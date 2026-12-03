//! Preemptible idle metadata maintenance, separate from conversational turns.

use super::*;

/// Mock fixtures can opt into a separate title queue without consuming their
/// conversational steps. This marker is ordinary prompt text, not an authority.
pub const AUTOMATIC_NAME_PROMPT_PREFIX: &str = "[automatic session title]";
const MAX_NAME_CHARS: usize = 80;

fn parse_name(items: &[Item]) -> Result<Option<String>> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Named {
        name: serde_json::Value,
    }
    let mut text = String::new();
    for item in items {
        match item {
            Item::Message {
                role: crate::item::Role::Assistant,
                text: part,
                ..
            } => text.push_str(part),
            Item::Reasoning { .. } => {}
            _ => bail!("the title response was not an assistant answer"),
        }
    }
    let named: Named = serde_json::from_str(text.trim()).context("invalid automatic title JSON")?;
    if named.name.is_null() {
        return Ok(None);
    }
    let name = named
        .name
        .as_str()
        .context("automatic title must be a string or null")?;
    let name = crate::session_store::validate_name(name)?;
    anyhow::ensure!(
        name.chars().count() <= MAX_NAME_CHARS,
        "automatic title exceeds {MAX_NAME_CHARS} characters"
    );
    Ok(Some(name.to_owned()))
}

fn notice(tx: &EventTx, error: &anyhow::Error) {
    // Metadata/provider diagnostics are human-only and bounded. Never invent a
    // conversation item or make a naming failure the conversational error.
    let report = diagnostic_error(error);
    let mut message: String = report.chars().take(1024).collect();
    if message.len() < report.len() {
        message.push('…');
    }
    let _ = tx.send(Event::Notice {
        source: "automatic_name".into(),
        message,
    });
}

impl Agent {
    /// Root-session policy opt-in. Children and ordinary fixtures default off.
    pub fn with_automatic_names(mut self, enabled: bool) -> Self {
        self.set_automatic_names(enabled);
        self
    }

    pub fn set_automatic_names(&mut self, enabled: bool) {
        self.automatic_names = enabled;
    }

    /// Try at most one eligible persisted title claim. The owner must cancel
    /// this future on new input/Stop/shutdown and bound its lifetime; dropping it
    /// does not lose completed auxiliary usage or its cancellation diagnostic.
    /// Naming errors are notices, not failures of the next conversational turn.
    pub async fn auto_name_if_due(&mut self, tx: &EventTx) -> Result<()> {
        if let Err(error) = self.try_automatic_name(tx).await {
            notice(tx, &error);
        }
        if let Err(error) = self.settle_automatic_names(tx) {
            notice(tx, &error);
        }
        Ok(())
    }

    /// Flush auxiliary facts after a dropped idle-maintenance future, including
    /// before the next main turn or final shutdown. Historical context accounting
    /// is unchanged; auxiliary usage never measures the main conversation.
    pub fn settle_automatic_names(&mut self, tx: &EventTx) -> Result<()> {
        self.flush_auxiliary(tx)?;
        // Ordinary naming/provider/metadata failures are nonfatal, but a
        // failed journal acceptance still poisons the session. Owners must
        // park before admitting another input turn when settlement fails.
        self.ensure_ready_for_input()
    }

    async fn try_automatic_name(&mut self, tx: &EventTx) -> Result<()> {
        if !self.automatic_names || self.phase() != Phase::Idle || !self.inbox.is_empty() {
            return Ok(());
        }
        // A failed request or interrupted tool exchange is not completed work.
        if !matches!(
            self.state.items().last(),
            Some(Item::Message {
                role: crate::item::Role::Assistant,
                ..
            })
        ) || self.human_turns() == 0
        {
            return Ok(());
        }
        let Some(path) = self.session_path().map(Path::to_path_buf) else {
            return Ok(());
        };
        let Some(store) = self.session_store.clone() else {
            return Ok(());
        };
        self.plugins.ensure_ready()?;
        let read_path = path.clone();
        let read_store = store.clone();
        let (cutoff, state) = tokio::task::spawn_blocking(move || -> Result<_> {
            let cutoff = read_store.context_measurement_start(&read_path)?;
            let state = read_store.automatic_name_state(&read_path)?;
            Ok((cutoff, state))
        })
        .await??;
        let Some(state) = state else { return Ok(()) };
        anyhow::ensure!(
            cutoff <= self.records().len(),
            "automatic title cutoff exceeds session history"
        );
        let through = u64::try_from(
            self.records()[cutoff..]
                .iter()
                .filter(
                    |record| matches!(record, SessionRecord::Item(item) if item.is_human_input()),
                )
                .count(),
        )?;
        let cadence = if state.name.is_some() { 3 } else { 1 };
        if through < state.attempted_through_human_turn.saturating_add(cadence) {
            return Ok(());
        }
        // A restored root may be eligible before its first main turn. Validate
        // its saved/explicit effort before claiming or dispatching auxiliary IO,
        // with the same fallback/error semantics as ordinary naming and chat.
        self.validate_startup_effort(tx).await?;
        let claim_path = path.clone();
        let claim_store = store.clone();
        let claim = tokio::task::spawn_blocking(move || {
            claim_store.claim_automatic_name(&claim_path, state.revision, through)
        })
        .await??;
        let Some(claim) = claim else { return Ok(()) };
        let generation = self.inbox.generation();
        self.flush_main_usage(tx)?;
        self.flush_auxiliary(tx)?;
        let mut items = self.plugins.materialize()?;
        let current = serde_json::to_string(&claim.name)?;
        items.push(Item::user(format!(
            "{AUTOMATIC_NAME_PROMPT_PREFIX}\nName this conversation for a list of saved sessions. \
             Do not continue the task or call tools. Return only {{\"name\":\"...\"}} or \
             {{\"name\":null}}. Use a concise, specific title of at most {MAX_NAME_CHARS} characters \
             in the conversation's language. Focus on the current/latest substantive human task, \
             not greetings, incidental tool output, or earlier unrelated work. Prefer the latest \
             human direction even when older context is longer. Current automatic title: {current}. \
             Return null if the task is still too vague to name, or the current title is already \
             appropriate. Change an existing title only when the new title is materially better."
        )));
        let request = AuxiliaryRequest {
            purpose: "session_name".into(),
            model: Some(self.state.model().to_owned()),
            effort: self.state.effort().map(str::to_owned),
            system: self.system.clone(),
            items,
            tools: self.tools.snapshot().specs(),
            output: Default::default(),
        };
        let mut cx = NativeInterceptorCx {
            conversation_id: self.conversation_id(),
            provider: self.provider.clone(),
            default_model: self.state.model().to_owned(),
            conversation: None,
            retry: *self.retry.pin()?,
            records: self.auxiliary.clone(),
            tx: tx.clone(),
        };
        let response = cx.complete(request).await;
        self.flush_auxiliary(tx)?;
        let Some(name) = parse_name(&response?.items)? else {
            return Ok(());
        };
        let saved = tokio::task::spawn_blocking(move || {
            store.save_automatic_name(&path, claim.revision, through, &name)
        })
        .await??;
        if let Some(saved) = saved {
            let _ = tx.send(Event::SessionNameChanged {
                path: saved.path,
                generation,
                revision: saved.revision,
                name: saved.name,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
