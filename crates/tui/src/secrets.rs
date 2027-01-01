//! Secret approval/unlock prompt and `:secrets` management panel.
//!
//! [`RequestPrompt`] and [`Panel`] are presentation and navigation only;
//! [`Requests`] and [`Manager`] run them against [`crate::SecretControl`]. Passwords are held in [`zeroize::Zeroizing`] and
//! never echoed in plaintext or written to prompt history or chat drafts.

use std::mem;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bruh_proto::pb;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::future::BoxFuture;
use pb::secret_request_info::Kind as RequestKind;
use pb::secret_target_info::Kind as TargetKind;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use tokio::{sync::watch, task::JoinHandle, time::Instant};
use zeroize::{Zeroize, Zeroizing};

use crate::overlays::{Overlay, Step};
use crate::{SecretControl, panel, view};

pub(crate) enum PromptOutcome {
    Stay,
    DismissWithdrawn,
    /// The connection names the conversation.
    Resolve(pb::ResolveSecretRequestRequest),
    Unlock {
        request_id: String,
        vault: String,
        password: Option<Zeroizing<String>>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveKind {
    Approval,
    Unlock,
}

/// Interactive prompt for pending [`pb::SecretRequestInfo`] items (approval or masked unlock).
pub(crate) struct RequestPrompt {
    active_id: Option<String>,
    active_kind: Option<ActiveKind>,
    password: Zeroizing<String>,
    scroll: usize,
    confirm_lease: bool,
    withdrawn: bool,
    pub armed: bool,
    pub error: Option<String>,
    pub busy: bool,
    pub default_ttl_secs: Option<u64>,
}

impl Default for RequestPrompt {
    fn default() -> Self {
        Self {
            active_id: None,
            active_kind: None,
            password: Zeroizing::new(String::new()),
            scroll: 0,
            confirm_lease: false,
            withdrawn: false,
            armed: true,
            error: None,
            busy: false,
            default_ttl_secs: None,
        }
    }
}

impl RequestPrompt {
    #[cfg(test)]
    pub fn sync(&mut self, requests: &[pb::SecretRequestInfo]) -> bool {
        self.sync_requests(requests, None, None)
    }

    /// Reconcile the prompt against `requests`.
    ///
    /// Keeps the currently active request pinned until it is resolved or
    /// removed so newly arriving requests cannot preempt an active unlock or
    /// approval mid-input. While `busy_id` is still in flight for the active
    /// request, wait for that operation to finish before judging whether the
    /// request vanished externally. Returns `true` when a different request
    /// becomes active (requiring an input drain and arming delay).
    pub fn sync_requests(
        &mut self,
        requests: &[pb::SecretRequestInfo],
        busy_id: Option<&str>,
        self_resolved_id: Option<&str>,
    ) -> bool {
        if self.withdrawn {
            return false;
        }
        if let Some(active) = &self.active_id {
            if busy_id == Some(active.as_str()) {
                return false;
            }
            if let Some(req) = shown(requests).find(|r| &r.id == active) {
                self.active_kind = Some(request_kind(req));
                return false;
            }
        }
        if self.active_kind == Some(ActiveKind::Unlock)
            && self_resolved_id != self.active_id.as_deref()
        {
            self.password.zeroize();
            self.active_id = None;
            self.active_kind = None;
            self.scroll = 0;
            self.confirm_lease = false;
            self.error = None;
            self.busy = false;
            self.withdrawn = true;
            return false;
        }
        let next = shown(requests).min_by_key(|r| (r.created_at_ms, &r.id));
        let next_id = next.map(|r| r.id.clone());
        let next_kind = next.map(request_kind);
        let changed = next_id.is_some() && next_id != self.active_id;
        self.active_id = next_id;
        self.active_kind = next_kind;
        self.password.zeroize();
        self.scroll = 0;
        self.confirm_lease = false;
        self.error = None;
        self.busy = false;
        changed
    }

    pub fn is_withdrawn(&self) -> bool {
        self.withdrawn
    }

    pub fn clear_withdrawn(&mut self) {
        self.withdrawn = false;
    }

    fn active_request<'a>(
        &self,
        requests: &'a [pb::SecretRequestInfo],
    ) -> Option<&'a pb::SecretRequestInfo> {
        let id = self.active_id.as_deref()?;
        shown(requests).find(|r| r.id == id)
    }

    pub fn paste(&mut self, text: &str, requests: &[pb::SecretRequestInfo]) {
        if self.withdrawn || !self.armed || self.busy {
            return;
        }
        let Some(req) = self.active_request(requests) else {
            return;
        };
        if !matches!(req.kind, Some(RequestKind::Unlock(_))) {
            return;
        }
        for ch in text.chars() {
            if !ch.is_control() {
                self.password.push(ch);
            }
        }
    }

    pub fn key(&mut self, key: KeyEvent, requests: &[pb::SecretRequestInfo]) -> PromptOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.withdrawn {
            if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
                return PromptOutcome::DismissWithdrawn;
            }
            return PromptOutcome::Stay;
        }
        let Some(req) = self.active_request(requests) else {
            return PromptOutcome::Stay;
        };
        if !self.armed || self.busy {
            return PromptOutcome::Stay;
        }
        let resolve = |decision: pb::SecretDecision, deny_reason: &str| {
            PromptOutcome::Resolve(pb::ResolveSecretRequestRequest {
                request_id: req.id.clone(),
                decision: decision.into(),
                deny_reason: deny_reason.into(),
                ..Default::default()
            })
        };
        let deny = || resolve(pb::SecretDecision::SECRET_DECISION_DENY, "");
        match &req.kind {
            None => PromptOutcome::Stay,
            Some(RequestKind::Approval(_)) => {
                if ctrl && key.code == KeyCode::Char('c') {
                    return deny();
                }
                if self.confirm_lease {
                    self.confirm_lease = false;
                    return match key.code {
                        KeyCode::Char('a' | 'A') if !ctrl && !alt => {
                            resolve(pb::SecretDecision::SECRET_DECISION_APPROVE_LEASE, "")
                        }
                        _ => PromptOutcome::Stay,
                    };
                }
                match key.code {
                    KeyCode::Char('y' | 'Y') if !ctrl && !alt => {
                        resolve(pb::SecretDecision::SECRET_DECISION_APPROVE_ONCE, "")
                    }
                    KeyCode::Char('a' | 'A') if !ctrl && !alt => {
                        self.confirm_lease = true;
                        PromptOutcome::Stay
                    }
                    KeyCode::Char('n' | 'N') if !ctrl && !alt => deny(),
                    KeyCode::Esc => deny(),
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                        self.scroll = self.scroll.saturating_sub(1);
                        PromptOutcome::Stay
                    }
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                        self.scroll = self.scroll.saturating_add(1);
                        PromptOutcome::Stay
                    }
                    KeyCode::PageUp => {
                        self.scroll = self.scroll.saturating_sub(10);
                        PromptOutcome::Stay
                    }
                    KeyCode::PageDown => {
                        self.scroll = self.scroll.saturating_add(10);
                        PromptOutcome::Stay
                    }
                    KeyCode::Home => {
                        self.scroll = 0;
                        PromptOutcome::Stay
                    }
                    KeyCode::End => {
                        self.scroll = usize::MAX;
                        PromptOutcome::Stay
                    }
                    _ => PromptOutcome::Stay,
                }
            }
            Some(RequestKind::Unlock(info)) => {
                if ctrl && key.code == KeyCode::Char('c') {
                    self.password.zeroize();
                    return deny();
                }
                match key.code {
                    KeyCode::Esc => {
                        self.password.zeroize();
                        resolve(
                            pb::SecretDecision::SECRET_DECISION_DENY,
                            "vault unlock cancelled",
                        )
                    }
                    KeyCode::Enter => {
                        let taken = mem::replace(&mut self.password, Zeroizing::new(String::new()));
                        let password = (!taken.is_empty()).then_some(taken);
                        self.error = None;
                        PromptOutcome::Unlock {
                            request_id: req.id.clone(),
                            vault: info.vault.clone(),
                            password,
                        }
                    }
                    KeyCode::Backspace => {
                        self.password.pop();
                        PromptOutcome::Stay
                    }
                    KeyCode::Char('u') if ctrl => {
                        self.password.zeroize();
                        PromptOutcome::Stay
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        self.password.push(c);
                        PromptOutcome::Stay
                    }
                    _ => PromptOutcome::Stay,
                }
            }
        }
    }

    pub fn draw(&mut self, frame: &mut Frame, requests: &[pb::SecretRequestInfo]) {
        if self.withdrawn {
            self.draw_withdrawn(frame);
            return;
        }
        let Some(req) = self.active_request(requests) else {
            let area = panel::shell(
                frame,
                "Secrets",
                "No pending requests",
                panel::hints(&[("Esc", "close")]),
            );
            render_lines(
                frame,
                area,
                vec![Line::styled("No pending secret requests.", panel::muted())],
                0,
            );
            return;
        };
        let total = shown(requests).count();
        match &req.kind {
            Some(RequestKind::Approval(info)) => self.draw_approval(frame, info, total),
            Some(RequestKind::Unlock(info)) => self.draw_unlock(frame, info, total),
            None => {}
        }
    }

    fn draw_withdrawn(&self, frame: &mut Frame) {
        let area = panel::shell(
            frame,
            "Unlock request closed",
            "Withdrawn or resolved elsewhere",
            panel::hints(&[("Esc", "close")]),
        );
        if area.width == 0 || area.height == 0 {
            return;
        }
        render_lines(
            frame,
            area,
            vec![
                Line::styled(
                    "The pending vault unlock request is no longer active.",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Line::raw(""),
                Line::styled(
                    "Keystrokes typed while it closed were discarded so they cannot enter the chat composer.",
                    panel::muted(),
                ),
                Line::raw(""),
                Line::raw("Press Esc to continue."),
            ],
            0,
        );
    }

    fn draw_approval(&mut self, frame: &mut Frame, info: &pb::SecretApprovalInfo, total: usize) {
        let heading = if total > 1 {
            format!("Secret access approval ({total} pending)")
        } else {
            "Secret access approval".into()
        };
        let target_kind = info.target.as_option().and_then(|t| t.kind.as_ref());
        let target = target_label(target_kind);
        let subtitle = Line::from(vec![
            Span::styled(format!("Agent {}", sanitize(&info.agent)), Style::default()),
            Span::styled(" · ", panel::muted()),
            Span::styled(sanitize(&target), panel::muted()),
        ]);
        let ttl_label = self.default_ttl_secs.map(format_lease_ttl);
        let hint = if !self.armed {
            panel::hints(&[("…", "arming input")])
        } else if self.confirm_lease {
            let label = match ttl_label.as_deref() {
                Some(ttl) => format!("confirm {ttl} lease"),
                None => "confirm lease".into(),
            };
            panel::hints(&[("a", label.as_str()), ("Esc", "cancel")])
        } else {
            let label = match ttl_label.as_deref() {
                Some(ttl) => format!("approve {ttl}"),
                None => "approve lease".into(),
            };
            panel::hints(&[
                ("y", "approve once"),
                ("a", label.as_str()),
                ("n/Esc", "deny"),
                ("↑↓", "scroll"),
            ])
        };
        let area = panel::shell_with_subtitle(frame, heading, subtitle, hint);
        if area.width == 0 || area.height == 0 {
            return;
        }

        let mut rows = vec![
            field("Agent", &info.agent, Style::default().fg(panel::ACCENT)),
            field("Target", &target, Style::default()),
        ];
        match target_kind {
            Some(TargetKind::Browser(browser)) if !browser.tls_verified => {
                rows.push(Line::styled(
                    "⚠ TLS verification disabled (ignore_https_errors)",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));
            }
            Some(TargetKind::Tool(tool)) if !tool.summary.is_empty() => {
                rows.push(field("Summary", &tool.summary, panel::muted()));
            }
            Some(TargetKind::Elicitation(elicitation)) if !elicitation.message.is_empty() => {
                rows.push(field("Message", &elicitation.message, panel::muted()));
            }
            _ => {}
        }

        for item in &info.items {
            rows.push(Line::raw(""));
            rows.push(field("Vault", &item.vault, Style::default()));
            rows.push(field(
                "Item",
                &format!(
                    "{} ({})",
                    item.item_name,
                    item_kind_label(item.item_kind.as_known())
                ),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            if let Some(folder) = &item.folder {
                rows.push(field("Folder", folder, Style::default()));
            }
            if let Some(username) = &item.username {
                rows.push(field("Username", username, Style::default()));
            }
            rows.push(field(
                "Fields",
                &item.fields.join(", "),
                Style::default().fg(panel::ACCENT),
            ));
            if !item.hosts.is_empty() {
                rows.push(field("Saved URIs", &item.hosts.join(", "), panel::muted()));
            }
            let (badge, badge_style) = origin_match_style(item.origin_match.as_known());
            rows.push(field("Origin", badge, badge_style));
            for warning in &item.warnings {
                rows.push(Line::from(vec![
                    Span::styled("⚠ ", Style::default().fg(Color::Yellow)),
                    Span::styled(sanitize(warning), Style::default().fg(Color::Red)),
                ]));
            }
        }

        if !self.armed {
            rows.push(Line::raw(""));
            rows.push(Line::styled(
                "Arming input… review details before responding.",
                panel::muted(),
            ));
        } else if self.confirm_lease {
            rows.push(Line::raw(""));
            let confirm_msg = match ttl_label.as_deref() {
                Some(ttl) => format!(
                    "⚠ Confirm {ttl} approval lease? Press 'a' again to confirm, or any other key to cancel."
                ),
                None => "⚠ Confirm approval lease? Press 'a' again to confirm, or any other key to cancel.".into(),
            };
            rows.push(Line::styled(
                confirm_msg,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if self.busy {
            rows.push(Line::raw(""));
            rows.push(Line::styled("Submitting decision…", panel::muted()));
        }
        if let Some(err) = &self.error {
            rows.push(Line::raw(""));
            rows.push(Line::styled(
                format!("Error: {}", sanitize(err)),
                Style::default().fg(Color::Red),
            ));
        }

        self.scroll = render_lines(frame, area, rows, self.scroll);
    }

    fn draw_unlock(&self, frame: &mut Frame, info: &pb::VaultUnlockInfo, total: usize) {
        let heading = if total > 1 {
            format!("Unlock vault ({total} pending)")
        } else {
            "Unlock vault".into()
        };
        let subtitle = Line::from(vec![
            Span::styled(format!("Agent {}", sanitize(&info.agent)), Style::default()),
            Span::styled(" · ", panel::muted()),
            Span::styled(format!("vault {}", sanitize(&info.vault)), panel::muted()),
        ]);
        let hint = if !self.armed {
            panel::hints(&[("…", "arming input")])
        } else {
            panel::hints(&[("Enter", "unlock"), ("Esc", "cancel"), ("Ctrl-U", "clear")])
        };
        let area = panel::shell_with_subtitle(frame, heading, subtitle, hint);
        if area.width == 0 || area.height == 0 {
            return;
        }

        let masked = "•".repeat(self.password.chars().count());
        let cursor = if self.busy { " (unlocking…)" } else { "▏" };
        let mut rows = vec![
            field("Agent", &info.agent, Style::default().fg(panel::ACCENT)),
            field(
                "Vault",
                &info.vault,
                Style::default().add_modifier(Modifier::BOLD),
            ),
            field("Reason", &info.reason, Style::default()),
            Line::raw(""),
            Line::from(vec![
                Span::styled(format!("{:<12}", "Password"), panel::title()),
                Span::raw(masked),
                Span::styled(cursor, panel::muted()),
            ]),
        ];
        if let Some(err) = &self.error {
            rows.push(Line::raw(""));
            rows.push(Line::styled(
                format!("Error: {}", sanitize(err)),
                Style::default().fg(Color::Red),
            ));
        }
        render_lines(frame, area, rows, 0);
    }
}

/// How long a request that just appeared ignores keys: they were meant for
/// what was there before.
pub const ARMING: Duration = Duration::from_millis(400);

/// The pending requests, put to the human one at a time until none is left:
/// the prompt, when it takes input, and the answer on its way to the host.
pub struct Requests {
    control: Arc<dyn SecretControl>,
    changes: watch::Receiver<u64>,
    /// As last synchronized: what is drawn is what a key answers.
    state: pb::SecretState,
    prompt: RequestPrompt,
    arming_delay: Duration,
    armed_at: Option<Instant>,
    pending: Option<JoinHandle<Result<()>>>,
    pending_id: Option<String>,
    self_resolved_id: Option<String>,
    asks: bool,
}

impl Requests {
    pub fn open(control: Arc<dyn SecretControl>, arming_delay: Duration) -> Self {
        let mut requests = Self {
            changes: control.subscribe(),
            state: pb::SecretState::default(),
            control,
            prompt: RequestPrompt::default(),
            arming_delay,
            armed_at: None,
            pending: None,
            pending_id: None,
            self_resolved_id: None,
            asks: false,
        };
        requests.sync();
        requests
    }

    /// Take in the host's state; closed once nothing is left to answer.
    pub(crate) fn sync(&mut self) -> Step {
        self.state = self.control.state();
        let changed = self.prompt.sync_requests(
            &self.state.pending_requests,
            self.pending_id.as_deref(),
            self.self_resolved_id.as_deref(),
        );
        if !self.prompt.is_withdrawn() && !any_pending(&self.state) && self.pending.is_none() {
            return Step::Close;
        }
        if changed {
            self.self_resolved_id = None;
            self.armed_at =
                (!self.arming_delay.is_zero()).then(|| Instant::now() + self.arming_delay);
            self.prompt.armed = self.armed_at.is_none();
            self.asks = true;
        }
        self.prompt.default_ttl_secs = self.state.default_ttl_secs;
        Step::Stay
    }

    fn answer(&mut self, request_id: String, answer: BoxFuture<'static, Result<()>>) {
        self.prompt.busy = true;
        self.pending_id = Some(request_id);
        self.pending = Some(tokio::spawn(answer));
    }
}

impl Overlay for Requests {
    fn size(&self) -> (u16, Option<u16>) {
        let active = self.prompt.active_request(&self.state.pending_requests);
        let rows = match active.and_then(|request| request.kind.as_ref()) {
            Some(RequestKind::Approval(info)) => info
                .items
                .iter()
                .map(|item| 9 + item.warnings.len())
                .sum::<usize>(),
            _ => 3,
        };
        (96, Some(u16::try_from(rows + 14).unwrap_or(u16::MAX)))
    }

    fn name(&self) -> &'static str {
        "secret-request"
    }

    fn draw(&mut self, frame: &mut Frame) {
        self.prompt.draw(frame, &self.state.pending_requests);
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        match self.prompt.key(key, &self.state.pending_requests) {
            PromptOutcome::Stay => {}
            PromptOutcome::DismissWithdrawn => {
                self.prompt.clear_withdrawn();
                self.self_resolved_id = None;
                self.asks = true;
            }
            PromptOutcome::Resolve(decision) => {
                let id = decision.request_id.clone();
                self.answer(id, self.control.resolve(decision));
            }
            PromptOutcome::Unlock {
                request_id,
                vault,
                password,
            } => self.answer(request_id, self.control.unlock(&vault, password)),
        }
        self.sync()
    }

    fn paste(&mut self, text: &str) {
        self.prompt.paste(text, &self.state.pending_requests);
    }

    fn asks(&mut self) -> bool {
        mem::take(&mut self.asks)
    }

    fn must_answer(&self) -> bool {
        true
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(async move {
            tokio::select! {
                _ = async { tokio::time::sleep_until(self.armed_at.unwrap()).await }, if self.armed_at.is_some() => {
                    self.armed_at = None;
                    self.prompt.armed = true;
                }
                Ok(()) = self.changes.changed() => {}
                result = async { self.pending.as_mut().unwrap().await }, if self.pending.is_some() => {
                    self.pending = None;
                    let completed_id = self.pending_id.take();
                    self.prompt.busy = false;
                    match result {
                        Ok(Ok(())) => {
                            self.prompt.error = None;
                            self.self_resolved_id = completed_id;
                        }
                        Ok(Err(error)) => self.prompt.error = Some(format!("{error:#}")),
                        Err(_) => self.prompt.error = Some("secret action interrupted".into()),
                    }
                }
                else => std::future::pending::<()>().await,
            }
            self.sync()
        })
    }
}

fn request_kind(req: &pb::SecretRequestInfo) -> ActiveKind {
    match req.kind {
        Some(RequestKind::Unlock(_)) => ActiveKind::Unlock,
        _ => ActiveKind::Approval,
    }
}

/// The requests the prompt can show: one of a kind this terminal does not
/// know is not among them.
fn shown(requests: &[pb::SecretRequestInfo]) -> impl Iterator<Item = &pb::SecretRequestInfo> {
    requests.iter().filter(|r| r.kind.is_some())
}

/// Something is waiting for the human to answer it.
pub fn any_pending(state: &pb::SecretState) -> bool {
    shown(&state.pending_requests).next().is_some()
}

fn vault_state(vault: &pb::VaultStatusInfo) -> Option<pb::VaultState> {
    vault.state.as_known()
}

fn is_locked(vault: &pb::VaultStatusInfo) -> bool {
    vault_state(vault) == Some(pb::VaultState::VAULT_STATE_LOCKED)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SelectedItem {
    Vault(String),
    Lease(String),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PanelMode {
    #[default]
    Overview,
    Detail,
    UnlockInput,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DetailAction {
    Unlock,
    Lock,
    Sync,
    RevokeLease(String),
    RevokeAll,
}

pub(crate) enum PanelOutcome {
    Stay,
    Close,
    Unlock {
        vault: String,
        password: Option<Zeroizing<String>>,
    },
    Lock(String),
    Sync(String),
    Revoke(Option<String>),
}

/// Interactive `:secrets` management panel showing vaults, active leases, and actions.
#[derive(Default)]
pub(crate) struct Panel {
    selected: Option<SelectedItem>,
    mode: PanelMode,
    action_cursor: usize,
    unlock_vault: Option<String>,
    password: Zeroizing<String>,
    pub notice: Option<(String, bool)>,
    pub busy: bool,
}

impl Panel {
    pub fn sync(&mut self, state: &pb::SecretState) {
        let exists = match &self.selected {
            Some(SelectedItem::Vault(id)) => state.vaults.iter().any(|v| &v.id == id),
            Some(SelectedItem::Lease(id)) => state.active_leases.iter().any(|l| &l.id == id),
            None => false,
        };
        if !exists {
            self.selected = state
                .vaults
                .first()
                .map(|v| SelectedItem::Vault(v.id.clone()))
                .or_else(|| {
                    state
                        .active_leases
                        .first()
                        .map(|l| SelectedItem::Lease(l.id.clone()))
                });
            if self.mode == PanelMode::Detail {
                self.mode = PanelMode::Overview;
                self.action_cursor = 0;
            }
        }
        if self.mode == PanelMode::UnlockInput {
            let vault_exists = self
                .unlock_vault
                .as_ref()
                .is_some_and(|id| state.vaults.iter().any(|v| &v.id == id));
            if !vault_exists {
                self.password.zeroize();
                self.unlock_vault = None;
                self.mode = PanelMode::Overview;
            }
        }
        let count = self.selected_actions(state).len();
        self.action_cursor = self.action_cursor.min(count.saturating_sub(1));
    }

    pub fn paste(&mut self, text: &str) {
        if self.busy || self.mode != PanelMode::UnlockInput {
            return;
        }
        for ch in text.chars() {
            if !ch.is_control() {
                self.password.push(ch);
            }
        }
    }

    pub fn action_finished(&mut self, result: &Result<()>) {
        self.busy = false;
        match result {
            Ok(()) => {
                if self.mode == PanelMode::UnlockInput {
                    self.password.zeroize();
                    self.unlock_vault = None;
                    self.mode = PanelMode::Overview;
                }
                self.notice = Some(("Done".into(), false));
            }
            Err(error) => {
                self.notice = Some((format!("{error:#}"), true));
            }
        }
    }

    pub fn key(&mut self, key: KeyEvent, state: &pb::SecretState) -> PanelOutcome {
        if self.busy {
            return PanelOutcome::Stay;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if self.mode == PanelMode::UnlockInput {
            if ctrl && key.code == KeyCode::Char('c') {
                self.password.zeroize();
                self.unlock_vault = None;
                self.mode = PanelMode::Overview;
                return PanelOutcome::Stay;
            }
            match key.code {
                KeyCode::Esc => {
                    self.password.zeroize();
                    self.unlock_vault = None;
                    self.mode = PanelMode::Overview;
                }
                KeyCode::Backspace => {
                    self.password.pop();
                }
                KeyCode::Char('u') if ctrl => {
                    self.password.zeroize();
                }
                KeyCode::Enter => {
                    let Some(vault) = self.unlock_vault.clone() else {
                        self.mode = PanelMode::Overview;
                        return PanelOutcome::Stay;
                    };
                    let taken = mem::replace(&mut self.password, Zeroizing::new(String::new()));
                    let password = (!taken.is_empty()).then_some(taken);
                    self.notice = None;
                    return PanelOutcome::Unlock { vault, password };
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.password.push(c);
                }
                _ => {}
            }
            return PanelOutcome::Stay;
        }

        if ctrl && key.code == KeyCode::Char('c') {
            return PanelOutcome::Close;
        }
        if key.code == KeyCode::Char('q') && !ctrl && !alt {
            return PanelOutcome::Close;
        }

        if self.mode == PanelMode::Detail {
            let actions = self.selected_actions(state);
            match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                    self.mode = PanelMode::Overview;
                    self.action_cursor = 0;
                    self.notice = None;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.action_cursor = self.action_cursor.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.action_cursor =
                        (self.action_cursor + 1).min(actions.len().saturating_sub(1));
                }
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                    if let Some((_, action)) = actions.get(self.action_cursor) {
                        self.notice = None;
                        return self.run_detail_action(action.clone());
                    }
                }
                _ => {}
            }
            return PanelOutcome::Stay;
        }

        // Overview mode
        let order = item_order(state);
        match key.code {
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => return PanelOutcome::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                if !order.is_empty() {
                    let cur = self
                        .selected
                        .as_ref()
                        .and_then(|s| order.iter().position(|item| item == s))
                        .unwrap_or(0);
                    self.selected = Some(order[cur.saturating_sub(1)].clone());
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !order.is_empty() {
                    let cur = self
                        .selected
                        .as_ref()
                        .and_then(|s| order.iter().position(|item| item == s))
                        .unwrap_or(0);
                    self.selected = Some(order[(cur + 1).min(order.len() - 1)].clone());
                }
            }
            KeyCode::Home => {
                self.selected = order.first().cloned();
            }
            KeyCode::End => {
                self.selected = order.last().cloned();
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if self.selected.is_some() {
                    self.mode = PanelMode::Detail;
                    self.action_cursor = 0;
                    self.notice = None;
                }
            }
            KeyCode::Char('u') if !ctrl && !alt => {
                let target = match &self.selected {
                    Some(SelectedItem::Vault(id)) => Some(id.clone()),
                    _ => state
                        .vaults
                        .iter()
                        .find(|v| is_locked(v))
                        .or_else(|| state.vaults.first())
                        .map(|v| v.id.clone()),
                };
                if let Some(vault_id) = target {
                    self.begin_unlock(vault_id);
                }
            }
            KeyCode::Char('x') if !ctrl && !alt => {
                if let Some(SelectedItem::Vault(id)) = &self.selected {
                    self.notice = None;
                    return PanelOutcome::Lock(id.clone());
                }
            }
            KeyCode::Char('s') if !ctrl && !alt => {
                if let Some(SelectedItem::Vault(id)) = &self.selected {
                    self.notice = None;
                    return PanelOutcome::Sync(id.clone());
                }
            }
            KeyCode::Char('r') | KeyCode::Delete if !ctrl && !alt => {
                if let Some(SelectedItem::Lease(id)) = &self.selected {
                    self.notice = None;
                    return PanelOutcome::Revoke(Some(id.clone()));
                }
            }
            KeyCode::Char('R') if !ctrl && !alt && !state.active_leases.is_empty() => {
                self.notice = None;
                return PanelOutcome::Revoke(None);
            }
            _ => {}
        }
        PanelOutcome::Stay
    }

    fn begin_unlock(&mut self, vault_id: String) {
        self.password.zeroize();
        self.unlock_vault = Some(vault_id);
        self.mode = PanelMode::UnlockInput;
        self.notice = None;
    }

    fn run_detail_action(&mut self, action: DetailAction) -> PanelOutcome {
        match action {
            DetailAction::Unlock => {
                if let Some(SelectedItem::Vault(id)) = &self.selected {
                    self.begin_unlock(id.clone());
                }
                PanelOutcome::Stay
            }
            DetailAction::Lock => match &self.selected {
                Some(SelectedItem::Vault(id)) => PanelOutcome::Lock(id.clone()),
                _ => PanelOutcome::Stay,
            },
            DetailAction::Sync => match &self.selected {
                Some(SelectedItem::Vault(id)) => PanelOutcome::Sync(id.clone()),
                _ => PanelOutcome::Stay,
            },
            DetailAction::RevokeLease(id) => {
                self.mode = PanelMode::Overview;
                PanelOutcome::Revoke(Some(id))
            }
            DetailAction::RevokeAll => {
                self.mode = PanelMode::Overview;
                PanelOutcome::Revoke(None)
            }
        }
    }

    fn selected_actions(&self, state: &pb::SecretState) -> Vec<(&'static str, DetailAction)> {
        match &self.selected {
            Some(SelectedItem::Vault(id)) => {
                let Some(vault) = state.vaults.iter().find(|v| &v.id == id) else {
                    return Vec::new();
                };
                match vault_state(vault) {
                    Some(pb::VaultState::VAULT_STATE_UNLOCKED) => vec![
                        ("Lock vault", DetailAction::Lock),
                        ("Sync vault", DetailAction::Sync),
                    ],
                    Some(pb::VaultState::VAULT_STATE_LOCKED) => vec![
                        ("Unlock vault", DetailAction::Unlock),
                        ("Sync vault", DetailAction::Sync),
                    ],
                    _ => vec![
                        ("Unlock / retry", DetailAction::Unlock),
                        ("Sync vault", DetailAction::Sync),
                    ],
                }
            }
            Some(SelectedItem::Lease(id)) => {
                if state.active_leases.iter().any(|l| &l.id == id) {
                    vec![
                        (
                            "Revoke selected lease",
                            DetailAction::RevokeLease(id.clone()),
                        ),
                        ("Revoke all leases", DetailAction::RevokeAll),
                    ]
                } else {
                    Vec::new()
                }
            }
            None => Vec::new(),
        }
    }

    pub fn draw(&self, frame: &mut Frame, state: &pb::SecretState) {
        match self.mode {
            PanelMode::UnlockInput => self.draw_unlock(frame),
            PanelMode::Detail => self.draw_detail(frame, state),
            PanelMode::Overview => self.draw_overview(frame, state),
        }
    }

    fn draw_unlock(&self, frame: &mut Frame) {
        let vault_id = self.unlock_vault.as_deref().unwrap_or("");
        let area = panel::shell(
            frame,
            format!("Unlock vault {}", sanitize(vault_id)),
            "Enter master password · masked input",
            panel::hints(&[("Enter", "unlock"), ("Esc", "cancel"), ("Ctrl-U", "clear")]),
        );
        if area.width == 0 || area.height == 0 {
            return;
        }
        let masked = "•".repeat(self.password.chars().count());
        let cursor = if self.busy { " (unlocking…)" } else { "▏" };
        let mut rows = vec![
            field(
                "Vault",
                vault_id,
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Line::raw(""),
            Line::from(vec![
                Span::styled(format!("{:<12}", "Password"), panel::title()),
                Span::raw(masked),
                Span::styled(cursor, panel::muted()),
            ]),
        ];
        if let Some((msg, is_err)) = &self.notice {
            rows.push(Line::raw(""));
            let style = if *is_err {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Green)
            };
            rows.push(Line::styled(sanitize(msg), style));
        }
        render_lines(frame, area, rows, 0);
    }

    fn draw_detail(&self, frame: &mut Frame, state: &pb::SecretState) {
        let (heading, subtitle, mut rows) = match &self.selected {
            Some(SelectedItem::Vault(id)) => {
                let Some(v) = state.vaults.iter().find(|v| &v.id == id) else {
                    self.draw_overview(frame, state);
                    return;
                };
                let (st_text, st_style, detail_reason) = vault_status_display(v);
                let mut rows = vec![
                    field(
                        "Vault",
                        &v.id,
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    field("Kind", &v.kind, Style::default()),
                    field("Status", st_text, st_style),
                ];
                if let Some(reason) = detail_reason {
                    rows.push(field("Details", reason, st_style));
                }
                (
                    format!("Vault · {}", sanitize(&v.id)),
                    format!("Secrets / {} · {}", sanitize(&v.id), sanitize(&v.kind)),
                    rows,
                )
            }
            Some(SelectedItem::Lease(id)) => {
                let Some(l) = state.active_leases.iter().find(|l| &l.id == id) else {
                    self.draw_overview(frame, state);
                    return;
                };
                let rows = vec![
                    field("Agent", &l.agent, Style::default().fg(panel::ACCENT)),
                    field("Vault", &l.vault, Style::default()),
                    field(
                        "Item",
                        &l.item_name,
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    field("Fields", &l.fields.join(", "), Style::default()),
                    field("Target", &l.target_label, Style::default()),
                    field(
                        "Remaining",
                        &format_ttl(l.expires_in_secs),
                        Style::default(),
                    ),
                ];
                (
                    format!("Lease · {}", sanitize(&l.item_name)),
                    format!("Secrets / lease · {}", sanitize(&l.agent)),
                    rows,
                )
            }
            None => {
                self.draw_overview(frame, state);
                return;
            }
        };

        let mut area = panel::shell(
            frame,
            heading,
            subtitle,
            panel::hints(&[
                ("↑↓/jk", "move"),
                ("→/l/Enter", "select"),
                ("←/h/Esc", "back"),
                ("q", "close"),
            ]),
        );
        area = render_notice(frame, area, self.notice.as_ref());
        if area.width == 0 || area.height == 0 {
            return;
        }

        rows.push(Line::raw(""));
        rows.push(Line::styled("Actions", panel::title()));
        let action_start = rows.len();
        let actions = self.selected_actions(state);
        for (i, (label, _)) in actions.iter().enumerate() {
            rows.push(Line::raw(format!("{}. {label}", i + 1)));
        }

        let mut focus = 0usize;
        let mut wrapped = Vec::new();
        let wrap_width = area.width.saturating_sub(2).max(1) as usize;
        for (i, line) in rows.into_iter().enumerate() {
            if i == action_start + self.action_cursor {
                focus = wrapped.len();
            }
            wrapped.extend(view::wrap_line(line, wrap_width));
        }
        let height = usize::from(area.height);
        let start = focus.saturating_sub(height.saturating_sub(1));
        for (i, line) in wrapped.into_iter().enumerate().skip(start).take(height) {
            let row_area = Rect::new(area.x, area.y + (i - start) as u16, area.width, 1);
            let is_selected = i == focus;
            let mut spans = vec![Span::raw(if is_selected { "❯ " } else { "  " })];
            spans.extend(line.spans);
            let style = if is_selected {
                panel::selected()
            } else {
                line.style
            };
            frame.render_widget(Paragraph::new(Line::from(spans)).style(style), row_area);
        }
    }

    fn draw_overview(&self, frame: &mut Frame, state: &pb::SecretState) {
        let subtitle = if state.pending_requests.is_empty() {
            format!(
                "{} vaults · {} active leases",
                state.vaults.len(),
                state.active_leases.len()
            )
        } else {
            format!(
                "{} vaults · {} active leases · {} pending requests",
                state.vaults.len(),
                state.active_leases.len(),
                state.pending_requests.len()
            )
        };
        let mut area = panel::shell(
            frame,
            "Secrets",
            subtitle,
            panel::hints(&[
                ("↑↓/jk", "move"),
                ("Enter", "actions"),
                ("u/x/s", "unlock/lock/sync"),
                ("r/R", "revoke/all"),
                ("Esc/q", "close"),
            ]),
        );
        area = render_notice(frame, area, self.notice.as_ref());
        if area.width == 0 || area.height == 0 {
            return;
        }

        // Build rows with explicit selection flags so Vaults and Active Leases
        // share one continuous `❯` selection and scroll cleanly on small viewports.
        struct Row {
            selected: bool,
            line: Line<'static>,
        }

        let mut rows: Vec<Row> = Vec::new();
        let w = area.width.saturating_sub(2);

        if state.vaults.is_empty() && state.active_leases.is_empty() {
            rows.push(Row {
                selected: false,
                line: Line::styled("No password manager vaults configured.", panel::title()),
            });
            rows.push(Row {
                selected: false,
                line: Line::styled(
                    "Configure `secrets` in ~/.bruh/config.yaml or ensure `bw` is on PATH.",
                    panel::muted(),
                ),
            });
        } else {
            rows.push(Row {
                selected: false,
                line: Line::styled("Vaults", panel::title()),
            });
            if state.vaults.is_empty() {
                rows.push(Row {
                    selected: false,
                    line: Line::styled("No vaults configured.", panel::muted()),
                });
            } else {
                if w >= 28 {
                    rows.push(Row {
                        selected: false,
                        line: vault_header(w),
                    });
                }
                for vault in &state.vaults {
                    let is_selected =
                        self.selected.as_ref() == Some(&SelectedItem::Vault(vault.id.clone()));
                    rows.push(Row {
                        selected: is_selected,
                        line: vault_row(vault, w),
                    });
                }
            }

            rows.push(Row {
                selected: false,
                line: Line::raw(""),
            });
            rows.push(Row {
                selected: false,
                line: Line::styled("Active leases", panel::title()),
            });
            if state.active_leases.is_empty() {
                rows.push(Row {
                    selected: false,
                    line: Line::styled("No active secret leases.", panel::muted()),
                });
            } else {
                if w >= 36 {
                    rows.push(Row {
                        selected: false,
                        line: lease_header(w),
                    });
                }
                for lease in &state.active_leases {
                    let is_selected =
                        self.selected.as_ref() == Some(&SelectedItem::Lease(lease.id.clone()));
                    rows.push(Row {
                        selected: is_selected,
                        line: lease_row(lease, w),
                    });
                }
            }
        }

        let focus = rows.iter().position(|r| r.selected).unwrap_or(0);
        let height = usize::from(area.height);
        let start = focus.saturating_sub(height.saturating_sub(1));
        for (i, row) in rows.into_iter().enumerate().skip(start).take(height) {
            let row_area = Rect::new(area.x, area.y + (i - start) as u16, area.width, 1);
            let mut spans = vec![Span::raw(if row.selected { "❯ " } else { "  " })];
            spans.extend(row.line.spans);
            let style = if row.selected {
                panel::selected()
            } else {
                row.line.style
            };
            frame.render_widget(Paragraph::new(Line::from(spans)).style(style), row_area);
        }
    }
}

/// The `:secrets` panel with the action it is running on the host.
pub struct Manager {
    control: Arc<dyn SecretControl>,
    changes: watch::Receiver<u64>,
    /// As last drawn.
    state: pb::SecretState,
    panel: Panel,
    pending: Option<JoinHandle<Result<()>>>,
}

impl Manager {
    /// `None` when the conversation has no password manager.
    pub fn open(control: Arc<dyn SecretControl>) -> Option<Self> {
        control.enabled().then(|| Self {
            changes: control.subscribe(),
            state: control.state(),
            control,
            panel: Panel::default(),
            pending: None,
        })
    }

    fn run(&mut self, notice: String, action: BoxFuture<'static, Result<()>>) {
        self.panel.busy = true;
        self.panel.notice = Some((notice, false));
        self.pending = Some(tokio::spawn(action));
    }
}

impl Overlay for Manager {
    fn size(&self) -> (u16, Option<u16>) {
        let rows = self.state.vaults.len() + self.state.active_leases.len();
        (104, Some(u16::try_from(rows + 16).unwrap_or(u16::MAX)))
    }

    fn name(&self) -> &'static str {
        "secrets"
    }

    fn draw(&mut self, frame: &mut Frame) {
        self.state = self.control.state();
        self.panel.sync(&self.state);
        self.panel.draw(frame, &self.state);
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        // While an action runs the panel takes no keys, so there is only one.
        match self.panel.key(key, &self.state) {
            PanelOutcome::Stay => {}
            PanelOutcome::Close => return Step::Close,
            PanelOutcome::Unlock { vault, password } => self.run(
                format!("Unlocking {vault}…"),
                self.control.unlock(&vault, password),
            ),
            PanelOutcome::Lock(vault) => {
                self.run(format!("Locking {vault}…"), self.control.lock(&vault))
            }
            PanelOutcome::Sync(vault) => {
                self.run(format!("Syncing {vault}…"), self.control.sync(&vault))
            }
            PanelOutcome::Revoke(lease) => self.run(
                match lease {
                    Some(_) => "Revoking lease…".into(),
                    None => "Revoking all leases…".into(),
                },
                self.control.revoke(lease.as_deref()),
            ),
        }
        Step::Stay
    }

    fn paste(&mut self, text: &str) {
        self.panel.paste(text);
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(async move {
            tokio::select! {
                Ok(()) = self.changes.changed() => {}
                result = async { self.pending.as_mut().unwrap().await }, if self.pending.is_some() => {
                    self.pending = None;
                    self.panel.action_finished(
                        &result.unwrap_or_else(|_| Err(anyhow::anyhow!("secret action stopped"))),
                    );
                }
                // Leases run out while it is open.
                _ = tokio::time::sleep(Duration::from_secs(1)), if !self.state.active_leases.is_empty() => {}
                else => std::future::pending::<()>().await,
            }
            Step::Stay
        })
    }
}

fn item_order(state: &pb::SecretState) -> Vec<SelectedItem> {
    state
        .vaults
        .iter()
        .map(|v| SelectedItem::Vault(v.id.clone()))
        .chain(
            state
                .active_leases
                .iter()
                .map(|l| SelectedItem::Lease(l.id.clone())),
        )
        .collect()
}

fn render_notice(frame: &mut Frame, mut area: Rect, notice: Option<&(String, bool)>) -> Rect {
    if let Some((msg, is_err)) = notice
        && area.height >= 2
    {
        let bottom = Rect::new(area.x, area.bottom() - 1, area.width, 1);
        let style = if *is_err {
            Style::default().fg(Color::Red)
        } else {
            Style::default().fg(Color::Green)
        };
        frame.render_widget(
            Paragraph::new(panel::fit(msg, area.width)).style(style),
            bottom,
        );
        area.height = area.height.saturating_sub(2);
    }
    area
}

fn render_lines(frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>, scroll: usize) -> usize {
    if area.width == 0 || area.height == 0 {
        return 0;
    }
    let width = usize::from(area.width).max(1);
    let wrapped: Vec<Line<'static>> = lines
        .into_iter()
        .flat_map(|line| view::wrap_line(line, width))
        .collect();
    let height = usize::from(area.height);
    let offset = scroll.min(wrapped.len().saturating_sub(height));
    frame.render_widget(
        Paragraph::new(
            wrapped
                .into_iter()
                .skip(offset)
                .take(height)
                .collect::<Vec<_>>(),
        ),
        area,
    );
    offset
}

fn vault_status_display(vault: &pb::VaultStatusInfo) -> (&'static str, Style, Option<&str>) {
    let reason = (!vault.reason.is_empty()).then_some(vault.reason.as_str());
    match vault_state(vault) {
        Some(pb::VaultState::VAULT_STATE_UNLOCKED) => {
            ("UNLOCKED", Style::default().fg(Color::Green), None)
        }
        Some(pb::VaultState::VAULT_STATE_LOCKED) => {
            ("LOCKED", Style::default().fg(Color::Yellow), reason)
        }
        _ => ("UNAVAILABLE", Style::default().fg(Color::Red), reason),
    }
}

fn vault_header(width: u16) -> Line<'static> {
    if width >= 54 {
        Line::styled(
            format!(
                "{:<16}  {:<10}  {:<12}  {}",
                "VAULT", "KIND", "STATE", "DETAILS"
            ),
            panel::muted(),
        )
    } else {
        Line::styled(format!("{:<14}  {}", "VAULT", "STATE"), panel::muted())
    }
}

fn vault_row(vault: &pb::VaultStatusInfo, width: u16) -> Line<'static> {
    let (st_text, st_style, reason) = vault_status_display(vault);
    if width >= 54 {
        let id = pad_fit(&vault.id, 16);
        let kind = pad_fit(&vault.kind, 10);
        let st = pad_fit(st_text, 12);
        let rest_width = width.saturating_sub(44);
        let details = reason
            .map(|r| panel::fit(r, rest_width))
            .unwrap_or_default();
        Line::from(vec![
            Span::raw(format!("{id}  ")),
            Span::styled(format!("{kind}  "), panel::muted()),
            Span::styled(format!("{st}  "), st_style),
            Span::styled(details, panel::muted()),
        ])
    } else if width >= 28 {
        let id_w = width.saturating_sub(14).max(4);
        let id = pad_fit(&vault.id, id_w);
        Line::from(vec![
            Span::raw(format!("{id}  ")),
            Span::styled(panel::fit(st_text, 12), st_style),
        ])
    } else {
        Line::raw(panel::fit(&vault.id, width))
    }
}

fn lease_header(width: u16) -> Line<'static> {
    if width >= 76 {
        Line::styled(
            format!(
                "{:<10}  {:<16}  {:<16}  {:<20}  {}",
                "AGENT", "ITEM", "FIELDS", "TARGET", "TTL"
            ),
            panel::muted(),
        )
    } else {
        Line::styled(
            format!("{:<16}  {:<12}  {}", "ITEM", "AGENT", "TTL"),
            panel::muted(),
        )
    }
}

fn lease_row(lease: &pb::SecretLeaseInfo, width: u16) -> Line<'static> {
    let ttl = format_ttl(lease.expires_in_secs);
    if width >= 76 {
        let agent = pad_fit(&lease.agent, 10);
        let item = pad_fit(&lease.item_name, 16);
        let fields = pad_fit(&lease.fields.join(","), 16);
        let target_w = width.saturating_sub(60).max(8);
        let target = pad_fit(&lease.target_label, target_w);
        Line::from(vec![
            Span::styled(format!("{agent}  "), panel::muted()),
            Span::raw(format!("{item}  ")),
            Span::styled(format!("{fields}  "), Style::default().fg(panel::ACCENT)),
            Span::styled(format!("{target}  "), panel::muted()),
            Span::raw(ttl),
        ])
    } else if width >= 36 {
        let item_w = width.saturating_sub(22).max(6);
        let item = pad_fit(&lease.item_name, item_w);
        let agent = pad_fit(&lease.agent, 10);
        Line::from(vec![
            Span::raw(format!("{item}  ")),
            Span::styled(format!("{agent}  "), panel::muted()),
            Span::raw(ttl),
        ])
    } else {
        Line::raw(panel::fit(&format!("{} ({ttl})", lease.item_name), width))
    }
}

fn pad_fit(text: &str, width: u16) -> String {
    use unicode_width::UnicodeWidthStr;
    let fitted = panel::fit(text, width);
    let pad = usize::from(width).saturating_sub(fitted.width());
    if pad == 0 {
        fitted
    } else {
        format!("{fitted}{}", " ".repeat(pad))
    }
}

fn format_lease_ttl(secs: u64) -> String {
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format_ttl(secs)
    }
}

fn format_ttl(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h{m:02}m")
    } else if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        format!("{m}m{s:02}s")
    } else {
        format!("{secs}s")
    }
}

/// What a request is for; one the host did not name reads as a tool
/// without a name.
fn target_label(target: Option<&TargetKind>) -> String {
    match target {
        Some(TargetKind::Browser(browser)) => format!("Browser · {}", browser.origin),
        Some(TargetKind::Tool(tool)) => format!("Tool · {}", tool.name),
        Some(TargetKind::Elicitation(elicitation)) => format!("MCP · {}", elicitation.server),
        None => "Tool · ".into(),
    }
}

fn item_kind_label(kind: Option<pb::SecretItemKind>) -> &'static str {
    use pb::SecretItemKind as K;
    match kind {
        Some(K::SECRET_ITEM_KIND_LOGIN) => "login",
        Some(K::SECRET_ITEM_KIND_CARD) => "card",
        Some(K::SECRET_ITEM_KIND_IDENTITY) => "identity",
        Some(K::SECRET_ITEM_KIND_NOTE) => "note",
        _ => "other",
    }
}

/// How an item's saved origins compare with the target; one the host did not
/// name reads as an external tool's.
fn origin_match_style(origin_match: Option<pb::SecretOriginMatch>) -> (&'static str, Style) {
    use pb::SecretOriginMatch as M;
    match origin_match {
        Some(M::SECRET_ORIGIN_MATCH_MATCHES) => (
            "MATCHES",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Some(M::SECRET_ORIGIN_MATCH_MISMATCH) => (
            "MISMATCH",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        Some(M::SECRET_ORIGIN_MATCH_NO_SAVED_URIS) => (
            "NO_SAVED_URIS",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Some(M::SECRET_ORIGIN_MATCH_INSECURE_HTTP) => (
            "INSECURE_HTTP",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        _ => (
            "EXTERNAL_TOOL",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    }
}

fn sanitize(text: &str) -> String {
    panel::fit(text, u16::MAX)
}

fn field(label: &str, value: &str, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<12}"), panel::muted()),
        Span::styled(sanitize(value), style),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use pb::SecretDecision as D;
    use pb::SecretOriginMatch as OriginMatch;
    use ratatui::{Terminal, backend::TestBackend};

    fn render_buffer(
        width: u16,
        height: u16,
        draw: impl FnOnce(&mut Frame),
    ) -> (String, Vec<ratatui::buffer::Cell>) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(draw).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text = buffer
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        (text, buffer.content)
    }

    pub(super) fn target(kind: TargetKind) -> pb::SecretTargetInfo {
        pb::SecretTargetInfo {
            kind: Some(kind),
            ..Default::default()
        }
    }

    pub(super) fn browser(origin: &str) -> TargetKind {
        TargetKind::Browser(Box::new(pb::SecretBrowserTarget {
            origin: origin.into(),
            tls_verified: true,
            ..Default::default()
        }))
    }

    fn approval_request(origin_match: OriginMatch, warnings: Vec<&str>) -> pb::SecretRequestInfo {
        pb::SecretRequestInfo {
            id: "req-1".into(),
            created_at_ms: 1,
            kind: Some(RequestKind::Approval(Box::new(pb::SecretApprovalInfo {
                agent: "worker-1".into(),
                target: target(browser("https://evil.example")).into(),
                items: vec![pb::SecretApprovalItemInfo {
                    vault: "bitwarden".into(),
                    item_id: "item-1".into(),
                    item_name: "GitHub (work)".into(),
                    item_kind: pb::SecretItemKind::SECRET_ITEM_KIND_LOGIN.into(),
                    folder: Some("Engineering".into()),
                    username: Some("alice@example.com".into()),
                    hosts: vec!["https://github.com".into()],
                    fields: vec!["username".into(), "password".into(), "totp".into()],
                    origin_match: origin_match.into(),
                    warnings: warnings.into_iter().map(str::to_string).collect(),
                    ..Default::default()
                }],
                ..Default::default()
            }))),
            ..Default::default()
        }
    }

    pub(super) fn unlock(
        id: &str,
        agent: &str,
        vault: &str,
        reason: &str,
    ) -> pb::SecretRequestInfo {
        pb::SecretRequestInfo {
            id: id.into(),
            created_at_ms: 1,
            kind: Some(RequestKind::Unlock(Box::new(pb::VaultUnlockInfo {
                agent: agent.into(),
                vault: vault.into(),
                reason: reason.into(),
                ..Default::default()
            }))),
            ..Default::default()
        }
    }

    fn unlock_request() -> pb::SecretRequestInfo {
        unlock("unlock-1", "root", "bitwarden", "Sign in to GitHub")
    }

    pub(super) fn vault(
        id: &str,
        kind: &str,
        state: pb::VaultState,
        reason: &str,
    ) -> pb::VaultStatusInfo {
        pb::VaultStatusInfo {
            id: id.into(),
            kind: kind.into(),
            state: state.into(),
            reason: reason.into(),
            can_unlock_interactive: state == pb::VaultState::VAULT_STATE_LOCKED,
            ..Default::default()
        }
    }

    /// The decision a prompt outcome sends: request, decision, lease and
    /// reason.
    fn decided(outcome: &PromptOutcome) -> Option<(&str, Option<D>, Option<u64>, &str)> {
        match outcome {
            PromptOutcome::Resolve(r) => Some((
                r.request_id.as_str(),
                r.decision.as_known(),
                r.ttl_secs,
                r.deny_reason.as_str(),
            )),
            _ => None,
        }
    }

    fn sample_state() -> pb::SecretState {
        use pb::VaultState as V;
        pb::SecretState {
            vaults: vec![
                vault(
                    "bitwarden",
                    "bitwarden",
                    V::VAULT_STATE_LOCKED,
                    "vault is locked",
                ),
                vault("backup", "memory", V::VAULT_STATE_UNLOCKED, ""),
                vault(
                    "broken",
                    "bw",
                    V::VAULT_STATE_UNAVAILABLE,
                    "bw binary missing",
                ),
            ],
            pending_requests: Vec::new(),
            active_leases: vec![
                pb::SecretLeaseInfo {
                    id: "lease-1".into(),
                    agent: "root".into(),
                    vault: "backup".into(),
                    item_id: "gh".into(),
                    item_name: "GitHub".into(),
                    target_label: "Browser · https://github.com".into(),
                    fields: vec!["password".into(), "username".into()],
                    expires_in_secs: 245,
                    ..Default::default()
                },
                pb::SecretLeaseInfo {
                    id: "lease-2".into(),
                    agent: "worker".into(),
                    vault: "backup".into(),
                    item_id: "gl".into(),
                    item_name: "GitLab".into(),
                    target_label: "Tool · bash".into(),
                    fields: vec!["token".into()],
                    expires_in_secs: 30,
                    ..Default::default()
                },
            ],
            default_ttl_secs: None,
            ..Default::default()
        }
    }

    #[test]
    fn approval_prompt_displays_origin_mismatch_warnings_and_dispatches_decisions() {
        let reqs = vec![approval_request(
            OriginMatch::SECRET_ORIGIN_MATCH_MISMATCH,
            vec!["Requested origin does not match saved hosts."],
        )];
        let mut prompt = RequestPrompt::default();
        prompt.sync(&reqs);

        let (text, cells) = render_buffer(100, 26, |f| prompt.draw(f, &reqs));
        assert!(text.contains("worker-1"), "{text}");
        assert!(text.contains("Browser · https://evil.example"), "{text}");
        assert!(text.contains("bitwarden"), "{text}");
        assert!(text.contains("GitHub (work)"), "{text}");
        assert!(text.contains("Engineering"), "{text}");
        assert!(text.contains("alice@example.com"), "{text}");
        assert!(text.contains("username, password, totp"), "{text}");
        assert!(text.contains("MISMATCH"), "{text}");
        assert!(text.contains("Requested origin does not match"), "{text}");
        assert!(cells.iter().any(|c| c.fg == Color::Red));

        // Bare Enter must never approve a secret request.
        assert!(matches!(
            prompt.key(KeyEvent::from(KeyCode::Enter), &reqs),
            PromptOutcome::Stay
        ));
        assert_eq!(
            decided(&prompt.key(KeyEvent::from(KeyCode::Char('y')), &reqs)),
            Some(("req-1", Some(D::SECRET_DECISION_APPROVE_ONCE), None, ""))
        );
        // Lease approval ('a') requires a second confirmation ('a'), and any
        // other key cancels the pending confirmation without approving.
        assert!(matches!(
            prompt.key(KeyEvent::from(KeyCode::Char('a')), &reqs),
            PromptOutcome::Stay
        ));
        assert!(matches!(
            prompt.key(KeyEvent::from(KeyCode::Esc), &reqs),
            PromptOutcome::Stay
        ));
        assert!(matches!(
            prompt.key(KeyEvent::from(KeyCode::Char('a')), &reqs),
            PromptOutcome::Stay
        ));
        assert_eq!(
            decided(&prompt.key(KeyEvent::from(KeyCode::Char('a')), &reqs)),
            Some(("req-1", Some(D::SECRET_DECISION_APPROVE_LEASE), None, ""))
        );
        let deny = Some(("req-1", Some(D::SECRET_DECISION_DENY), None, ""));
        assert_eq!(
            decided(&prompt.key(KeyEvent::from(KeyCode::Char('n')), &reqs)),
            deny
        );
        assert_eq!(
            decided(&prompt.key(KeyEvent::from(KeyCode::Esc), &reqs)),
            deny
        );
        assert_eq!(
            decided(&prompt.key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &reqs
            )),
            deny
        );
    }

    #[test]
    fn approval_prompt_renders_configured_lease_ttl_without_hardcoding_5m() {
        let reqs = vec![approval_request(
            OriginMatch::SECRET_ORIGIN_MATCH_MATCHES,
            vec![],
        )];

        // Non-default 2-minute TTL renders 2m in both initial hint and confirmation step.
        let mut prompt = RequestPrompt {
            default_ttl_secs: Some(120),
            ..Default::default()
        };
        prompt.sync(&reqs);

        let (initial, _) = render_buffer(100, 20, |f| prompt.draw(f, &reqs));
        assert!(initial.contains("approve 2m"), "{initial}");
        assert!(!initial.contains("5m"), "{initial}");

        prompt.key(KeyEvent::from(KeyCode::Char('a')), &reqs);
        let (confirm, _) = render_buffer(100, 20, |f| prompt.draw(f, &reqs));
        assert!(confirm.contains("confirm 2m lease"), "{confirm}");
        assert!(confirm.contains("Confirm 2m approval lease?"), "{confirm}");
        assert!(!confirm.contains("5m"), "{confirm}");
        assert!(!confirm.contains("5-minute"), "{confirm}");

        // Sub-minute and whole-hour TTLs format concisely.
        prompt.key(KeyEvent::from(KeyCode::Esc), &reqs);
        prompt.default_ttl_secs = Some(45);
        prompt.key(KeyEvent::from(KeyCode::Char('a')), &reqs);
        let (secs_text, _) = render_buffer(100, 20, |f| prompt.draw(f, &reqs));
        assert!(
            secs_text.contains("Confirm 45s approval lease?"),
            "{secs_text}"
        );

        prompt.key(KeyEvent::from(KeyCode::Esc), &reqs);
        prompt.default_ttl_secs = Some(3600);
        let (hour_text, _) = render_buffer(100, 20, |f| prompt.draw(f, &reqs));
        assert!(hour_text.contains("approve 1h"), "{hour_text}");

        // Unknown default TTL omits any duration claim instead of guessing 5m.
        prompt.default_ttl_secs = None;
        let (unknown_initial, _) = render_buffer(100, 20, |f| prompt.draw(f, &reqs));
        assert!(
            unknown_initial.contains("approve lease"),
            "{unknown_initial}"
        );
        assert!(!unknown_initial.contains("5m"), "{unknown_initial}");

        prompt.key(KeyEvent::from(KeyCode::Char('a')), &reqs);
        let (unknown_confirm, _) = render_buffer(100, 20, |f| prompt.draw(f, &reqs));
        assert!(
            unknown_confirm.contains("confirm lease"),
            "{unknown_confirm}"
        );
        assert!(
            unknown_confirm.contains("Confirm approval lease?"),
            "{unknown_confirm}"
        );
        assert!(!unknown_confirm.contains("5m"), "{unknown_confirm}");
        assert!(!unknown_confirm.contains("5-minute"), "{unknown_confirm}");
    }

    #[test]
    fn approval_prompt_clamps_scroll_after_end_and_overscroll() {
        let mut req = approval_request(OriginMatch::SECRET_ORIGIN_MATCH_MATCHES, vec![]);
        if let Some(RequestKind::Approval(ref mut info)) = req.kind {
            let base = info.items[0].clone();
            info.items = (0..12)
                .map(|i| {
                    let mut item = base.clone();
                    item.item_name = format!("Item {i:02}");
                    item
                })
                .collect();
        }
        let reqs = vec![req];
        let mut prompt = RequestPrompt::default();
        prompt.sync(&reqs);

        // Render initial frame at height 16 so content overflows.
        let (top_text, _) = render_buffer(80, 16, |f| prompt.draw(f, &reqs));
        assert!(top_text.contains("Item 00"), "{top_text}");
        assert!(!top_text.contains("Item 11"), "{top_text}");

        // End jumps to bottom and clamps stored scroll instead of leaving usize::MAX.
        prompt.key(KeyEvent::from(KeyCode::End), &reqs);
        let (end_text, _) = render_buffer(80, 16, |f| prompt.draw(f, &reqs));
        assert!(end_text.contains("Item 11"), "{end_text}");
        let max_scroll = prompt.scroll;
        assert!(max_scroll > 0 && max_scroll < 1000, "scroll={max_scroll}");

        // Overscrolling past the end stays clamped.
        prompt.key(KeyEvent::from(KeyCode::PageDown), &reqs);
        let _ = render_buffer(80, 16, |f| prompt.draw(f, &reqs));
        assert_eq!(prompt.scroll, max_scroll);

        // A single Up moves up immediately from the clamped bottom.
        prompt.key(KeyEvent::from(KeyCode::Up), &reqs);
        let _ = render_buffer(80, 16, |f| prompt.draw(f, &reqs));
        assert_eq!(prompt.scroll, max_scroll - 1);
    }

    #[test]
    fn newly_arrived_request_sorting_earlier_does_not_preempt_active_unlock() {
        let mut req_unlock = unlock_request();
        req_unlock.id = "zzz-unlock".into();
        let mut req_approval = approval_request(OriginMatch::SECRET_ORIGIN_MATCH_MATCHES, vec![]);
        req_approval.id = "aaa-approval".into();

        let mut prompt = RequestPrompt::default();
        assert!(prompt.sync(&[req_unlock.clone()]));
        prompt.key(
            KeyEvent::from(KeyCode::Char('s')),
            std::slice::from_ref(&req_unlock),
        );
        prompt.key(
            KeyEvent::from(KeyCode::Char('e')),
            std::slice::from_ref(&req_unlock),
        );

        // New request sorts ahead lexicographically; active unlock stays pinned
        // and keeps its in-progress password.
        let both = vec![req_approval, req_unlock];
        assert!(!prompt.sync(&both));
        assert_eq!(prompt.active_id.as_deref(), Some("zzz-unlock"));
        match prompt.key(KeyEvent::from(KeyCode::Enter), &both) {
            PromptOutcome::Unlock {
                request_id,
                password,
                ..
            } => {
                assert_eq!(request_id, "zzz-unlock");
                assert_eq!(password.as_deref().map(String::as_str), Some("se"));
            }
            _ => panic!("expected Unlock outcome for pinned request"),
        }
    }

    #[test]
    fn unlock_prompt_masks_password_accepts_literal_nav_keys_and_shows_errors() {
        let reqs = vec![unlock_request()];
        let mut prompt = RequestPrompt::default();
        prompt.sync(&reqs);

        // Type literal j, k, q, y, n, plus backspace and paste.
        let secret_chars = ['q', 'j', 'k', 'y', 'n', 'X', '!'];
        for ch in secret_chars {
            assert!(matches!(
                prompt.key(KeyEvent::from(KeyCode::Char(ch)), &reqs),
                PromptOutcome::Stay
            ));
        }
        // Delete '!' then type 'Z'
        prompt.key(KeyEvent::from(KeyCode::Backspace), &reqs);
        prompt.key(KeyEvent::from(KeyCode::Char('Z')), &reqs);

        let (text, cells) = render_buffer(90, 20, |f| prompt.draw(f, &reqs));
        assert!(text.contains("bitwarden"), "{text}");
        assert!(text.contains("Sign in to GitHub"), "{text}");
        assert!(text.contains("•••••••"), "{text}");
        assert!(
            !text.contains("qjkynX"),
            "plaintext password leaked: {text}"
        );
        assert!(
            !text.contains("qjkynXZ"),
            "plaintext password leaked: {text}"
        );
        assert!(!text.contains("qjkyn"), "plaintext password leaked: {text}");

        // Enter submits Zeroizing<String> and clears internal buffer.
        let outcome = prompt.key(KeyEvent::from(KeyCode::Enter), &reqs);
        match outcome {
            PromptOutcome::Unlock {
                request_id,
                vault,
                password,
            } => {
                assert_eq!(request_id, "unlock-1");
                assert_eq!(vault, "bitwarden");
                let pw: Zeroizing<String> = password.expect("password should be Some");
                assert_eq!(&*pw, "qjkynXZ");
            }
            _ => panic!("expected Unlock outcome"),
        }
        assert!(prompt.password.is_empty());

        // Bad password shows inline error in red so user can retry.
        prompt.error = Some("invalid master password".into());
        let (err_text, err_cells) = render_buffer(90, 20, |f| prompt.draw(f, &reqs));
        assert!(err_text.contains("invalid master password"), "{err_text}");
        assert!(err_cells.iter().any(|c| c.fg == Color::Red));
        let _ = cells;

        // Esc denies with cancellation reason; Ctrl-C denies with None.
        assert_eq!(
            decided(&prompt.key(KeyEvent::from(KeyCode::Esc), &reqs)),
            Some((
                "unlock-1",
                Some(D::SECRET_DECISION_DENY),
                None,
                "vault unlock cancelled"
            ))
        );
        assert_eq!(
            decided(&prompt.key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &reqs
            )),
            Some(("unlock-1", Some(D::SECRET_DECISION_DENY), None, ""))
        );
    }

    #[test]
    fn secrets_panel_displays_vaults_leases_and_dispatches_actions() {
        let state = sample_state();
        let mut panel = Panel::default();
        panel.sync(&state);

        let (text, cells) = render_buffer(100, 26, |f| panel.draw(f, &state));
        assert!(text.contains("bitwarden"), "{text}");
        assert!(text.contains("LOCKED"), "{text}");
        assert!(text.contains("backup"), "{text}");
        assert!(text.contains("UNLOCKED"), "{text}");
        assert!(text.contains("broken"), "{text}");
        assert!(text.contains("UNAVAILABLE"), "{text}");
        assert!(text.contains("GitHub"), "{text}");
        assert!(text.contains("4m05s"), "{text}");
        assert!(text.contains("GitLab"), "{text}");
        assert!(text.contains("30s"), "{text}");
        assert!(cells.iter().any(|c| c.symbol() == "❯"));
        assert!(cells.iter().any(|c| c.bg == panel::SELECTION));

        // Unlock first vault via 'u' -> masked input mode, literal j/k/q allowed.
        assert!(matches!(
            panel.key(KeyEvent::from(KeyCode::Char('u')), &state),
            PanelOutcome::Stay
        ));
        for ch in ['q', 'j', 'k', '1'] {
            assert!(matches!(
                panel.key(KeyEvent::from(KeyCode::Char(ch)), &state),
                PanelOutcome::Stay
            ));
        }
        let (unlock_text, _) = render_buffer(100, 26, |f| panel.draw(f, &state));
        assert!(unlock_text.contains("••••"), "{unlock_text}");
        assert!(!unlock_text.contains("qjk1"), "{unlock_text}");
        match panel.key(KeyEvent::from(KeyCode::Enter), &state) {
            PanelOutcome::Unlock { vault, password } => {
                assert_eq!(vault, "bitwarden");
                assert_eq!(password.as_deref().map(String::as_str), Some("qjk1"));
            }
            _ => panic!("expected unlock"),
        }
        panel.action_finished(&Ok(()));

        // Move down to `backup` (Unlocked) and test Lock and Sync.
        panel.key(KeyEvent::from(KeyCode::Down), &state);
        assert!(matches!(
            panel.key(KeyEvent::from(KeyCode::Char('x')), &state),
            PanelOutcome::Lock(ref id) if id == "backup"
        ));
        assert!(matches!(
            panel.key(KeyEvent::from(KeyCode::Char('s')), &state),
            PanelOutcome::Sync(ref id) if id == "backup"
        ));

        // Move down past `broken` to `lease-1` and revoke selected, then revoke all.
        panel.key(KeyEvent::from(KeyCode::Down), &state);
        panel.key(KeyEvent::from(KeyCode::Down), &state);
        assert!(matches!(
            panel.key(KeyEvent::from(KeyCode::Char('r')), &state),
            PanelOutcome::Revoke(Some(ref id)) if id == "lease-1"
        ));
        assert!(matches!(
            panel.key(KeyEvent::from(KeyCode::Char('R')), &state),
            PanelOutcome::Revoke(None)
        ));
    }

    #[test]
    fn tiny_and_1x1_viewports_never_panic() {
        let state = sample_state();
        let mut panel = Panel::default();
        panel.sync(&state);

        let approval_reqs = vec![approval_request(
            OriginMatch::SECRET_ORIGIN_MATCH_NO_SAVED_URIS,
            vec!["no URIs"],
        )];
        let mut approval_prompt = RequestPrompt::default();
        approval_prompt.sync(&approval_reqs);

        let unlock_reqs = vec![unlock_request()];
        let mut unlock_prompt = RequestPrompt::default();
        unlock_prompt.sync(&unlock_reqs);
        unlock_prompt.key(KeyEvent::from(KeyCode::Char('x')), &unlock_reqs);

        for (w, h) in [(1, 1), (2, 2), (10, 4), (24, 8), (60, 18), (120, 30)] {
            let _ = render_buffer(w, h, |f| panel.draw(f, &state));
            let _ = render_buffer(w, h, |f| approval_prompt.draw(f, &approval_reqs));
            let _ = render_buffer(w, h, |f| unlock_prompt.draw(f, &unlock_reqs));
        }

        // Also unlock input mode at 1x1
        panel.key(KeyEvent::from(KeyCode::Char('u')), &state);
        let _ = render_buffer(1, 1, |f| panel.draw(f, &state));
    }

    #[test]
    fn colon_secrets_and_no_manager_preserve_draft() {
        let mut ui = crate::tests::ui(false);
        ui.input.insert_str("draft stays here");
        ui.input.left();
        let cursor = ui.input.cursor();

        assert!(matches!(
            crate::Ui::command(":secrets"),
            crate::Action::Secrets
        ));
        assert_eq!(ui.input.text(), "draft stays here");
        assert_eq!(ui.input.cursor(), cursor);
        assert!(ui.inbox.is_empty());
    }

    #[test]
    fn detail_navigation_and_unlock_input_cancel_and_paste() {
        let state = sample_state();
        let mut panel = Panel::default();
        panel.sync(&state);

        // Enter detail view on locked vault `bitwarden`.
        assert!(matches!(
            panel.key(KeyEvent::from(KeyCode::Right), &state),
            PanelOutcome::Stay
        ));
        let (detail_text, _) = render_buffer(100, 24, |f| panel.draw(f, &state));
        assert!(detail_text.contains("Vault · bitwarden"), "{detail_text}");
        assert!(detail_text.contains("1. Unlock vault"), "{detail_text}");
        assert!(detail_text.contains("2. Sync vault"), "{detail_text}");

        // Enter UnlockInput from detail view, paste characters, then Esc cancels.
        panel.key(KeyEvent::from(KeyCode::Enter), &state);
        panel.paste("pasted\nsecret");
        let (pw_text, _) = render_buffer(100, 24, |f| panel.draw(f, &state));
        assert!(pw_text.contains("••••••••••••"), "{pw_text}");
        assert!(!pw_text.contains("pasted"), "{pw_text}");
        assert!(!pw_text.contains("secret"), "{pw_text}");

        panel.key(KeyEvent::from(KeyCode::Esc), &state);
        assert!(panel.password.is_empty());

        // Enter detail again and close directly with 'q'.
        panel.key(KeyEvent::from(KeyCode::Char('l')), &state);
        assert!(matches!(
            panel.key(KeyEvent::from(KeyCode::Char('q')), &state),
            PanelOutcome::Close
        ));
    }

    mod integration {
        use super::*;
        use crate::{ProviderPanel, SecretControl, keys::Keys, tests::Recorder};
        use crossterm::event::Event as TermEvent;
        use futures_util::future::BoxFuture;
        use std::sync::{Arc, Mutex};
        use tokio::sync::{mpsc, watch};

        /// A host's password manager as the terminal sees it: what it
        /// reports changes only when a call (here or, in the tests, from
        /// elsewhere) changes it.
        struct FakeControl {
            state: Mutex<pb::SecretState>,
            tx: watch::Sender<u64>,
            /// What every vault unlocks with.
            password: String,
            /// Every decision the host accepted, in order.
            resolved: Mutex<Vec<pb::ResolveSecretRequestRequest>>,
            /// Vaults unlocked, in order.
            unlocked: Mutex<Vec<String>>,
        }

        impl FakeControl {
            fn new(state: pb::SecretState, password: &str) -> Arc<Self> {
                Arc::new(Self {
                    state: Mutex::new(state),
                    tx: watch::channel(0u64).0,
                    password: password.into(),
                    resolved: Mutex::default(),
                    unlocked: Mutex::default(),
                })
            }

            fn change(&self, change: impl FnOnce(&mut pb::SecretState)) {
                change(&mut self.state.lock().unwrap());
                self.tx.send_modify(|v| *v += 1);
            }

            fn set_vault(&self, id: &str, state: pb::VaultState) {
                self.change(|secrets| {
                    for vault in secrets.vaults.iter_mut().filter(|v| v.id == id) {
                        vault.state = state.into();
                    }
                });
            }

            fn answered(&self, result: Result<()>) -> BoxFuture<'static, Result<()>> {
                Box::pin(std::future::ready(result))
            }
        }

        impl SecretControl for FakeControl {
            fn state(&self) -> pb::SecretState {
                self.state.lock().unwrap().clone()
            }

            fn subscribe(&self) -> watch::Receiver<u64> {
                self.tx.subscribe()
            }

            fn resolve(
                &self,
                decision: pb::ResolveSecretRequestRequest,
            ) -> BoxFuture<'static, Result<()>> {
                let mut found = false;
                self.change(|secrets| {
                    let before = secrets.pending_requests.len();
                    secrets
                        .pending_requests
                        .retain(|r| r.id != decision.request_id);
                    found = secrets.pending_requests.len() != before;
                    if found
                        && decision.decision.as_known() == Some(D::SECRET_DECISION_APPROVE_LEASE)
                    {
                        secrets.active_leases.push(pb::SecretLeaseInfo {
                            id: format!("lease-{}", decision.request_id),
                            ..Default::default()
                        });
                    }
                });
                if !found {
                    return self.answered(Err(anyhow::anyhow!("no such request")));
                }
                self.resolved.lock().unwrap().push(decision);
                self.answered(Ok(()))
            }

            fn unlock(
                &self,
                vault: &str,
                password: Option<Zeroizing<String>>,
            ) -> BoxFuture<'static, Result<()>> {
                if password.as_deref().map(String::as_str) != Some(self.password.as_str()) {
                    return self.answered(Err(anyhow::anyhow!("invalid master password")));
                }
                self.set_vault(vault, pb::VaultState::VAULT_STATE_UNLOCKED);
                // Unlocking answers whoever waited for the vault.
                self.change(|secrets| {
                    secrets.pending_requests.retain(
                        |r| !matches!(&r.kind, Some(RequestKind::Unlock(u)) if u.vault == vault),
                    )
                });
                self.unlocked.lock().unwrap().push(vault.into());
                self.answered(Ok(()))
            }

            fn lock(&self, vault: &str) -> BoxFuture<'static, Result<()>> {
                self.set_vault(vault, pb::VaultState::VAULT_STATE_LOCKED);
                self.answered(Ok(()))
            }

            fn sync(&self, _vault: &str) -> BoxFuture<'static, Result<()>> {
                self.change(|_| {});
                self.answered(Ok(()))
            }

            fn revoke(&self, lease_id: Option<&str>) -> BoxFuture<'static, Result<()>> {
                self.change(|secrets| {
                    secrets
                        .active_leases
                        .retain(|l| lease_id.is_some_and(|id| l.id != id))
                });
                self.answered(Ok(()))
            }
        }

        /// A request for `agent`'s use of the GitHub login in vault `bw`.
        fn github_request(
            id: &str,
            created_at_ms: u64,
            agent: &str,
            to: TargetKind,
        ) -> pb::SecretRequestInfo {
            pb::SecretRequestInfo {
                id: id.into(),
                created_at_ms,
                kind: Some(RequestKind::Approval(Box::new(pb::SecretApprovalInfo {
                    agent: agent.into(),
                    target: target(to).into(),
                    items: vec![pb::SecretApprovalItemInfo {
                        vault: "bw".into(),
                        item_id: "gh".into(),
                        item_name: "GitHub".into(),
                        item_kind: pb::SecretItemKind::SECRET_ITEM_KIND_LOGIN.into(),
                        username: Some("alice@example.com".into()),
                        hosts: vec!["https://github.com".into()],
                        fields: vec!["password".into()],
                        origin_match: OriginMatch::SECRET_ORIGIN_MATCH_MATCHES.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }))),
                ..Default::default()
            }
        }

        fn manager(state: pb::VaultState, requests: Vec<pb::SecretRequestInfo>) -> pb::SecretState {
            let reason = if state == pb::VaultState::VAULT_STATE_LOCKED {
                "vault is locked"
            } else {
                ""
            };
            pb::SecretState {
                vaults: vec![vault("bw", "memory", state, reason)],
                pending_requests: requests,
                ..Default::default()
            }
        }

        struct TestPanel {
            terminal: Terminal<TestBackend>,
            frames: mpsc::UnboundedSender<String>,
        }

        impl TestPanel {
            fn new() -> (Self, mpsc::UnboundedReceiver<String>) {
                let (frames, rx) = mpsc::unbounded_channel();
                (
                    Self {
                        terminal: Terminal::new(TestBackend::new(100, 24)).unwrap(),
                        frames,
                    },
                    rx,
                )
            }
        }

        impl ProviderPanel for TestPanel {
            fn draw(&mut self, render: impl FnOnce(&mut Frame)) -> Result<()> {
                self.terminal.draw(render)?;
                let buf = self.terminal.backend().buffer();
                let text = (0..buf.area.height)
                    .map(|y| {
                        (0..buf.area.width)
                            .map(|x| buf[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let _ = self.frames.send(text);
                Ok(())
            }
        }

        fn press(tx: &mpsc::UnboundedSender<std::io::Result<TermEvent>>, code: KeyCode) {
            tx.send(Ok(TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))))
                .unwrap();
        }

        #[tokio::test]
        async fn no_manager_configured_sets_status_message() {
            let mut ui = crate::tests::ui(false);
            let mut rec = Recorder::new(80);
            let (mut keys, _tx) = Keys::scripted();
            ui.show_secrets(&mut rec, &mut keys).await.unwrap();
            assert_eq!(
                ui.message.as_deref(),
                Some("no password manager is configured")
            );
        }

        #[tokio::test]
        async fn request_prompt_auto_closes_when_resolved_externally_and_preserves_draft() {
            let ctrl = FakeControl::new(
                manager(
                    pb::VaultState::VAULT_STATE_UNLOCKED,
                    vec![github_request(
                        "req-1",
                        1,
                        "root",
                        browser("https://github.com"),
                    )],
                ),
                "pw",
            );
            let mut ui = crate::tests::ui(false);
            ui.opts.secrets = Some(ctrl.clone());
            ui.input.insert_str("keep my draft");
            ui.input.left();
            let cursor = ui.input.cursor();

            let mut rec = Recorder::new(80);
            let (mut keys, _key_tx) = Keys::scripted();
            let (panel, mut frames) = TestPanel::new();

            let ui_fut = ui.show_secret_requests_with(
                &mut rec,
                &mut keys,
                |_| Ok(panel),
                std::time::Duration::ZERO,
            );
            let resolver = async {
                // Wait until the approval frame is actually drawn.
                loop {
                    let frame = frames.recv().await.unwrap();
                    if frame.contains("Secret access approval") {
                        break;
                    }
                }
                // Resolve externally (e.g. from web UI): modal must close automatically.
                let req_id = ctrl.state().pending_requests[0].id.clone();
                ctrl.resolve(pb::ResolveSecretRequestRequest {
                    request_id: req_id,
                    decision: D::SECRET_DECISION_APPROVE_ONCE.into(),
                    ..Default::default()
                })
                .await
                .unwrap();
            };

            let (alive_res, ()) = tokio::join!(ui_fut, resolver);
            assert!(alive_res.unwrap());
            let resolved = ctrl.resolved.lock().unwrap();
            assert_eq!(resolved.len(), 1);
            assert_eq!(
                resolved[0].decision.as_known(),
                Some(D::SECRET_DECISION_APPROVE_ONCE)
            );
            assert_eq!(ui.input.text(), "keep my draft");
            assert_eq!(ui.input.cursor(), cursor);
        }

        #[tokio::test]
        async fn unlock_prompt_retries_bad_password_and_unlocks_without_echoing_secret() {
            let ctrl = FakeControl::new(
                manager(
                    pb::VaultState::VAULT_STATE_LOCKED,
                    vec![unlock("unlock-1", "root", "bw", "need creds")],
                ),
                "qjk-secret",
            );

            let mut ui = crate::tests::ui(false);
            ui.opts.secrets = Some(ctrl.clone());
            ui.input.insert_str("untouched");

            let mut rec = Recorder::new(80);
            let (mut keys, key_tx) = Keys::scripted();
            let (panel, mut frames) = TestPanel::new();

            let ui_fut = ui.show_secret_requests_with(
                &mut rec,
                &mut keys,
                |_| Ok(panel),
                std::time::Duration::ZERO,
            );
            let driver = async {
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("Unlock vault") {
                        break;
                    }
                }
                // Wrong password first
                for c in ['b', 'a', 'd'] {
                    press(&key_tx, KeyCode::Char(c));
                }
                press(&key_tx, KeyCode::Enter);
                loop {
                    let f = frames.recv().await.unwrap();
                    assert!(!f.contains("bad"), "plaintext leaked: {f}");
                    if f.contains("invalid master password") {
                        break;
                    }
                }
                // Correct password containing literal navigation chars q/j/k
                for c in "qjk-secret".chars() {
                    press(&key_tx, KeyCode::Char(c));
                }
                press(&key_tx, KeyCode::Enter);
                while let Some(f) = frames.recv().await {
                    assert!(!f.contains("qjk-secret"), "plaintext leaked: {f}");
                }
            };

            let (alive_res, ()) = tokio::join!(ui_fut, driver);
            assert!(alive_res.unwrap());
            assert_eq!(*ctrl.unlocked.lock().unwrap(), ["bw"]);
            assert!(ctrl.state().pending_requests.is_empty());
            assert_eq!(ui.input.text(), "untouched");
        }

        #[tokio::test]
        async fn secrets_panel_unlocks_locks_syncs_and_revokes_leases_end_to_end() {
            let ctrl = FakeControl::new(
                manager(pb::VaultState::VAULT_STATE_LOCKED, Vec::new()),
                "panel-pass",
            );

            let mut ui = crate::tests::ui(false);
            ui.opts.secrets = Some(ctrl.clone());
            ui.input.insert_str("panel draft");

            let mut rec = Recorder::new(80);
            let (mut keys, key_tx) = Keys::scripted();
            let (panel, mut frames) = TestPanel::new();

            let ui_fut = ui.show_secrets_with(&mut rec, &mut keys, |_| Ok(panel));
            // The panel ignores keys while an action runs, and a host
            // notification can redraw an earlier "Done". So each step waits
            // for its own "…ing" notice (always drawn once after the key is
            // handled) and then for that action's completion.
            let driver = async {
                async fn until(
                    frames: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
                    done: impl Fn(&str) -> bool,
                ) {
                    loop {
                        let f = frames.recv().await.unwrap();
                        assert!(!f.contains("panel-pass"), "plaintext leaked: {f}");
                        if done(&f) {
                            break;
                        }
                    }
                }
                let locked = |f: &str| f.contains("LOCKED") && !f.contains("UNLOCKED");
                until(&mut frames, locked).await;
                // Unlock vault via 'u', type password, press Enter.
                press(&key_tx, KeyCode::Char('u'));
                for c in "panel-pass".chars() {
                    press(&key_tx, KeyCode::Char(c));
                }
                press(&key_tx, KeyCode::Enter);
                until(&mut frames, |f| f.contains("Unlocking")).await;
                until(&mut frames, |f| {
                    f.contains("UNLOCKED") && f.contains("Done")
                })
                .await;
                // Sync vault ('s'), then lock vault ('x'), then quit ('q').
                press(&key_tx, KeyCode::Char('s'));
                until(&mut frames, |f| f.contains("Syncing")).await;
                until(&mut frames, |f| f.contains("Done")).await;
                press(&key_tx, KeyCode::Char('x'));
                until(&mut frames, |f| f.contains("Locking")).await;
                until(&mut frames, |f| locked(f) && f.contains("Done")).await;
                press(&key_tx, KeyCode::Char('q'));
            };

            let (res, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                tokio::join!(ui_fut, driver)
            })
            .await
            .expect("secrets panel test stalled");
            res.unwrap();
            assert_eq!(ui.input.text(), "panel draft");
        }

        #[tokio::test(start_paused = true)]
        async fn typeahead_and_arming_delay_do_not_approve_or_double_approve_requests() {
            let ctrl = FakeControl::new(
                manager(
                    pb::VaultState::VAULT_STATE_UNLOCKED,
                    vec![
                        github_request("req-1", 1, "root", browser("https://github.com")),
                        github_request(
                            "req-2",
                            2,
                            "worker",
                            TargetKind::Tool(Box::new(pb::SecretToolTarget {
                                name: "bash".into(),
                                summary: "run curl".into(),
                                ..Default::default()
                            })),
                        ),
                    ],
                ),
                "pw",
            );
            let mut ui = crate::tests::ui(false);
            ui.opts.secrets = Some(ctrl.clone());

            let mut rec = Recorder::new(80);
            let (mut keys, key_tx) = Keys::scripted();
            // Type-ahead already buffered before the prompt opens.
            press(&key_tx, KeyCode::Char('y'));
            press(&key_tx, KeyCode::Char('a'));
            press(&key_tx, KeyCode::Enter);

            let (panel, mut frames) = TestPanel::new();
            let arming = std::time::Duration::from_millis(400);
            let ui_fut = ui.show_secret_requests_with(&mut rec, &mut keys, |_| Ok(panel), arming);
            let driver = async {
                // First paint shows arming state; buffered type-ahead was drained.
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("arming input") {
                        break;
                    }
                }
                assert_eq!(ctrl.state().pending_requests.len(), 2);

                // Keys sent during the 400ms arming window are also ignored.
                press(&key_tx, KeyCode::Char('y'));
                press(&key_tx, KeyCode::Char('a'));
                tokio::task::yield_now().await;
                assert_eq!(ctrl.state().pending_requests.len(), 2);

                // Wait until the first request arms, then double-tap 'y'.
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("approve once") {
                        break;
                    }
                }
                press(&key_tx, KeyCode::Char('y'));
                press(&key_tx, KeyCode::Char('y'));

                // Second request must transition through its own arming window
                // (second 'y' drained/ignored).
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("arming input") {
                        break;
                    }
                }
                assert_eq!(ctrl.state().pending_requests.len(), 1);

                // Once second request is armed, deny it with 'n'.
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("approve once") {
                        break;
                    }
                }
                press(&key_tx, KeyCode::Char('n'));
            };

            let (alive_res, ()) = tokio::join!(ui_fut, driver);
            assert!(alive_res.unwrap());
            // One was approved once and one was denied (neither double-approved).
            let decisions: Vec<_> = ctrl
                .resolved
                .lock()
                .unwrap()
                .iter()
                .map(|r| (r.request_id.clone(), r.decision.as_known()))
                .collect();
            assert_eq!(
                decisions,
                [
                    ("req-1".to_string(), Some(D::SECRET_DECISION_APPROVE_ONCE)),
                    ("req-2".to_string(), Some(D::SECRET_DECISION_DENY)),
                ]
            );
        }

        #[tokio::test(start_paused = true)]
        async fn withdrawn_unlock_absorbs_password_tail_until_esc_without_leaking_to_composer() {
            let ctrl = FakeControl::new(
                manager(
                    pb::VaultState::VAULT_STATE_LOCKED,
                    vec![unlock("unlock-1", "root", "bw", "need creds")],
                ),
                "hunter2",
            );

            let mut ui = crate::tests::ui(false);
            ui.opts.secrets = Some(ctrl.clone());
            ui.input.insert_str("keep:");

            let mut rec = Recorder::new(80);
            let (mut keys, key_tx) = Keys::scripted();
            let (panel, mut frames) = TestPanel::new();
            let arming = std::time::Duration::from_millis(400);
            let ui_fut = ui.show_secret_requests_with(&mut rec, &mut keys, |_| Ok(panel), arming);

            let driver = async {
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("Enter") && f.contains("unlock") {
                        break;
                    }
                }
                // User starts typing their password.
                for c in ['h', 'u', 'n'] {
                    press(&key_tx, KeyCode::Char(c));
                }
                // Another frontend unlocks (or tool call cancels) mid-password.
                ctrl.unlock("bw", Some(Zeroizing::new("hunter2".into())))
                    .await
                    .unwrap();

                // Modal transitions to withdrawn screen instead of closing into composer.
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("Unlock request closed") {
                        break;
                    }
                }
                // Remaining password tail + habitual Enter are absorbed safely.
                for c in ['t', 'e', 'r', '2'] {
                    press(&key_tx, KeyCode::Char(c));
                }
                press(&key_tx, KeyCode::Enter);
                tokio::task::yield_now().await;

                // Only Esc closes the withdrawn notice.
                press(&key_tx, KeyCode::Esc);
            };

            let (alive_res, ()) = tokio::join!(ui_fut, driver);
            assert!(alive_res.unwrap());
            // Unlocked once, from elsewhere; nothing typed here reached the host.
            assert_eq!(*ctrl.unlocked.lock().unwrap(), ["bw"]);
            assert!(ctrl.resolved.lock().unwrap().is_empty());
            // Zero password characters leaked to composer or queued inbox.
            assert_eq!(ui.input.text(), "keep:");
            assert!(ui.inbox.is_empty());
            assert!(keys.drain());
        }

        #[tokio::test]
        async fn approval_prompt_threads_default_ttl_from_secret_state() {
            let mut state = manager(
                pb::VaultState::VAULT_STATE_UNLOCKED,
                vec![github_request(
                    "req-1",
                    1,
                    "root",
                    browser("https://github.com"),
                )],
            );
            state.default_ttl_secs = Some(600);
            let ctrl = FakeControl::new(state, "pw");
            let mut ui = crate::tests::ui(false);
            ui.opts.secrets = Some(ctrl.clone());

            let mut rec = Recorder::new(100);
            let (mut keys, key_tx) = Keys::scripted();
            let (panel, mut frames) = TestPanel::new();

            let ui_fut = ui.show_secret_requests_with(
                &mut rec,
                &mut keys,
                |_| Ok(panel),
                std::time::Duration::ZERO,
            );
            let driver = async {
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("approve 10m") {
                        assert!(!f.contains("5m"), "{f}");
                        break;
                    }
                }
                press(&key_tx, KeyCode::Char('a'));
                loop {
                    let f = frames.recv().await.unwrap();
                    if f.contains("Confirm 10m approval lease?") {
                        assert!(f.contains("confirm 10m lease"), "{f}");
                        assert!(!f.contains("5-minute"), "{f}");
                        break;
                    }
                }
                press(&key_tx, KeyCode::Char('a'));
            };

            let (alive_res, ()) = tokio::join!(ui_fut, driver);
            assert!(alive_res.unwrap());
            // A lease of the host's default length: the terminal names none.
            let resolved = ctrl.resolved.lock().unwrap();
            assert_eq!(resolved.len(), 1);
            assert_eq!(
                resolved[0].decision.as_known(),
                Some(D::SECRET_DECISION_APPROVE_LEASE)
            );
            assert_eq!(resolved[0].ttl_secs, None);
            assert_eq!(ctrl.state().active_leases.len(), 1);
        }
    }
}
