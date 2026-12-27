//! Optional harness capabilities. Supplying a store explicitly grants read access
//! to its catalog; callers must scope that store to the intended authority.
use async_trait::async_trait;
use bruh_core::{
    Item,
    action::Action,
    diagnostics::model_error,
    execution::{Host, HostEffect, Operation, validation},
    inbox::Inbox,
    messaging::{Kind, Outcome, OutcomeStatus, Receipt, SessionMessenger},
    provider::{ProviderId, Providers},
    session_store::{SessionCursor, SessionQuery, SessionStore},
    switching::{self, SessionSwitcher},
    tool::{MessageKind, MessageOutcome, MessageSent, MessageTarget},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

const MAX_BYTES: usize = 64 * 1024;
const MAX_HANDLES: usize = 4096;
#[derive(Default)]
struct Catalog {
    paths: BTreeMap<String, PathBuf>,
    /// Session titles as the store listed them, for a message's card.
    titles: BTreeMap<String, String>,
    cursors: BTreeMap<String, SessionCursor>,
    serial: usize,
}
impl Catalog {
    /// A session's id: stable for its journal, so one found by an earlier
    /// script still reads in the next, and opaque (no path crosses).
    fn handle(&mut self, path: &std::path::Path) -> Result<String, String> {
        let id = switching::session_handle(path);
        if !self.paths.contains_key(&id) && self.paths.len() >= MAX_HANDLES {
            return Err("catalog handle limit exceeded; start a new execution".into());
        }
        self.paths.insert(id.clone(), path.to_owned());
        Ok(id)
    }
    /// [`Self::handle`], remembering the session's title.
    fn handle_titled(
        &mut self,
        path: &std::path::Path,
        title: Option<&str>,
    ) -> Result<String, String> {
        let id = self.handle(path)?;
        match title.filter(|t| !t.trim().is_empty()) {
            Some(title) => self.titles.insert(id.clone(), title.to_owned()),
            None => self.titles.remove(&id),
        };
        Ok(id)
    }
    fn token(&mut self) -> Result<String, String> {
        if self.serial >= MAX_HANDLES {
            return Err("catalog handle limit exceeded; start a new execution".into());
        }
        self.serial += 1;
        Ok(format!("h{}", self.serial))
    }
}

/// External adapter, not an agent controller. Selections are queued for the
/// next idle boundary and compaction for a complete-history boundary; no operation
/// resumes, deletes, or directly mutates an agent.
pub struct HarnessHost {
    providers: Providers,
    inbox: Inbox,
    store: Option<Arc<dyn SessionStore>>,
    messenger: Option<Arc<dyn SessionMessenger>>,
    switcher: Option<Arc<dyn SessionSwitcher>>,
    generation: u64,
    catalog: Mutex<Catalog>,
}
impl HarnessHost {
    pub fn new(providers: Providers, inbox: Inbox, store: Option<Arc<dyn SessionStore>>) -> Self {
        let generation = inbox.snapshot().generation;
        Self {
            providers,
            inbox,
            store,
            messenger: None,
            switcher: None,
            generation,
            catalog: Mutex::default(),
        }
    }
    pub fn with_messenger(mut self, messenger: Arc<dyn SessionMessenger>) -> Self {
        self.messenger = Some(messenger);
        self
    }
    pub fn with_switcher(mut self, switcher: Arc<dyn SessionSwitcher>) -> Self {
        self.switcher = Some(switcher);
        self
    }
    fn current(&self) -> Result<(), String> {
        if self.inbox.snapshot().generation != self.generation {
            Err("session changed".into())
        } else {
            Ok(())
        }
    }
    /// The journal behind a session id, looked up in the store when this host
    /// has not handed it out itself (an id from an earlier execution or agent).
    async fn session_path(&self, id: &str) -> Result<PathBuf, String> {
        const UNKNOWN: &str = "unknown authorized session id; search the catalog first";
        if let Some(path) = self.catalog.lock().unwrap().paths.get(id).cloned() {
            return Ok(path);
        }
        let store = self.store.clone().ok_or(UNKNOWN)?;
        if !(id.len() == 13 && id.starts_with('s')) {
            return Err(UNKNOWN.into());
        }
        let wanted = id.to_owned();
        let found = tokio::task::spawn_blocking(
            move || -> Result<Option<(PathBuf, Option<String>)>, String> {
                let mut after = None;
                for _ in 0..500 {
                    let page = store
                        .list(&SessionQuery {
                            project: None,
                            after,
                            limit: 200,
                        })
                        .map_err(|e| model_error(&e))?;
                    if let Some(info) = page
                        .sessions
                        .iter()
                        .find(|i| switching::session_handle(&i.path) == wanted)
                    {
                        return Ok(Some((info.path.clone(), info.name.clone())));
                    }
                    match page.next {
                        Some(next) => after = Some(next),
                        None => break,
                    }
                }
                Ok(None)
            },
        )
        .await
        .map_err(|e| e.to_string())??;
        let (path, title) = found.ok_or(UNKNOWN)?;
        self.current()?;
        self.catalog
            .lock()
            .unwrap()
            .handle_titled(&path, title.as_deref())?;
        Ok(path)
    }
    /// `invoke`, adding to `effects` what it did that a frontend shows.
    async fn invoke(
        &self,
        name: &str,
        args: &Value,
        effects: &mut Vec<HostEffect>,
    ) -> Result<Value, String> {
        match name {
            "models.list" | "models.search" => {
                let query = args["query"].as_str().unwrap_or("").to_lowercase();
                let offset = args["offset"].as_u64().unwrap_or(0) as usize;
                let limit = args["limit"].as_u64().unwrap_or(25) as usize;
                let selected = args
                    .get("provider")
                    .map(|provider| serde_json::from_value::<ProviderId>(provider.clone()))
                    .transpose()
                    .map_err(|error| error.to_string())?;
                let mut rows = Vec::new();
                for provider in self.providers.instances() {
                    let name = &provider.id();
                    if selected.as_ref().is_some_and(|provider| provider != name) {
                        continue;
                    }
                    for model in provider.models().await {
                        if [&name.kind, &name.name, &model]
                            .into_iter()
                            .any(|value| value.to_lowercase().contains(&query))
                        {
                            rows.push((name.to_owned(), model));
                        }
                    }
                }
                let next = (offset.saturating_add(limit) < rows.len()).then_some(offset + limit);
                let mut models = Vec::new();
                for (name, model) in rows.into_iter().skip(offset).take(limit) {
                    let options = self
                        .providers
                        .get(&name)
                        .expect("registered")
                        .effort_options(&model)
                        .await;
                    models.push(json!({"provider":name,"model":model,"efforts":options.levels,"default_effort":options.default}));
                }
                Ok(json!({"models":models,"next_offset":next}))
            }
            "models.select" => {
                let provider: ProviderId = serde_json::from_value(args["provider"].clone())
                    .map_err(|error| error.to_string())?;
                let model = args["model"].as_str().expect("validated");
                let effort = args["effort"].as_str().map(str::to_owned);
                let entry = self.providers.get(&provider).ok_or("unknown provider")?;
                if !entry.models().await.iter().any(|m| m == model) {
                    return Err("unknown model for provider".into());
                }
                let options = entry.effort_options(model).await;
                if effort.as_ref().is_some_and(|e| !options.levels.contains(e)) {
                    return Err("unsupported effort".into());
                }
                let id = self
                    .inbox
                    .push_action_for(
                        self.generation,
                        Action::Select {
                            provider,
                            model: model.into(),
                            effort,
                        },
                    )
                    .ok_or("session changed")?;
                Ok(json!({"action_id":id,"status":"queued","applies":"next_turn"}))
            }
            "context.compact" => {
                let id = self
                    .inbox
                    .request_compaction_for(self.generation)
                    .ok_or("session changed")?;
                Ok(json!({"action_id":id,"status":"queued","applies":"next_boundary"}))
            }
            "self.name" => {
                let name = args["name"]
                    .as_str()
                    .map(|name| {
                        bruh_core::session_store::validate_name(name)
                            .map(str::to_owned)
                            .map_err(|error| model_error(&error))
                    })
                    .transpose()?;
                let id = self
                    .inbox
                    .push_action_for(self.generation, Action::Name(name))
                    .ok_or("session changed")?;
                Ok(json!({"action_id":id,"status":"queued","applies":"next_turn"}))
            }
            "self.inspect" => {
                let snapshot = self.inbox.snapshot();
                let session_id = snapshot
                    .session_path
                    .as_deref()
                    .map(switching::session_handle);
                let pending_switch = self
                    .inbox
                    .pending_switch_summary()
                    .map(|p| json!({"switch_id": p.switch_id, "target_id": p.target_id}));
                let settings = snapshot
                    .settings
                    .map(|s| json!({"provider":s.provider,"model":s.model,"effort":s.effort}));
                Ok(json!({
                    "generation": snapshot.generation,
                    "session_id": session_id,
                    "pending_switch": pending_switch,
                    "settings": settings,
                    "pending_actions": snapshot.actions.len(),
                    "scratchpad": bruh_core::process::Journal::current().scratchpad(),
                }))
            }
            "sessions.switch" => {
                let call_cx = bruh_core::execution::current_call();
                if call_cx.as_ref().is_some_and(|cx| !cx.foreground) {
                    return Err(
                        "background: sessions.switch must be called from a foreground script"
                            .into(),
                    );
                }
                let switcher = self
                    .switcher
                    .as_ref()
                    .ok_or("session switching not granted")?;
                let id = args["id"].as_str().expect("validated");
                let handoff = args
                    .get("handoff")
                    .and_then(Value::as_str)
                    .map(switching::validate_handoff)
                    .transpose()?;
                let target_path = self.session_path(id).await?;
                let source_path = self.inbox.snapshot().session_path;
                if source_path
                    .as_deref()
                    .is_some_and(|src| switching::same_file(src, &target_path))
                {
                    return Err("self: already in that session".into());
                }
                let (target, stops) = switcher
                    .preflight(source_path.as_deref(), &target_path, id, handoff.is_some())
                    .await?;
                let req = self.inbox.queue_switch_for(
                    self.generation,
                    call_cx.map(|cx| cx.call_id),
                    target,
                    handoff,
                    stops,
                )?;
                Ok(json!({
                    "switch_id": req.switch_id,
                    "status": "queued",
                    "applies": "turn_end",
                    "stops": {
                        "processes": req.stops.processes,
                        "active_agents": req.stops.active_agents,
                    },
                    "target": {
                        "id": req.target.id,
                        "name": req.target.name,
                        "provider": req.target.provider,
                        "model": req.target.model,
                        "project": req.target.project,
                    },
                }))
            }
            "sessions.cancelSwitch" => {
                let _ = self
                    .switcher
                    .as_ref()
                    .ok_or("session switching not granted")?;
                let cancelled = self.inbox.cancel_switch_for(self.generation)?;
                Ok(json!({"cancelled": cancelled}))
            }
            "sessions.send" | "sessions.ask" => {
                let messenger = self
                    .messenger
                    .as_ref()
                    .ok_or("session messaging not granted")?;
                let id = args["id"].as_str().expect("validated");
                let target = self.session_path(id).await?;
                let message = args["message"].as_str().expect("validated");
                let request = name == "sessions.ask" || args["request"].as_bool().unwrap_or(false);
                let receipt = messenger
                    .send(&target.to_string_lossy(), message, request)
                    .await?;
                let title = self
                    .catalog
                    .lock()
                    .unwrap()
                    .titles
                    .get(id)
                    .cloned()
                    .unwrap_or_default();
                let (kind, request_id) = match receipt.kind {
                    Kind::Request => (MessageKind::Request, receipt.request_id.clone()),
                    Kind::Note => (MessageKind::Note, String::new()),
                };
                let sent = MessageSent::new(
                    MessageTarget::Session {
                        id: id.to_owned(),
                        title,
                    },
                    kind,
                    request_id,
                    message,
                );
                if name != "sessions.ask" {
                    effects.push(HostEffect::Message(sent));
                    return Ok(queue_receipt(receipt));
                }
                let (result, outcome) = match messenger.wait(&receipt.request_id).await {
                    Ok(outcome) => settled(outcome),
                    Err(error) => {
                        let seen = MessageOutcome::failure(&error);
                        (Err(error), seen)
                    }
                };
                effects.push(HostEffect::Message(sent.awaited(Some(outcome))));
                result
            }
            "sessions.wait" => {
                let messenger = self
                    .messenger
                    .as_ref()
                    .ok_or("session messaging not granted")?;
                answer(
                    messenger
                        .wait(args["requestId"].as_str().expect("validated"))
                        .await?,
                )
            }
            "sessions.search" => {
                let store = self.store.clone().ok_or("session access not granted")?;
                let after = if let Some(token) = args["cursor"].as_str() {
                    Some(
                        self.catalog
                            .lock()
                            .unwrap()
                            .cursors
                            .get(token)
                            .cloned()
                            .ok_or("unknown catalog cursor")?,
                    )
                } else {
                    None
                };
                let project = args["project"].as_str().map(str::to_owned);
                if after.as_ref().is_some_and(|c| c.project != project) {
                    return Err("cursor project does not match".into());
                }
                let limit = args["limit"].as_u64().unwrap_or(25) as usize;
                let terms: Vec<String> = args["query"]
                    .as_str()
                    .map(|q| {
                        q.to_lowercase()
                            .split_whitespace()
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let page = tokio::task::spawn_blocking(move || {
                    search_sessions(store.as_ref(), project, after, limit, &terms)
                })
                .await
                .map_err(|e| e.to_string())??;
                self.current()?;
                if page.sessions.len() > limit {
                    return Err("store exceeded page limit".into());
                }
                let current_path = self.inbox.snapshot().session_path;
                let mut catalog = self.catalog.lock().unwrap();
                let mut sessions = Vec::new();
                for info in page.sessions {
                    let id = catalog.handle_titled(&info.path, info.name.as_deref())?;
                    let current = current_path
                        .as_deref()
                        .is_some_and(|cur| switching::same_file(cur, &info.path));
                    sessions.push(json!({"id":id,"name":info.name,"provider":info.meta.provider,"model":info.meta.model,"project":info.meta.cwd,"activity":info.activity,"revision":info.revision,"current":current}));
                }
                let next = if let Some(cursor) = page.next {
                    let id = catalog.token()?;
                    catalog.cursors.insert(id.clone(), cursor);
                    Some(id)
                } else {
                    None
                };
                Ok(json!({"sessions":sessions,"next_cursor":next}))
            }
            "sessions.read" => {
                let store = self.store.clone().ok_or("session access not granted")?;
                let path = self
                    .session_path(args["id"].as_str().expect("validated"))
                    .await?;
                let offset = args["offset"].as_u64().unwrap_or(0) as usize;
                let limit = args["limit"].as_u64().unwrap_or(25) as usize;
                tokio::task::spawn_blocking(move || {
                    let loaded = store.load(&path).map_err(|e| model_error(&e))?;
                    let count = loaded.items.len();
                    let mut items = Vec::new();
                    // A page ends where the next item would pass the byte
                    // bound, rather than failing; one item larger than the
                    // whole bound is cut, saying so.
                    let mut size = 64;
                    let mut taken = 0;
                    for item in loaded.items.into_iter().skip(offset).take(limit) {
                        // Opaque provider state and images are deliberately not exported.
                        let (kind, mut text) = match item {
                            Item::Message { role, text, .. } => {
                                (format!("{role:?}").to_lowercase(), text)
                            }
                            Item::Reasoning { text, .. } => ("reasoning".into(), text),
                            Item::ToolCall { name, args, .. } => {
                                ("tool_call".into(), format!("{name}: {args}"))
                            }
                            Item::ToolResult { output, .. } => ("tool_result".into(), output.into()),
                        };
                        let room = MAX_BYTES - 1024 - size;
                        let cost =
                            |text: &str| Value::from(text).to_string().len() + kind.len() + 24;
                        if cost(&text) > room {
                            if !items.is_empty() {
                                break;
                            }
                            let total = text.len();
                            let mut keep = room;
                            while keep > 0
                                && cost(&text[..text.floor_char_boundary(keep)]) + 64 > room
                            {
                                keep /= 2;
                            }
                            text.truncate(text.floor_char_boundary(keep));
                            text.push_str(&format!("\n[cut: {} of {total} bytes]", text.len()));
                        }
                        size += cost(&text);
                        taken += 1;
                        items.push(json!({"kind":kind,"text":text}));
                    }
                    let next = offset.saturating_add(taken);
                    bounded(json!({"items":items,"next_offset":(next<count).then_some(next)}))
                })
                .await
                .map_err(|e| e.to_string())?
            }
            _ => Err("unknown harness operation".into()),
        }
    }
}
fn queue_receipt(receipt: Receipt) -> Value {
    let kind = match receipt.kind {
        Kind::Note => "note",
        Kind::Request => "request",
    };
    json!({"requestId":receipt.request_id,"kind":kind,"status":"queued"})
}
fn answer(outcome: Outcome) -> Result<Value, String> {
    settled(outcome).0
}

/// What a session request came to, for the model and for its message card,
/// from one reading of its status: the model's text is bounded with
/// `truncated`, the card's by [`MessageOutcome`] with the whole size.
fn settled(outcome: Outcome) -> (Result<Value, String>, MessageOutcome) {
    let status = match outcome.status {
        OutcomeStatus::Completed => "completed",
        OutcomeStatus::Stopped => "stopped",
        OutcomeStatus::Failed => "failed",
        OutcomeStatus::Discarded => "discarded",
        OutcomeStatus::Interrupted => "interrupted",
    };
    let completed = outcome.status == OutcomeStatus::Completed;
    let seen = if completed {
        MessageOutcome::answer(&outcome.text)
    } else if outcome.text.is_empty() {
        MessageOutcome::failure(&format!(
            "session request {} {status}",
            outcome.receipt.request_id
        ))
    } else {
        MessageOutcome::failure(&format!(
            "session request {} {status}\n{}",
            outcome.receipt.request_id, outcome.text
        ))
    };
    let mut text = outcome.text;
    let truncated = text.len() > MAX_BYTES / 8;
    if truncated {
        let mut end = MAX_BYTES / 8;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    if !completed && outcome.receipt.kind == Kind::Request {
        let detail = if text.is_empty() {
            String::new()
        } else {
            format!("\n{text}")
        };
        return (
            Err(format!(
                "session request {} {status}{detail}",
                outcome.receipt.request_id
            )),
            seen,
        );
    }
    (
        Ok(
            json!({"requestId":outcome.receipt.request_id,"status":status,"text":text,"truncated":truncated}),
        ),
        seen,
    )
}

/// A page of sessions; with `terms`, only those whose name, project, model,
/// provider or journal name contain every term, scanning on until the page is
/// full. The cursor then follows the last match.
fn search_sessions(
    store: &dyn SessionStore,
    project: Option<String>,
    after: Option<SessionCursor>,
    limit: usize,
    terms: &[String],
) -> Result<bruh_core::session_store::SessionPage, String> {
    if terms.is_empty() {
        return store
            .list(&SessionQuery {
                project,
                after,
                limit,
            })
            .map_err(|e| model_error(&e));
    }
    let mut found = Vec::new();
    let mut after = after;
    for _ in 0..500 {
        let page = store
            .list(&SessionQuery {
                project: project.clone(),
                after: after.clone(),
                limit: 200,
            })
            .map_err(|e| model_error(&e))?;
        for info in page.sessions {
            let haystack = format!(
                "{} {} {} {} {}",
                info.name.as_deref().unwrap_or(""),
                info.meta.cwd,
                info.meta.model,
                serde_json::to_string(&info.meta.provider).unwrap_or_default(),
                info.path
                    .file_stem()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default(),
            )
            .to_lowercase();
            if terms.iter().all(|t| haystack.contains(t.as_str())) {
                found.push(info);
                if found.len() == limit {
                    let last = found.last().expect("one found");
                    let next = SessionCursor {
                        activity: last.activity,
                        path: last.path.clone(),
                        project: project.clone(),
                    };
                    return Ok(bruh_core::session_store::SessionPage {
                        sessions: found,
                        next: Some(next),
                    });
                }
            }
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    Ok(bruh_core::session_store::SessionPage {
        sessions: found,
        next: None,
    })
}

fn bounded(value: Value) -> Result<Value, String> {
    if value.to_string().len() > MAX_BYTES {
        Err("operation output exceeds 64 KiB; request a smaller page".into())
    } else {
        Ok(value)
    }
}
fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
fn string() -> Value {
    json!({"type":"string"})
}
fn provider_schema() -> Value {
    object(json!({"type":string(),"name":string()}), &["type", "name"])
}
fn nullable_string() -> Value {
    json!({"type":["string","null"]})
}
fn integer() -> Value {
    json!({"type":"integer","minimum":0})
}
fn array(items: Value) -> Value {
    json!({"type":"array","items":items})
}
fn operation(name: &str, description: &str, input: Value, output: Value) -> Operation {
    Operation {
        name: name.into(),
        description: description.into(),
        input_schema: input,
        output_schema: Some(output),
        mcp: None,
    }
}
#[async_trait]
impl Host for HarnessHost {
    fn snapshot(&self) -> Option<Arc<dyn Host>> {
        let mut snapshot = Self::new(
            self.providers.clone(),
            self.inbox.clone(),
            self.store.clone(),
        );
        snapshot.messenger = self
            .messenger
            .as_ref()
            .and_then(|messenger| messenger.snapshot());
        snapshot.switcher = self
            .switcher
            .as_ref()
            .and_then(|switcher| switcher.snapshot());
        Some(Arc::new(snapshot))
    }
    fn operations(&self) -> Vec<Operation> {
        let paging = json!({"offset":{"type":"integer","minimum":0,"maximum":1000000},"limit":{"type":"integer","minimum":1,"maximum":100},"provider":provider_schema(),"query":string()});
        let model = object(
            json!({"provider":provider_schema(),"model":string(),"efforts":array(string()),"default_effort":nullable_string()}),
            &["provider", "model", "efforts", "default_effort"],
        );
        let models = object(
            json!({"models":array(model),"next_offset":{"type":["integer","null"]}}),
            &["models", "next_offset"],
        );
        let settings = object(
            json!({"provider":provider_schema(),"model":string(),"effort":nullable_string()}),
            &["provider", "model", "effort"],
        );
        let mut ops = vec![
            operation(
                "models.list",
                "List explicit provider/model pairs; never infer a provider.",
                object(paging.clone(), &[]),
                models.clone(),
            ),
            operation(
                "models.search",
                "Substring search of provider and model names.",
                object(paging, &[]),
                models,
            ),
            operation(
                "models.select",
                "Switch the calling agent’s own model on its next idle turn. To switch a child, ask it to call models.select itself. Receipt is acceptance, not application.",
                object(
                    json!({"provider":provider_schema(),"model":string(),"effort":nullable_string()}),
                    &["provider", "model"],
                ),
                object(
                    json!({"action_id":integer(),"status":{"const":"queued"},"applies":{"const":"next_turn"}}),
                    &["action_id", "status", "applies"],
                ),
            ),
            operation(
                "context.compact",
                "Request compaction of the current agent's context at the next complete-history boundary, before its next model step. Receipt is acceptance, not completion; return from the script so its tool exchange can finish. Duplicate requests share one action. Uses the configured compactor, not the session archive.",
                object(json!({}), &[]),
                object(
                    json!({"action_id":integer(),"status":{"const":"queued"},"applies":{"const":"next_boundary"}}),
                    &["action_id", "status", "applies"],
                ),
            ),
            operation(
                "self.name",
                "Name the current session in the session list, as :name does; null clears it. A name given here is a manual name: automatic naming no longer changes it. Queued for when the agent is idle; receipt is acceptance, not application.",
                object(
                    json!({"name":{"anyOf":[{"type":"string","minLength":1,"maxLength":256},{"type":"null"}]}}),
                    &["name"],
                ),
                object(
                    json!({"action_id":integer(),"status":{"const":"queued"},"applies":{"const":"next_turn"}}),
                    &["action_id", "status", "applies"],
                ),
            ),
            operation(
                "self.inspect",
                "Inspect current generation, opaque session_id, pending switch, settings, queued action count and optional session scratchpad path; no conversation or credentials.",
                object(json!({}), &[]),
                object(
                    json!({
                        "generation": integer(),
                        "session_id": nullable_string(),
                        "pending_switch": {"anyOf": [object(json!({"switch_id": string(), "target_id": string()}), &["switch_id", "target_id"]), {"type": "null"}]},
                        "settings": {"anyOf": [settings, {"type": "null"}]},
                        "pending_actions": integer(),
                        "scratchpad": nullable_string()
                    }),
                    &[
                        "generation",
                        "session_id",
                        "pending_switch",
                        "settings",
                        "pending_actions",
                        "scratchpad",
                    ],
                ),
            ),
        ];
        if self.store.is_some() {
            let session = object(
                json!({"id":string(),"name":nullable_string(),"provider":provider_schema(),"model":string(),"project":string(),"activity":{"type":"integer"},"revision":integer(),"current":{"type":"boolean"}}),
                &[
                    "id", "name", "provider", "model", "project", "activity", "revision", "current",
                ],
            );
            ops.push(operation("sessions.search", "Browse authorized session metadata, newest first, optionally filtered by exact project and by query: words that must all appear in the session's name, project, model or provider (not its conversation). Ids are opaque and stay valid across scripts; cursors only within one. Each entry marks current: true for the active session.",object(json!({"query":string(),"project":string(),"cursor":string(),"limit":{"type":"integer","minimum":1,"maximum":100}}), &[]),object(json!({"sessions":array(session),"next_cursor":nullable_string()}), &["sessions","next_cursor"])));
            ops.push(operation("sessions.read", "Read a bounded page of current conversation items from an authorized catalog id. No path reads; opaque provider state and images omitted.",object(json!({"id":string(),"offset":{"type":"integer","minimum":0,"maximum":1000000},"limit":{"type":"integer","minimum":1,"maximum":100}}), &["id"]),object(json!({"items":array(object(json!({"kind":string(),"text":string()}), &["kind","text"])),"next_offset":{"type":["integer","null"]}}), &["items","next_offset"])));
            if self.switcher.is_some() {
                let target = object(
                    json!({"id":string(),"name":nullable_string(),"provider":provider_schema(),"model":string(),"project":string()}),
                    &["id", "name", "provider", "model", "project"],
                );
                let stops = object(
                    json!({"processes":integer(),"active_agents":integer()}),
                    &["processes", "active_agents"],
                );
                ops.push(operation(
                    "sessions.switch",
                    "Queue an exec-style switch from this session into an authorized target session at turn end. Cleanly tears down outgoing session resources (10 s bounded grace) while preserving the outgoing journal on disk, then opens the target and optionally delivers an agent-origin handoff. Foreground scripts only; finish your turn without further tool calls so the switch applies.",
                    object(
                        json!({"id":string(),"handoff":{"type":"string","minLength":1,"maxLength":65536}}),
                        &["id"],
                    ),
                    object(
                        json!({"switch_id":string(),"status":{"const":"queued"},"applies":{"const":"turn_end"},"stops":stops,"target":target}),
                        &["switch_id", "status", "applies", "stops", "target"],
                    ),
                ));
                ops.push(operation(
                    "sessions.cancelSwitch",
                    "Withdraw a session switch queued earlier in this turn.",
                    object(json!({}), &[]),
                    object(json!({"cancelled":{"type":"boolean"}}), &["cancelled"]),
                ));
            }
        }
        if self.messenger.is_some() {
            let receipt = object(
                json!({"requestId":string(),"kind":{"enum":["note","request"]},"status":{"const":"queued"}}),
                &["requestId", "kind", "status"],
            );
            let reply = object(
                json!({"requestId":string(),"status":{"const":"completed"},"text":string(),"truncated":{"type":"boolean"}}),
                &["requestId", "status", "text", "truncated"],
            );
            if self.store.is_some() {
                ops.push(operation(
                    "sessions.send",
                    "Queue a peer-session note, or an explicit request with request=true. Use an authorized session id: one sessions.search found (now or earlier), or the one a session message's header names. Queue acceptance is not model delivery. Source identity is supplied by the live session grant. Does not resume offline sessions or execute colon commands.",
                    object(json!({"id":string(),"message":{"type":"string","minLength":1,"maxLength":65536},"request":{"type":"boolean"}}), &["id", "message"]),
                    receipt,
                ));
                ops.push(operation(
                    "sessions.ask",
                    "Queue an explicit peer-session request and await the final reply of the turn consuming it. Use a background script to keep this turn free. Failed or stopped requests reject; dropping the wait never stops accepted recipient work. No implicit tree ancestry or automatic reply loop.",
                    object(json!({"id":string(),"message":{"type":"string","minLength":1,"maxLength":65536}}), &["id", "message"]),
                    reply,
                ));
            }
            ops.push(operation(
                "sessions.wait",
                "Await a previously queued note or request authorized to this source. Notes report delivery as data: completed means accepted without a reply, discarded means the note was dropped before acceptance, and interrupted means delivery is uncertain. Failed/stopped requests reject. Detaching does not cancel recipient work.",
                object(json!({"requestId":string()}), &["requestId"]),
                object(
                    json!({"requestId":string(),"status":{"enum":["completed","stopped","failed","discarded","interrupted"]},"text":string(),"truncated":{"type":"boolean"}}),
                    &["requestId", "status", "text", "truncated"],
                ),
            ));
        }
        ops
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        self.call_with_effects(name, args).await.0
    }
    async fn call_with_effects(
        &self,
        name: &str,
        args: Value,
    ) -> (Result<Value, String>, Vec<HostEffect>) {
        let mut effects = Vec::new();
        let result = self.checked(name, args, &mut effects).await;
        (result, effects)
    }
}

impl HarnessHost {
    async fn checked(
        &self,
        name: &str,
        args: Value,
        effects: &mut Vec<HostEffect>,
    ) -> Result<Value, String> {
        self.current()?;
        let op = self
            .operations()
            .into_iter()
            .find(|op| op.name == name)
            .ok_or("unknown or unauthorized harness operation")?;
        validation::validate(&op.input_schema, &args)?;
        let value = bounded(self.invoke(name, &args, effects).await?)?;
        self.current()?;
        validation::validate(op.output_schema.as_ref().expect("output contract"), &value)?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::{
        EventTx,
        provider::{EffortOptions, Provider, Request, Response},
        session::{Loaded, Meta, SessionWriter},
        session_store::{SessionInfo, SessionPage},
    };
    use std::path::Path;

    mod instances;
    mod messaging;
    mod switching;

    struct Fake;
    #[async_trait]
    impl Provider for Fake {
        fn name(&self) -> &str {
            "fake"
        }
        fn default_model(&self) -> &str {
            "one"
        }
        async fn models(&self) -> Vec<String> {
            vec!["one".into(), "two".into()]
        }
        async fn effort_options(&self, _: &str) -> EffortOptions {
            EffortOptions {
                levels: vec!["low".into()],
                default: None,
            }
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
            panic!("must never infer")
        }
    }
    fn host(store: Option<Arc<dyn SessionStore>>) -> HarnessHost {
        let mut providers = Providers::new();
        providers.register(Arc::new(Fake));
        HarnessHost::new(providers, Inbox::new(), store)
    }
    #[tokio::test]
    async fn selection_is_only_a_queue_receipt_and_validates_explicit_pairs() {
        let h = host(None);
        for args in [
            json!({"provider":{"type":"missing","name":"default"},"model":"one"}),
            json!({"provider":{"type":"fake","name":"default"},"model":"missing"}),
            json!({"provider":{"type":"fake","name":"default"},"model":"one","effort":"high"}),
            json!({"provider":"fake","model":"one"}),
            json!({"provider":"fake/default","model":"one"}),
            json!({"provider":{"type":"fake"},"model":"one"}),
            json!({"model":"one"}),
        ] {
            assert!(h.call("models.select", args).await.is_err());
        }
        assert!(h.inbox.snapshot().actions.is_empty());
        let result = h
            .call(
                "models.select",
                json!({"provider":{"type":"fake","name":"default"},"model":"one","effort":"low"}),
            )
            .await
            .unwrap();
        assert_eq!(result["applies"], "next_turn");
        assert_eq!(result["status"], "queued");
        assert!(h.inbox.snapshot().settings.is_none());
        assert_eq!(h.inbox.snapshot().actions.len(), 1);
    }
    #[tokio::test]
    async fn naming_the_session_queues_the_name_action_and_validates_first() {
        let h = host(None);
        for args in [
            json!({}),
            json!({"name":""}),
            json!({"name":"   "}),
            json!({"name":"two\nlines"}),
            json!({"name":"x".repeat(257)}),
        ] {
            assert!(h.call("self.name", args).await.is_err());
        }
        assert!(h.inbox.snapshot().actions.is_empty());
        let receipt = h
            .call("self.name", json!({"name":"  Split the home page  "}))
            .await
            .unwrap();
        assert_eq!(receipt["status"], "queued");
        assert_eq!(receipt["applies"], "next_turn");
        h.call("self.name", json!({"name":null})).await.unwrap();
        let actions: Vec<_> = h
            .inbox
            .snapshot()
            .actions
            .into_iter()
            .map(|pending| pending.action)
            .collect();
        assert_eq!(
            actions,
            [
                Action::Name(Some("Split the home page".into())),
                Action::Name(None)
            ]
        );
        let execution = crate::execute(
            "import {self} from 'bruh'; return await self.name({name: 'From a script'})",
            Arc::new(host(None)),
            crate::Limits::default(),
        )
        .await
        .unwrap();
        assert_eq!(execution.value["status"], "queued");
    }
    #[tokio::test]
    async fn context_compaction_is_a_coalesced_receipt_without_a_store_grant() {
        let h = host(None);
        let receipt = h.call("context.compact", json!({})).await.unwrap();
        assert_eq!(receipt["status"], "queued");
        assert_eq!(receipt["applies"], "next_boundary");
        assert!(receipt["action_id"].is_u64());
        assert_eq!(h.call("context.compact", json!({})).await.unwrap(), receipt);
        let snapshot = h.inbox.snapshot();
        assert_eq!(snapshot.actions.len(), 1);
        assert_eq!(snapshot.actions[0].action, Action::Compact);
        assert!(!snapshot.actions[0].running);
        assert!(snapshot.settings.is_none());
    }
    #[tokio::test]
    async fn context_compaction_validates_before_queuing_and_rejects_stale_hosts() {
        let mut h = host(None);
        for args in [Value::Null, json!([]), json!({"summary":"replacement"})] {
            assert!(h.call("context.compact", args).await.is_err());
        }
        assert!(h.inbox.snapshot().actions.is_empty());
        h.generation += 1;
        assert_eq!(
            h.call("context.compact", json!({})).await.unwrap_err(),
            "session changed"
        );
        assert!(h.inbox.snapshot().actions.is_empty());
    }
    #[tokio::test]
    async fn context_compaction_is_discoverable_and_works_as_an_import_and_global() {
        for source in [
            "return await context.compact({})",
            "import {context} from 'bruh'; return await context.compact({})",
            "return await tools.call('context.compact', {})",
        ] {
            let h = Arc::new(host(None));
            let execution = crate::execute(source, h.clone(), crate::Limits::default())
                .await
                .unwrap();
            assert_eq!(execution.value["status"], "queued", "{source}");
            assert_eq!(execution.value["applies"], "next_boundary");
            assert_eq!(h.inbox.snapshot().actions.len(), 1);
        }
        let execution = crate::execute(
            "return {search: tools.search('context.compact'), description: tools.describe('context.compact')}",
            Arc::new(host(None)),
            crate::Limits::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            execution.value["search"]["results"][0]["name"],
            "context.compact"
        );
        assert!(
            execution.value["description"]["declaration"]
                .as_str()
                .unwrap()
                .contains("next_boundary")
        );
    }
    #[tokio::test]
    async fn model_pagination_search_and_schema_bounds() {
        let h = host(None);
        let page = h.call("models.list", json!({"limit":1})).await.unwrap();
        assert_eq!(page["models"][0]["model"], "one");
        assert_eq!(page["next_offset"], 1);
        let page = h
            .call("models.search", json!({"query":"TWO"}))
            .await
            .unwrap();
        assert_eq!(page["models"].as_array().unwrap().len(), 1);
        for args in [
            json!({"limit":0}),
            json!({"limit":101}),
            json!({"offset":-1}),
            json!({"unknown":true}),
        ] {
            assert!(h.call("models.list", args).await.is_err());
        }
    }
    #[tokio::test]
    async fn named_instances_keep_distinct_models_filters_search_and_selections() {
        let mut providers = Providers::new();
        for name in ["alpha", "beta"] {
            providers.register(Arc::new(bruh_core::provider::Instance::new(
                name.into(),
                Arc::new(Fake),
            )));
        }
        let h = Arc::new(HarnessHost::new(providers, Inbox::new(), None));
        let alpha = json!({"type":"fake","name":"alpha"});
        let beta = json!({"type":"fake","name":"beta"});
        let all = h.call("models.list", json!({})).await.unwrap();
        assert_eq!(all["models"].as_array().unwrap().len(), 4);
        assert_eq!(all["models"][0]["provider"], alpha);
        assert_eq!(all["models"][2]["provider"], beta);
        let filtered = h
            .call("models.list", json!({"provider":beta}))
            .await
            .unwrap();
        assert_eq!(filtered["models"].as_array().unwrap().len(), 2);
        assert!(
            filtered["models"]
                .as_array()
                .unwrap()
                .iter()
                .all(|model| model["provider"] == beta)
        );
        let searched = h
            .call("models.search", json!({"query":"ALPHA"}))
            .await
            .unwrap();
        assert_eq!(searched["models"].as_array().unwrap().len(), 2);
        assert!(
            searched["models"]
                .as_array()
                .unwrap()
                .iter()
                .all(|model| model["provider"] == alpha)
        );
        let narrowed = h
            .call("models.search", json!({"query":"two","provider":beta}))
            .await
            .unwrap();
        assert_eq!(narrowed["models"].as_array().unwrap().len(), 1);
        assert_eq!(narrowed["models"][0]["provider"], beta);
        for provider in [json!("fake"), json!("fake/beta"), json!({"type":"fake"})] {
            assert!(
                h.call("models.list", json!({"provider":provider}))
                    .await
                    .is_err()
            );
        }
        let execution = crate::execute(
            "const found = await models.list({provider:{type:'fake',name:'beta'}}); \
             const selected = found.models[0]; \
             await models.select({provider:selected.provider,model:selected.model}); \
             return selected;",
            h.clone(),
            crate::Limits::default(),
        )
        .await
        .unwrap();
        assert_eq!(execution.value["provider"], beta);
        assert_eq!(
            h.inbox.snapshot().actions[0].action,
            Action::Select {
                provider: ProviderId::new("fake", "beta"),
                model: "one".into(),
                effort: None,
            }
        );
    }
    #[tokio::test]
    async fn inspect_exposes_invocation_scoped_optional_scratchpad() {
        let h = host(None);
        assert_eq!(
            h.call("self.inspect", json!({})).await.unwrap()["scratchpad"],
            Value::Null
        );
        let scratchpad = PathBuf::from("/captured/session/scratch");
        let value = bruh_core::process::Journal::new(None)
            .with_scratchpad(Some(&scratchpad))
            .enter(h.call("self.inspect", json!({})))
            .await
            .unwrap();
        assert_eq!(value["scratchpad"], scratchpad.to_string_lossy().as_ref());
        let operation = h
            .operations()
            .into_iter()
            .find(|op| op.name == "self.inspect")
            .unwrap();
        let schema = operation.output_schema.unwrap();
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("scratchpad"))
        );
        validation::validate(&schema, &value).unwrap();
    }

    #[tokio::test]
    async fn store_capabilities_are_opt_in_and_stale_snapshots_fail() {
        let mut h = host(None);
        assert!(
            !h.operations()
                .iter()
                .any(|op| op.name.starts_with("sessions."))
        );
        assert!(
            h.call("sessions.read", json!({"id":"/etc/passwd"}))
                .await
                .is_err()
        );
        h.generation += 1;
        assert!(
            h.call("self.inspect", json!({}))
                .await
                .unwrap_err()
                .contains("session changed")
        );
        assert!(
            h.call(
                "models.select",
                json!({"provider":{"type":"fake","name":"default"},"model":"one"})
            )
            .await
            .is_err()
        );
        assert!(h.inbox.snapshot().actions.is_empty());
    }
    struct Store;
    fn info(n: i64) -> SessionInfo {
        SessionInfo {
            path: PathBuf::from(format!("/authorized/{n}")),
            name: Some(format!("session {n}")),
            meta: Meta {
                provider: ProviderId::default_instance("fake"),
                model: "one".into(),
                cwd: "project".into(),
            },
            activity: n,
            revision: 1,
        }
    }
    impl SessionStore for Store {
        fn create(&self, _: &Path, _: &Meta) -> anyhow::Result<Box<dyn SessionWriter>> {
            panic!("read only")
        }
        fn open(&self, _: &Path) -> anyhow::Result<Box<dyn SessionWriter>> {
            panic!("read only")
        }
        fn load(&self, path: &Path) -> anyhow::Result<Loaded> {
            assert_eq!(path, Path::new("/authorized/1"));
            Ok(Loaded {
                meta: info(1).meta,
                records: vec![],
                items: vec![Item::user("hello"), Item::assistant("world")],
                usage: vec![],
                auxiliary: vec![],
            })
        }
        fn list(&self, query: &SessionQuery) -> anyhow::Result<SessionPage> {
            // Lookups and queries scan the whole catalog in large pages.
            if query.limit > 1 {
                let sessions = [info(1), info(2)]
                    .into_iter()
                    .filter(|s| query.after.as_ref().is_none_or(|a| s.activity > a.activity))
                    .collect();
                return Ok(SessionPage {
                    sessions,
                    next: None,
                });
            }
            Ok(if query.after.is_some() {
                SessionPage {
                    sessions: vec![info(2)],
                    next: None,
                }
            } else {
                SessionPage {
                    sessions: vec![info(1)],
                    next: Some(SessionCursor {
                        activity: 1,
                        path: info(1).path,
                        project: query.project.clone(),
                    }),
                }
            })
        }
        fn metadata(&self, _: &Path) -> anyhow::Result<SessionInfo> {
            panic!("no arbitrary path validation")
        }
        fn rename(&self, _: &Path, _: u64, _: Option<&str>) -> anyhow::Result<SessionInfo> {
            panic!("read only")
        }
        fn reconcile(&self) -> anyhow::Result<Vec<String>> {
            panic!("read only")
        }
    }
    #[tokio::test]
    async fn catalog_scopes_reads_and_cursor_pages() {
        let h = host(Some(Arc::new(Store)));
        assert!(
            h.call("sessions.read", json!({"id":"/authorized/1"}))
                .await
                .is_err()
        );
        let page = h
            .call("sessions.search", json!({"limit":1,"project":"project"}))
            .await
            .unwrap();
        assert!(page["sessions"][0].get("path").is_none());
        assert_eq!(
            page["sessions"][0]["provider"],
            json!({"type":"fake","name":"default"})
        );
        let id = page["sessions"][0]["id"].clone();
        let read = h
            .call("sessions.read", json!({"id":id,"limit":1}))
            .await
            .unwrap();
        assert_eq!(read["items"][0]["text"], "hello");
        assert_eq!(read["next_offset"], 1);
        let read = h
            .call("sessions.read", json!({"id":id,"limit":1,"offset":1}))
            .await
            .unwrap();
        assert_eq!(read["items"][0]["text"], "world");
        assert!(read["next_offset"].is_null());
        assert!(
            h.call(
                "sessions.search",
                json!({"limit":1,"cursor":page["next_cursor"]})
            )
            .await
            .is_err()
        );
        let next = h
            .call(
                "sessions.search",
                json!({"limit":1,"project":"project","cursor":page["next_cursor"]}),
            )
            .await
            .unwrap();
        assert_eq!(next["sessions"][0]["name"], "session 2");
        assert!(next["next_cursor"].is_null());
        // Ids are stable: a later execution reads one it did not hand out,
        // because the store still lists that session. Ids it does not list fail.
        let fresh = h.snapshot().unwrap();
        let read = fresh.call("sessions.read", json!({"id":id})).await.unwrap();
        assert_eq!(read["items"][0]["text"], "hello");
        assert!(
            fresh
                .call("sessions.read", json!({"id":"s000000000000"}))
                .await
                .unwrap_err()
                .contains("unknown authorized session id")
        );
        let found = fresh
            .call("sessions.search", json!({"query":"Session 2"}))
            .await
            .unwrap();
        assert_eq!(found["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(found["sessions"][0]["name"], "session 2");
    }

    struct BigStore;
    impl SessionStore for BigStore {
        fn create(&self, path: &Path, meta: &Meta) -> anyhow::Result<Box<dyn SessionWriter>> {
            Store.create(path, meta)
        }
        fn open(&self, path: &Path) -> anyhow::Result<Box<dyn SessionWriter>> {
            Store.open(path)
        }
        fn load(&self, _: &Path) -> anyhow::Result<Loaded> {
            let big = |n| Item::assistant("x".repeat(n));
            Ok(Loaded {
                meta: info(1).meta,
                records: vec![],
                items: vec![big(40_000), big(40_000), big(200_000)],
                usage: vec![],
                auxiliary: vec![],
            })
        }
        fn list(&self, _: &SessionQuery) -> anyhow::Result<SessionPage> {
            Ok(SessionPage {
                sessions: vec![info(1)],
                next: None,
            })
        }
        fn metadata(&self, path: &Path) -> anyhow::Result<SessionInfo> {
            Store.metadata(path)
        }
        fn rename(
            &self,
            path: &Path,
            revision: u64,
            name: Option<&str>,
        ) -> anyhow::Result<SessionInfo> {
            Store.rename(path, revision, name)
        }
        fn reconcile(&self) -> anyhow::Result<Vec<String>> {
            Store.reconcile()
        }
    }
    #[tokio::test]
    async fn read_pages_end_at_the_byte_bound_instead_of_failing() {
        let h = host(Some(Arc::new(BigStore)));
        let page = h.call("sessions.search", json!({})).await.unwrap();
        let id = page["sessions"][0]["id"].clone();
        let first = h
            .call("sessions.read", json!({"id":id,"limit":100}))
            .await
            .unwrap();
        assert_eq!(first["items"].as_array().unwrap().len(), 1);
        assert_eq!(first["next_offset"], 1);
        let second = h
            .call("sessions.read", json!({"id":id,"offset":2}))
            .await
            .unwrap();
        let text = second["items"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("[cut: ") && text.ends_with("of 200000 bytes]"),
            "{}",
            &text[text.len() - 40..]
        );
        assert!(second["next_offset"].is_null());
    }
    struct DiagnosticStore {
        fail_search: bool,
    }
    fn diagnostic_failure() -> anyhow::Error {
        const SECRET: &str = "PRIVATE_SCRIPT_RESPONSE_BODY_196e";
        bruh_core::diagnostics::attach(
            anyhow::anyhow!("SDK body: {SECRET}"),
            "session storage failed",
            format!("Full response:\n{SECRET}"),
        )
        .context(format!("private outer context: {SECRET}"))
    }
    impl SessionStore for DiagnosticStore {
        fn create(&self, path: &Path, meta: &Meta) -> anyhow::Result<Box<dyn SessionWriter>> {
            Store.create(path, meta)
        }
        fn open(&self, path: &Path) -> anyhow::Result<Box<dyn SessionWriter>> {
            Store.open(path)
        }
        fn load(&self, _: &Path) -> anyhow::Result<Loaded> {
            Err(diagnostic_failure())
        }
        fn list(&self, query: &SessionQuery) -> anyhow::Result<SessionPage> {
            if self.fail_search {
                Err(diagnostic_failure())
            } else {
                Store.list(query)
            }
        }
        fn metadata(&self, path: &Path) -> anyhow::Result<SessionInfo> {
            Store.metadata(path)
        }
        fn rename(
            &self,
            path: &Path,
            revision: u64,
            name: Option<&str>,
        ) -> anyhow::Result<SessionInfo> {
            Store.rename(path, revision, name)
        }
        fn reconcile(&self) -> anyhow::Result<Vec<String>> {
            Store.reconcile()
        }
    }
    #[tokio::test]
    async fn typed_session_failures_enter_the_script_bridge_only_as_model_safe_summaries() {
        for (fail_search, source) in [
            (
                true,
                "import {sessions} from 'bruh'; let message=''; try { await sessions.search({limit:1}); } catch (error) { message=error.message; } export default message;",
            ),
            (
                false,
                "import {sessions} from 'bruh'; const page=await sessions.search({limit:1}); let message=''; try { await sessions.read({id:page.sessions[0].id}); } catch (error) { message=error.message; } export default message;",
            ),
        ] {
            let host = host(Some(Arc::new(DiagnosticStore { fail_search })));
            let execution = crate::execute(source, Arc::new(host), crate::Limits::default())
                .await
                .unwrap();
            assert_eq!(execution.value, json!("session storage failed"));
            assert!(
                !serde_json::to_string(&execution)
                    .unwrap()
                    .contains("PRIVATE_SCRIPT_RESPONSE_BODY_196e")
            );
        }
    }
    #[test]
    fn oversized_output_fails_instead_of_truncating_silently() {
        assert!(bounded(json!({"text":"x".repeat(MAX_BYTES)})).is_err());
    }
}
