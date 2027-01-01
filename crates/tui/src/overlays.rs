//! The inline terminal's panels as overlays another frontend draws where it
//! likes: the same panel state, drawing and keys, and the same calls on the
//! connection, without the inline terminal's alternate-screen loop (which
//! itself runs the two secret overlays and the sign-in). A
//! full-screen renderer (`--fullscreen`) draws one into a part of its screen,
//! routes keys to it, and waits on [`Overlay::changed`] beside its other
//! events.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use ratatui::Frame;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tokio::sync::{oneshot, watch};

use crate::command::Places;
use crate::input::Input;
use crate::link::{self, ActionKind};
use crate::{
    BrowserProfile, CatalogLoad, McpControl, McpRuntime, agents, browser_profiles, listed,
    load_catalog, mcp, panel, picker, provider_names, quota, sessions, skills, tasks,
};

/// What a key did to an overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Stay,
    Close,
    /// Close, and say this where the human looks.
    Said(String),
    /// Say this once the queued setup selection succeeds.
    Setup {
        action: u64,
        greeting: String,
    },
    /// Stay open, and put this on the clipboard.
    Copy(String),
    /// Show this agent's conversation.
    View(String),
    /// Open a saved session from the catalog generation the panel showed.
    SelectSession {
        generation: u64,
        path: PathBuf,
    },
    /// Close and pass the authorized profile's canonical path to the frontend.
    SelectBrowserProfile(String),
}

/// One panel, drawn into whatever frame it is given.
pub trait Overlay: Send {
    /// What it shows, for the frontend's own use (tests, titles).
    fn name(&self) -> &'static str;
    fn draw(&mut self, frame: &mut Frame);
    fn key(&mut self, key: KeyEvent) -> Step;
    /// A resize can invalidate a prompt before the next frame is drawn.
    fn resized(&mut self) {}
    /// Pasted text, for a panel with a field to put it in.
    fn paste(&mut self, _text: &str) {}
    /// True once each time it puts something new to the human: what was typed
    /// before they saw it is no answer, and the frontend drops it.
    fn asks(&mut self) -> bool {
        false
    }
    /// Whether only an answer closes it: a click beside it does not.
    fn must_answer(&self) -> bool {
        false
    }
    /// Resolves once there is something new to draw: a catalog arrived, a
    /// table changed, a clock ticked. Keys replayed once data arrives can
    /// also return a step. Pending forever when nothing can.
    fn changed(&mut self) -> BoxFuture<'_, Step>;
    /// The size it wants, in cells: its width, and its height when its
    /// content decides it (`None`: as tall as the frontend allows).
    fn size(&self) -> (u16, Option<u16>) {
        (120, None)
    }
    /// The root's status as the frontend knows it now, for panels that list
    /// the root beside other agents.
    fn root(&mut self, _status: &pb::AgentStatus) {}
}

fn ctrl(key: &KeyEvent, c: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char(c)
}

pub(crate) fn select_action(
    provider: &ProviderId,
    model: String,
    effort: Option<String>,
) -> pb::ActionSpec {
    link::action(ActionKind::Select(Box::new(pb::ActionSelect {
        provider: pb::ProviderIdentity {
            r#type: provider.kind.clone(),
            name: provider.name.clone(),
            ..Default::default()
        }
        .into(),
        model,
        effort,
        ..Default::default()
    })))
}

pub(crate) const CHANGED: &str = "session changed while the panel was open; reopen it to select";

// ------------------------------------------------------------------ Ctrl-P

/// The provider, model and effort picker (Ctrl-P), with its quota pane (u).
pub struct Picker {
    providers: Arc<dyn link::Providers>,
    inbox: Arc<dyn link::Queue>,
    generation: u64,
    picker: picker::Picker,
    names: Vec<ProviderId>,
    refresh: Option<BoxFuture<'static, anyhow::Result<pb::ListProvidersResponse>>>,
    fetch: FuturesUnordered<BoxFuture<'static, (ProviderId, CatalogLoad)>>,
    quota: quota::Pane,
    sign_in: Option<(ProviderId, SignIn)>,
}

impl Picker {
    /// `None` when the host has no providers to pick from.
    pub fn open(
        providers: Arc<dyn link::Providers>,
        inbox: Arc<dyn link::Queue>,
        current: &ProviderId,
    ) -> Option<Self> {
        let names = provider_names(&providers.list());
        let snapshot = inbox.snapshot();
        let provider = snapshot
            .settings
            .as_option()
            .and_then(|settings| settings.provider.as_option())
            .map_or_else(|| current.clone(), link::provider_id);
        let picker = picker::Picker::new(names.clone(), &provider);
        if picker.is_empty() {
            return None;
        }
        // Readiness is as last listed: list again, underneath the picker.
        let refresh = Some(providers.refresh());
        Some(Picker {
            providers,
            inbox,
            generation: snapshot.generation,
            picker,
            names,
            refresh,
            fetch: FuturesUnordered::new(),
            quota: quota::Pane::default(),
            sign_in: None,
        })
    }

    /// What the open sign-in's `step` is to the picker: over, it is back.
    fn signing_in(&mut self, step: Step) -> Step {
        if !matches!(step, Step::Said(_)) {
            return step;
        }
        if let Some((provider, sign_in)) = self.sign_in.take() {
            match sign_in.outcome() {
                Some(Ok(())) => {
                    self.picker.set_loading(&provider);
                    let entry = listed(&self.providers.list(), &provider).cloned();
                    let load = load_catalog(self.providers.clone(), entry, provider);
                    self.fetch.push(Box::pin(load));
                }
                Some(Err(error)) => self.picker.set_login(&provider, Some(error.to_string())),
                None => self.picker.set_login(&provider, None),
            }
        }
        Step::Stay
    }

    fn catalog(&mut self, name: ProviderId, catalog: CatalogLoad) {
        match catalog {
            CatalogLoad::Ready(catalog, unavailable) => {
                for choice in &catalog {
                    self.inbox
                        .observe_effort_options(pb::ObservedEffortOptions {
                            provider: pb::ProviderIdentity {
                                r#type: name.kind.clone(),
                                name: name.name.clone(),
                                ..Default::default()
                            }
                            .into(),
                            model: choice.id.clone(),
                            levels: choice.info.efforts.clone(),
                            default_effort: choice.info.default_effort.clone(),
                            ..Default::default()
                        });
                }
                self.picker.set_catalog(&name, catalog, unavailable);
            }
            CatalogLoad::Login => self.picker.set_login(&name, None),
            CatalogLoad::Unavailable(error) => self.picker.set_unavailable(&name, error),
        }
    }
}

impl Overlay for Picker {
    fn size(&self) -> (u16, Option<u16>) {
        match &self.sign_in {
            Some((_, sign_in)) => sign_in.size(),
            None => (84, Some(10 + self.picker.rows().len() as u16)),
        }
    }

    fn name(&self) -> &'static str {
        "models"
    }

    fn draw(&mut self, frame: &mut Frame) {
        if let Some((_, sign_in)) = &mut self.sign_in {
            sign_in.draw(frame);
        } else if self.quota.is_open() {
            self.quota.draw(frame);
        } else {
            crate::view::picker_panel(frame, &self.picker);
        }
    }

    fn paste(&mut self, text: &str) {
        if let Some((_, sign_in)) = &mut self.sign_in {
            sign_in.paste(text);
        }
    }

    fn asks(&mut self) -> bool {
        self.sign_in
            .as_mut()
            .is_some_and(|(_, sign_in)| sign_in.asks())
    }

    fn must_answer(&self) -> bool {
        self.sign_in.is_some()
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        if let Some((_, sign_in)) = &mut self.sign_in {
            let step = sign_in.key(key);
            return self.signing_in(step);
        }
        if ctrl(&key, 'c') || ctrl(&key, 'p') {
            return Step::Close;
        }
        if self.quota.is_open() {
            return match self.quota.key(key.code, &self.providers) {
                quota::Outcome::ClosePicker => Step::Close,
                quota::Outcome::Stay => Step::Stay,
            };
        }
        if key.code == KeyCode::Char('u') {
            if let Some((provider, _)) = self.picker.quota_focus() {
                self.quota.open(&self.providers, provider);
            }
            return Step::Stay;
        }
        match self.picker.key(key.code) {
            picker::Outcome::Stay => Step::Stay,
            picker::Outcome::Close => Step::Close,
            picker::Outcome::Pick {
                provider,
                model,
                effort,
            } => {
                let action = select_action(&provider, model.clone(), effort);
                match self.inbox.push_action_for(self.generation, action) {
                    Some(_) => Step::Said(format!("model: {}/{model}", provider.label())),
                    None => Step::Said(CHANGED.into()),
                }
            }
            picker::Outcome::Login { provider } => {
                let sign_in = SignIn::open(self.providers.clone(), provider.clone());
                self.sign_in = Some((provider, sign_in));
                Step::Stay
            }
        }
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(async move {
            tokio::select! {
                step = async { self.sign_in.as_mut().unwrap().1.changed().await }, if self.sign_in.is_some() => {
                    return self.signing_in(step);
                }
                result = async { self.refresh.as_mut().expect("refreshing").await }, if self.refresh.is_some() => {
                    self.refresh = None;
                    match result {
                        Ok(list) => {
                            let current = provider_names(&list);
                            if current != self.names {
                                self.picker.sync(current.clone());
                                self.names = current;
                            }
                            for name in self.names.clone() {
                                let entry = listed(&list, &name).cloned();
                                self.fetch.push(Box::pin(load_catalog(self.providers.clone(), entry, name)));
                            }
                        }
                        Err(error) => {
                            for name in &self.names {
                                self.picker.set_unavailable(name, error.to_string());
                            }
                        }
                    }
                }
                Some((name, catalog)) = self.fetch.next(), if !self.fetch.is_empty() => {
                    self.catalog(name, catalog);
                }
                completion = self.quota.next(), if self.quota.is_loading() => {
                    self.quota.accept(completion);
                }
                // Quota ages advance while it is open.
                _ = tokio::time::sleep(Duration::from_secs(1)), if self.quota.is_open() => {}
                else => std::future::pending::<()>().await,
            }
            Step::Stay
        })
    }
}

// ------------------------------------------------------------------ sign-in

/// Whether `provider` is out of use until a login the host can run.
pub fn needs_sign_in(list: &pb::ListProvidersResponse, provider: &ProviderId) -> bool {
    crate::supports_login(list, provider) && crate::needs_login(list, provider)
}

/// One provider's browser login. The second factor (a security key, a
/// passkey) is the browser's business; this only hands over the URL and waits
/// for the redirect or a pasted code. Once the provider is done it stays
/// until dismissed: a pasted redirect and Enter may still be on their way,
/// and belong here, not in the chat. Over, it returns [`Step::Said`], and
/// [`Self::outcome`] says how it ended.
pub struct SignIn {
    provider: ProviderId,
    notice: Option<String>,
    /// Dropped, it cancels the attempt.
    login: Option<BoxFuture<'static, anyhow::Result<()>>>,
    url_rx: Option<oneshot::Receiver<String>>,
    url: Option<String>,
    manual_tx: Option<oneshot::Sender<String>>,
    authorization: Input,
    clipboard: Option<&'static str>,
    asks: bool,
    outcome: Option<anyhow::Result<()>>,
}

impl SignIn {
    pub fn open(providers: Arc<dyn link::Providers>, provider: ProviderId) -> Self {
        let notice = listed(&providers.list(), &provider)
            .filter(|entry| entry.interactive_login)
            .and_then(|entry| entry.login_notice.clone());
        Self::with_notice(providers, provider, notice)
    }

    /// Setup has a fresher listing than the conversation's provider cache.
    pub(crate) fn with_notice(
        providers: Arc<dyn link::Providers>,
        provider: ProviderId,
        notice: Option<String>,
    ) -> Self {
        let (url_tx, url_rx) = oneshot::channel();
        let (manual_tx, manual_rx) = oneshot::channel();
        SignIn {
            notice,
            login: Some(crate::login(providers, provider.clone(), url_tx, manual_rx)),
            provider,
            url_rx: Some(url_rx),
            url: None,
            manual_tx: Some(manual_tx),
            authorization: Input::new(),
            clipboard: None,
            asks: false,
            outcome: None,
        }
    }

    /// How it ended; `None` when the human cancelled.
    pub fn outcome(self) -> Option<anyhow::Result<()>> {
        self.outcome
    }

    /// The frontend could not take [`Step::Copy`].
    pub fn not_copied(&mut self) {
        self.clipboard = Some("Clipboard unavailable; open this URL manually:");
    }

    /// Takes a pasted code: the URL is out, and none was submitted.
    fn accepts(&self) -> bool {
        self.url.is_some() && self.manual_tx.is_some()
    }

    /// What is shown while it runs. `tight` leaves out what a short screen
    /// has no room for: the field for a code must stay on it.
    fn lines(&self, tight: bool) -> Vec<Line<'static>> {
        let Some(url) = &self.url else {
            return vec![Line::styled("Starting sign-in…", panel::muted())];
        };
        let field = if self.manual_tx.is_some() {
            let typed = self.authorization.text().chars().count();
            format!("> {}", "•".repeat(typed))
        } else {
            "Code submitted; waiting for the provider…".into()
        };
        let clipboard = self
            .clipboard
            .unwrap_or("Open this authorization URL (Ctrl-Y copies it):");
        let mut lines = vec![
            Line::styled(clipboard, panel::muted()),
            Line::raw(url.clone()),
        ];
        if tight {
            lines.push(Line::styled(
                "Or paste the redirect URL or code:",
                panel::title(),
            ));
        } else {
            lines.insert(
                0,
                Line::styled(
                    "Finish signing in in the browser; a security key or passkey \
                     prompt appears there.",
                    panel::muted(),
                ),
            );
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                "If the browser is elsewhere, paste the final redirect URL or \
                 authorization code:",
                panel::title(),
            ));
        }
        lines.push(Line::raw(field));
        lines
    }

    fn forget(&mut self) {
        self.login = None;
        self.url_rx = None;
        self.url = None;
        self.manual_tx = None;
        self.authorization.clear();
    }
}

impl Overlay for SignIn {
    fn size(&self) -> (u16, Option<u16>) {
        // The URL wraps to what width there is, and must be readable whole.
        (100, None)
    }

    fn name(&self) -> &'static str {
        "sign-in"
    }

    fn draw(&mut self, frame: &mut Frame) {
        let title = format!("Sign in to {}", self.provider.label());
        const SUBTITLE: &str = "Model / browser authorization";
        if let Some(outcome) = &self.outcome {
            let area = panel::shell(frame, title, SUBTITLE, panel::hints(&[("Esc", "close")]));
            let status = if outcome.is_ok() {
                "Sign-in complete"
            } else {
                "Sign-in failed"
            };
            frame.render_widget(
                Paragraph::new(vec![Line::raw(status), Line::raw("Press Esc to continue.")]),
                area,
            );
            return;
        }
        let area = panel::shell(
            frame,
            title,
            SUBTITLE,
            panel::hints(&[
                ("Enter", "submit"),
                ("Ctrl-Y", "copy URL"),
                ("Esc", "cancel"),
            ]),
        );
        let text = |tight| {
            let mut text = self.lines(tight);
            if let Some(notice) = &self.notice {
                let gap = (!tight).then(|| Line::raw(""));
                text.splice(
                    0..0,
                    notice
                        .lines()
                        .map(|line| Line::raw(line.to_owned()))
                        .chain(gap),
                );
            }
            text
        };
        let rows = |text: &[Line<'static>]| -> usize {
            let wrap = |line: &Line<'static>| {
                crate::view::wrap_line(line.clone(), area.width.into()).len()
            };
            text.iter().map(wrap).sum()
        };
        let mut shown = text(false);
        if rows(&shown) > usize::from(area.height) {
            shown = text(true);
        }
        frame.render_widget(
            Paragraph::new(shown).wrap(ratatui::widgets::Wrap { trim: false }),
            area,
        );
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        // Enter is never dismissal.
        if key.code == KeyCode::Esc || ctrl(&key, 'c') {
            self.forget();
            let provider = self.provider.label();
            return Step::Said(match &self.outcome {
                Some(Ok(())) => format!("signed in to {provider}; send a message to continue"),
                Some(Err(error)) => format!("sign-in to {provider} failed: {error:#}"),
                None => format!("{provider} sign-in cancelled"),
            });
        }
        if ctrl(&key, 'y') {
            return self.url.clone().map_or(Step::Stay, |url| {
                self.clipboard = Some("Clipboard copy requested:");
                Step::Copy(url)
            });
        }
        match key.code {
            KeyCode::Enter if self.accepts() && !self.authorization.is_empty() => {
                if let Some(tx) = self.manual_tx.take() {
                    let _ = tx.send(self.authorization.text().to_string());
                    self.authorization.clear();
                }
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL) && self.accepts() =>
            {
                self.authorization.insert(c);
            }
            KeyCode::Backspace => self.authorization.backspace(),
            KeyCode::Delete => self.authorization.delete(),
            KeyCode::Left => self.authorization.left(),
            KeyCode::Right => self.authorization.right(),
            KeyCode::Home => self.authorization.home(),
            KeyCode::End => self.authorization.end(),
            _ => {}
        }
        Step::Stay
    }

    fn paste(&mut self, text: &str) {
        if self.accepts() {
            self.authorization.insert_str(text);
        }
    }

    fn asks(&mut self) -> bool {
        std::mem::take(&mut self.asks)
    }

    fn must_answer(&self) -> bool {
        true
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(async move {
            let Some(login) = &mut self.login else {
                return std::future::pending().await;
            };
            tokio::select! {
                result = login => {
                    self.forget();
                    self.outcome = Some(result);
                    self.asks = true;
                }
                // Login may finish without ever publishing a URL.
                url = async { self.url_rx.as_mut().unwrap().await }, if self.url_rx.is_some() => {
                    self.url_rx = None;
                    self.url = url.ok();
                }
            }
            Step::Stay
        })
    }
}

// ------------------------------------------------------------------ Ctrl-S

type Load = BoxFuture<'static, anyhow::Result<sessions::Pager>>;

/// The saved sessions (Ctrl-S): page through them, search with `/`, resume one.
pub struct Sessions {
    generation: u64,
    current: Option<PathBuf>,
    pager: Option<sessions::Pager>,
    visible_page: Option<sessions::PageView>,
    loading: Option<Load>,
    pending: VecDeque<KeyEvent>,
    searching: bool,
    error: Option<String>,
}

impl Sessions {
    pub fn open(
        store: Arc<dyn link::Sessions>,
        snapshot: pb::InboxSnapshot,
        written: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        let current = link::path(&snapshot.session_path);
        let path = current.clone();
        Sessions {
            generation: snapshot.generation,
            current,
            pager: None,
            visible_page: None,
            loading: Some(Box::pin(async move {
                written.await;
                sessions::Pager::new(store, path.as_deref()).await
            })),
            pending: VecDeque::new(),
            searching: false,
            error: None,
        }
    }

    fn select(&self, session: pb::ConversationSummary) -> Step {
        Step::SelectSession {
            generation: self.generation,
            path: PathBuf::from(session.path.unwrap_or_default()),
        }
    }

    fn dismisses(&self, key: KeyEvent) -> bool {
        !self.searching
            && matches!(
                key.code,
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h' | 'q')
            )
    }

    fn page_key(&mut self, key: KeyEvent) -> Step {
        if self.dismisses(key) {
            return Step::Close;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(mut page) = self.pager.take() else {
            return Step::Stay;
        };
        if let Some(search) = page.search.as_mut() {
            match key.code {
                KeyCode::Enter => {
                    let chosen = search.selected().cloned();
                    self.pager = Some(page);
                    return chosen.map_or(Step::Stay, |s| self.select(s));
                }
                KeyCode::Esc => {
                    page.search = None;
                    self.searching = false;
                }
                KeyCode::Backspace => search.pop(),
                KeyCode::Up => search.step(-1),
                KeyCode::Down => search.step(1),
                KeyCode::PageUp => search.step(-10),
                KeyCode::PageDown => search.step(10),
                KeyCode::Char(c) if !control => search.push(c),
                _ => {}
            }
            self.pager = Some(page);
            return Step::Stay;
        }
        if matches!(
            key.code,
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l')
        ) {
            let chosen = page.selected().cloned();
            self.pager = Some(page);
            return chosen.map_or(Step::Stay, |s| self.select(s));
        }
        use sessions::Direction::{Down, Up};
        let needs_load = match key.code {
            KeyCode::Up | KeyCode::Char('k') => !page.step_locally(Up),
            KeyCode::Down | KeyCode::Char('j') => !page.step_locally(Down),
            KeyCode::PageUp => page.can_turn(Up),
            KeyCode::PageDown => page.can_turn(Down),
            KeyCode::Char('/' | 'r') => true,
            _ => false,
        };
        if needs_load {
            self.searching = key.code == KeyCode::Char('/');
            self.visible_page = (!self.searching).then(|| page.page_view());
            let path = self.current.clone();
            self.loading = Some(Box::pin(async move {
                match key.code {
                    KeyCode::Up | KeyCode::PageUp | KeyCode::Char('k') => {
                        page.previous_page().await?
                    }
                    KeyCode::Down | KeyCode::PageDown | KeyCode::Char('j') => {
                        page.next_page().await?
                    }
                    KeyCode::Char('/') => page.start_search().await?,
                    _ => page.refresh(path.as_deref()).await?,
                }
                Ok(page)
            }));
        } else {
            self.pager = Some(page);
        }
        Step::Stay
    }
}

impl Overlay for Sessions {
    fn size(&self) -> (u16, Option<u16>) {
        (124, Some(24))
    }

    fn name(&self) -> &'static str {
        "sessions"
    }

    fn draw(&mut self, frame: &mut Frame) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as i64;
        if let Some(pager) = &self.pager {
            pager.draw(frame, self.current.as_deref(), now_ms);
        } else if let Some(page) = &self.visible_page {
            page.draw(frame, self.current.as_deref(), now_ms);
        } else {
            let said = self
                .error
                .clone()
                .unwrap_or_else(|| "Loading sessions…".into());
            let area = panel::shell(
                frame,
                "Resume session",
                said.clone(),
                panel::hints(&[("Esc", "close")]),
            );
            frame.render_widget(Paragraph::new(Line::styled(said, panel::muted())), area);
        }
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        if ctrl(&key, 'c') || ctrl(&key, 's') {
            return Step::Close;
        }
        // A queued '/' turns subsequent dismissal keys into search input.
        if self.loading.is_some()
            && (!self.dismisses(key) || self.pending.iter().any(|k| k.code == KeyCode::Char('/')))
        {
            self.pending.push_back(key);
            return Step::Stay;
        }
        self.page_key(key)
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(async move {
            let Some(loading) = self.loading.as_mut() else {
                return std::future::pending().await;
            };
            let result = loading.await;
            self.loading = None;
            self.visible_page = None;
            match result {
                Ok(pager) => {
                    self.pager = Some(pager);
                    // Keys typed while it loaded, in order.
                    while self.loading.is_none()
                        && self.pager.is_some()
                        && let Some(key) = self.pending.pop_front()
                    {
                        let step = self.page_key(key);
                        if step != Step::Stay {
                            return step;
                        }
                    }
                }
                Err(error) => {
                    self.error = Some(format!("session catalog: {error:#}"));
                    self.searching = false;
                    self.pending.clear();
                }
            }
            Step::Stay
        })
    }
}

// ------------------------------------------------------------------ Ctrl-K

/// Skills (Ctrl-K), as the skills plugin lists them.
pub struct Skills {
    commands: Arc<dyn link::CommandSource>,
    updates: watch::Receiver<u64>,
    panel: skills::Panel,
    stale: bool,
}

impl Skills {
    pub fn open(commands: Arc<dyn link::CommandSource>) -> Self {
        let updates = commands.subscribe();
        Skills {
            commands,
            updates,
            panel: skills::Panel::default(),
            stale: true,
        }
    }
}

impl Overlay for Skills {
    fn size(&self) -> (u16, Option<u16>) {
        (116, Some(12 + self.panel.len().max(1) as u16))
    }

    fn name(&self) -> &'static str {
        "skills"
    }

    fn draw(&mut self, frame: &mut Frame) {
        if self.stale {
            self.stale = false;
            self.updates.borrow_and_update();
            let notice = |notice: String| pb::CommandTableInfo {
                title: "Skills".into(),
                notice,
                ..Default::default()
            };
            let table = match self.commands.prepare(":skills all") {
                Ok(Some(output)) => match output.table.into_option() {
                    Some(table) => table,
                    None => notice(output.message.unwrap_or_default()),
                },
                Ok(None) => notice("The skills plugin is disabled.".into()),
                Err(error) => notice(format!("Could not list skills: {error:#}")),
            };
            self.panel.sync(table);
        }
        self.panel.draw(frame);
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        if self.panel.key(key) {
            Step::Close
        } else {
            Step::Stay
        }
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(async move {
            if self.updates.changed().await.is_err() {
                return std::future::pending().await;
            }
            self.stale = true;
            Step::Stay
        })
    }
}

// ------------------------------------------------------------------ Ctrl-M

const MCP_POLL: Duration = Duration::from_millis(250);

/// MCP servers (Ctrl-M): their state, tools and actions.
pub struct Mcp {
    runtime: Arc<McpRuntime>,
    control: Option<Arc<dyn McpControl>>,
    panel: mcp::Panel,
    pending: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    next_poll: tokio::time::Instant,
}

impl Mcp {
    pub fn open(runtime: Arc<McpRuntime>, control: Option<Arc<dyn McpControl>>) -> Self {
        Mcp {
            runtime,
            control,
            panel: mcp::Panel::default(),
            pending: None,
            next_poll: tokio::time::Instant::now() + MCP_POLL,
        }
    }
}

impl Overlay for Mcp {
    fn size(&self) -> (u16, Option<u16>) {
        (104, Some(10 + (self.runtime)().len() as u16))
    }

    fn name(&self) -> &'static str {
        "mcp"
    }

    fn draw(&mut self, frame: &mut Frame) {
        let entries = (self.runtime)();
        self.panel.sync(&entries);
        self.panel.draw(frame, &entries);
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        let entries = (self.runtime)();
        match self.panel.key(key, &entries) {
            mcp::Outcome::Close => Step::Close,
            mcp::Outcome::Stay => Step::Stay,
            mcp::Outcome::Action(entry, choice) => {
                if self.pending.is_none() {
                    match self.control.clone() {
                        Some(control) => {
                            self.pending = Some(tokio::spawn(match choice {
                                mcp::Choice::Run(action) => {
                                    control.action(entry.id, entry.generation, action)
                                }
                                mcp::Choice::OpenLink(url) => {
                                    control.open_authorization(entry.id, entry.generation, url)
                                }
                            }));
                        }
                        None => {
                            self.panel.notice =
                                Some("MCP management is unavailable in this build".into())
                        }
                    }
                }
                Step::Stay
            }
        }
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(async move {
            // The runtime projection has no change signal. Keep the polling
            // deadline across cancellations when another frontend event wins.
            tokio::time::sleep_until(self.next_poll).await;
            self.next_poll = tokio::time::Instant::now() + MCP_POLL;
            if self.pending.as_ref().is_some_and(|task| task.is_finished())
                && let Some(task) = self.pending.take()
            {
                self.panel.notice = match task.await {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error.to_string()),
                    Err(_) => Some("MCP action stopped".into()),
                };
            }
            Step::Stay
        })
    }
}

// ------------------------------------------------------------------ Ctrl-B

/// The root's background tasks (Ctrl-B).
pub struct Tasks {
    tasks: Arc<dyn link::TaskView>,
    changes: watch::Receiver<()>,
    panel: tasks::Panel,
    places: Places,
    page: usize,
    listed: Vec<pb::TaskInfo>,
}

impl Tasks {
    pub fn open(tasks: Arc<dyn link::TaskView>, places: Places) -> Self {
        let changes = tasks.subscribe_tally();
        Tasks {
            tasks,
            changes,
            panel: tasks::Panel::default(),
            places,
            page: 1,
            listed: Vec::new(),
        }
    }
}

impl Overlay for Tasks {
    fn size(&self) -> (u16, Option<u16>) {
        (104, Some(12 + self.listed.len().max(1) as u16))
    }

    fn name(&self) -> &'static str {
        "tasks"
    }

    fn draw(&mut self, frame: &mut Frame) {
        let list = self.tasks.list();
        let mut tasks = list.tasks;
        tasks.reverse();
        let omitted = usize::try_from(list.omitted).unwrap_or(usize::MAX);
        self.page = self.panel.draw(
            frame,
            &tasks,
            omitted,
            &self.places,
            agents::spinner_frame(),
        );
        self.listed = tasks;
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        match self.panel.key(key, &self.listed, self.page) {
            tasks::Outcome::Close => Step::Close,
            tasks::Outcome::Stay => Step::Stay,
        }
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        let ticking = self.listed.iter().any(tasks::open);
        Box::pin(async move {
            tokio::select! {
                Ok(()) = self.changes.changed() => {}
                _ = tokio::time::sleep(crate::SPINNER_FRAME), if ticking => {}
                else => std::future::pending::<()>().await,
            }
            Step::Stay
        })
    }
}

// ------------------------------------------------------------------ Ctrl-T

/// The session's agents (Ctrl-T), the root first.
pub struct Agents {
    control: Arc<dyn link::AgentTable>,
    changed: watch::Receiver<u64>,
    panel: agents::Panel,
    places: Places,
    root: pb::AgentStatus,
    listed: Vec<pb::AgentStatus>,
}

impl Agents {
    pub fn open(
        control: Arc<dyn link::AgentTable>,
        root: pb::AgentStatus,
        places: Places,
        shown: &str,
    ) -> Self {
        let listed: Vec<_> = std::iter::once(root.clone())
            .chain(control.entries())
            .collect();
        Agents {
            changed: control.subscribe(),
            panel: agents::Panel::at(&listed, shown),
            control,
            places,
            root,
            listed,
        }
    }
}

impl Overlay for Agents {
    fn size(&self) -> (u16, Option<u16>) {
        (104, Some(12 + self.listed.len() as u16))
    }

    fn name(&self) -> &'static str {
        "agents"
    }

    fn root(&mut self, status: &pb::AgentStatus) {
        self.root = status.clone();
    }

    fn draw(&mut self, frame: &mut Frame) {
        self.listed = std::iter::once(self.root.clone())
            .chain(self.control.entries())
            .collect();
        let deleted = self.control.deleted();
        self.panel.draw(frame, &self.listed, &deleted, &self.places);
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        match self.panel.key(key, &self.listed) {
            agents::Outcome::Close => Step::Close,
            agents::Outcome::Stay => Step::Stay,
            agents::Outcome::View(name) => Step::View(name),
            agents::Outcome::Stop(name) => {
                self.panel.notice = Some(match self.control.stop(&name) {
                    Ok(()) => format!("stopped {name}'s turn"),
                    Err(error) => format!("{error:#}"),
                });
                Step::Stay
            }
            agents::Outcome::Delete(name) => {
                self.panel.notice = Some(match self.control.delete(&name) {
                    Ok(names) => format!("deleted {}", names.join(", ")),
                    Err(error) => format!("{error:#}"),
                });
                Step::Stay
            }
        }
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        let running = self.listed.iter().any(agents::running);
        Box::pin(async move {
            tokio::select! {
                Ok(()) = self.changed.changed() => {}
                _ = tokio::time::sleep(crate::SPINNER_FRAME), if running => {}
                else => std::future::pending::<()>().await,
            }
            Step::Stay
        })
    }
}

// --------------------------------------------------------- :browser-profile

/// The inline browser profile chooser, with discovery but no credential I/O.
pub struct BrowserProfiles {
    panel: browser_profiles::Panel,
    entries: Vec<pb::BrowserProfile>,
}

impl BrowserProfiles {
    pub fn open(control: &dyn BrowserProfile) -> anyhow::Result<Self> {
        Ok(Self {
            panel: browser_profiles::Panel::default(),
            entries: control.list()?,
        })
    }
}

impl Overlay for BrowserProfiles {
    fn size(&self) -> (u16, Option<u16>) {
        let rows = u16::try_from(self.entries.len().max(1)).unwrap_or(u16::MAX);
        // Compact shell (7), authorization (3), selected path (2), and
        // a table tall enough to retain its column headings with one entry.
        (120, Some(rows.saturating_add(14)))
    }

    fn name(&self) -> &'static str {
        "browser-profile"
    }

    fn draw(&mut self, frame: &mut Frame) {
        self.panel.draw(frame, &self.entries);
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        match self.panel.key(key, &self.entries) {
            browser_profiles::Outcome::Stay => Step::Stay,
            browser_profiles::Outcome::Close => Step::Close,
            browser_profiles::Outcome::Select(path) => Step::SelectBrowserProfile(path),
        }
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(std::future::pending())
    }
}

// ------------------------------------------------------------------ Ctrl-R

/// Finished tool calls' whole outputs (Ctrl-R), one at a time.
pub struct Outputs {
    viewer: crate::outputs::Viewer,
    outputs: Vec<Arc<crate::outputs::Output>>,
    page: usize,
}

impl Outputs {
    /// Each finished call: its tool, its arguments and its result, oldest first.
    pub fn open(calls: Vec<(String, String, pb::ToolResult)>) -> Self {
        let outputs = calls
            .iter()
            .map(|(name, args, result)| crate::view::output(name, args, result))
            .collect();
        Outputs {
            viewer: crate::outputs::Viewer::default(),
            outputs,
            page: 1,
        }
    }
}

impl Overlay for Outputs {
    fn size(&self) -> (u16, Option<u16>) {
        (132, None)
    }

    fn name(&self) -> &'static str {
        "outputs"
    }

    fn draw(&mut self, frame: &mut Frame) {
        self.page = self.viewer.render(frame, &self.outputs);
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        if self.viewer.key(key, self.page, self.outputs.len()) {
            Step::Close
        } else {
            Step::Stay
        }
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(std::future::pending())
    }
}

// ----------------------------------------------------------- :diagnostics

pub use crate::diagnostics::Panel as Diagnostics;

// --------------------------------------------- secret requests and :secrets

pub use crate::secrets::{ARMING, Manager as Secrets, Requests as SecretRequests, any_pending};

// ------------------------------------------------------------------ F1

/// Keys and commands (F1, `?`): sections of a key and what it does.
pub struct Help {
    sections: Vec<(String, Vec<(String, String)>)>,
    offset: usize,
    page: usize,
}

impl Help {
    pub fn open(sections: Vec<(String, Vec<(String, String)>)>) -> Self {
        Help {
            sections,
            offset: 0,
            page: 1,
        }
    }
}

impl Overlay for Help {
    fn size(&self) -> (u16, Option<u16>) {
        (
            92,
            Some(
                6 + self
                    .sections
                    .iter()
                    .map(|(_, rows)| rows.len() as u16 + 2)
                    .sum::<u16>(),
            ),
        )
    }

    fn name(&self) -> &'static str {
        "help"
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = panel::shell(
            frame,
            "Keys",
            "",
            panel::hints(&[("↑↓ PgUp/PgDn", "scroll"), ("Esc", "close")]),
        );
        let key_width = self
            .sections
            .iter()
            .flat_map(|(_, rows)| {
                rows.iter()
                    .map(|(key, _)| unicode_width::UnicodeWidthStr::width(key.as_str()))
            })
            .max()
            .unwrap_or(0)
            + 3;
        let mut lines = Vec::new();
        for (i, (title, rows)) in self.sections.iter().enumerate() {
            if i > 0 {
                lines.push(Line::default());
            }
            lines.push(Line::styled(title.clone(), panel::title()));
            for (key, what) in rows {
                let pad =
                    key_width.saturating_sub(unicode_width::UnicodeWidthStr::width(key.as_str()));
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {key}{}", " ".repeat(pad)),
                        ratatui::style::Style::default().fg(panel::ACCENT),
                    ),
                    Span::raw(what.clone()),
                ]));
            }
        }
        let height = usize::from(area.height);
        self.page = height.max(1);
        self.offset = self.offset.min(lines.len().saturating_sub(height));
        frame.render_widget(
            Paragraph::new(
                lines
                    .into_iter()
                    .skip(self.offset)
                    .take(height)
                    .collect::<Vec<_>>(),
            ),
            area,
        );
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::F(1) | KeyCode::Char('?') => Step::Close,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Step::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.offset = self.offset.saturating_sub(1);
                Step::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.offset = self.offset.saturating_add(1);
                Step::Stay
            }
            KeyCode::PageUp => {
                self.offset = self.offset.saturating_sub(self.page);
                Step::Stay
            }
            KeyCode::PageDown => {
                self.offset = self.offset.saturating_add(self.page);
                Step::Stay
            }
            _ => Step::Stay,
        }
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(std::future::pending())
    }
}

/// The `:` commands the inline terminal completes.
pub fn commands() -> &'static [&'static str] {
    crate::COLON_COMMANDS
}

/// Draw with `f` as a compact panel: its title and subtitle on one row.
pub fn compact<R>(f: impl FnOnce() -> R) -> R {
    panel::compact(f)
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use futures_util::FutureExt;
    use ratatui::{Terminal, backend::TestBackend};
    use tokio::sync::oneshot;

    #[derive(Default)]
    struct Catalog {
        fail: AtomicBool,
        calls: AtomicUsize,
        extra: usize,
        wait: Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl link::Sessions for Catalog {
        fn conversations(
            &self,
        ) -> BoxFuture<'static, anyhow::Result<pb::ListConversationsResponse>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let fail = self.fail.load(Ordering::Relaxed);
            let extra = self.extra;
            let wait = self.wait.lock().unwrap().take();
            Box::pin(async move {
                if let Some(wait) = wait {
                    wait.await.unwrap();
                }
                if fail {
                    anyhow::bail!("catalog unavailable");
                }
                let mut conversations = vec![
                    pb::ConversationSummary {
                        id: "source".into(),
                        path: Some("/sessions/source.jsonl".into()),
                        activity: 1,
                        ..Default::default()
                    },
                    pb::ConversationSummary {
                        id: "fork".into(),
                        path: Some("/sessions/fork.jsonl".into()),
                        ..Default::default()
                    },
                ];
                conversations.extend((0..extra).map(|i| pb::ConversationSummary {
                    id: format!("session-{i}"),
                    path: Some(format!("/sessions/session-{i}.jsonl")),
                    activity: -1 - i as i64,
                    ..Default::default()
                }));
                Ok(pb::ListConversationsResponse {
                    conversations,
                    ..Default::default()
                })
            })
        }

        fn shown(&self) -> Option<pb::ConversationSummary> {
            None
        }

        fn rename(
            &self,
            _: pb::RenameConversationRequest,
        ) -> BoxFuture<'static, anyhow::Result<pb::RenameConversationResponse>> {
            unreachable!("the session picker only reads the catalog")
        }
    }

    fn press(panel: &mut Sessions, code: KeyCode) -> Step {
        panel.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn screen(panel: &mut Sessions) -> String {
        let mut terminal = Terminal::new(TestBackend::new(124, 24)).unwrap();
        terminal
            .draw(|frame| compact(|| panel.draw(frame)))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[tokio::test]
    async fn row_keys_draw_the_new_selection_immediately_without_a_catalog_call() {
        let catalog = Arc::new(Catalog::default());
        let mut panel = Sessions::open(
            catalog.clone(),
            pb::InboxSnapshot::default(),
            std::future::ready(()),
        );
        assert_eq!(panel.changed().await, Step::Stay);
        for (code, selected) in [
            (KeyCode::Char('k'), "source"),
            (KeyCode::PageUp, "source"),
            (KeyCode::Char('j'), "fork"),
            (KeyCode::Char('j'), "fork"),
            (KeyCode::PageDown, "fork"),
            (KeyCode::Up, "source"),
            (KeyCode::Down, "fork"),
            (KeyCode::Char('k'), "source"),
        ] {
            assert_eq!(press(&mut panel, code), Step::Stay);
            let text = screen(&mut panel);
            assert!(text.contains(&format!("❯ {selected}.jsonl")), "{text}");
            assert!(!text.contains("Loading sessions"));
            assert!(panel.changed().now_or_never().is_none());
        }
        assert_eq!(catalog.calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn page_crossings_keep_the_old_page_visible_and_replay_keys_in_order() {
        let catalog = Arc::new(Catalog {
            extra: 50,
            ..Default::default()
        });
        let mut panel = Sessions::open(
            catalog.clone(),
            pb::InboxSnapshot {
                generation: 42,
                session_path: "/sessions/session-47.jsonl".into(),
                ..Default::default()
            },
            std::future::ready(()),
        );
        assert_eq!(panel.changed().await, Step::Stay);

        let (ready, wait) = oneshot::channel();
        *catalog.wait.lock().unwrap() = Some(wait);
        assert_eq!(press(&mut panel, KeyCode::Char('j')), Step::Stay);
        assert!(panel.changed().now_or_never().is_none());
        let text = screen(&mut panel);
        assert!(text.contains("❯ ● session-47.jsonl"), "{text}");
        assert!(text.contains("page 1 · 50/50+"), "{text}");
        assert!(!text.contains("Loading sessions"));

        // Move to the last row, back twice (across the boundary), then up
        // one more row before selecting. A load must not overtake any key.
        for code in [
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Char('k'),
            KeyCode::Char('k'),
            KeyCode::Enter,
        ] {
            assert_eq!(press(&mut panel, code), Step::Stay);
        }
        ready.send(()).unwrap();
        assert_eq!(panel.changed().await, Step::Stay);
        let text = screen(&mut panel);
        assert!(text.contains("❯ session-48.jsonl"), "{text}");
        assert!(text.contains("page 2 · 1/2"), "{text}");
        assert!(!text.contains("Loading sessions"));
        assert_eq!(
            panel.changed().await,
            Step::SelectSession {
                generation: 42,
                path: "/sessions/session-46.jsonl".into(),
            }
        );
        assert_eq!(catalog.calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn escape_dismisses_a_loading_picker_even_after_queued_navigation() {
        let mut panel = Sessions::open(
            Arc::new(Catalog::default()),
            pb::InboxSnapshot::default(),
            std::future::pending(),
        );
        assert!(panel.changed().now_or_never().is_none());
        assert_eq!(press(&mut panel, KeyCode::Char('j')), Step::Stay);
        assert_eq!(press(&mut panel, KeyCode::Esc), Step::Close);
    }

    #[tokio::test]
    async fn a_selection_queued_during_catalog_load_is_returned_to_the_frontend() {
        let (saved, wait) = oneshot::channel();
        let mut panel = Sessions::open(
            Arc::new(Catalog::default()),
            pb::InboxSnapshot {
                generation: 42,
                ..Default::default()
            },
            async { wait.await.unwrap() },
        );
        assert!(panel.changed().now_or_never().is_none());
        for code in [
            KeyCode::Char('/'),
            KeyCode::Esc,
            KeyCode::Down,
            KeyCode::Enter,
        ] {
            assert_eq!(press(&mut panel, code), Step::Stay);
        }
        saved.send(()).unwrap();
        assert_eq!(panel.changed().await, Step::Stay);
        assert_eq!(
            panel.changed().await,
            Step::SelectSession {
                generation: 42,
                path: "/sessions/fork.jsonl".into()
            }
        );
    }

    #[tokio::test]
    async fn escape_closes_after_search_loading_fails() {
        let catalog = Arc::new(Catalog::default());
        let mut panel = Sessions::open(
            catalog.clone(),
            pb::InboxSnapshot::default(),
            std::future::ready(()),
        );
        assert_eq!(panel.changed().await, Step::Stay);

        catalog.fail.store(true, Ordering::Relaxed);
        for code in [KeyCode::Char('/'), KeyCode::Char('x')] {
            assert_eq!(
                panel.key(KeyEvent::new(code, KeyModifiers::NONE)),
                Step::Stay
            );
        }
        assert_eq!(panel.changed().await, Step::Stay);
        assert_eq!(
            panel.error.as_deref(),
            Some("session catalog: catalog unavailable")
        );
        assert!(screen(&mut panel).contains("catalog unavailable"));
        assert!(panel.pending.is_empty());
        assert_eq!(
            panel.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Step::Close
        );
    }
}

#[cfg(test)]
mod mcp_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn action_completion_survives_frontend_ticks() {
        let mut panel = Mcp::open(Arc::new(|| Arc::from([])), None);
        panel.pending = Some(tokio::spawn(async { anyhow::bail!("action failed") }));

        let tick = Duration::from_millis(80);
        for _ in 0..3 {
            assert!(tokio::time::timeout(tick, panel.changed()).await.is_err());
        }
        assert_eq!(
            tokio::time::timeout(tick, panel.changed()).await.unwrap(),
            Step::Stay
        );
        assert_eq!(panel.panel.notice.as_deref(), Some("action failed"));
        assert!(panel.pending.is_none());
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn one_profile_fits_the_small_card_with_authorization_and_hints() {
        let mut picker = BrowserProfiles {
            panel: browser_profiles::Panel::default(),
            entries: vec![pb::BrowserProfile {
                name: "Fixture".into(),
                path: "/profiles/source with spaces".into(),
                ..Default::default()
            }],
        };
        let (width, height) = picker.size();
        assert_eq!((width, height), (120, Some(15)));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height.unwrap()))
                .unwrap();
        terminal
            .draw(|frame| compact(|| picker.draw(frame)))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for expected in [
            "Selecting authorizes",
            "PROFILE",
            "Fixture",
            "NOT IN USE",
            "/profiles/source with spaces",
            "authorize & select",
            "cancel",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
    }
}
