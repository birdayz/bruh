//! First-run provider setup (docs/specs/setup.md) as an overlay: the host's
//! list, and what the chosen provider needs. Both terminals draw it, in a
//! conversation or, with [`crate::set_up`], before there is one. The host decides
//! what is ready, what to ask for and whether a check passed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::future::BoxFuture;
use futures_util::{StreamExt, stream::BoxStream};
use pb::__buffa::oneof::save_provider_setup_response::Result as Saved;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::input::Input;
use crate::overlays::{CHANGED, Overlay, SignIn, Step, select_action};
use crate::{link, panel, view};

pub const RETRY_HINT: &str = "Use :setup to check or change your provider.";

/// What a save changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub provider: ProviderId,
    pub model: String,
    label: String,
    stored: String,
}

impl Done {
    /// A resume or explicit model can override the one offered by setup.
    pub fn greeting(&self, model: &str) -> String {
        format!("{} · {model}{} · Ctrl-P: model", self.label, self.stored)
    }
}

/// The whole greeting, reflowed at the current terminal width.
pub fn greeting_rows(message: &str, width: usize) -> Vec<Line<'static>> {
    view::wrap_line(Line::raw(message.to_owned()), width)
}

pub struct Setup {
    host: Arc<dyn link::Setup>,
    providers: Arc<dyn link::Providers>,
    /// An instance named alongside --setup.
    start: Option<ProviderId>,
    offer: pb::GetProviderSetupResponse,
    cursor: usize,
    view: View,
    work: Option<Work>,
    /// Why the last call came to nothing.
    problem: Option<String>,
    asks: bool,
    /// Terminal size when the missing item and full download action were shown.
    install_shown: Option<(u16, u16)>,
    done: Option<Done>,
    /// The conversation the result is selected in, as it was when this opened.
    conversation: Option<(Arc<dyn link::Queue>, u64)>,
}

enum View {
    List,
    Connect(Form),
    SignIn(Box<SignIn>),
    Requirements(Vec<pb::SetupRequirement>),
    Models(Models),
}

/// What a person enters for one provider.
#[derive(Default)]
struct Form {
    key: Input,
    address: Input,
    on_address: bool,
}

struct Models {
    form: Form,
    all: Vec<String>,
    filter: Input,
    cursor: usize,
}

impl Models {
    fn shown(&self) -> Vec<&String> {
        let filter = self.filter.text().to_lowercase();
        let found = |model: &&String| model.to_lowercase().contains(&filter);
        self.all.iter().filter(found).collect()
    }
}

enum Work {
    Prepare {
        stream: BoxStream<'static, Result<pb::PrepareProviderSetupResponse>>,
        progress: String,
        since: Instant,
    },
    List(BoxFuture<'static, Result<pb::GetProviderSetupResponse>>),
    Save(
        Instant,
        BoxFuture<'static, Result<pb::SaveProviderSetupResponse>>,
    ),
}

impl Setup {
    pub fn open(
        host: Arc<dyn link::Setup>,
        providers: Arc<dyn link::Providers>,
        start: Option<ProviderId>,
    ) -> Self {
        Self {
            work: Some(Work::List(host.list())),
            host,
            providers,
            start,
            offer: Default::default(),
            cursor: 0,
            view: View::List,
            problem: None,
            asks: false,
            install_shown: None,
            done: None,
            conversation: None,
        }
    }

    /// Select what it saves in the conversation of `inbox`.
    pub fn selecting(mut self, inbox: Arc<dyn link::Queue>) -> Self {
        let generation = inbox.snapshot().generation;
        self.conversation = Some((inbox, generation));
        self
    }

    /// What the terminal read.
    pub(crate) fn event(
        &mut self,
        event: Event,
        size: impl FnOnce() -> std::io::Result<(u16, u16)>,
    ) -> Step {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                // Input can beat SIGWINCH to the reader. These panels fill
                // the terminal, unlike a live fullscreen overlay.
                if key.code == KeyCode::Enter
                    && self.install_shown.is_some()
                    && self.install_shown != size().ok()
                {
                    self.resized();
                }
                self.key(key)
            }
            Event::Resize(..) => {
                self.resized();
                Step::Stay
            }
            Event::Paste(text) => {
                self.paste(&text);
                Step::Stay
            }
            _ => Step::Stay,
        }
    }

    /// The frontend could not take [`Step::Copy`].
    pub fn not_copied(&mut self) {
        if let View::SignIn(sign_in) = &mut self.view {
            sign_in.not_copied();
        }
    }

    /// What it saved, once it is over; `None` when the human left.
    pub fn done(self) -> Option<Done> {
        self.done
    }

    fn row(&self) -> Option<&pb::SetupProvider> {
        self.offer.providers.get(self.cursor)
    }

    fn id(&self) -> Option<ProviderId> {
        self.row()?.id.as_option().map(link::provider_id)
    }

    fn form(&self) -> Form {
        let mut form = Form::default();
        if let Some(address) = self.row().and_then(|row| row.address.as_ref()) {
            form.address.insert_str(address);
            form.on_address = true;
        }
        form
    }

    fn listed(&mut self, offer: pb::GetProviderSetupResponse) {
        let wanted = self.id().or_else(|| self.start.clone());
        let first = self.offer.providers.is_empty();
        self.offer = offer;
        let found = self.offer.providers.iter().position(|row| {
            row.id.as_option().map(link::provider_id).as_ref() == wanted.as_ref()
                && wanted.is_some()
        });
        if found.is_none()
            && let Some(id) = wanted
        {
            // A recheck can lose its instance to a config reload. Never let
            // Enter substitute the first ready account for the missing one.
            self.offer.providers.clear();
            self.problem = Some(format!(
                "Unknown provider {id}. Reopen setup to choose another."
            ));
            return;
        }
        self.cursor = found.unwrap_or(0);
        // Open a missing requirement directly, but a ready row must still
        // wait for Enter before we save a default.
        if first && found.is_some() && self.row().is_some_and(|row| !row.ready) {
            self.choose();
        }
    }

    /// Enter on the list: use what works, ask for the rest.
    fn choose(&mut self) {
        let Some(row) = self.offer.providers.get(self.cursor) else {
            return;
        };
        self.problem = None;
        if row.requirements {
            self.view = View::Requirements(Vec::new());
            self.prepare(false);
        } else if row.ready {
            self.save(false);
        } else if row.takes_key || row.address.is_some() {
            self.view = View::Connect(self.form());
        } else if row.interactive_login {
            let Some(id) = self.id() else { return };
            let sign_in = SignIn::with_notice(self.providers.clone(), id, row.login_notice.clone());
            self.view = View::SignIn(Box::new(sign_in));
        } else {
            self.view = View::Connect(Form::default());
        }
    }

    fn prepare(&mut self, install: bool) {
        let Some(row) = self.row() else { return };
        let stream = self.host.prepare(pb::PrepareProviderSetupRequest {
            provider: row.id.clone(),
            install,
            ..Default::default()
        });
        self.problem = None;
        self.install_shown = None;
        self.work = Some(Work::Prepare {
            stream,
            progress: "Checking requirements…".into(),
            since: Instant::now(),
        });
    }

    fn prepared(&mut self, result: Option<Result<pb::PrepareProviderSetupResponse>>) {
        self.work = None;
        self.asks = true;
        match result {
            Some(Ok(response)) if !response.requirements.is_empty() => {
                if response.requirements.iter().all(|line| line.met) {
                    self.view = View::List;
                    self.save(false);
                } else {
                    self.view = View::Requirements(response.requirements);
                }
            }
            Some(Err(error)) => self.problem = Some(format!("{error:#}")),
            _ => self.problem = Some("The host returned no checklist".into()),
        }
    }

    fn save(&mut self, unchecked: bool) {
        let Some(row) = self.row() else { return };
        let (form, model) = match &self.view {
            View::Connect(form) => (Some(form), String::new()),
            View::Models(models) => match models.shown().get(models.cursor) {
                Some(model) => (Some(&models.form), (*model).clone()),
                None => return,
            },
            _ => (None, String::new()),
        };
        let key = form.map(|form| form.key.text().trim()).unwrap_or_default();
        let address = form
            .map(|form| form.address.text().trim())
            .filter(|address| {
                row.address
                    .as_deref()
                    .is_some_and(|used| !key.is_empty() || used != *address)
            });
        let request = pb::SaveProviderSetupRequest {
            provider: row.id.clone(),
            // Left empty, the key in use stays, unless it is another address's.
            key: (row.takes_key && (!key.is_empty() || address.is_some())).then(|| key.to_string()),
            address: address.map(String::from),
            model,
            select: true,
            unchecked,
            ..Default::default()
        };
        self.problem = None;
        self.work = Some(Work::Save(Instant::now(), self.host.save(request)));
    }

    fn failed(&mut self, problem: String) {
        self.problem = Some(problem);
        // Where it can be corrected.
        if matches!(self.view, View::List | View::SignIn(_)) {
            self.view = View::Connect(self.form());
        }
    }

    fn saved(&mut self, result: Result<pb::SaveProviderSetupResponse>) -> Step {
        match result.map(|response| response.result) {
            Ok(Some(Saved::Saved(saved))) => {
                let (Some(row), Some(provider)) = (self.row(), self.id()) else {
                    return Step::Close;
                };
                let stored = match &self.view {
                    View::Connect(form) | View::Models(Models { form, .. })
                        if !form.key.is_empty() =>
                    {
                        format!(" · key in {}", self.offer.credentials_path)
                    }
                    _ => String::new(),
                };

                let done = Done {
                    provider,
                    model: saved.model,
                    label: row.label.clone(),
                    stored,
                };
                let line = done.greeting(&done.model);
                let step = if let Some((inbox, generation)) = &self.conversation {
                    let select = select_action(&done.provider, done.model.clone(), None);
                    let Some(action) = inbox.push_action_for(*generation, select) else {
                        return Step::Said(CHANGED.into());
                    };
                    Step::Setup {
                        action,
                        greeting: line,
                    }
                } else {
                    Step::Said(line)
                };
                self.done = Some(done);
                return step;
            }
            Ok(Some(Saved::ChooseModel(models))) => {
                let form = match std::mem::replace(&mut self.view, View::List) {
                    View::Connect(form) => form,
                    _ => self.form(),
                };
                self.view = View::Models(Models {
                    form,
                    all: models.models,
                    filter: Input::new(),
                    cursor: 0,
                });
            }
            Ok(Some(Saved::Problem(problem))) => self.failed(problem.message),
            Ok(None) => self.failed("the host did not say what became of it".into()),
            Err(error) => self.failed(format!("{error:#}")),
        }
        Step::Stay
    }

    fn signed_in(&mut self, step: Step) -> Step {
        let Step::Said(_) = step else { return step };
        let View::SignIn(sign_in) = std::mem::replace(&mut self.view, View::List) else {
            return Step::Stay;
        };
        match sign_in.outcome() {
            Some(Ok(())) => self.save(false),
            Some(Err(error)) => self.problem = Some(format!("{error:#}")),
            None => {}
        }
        self.asks = true;
        Step::Stay
    }

    fn list_key(&mut self, key: KeyEvent) -> Step {
        let last = self.offer.providers.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc => return Step::Close,
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.cursor = (self.cursor + 1).min(last),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = last,
            KeyCode::Enter => self.choose(),
            // What works can still get another key or address.
            KeyCode::Char('e') if self.editable() => {
                self.problem = None;
                self.view = View::Connect(self.form());
            }
            _ => {}
        }
        Step::Stay
    }

    fn can_save_anyway(&self) -> bool {
        self.problem.is_some() && matches!(self.view, View::Connect(_) | View::Models(_))
    }

    fn editable(&self) -> bool {
        self.row()
            .is_some_and(|row| row.takes_key || row.address.is_some())
    }

    fn connect_key(&mut self, key: KeyEvent) -> Step {
        let (asked, both, ready) = self.row().map_or((false, false, false), |row| {
            let address = row.address.is_some();
            (
                row.takes_key || address,
                row.takes_key && address,
                row.ready,
            )
        });
        let View::Connect(form) = &mut self.view else {
            return Step::Stay;
        };
        match key.code {
            KeyCode::Esc => {
                self.problem = None;
                self.view = View::List;
                return Step::Stay;
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down if both => {
                form.on_address = !form.on_address;
                return Step::Stay;
            }
            KeyCode::Enter if !asked && self.problem.is_none() => {
                // Nothing to enter: whether it works by now.
                self.view = View::List;
                self.work = Some(Work::List(self.host.list()));
                return Step::Stay;
            }
            KeyCode::Enter
                if !asked || ready || form.on_address || both || !form.key.is_empty() =>
            {
                self.save(false);
                return Step::Stay;
            }
            _ => {}
        }
        if asked {
            let field = if form.on_address {
                &mut form.address
            } else {
                &mut form.key
            };
            edit(field, key);
        }
        Step::Stay
    }

    fn models_key(&mut self, key: KeyEvent) -> Step {
        let View::Models(models) = &mut self.view else {
            return Step::Stay;
        };
        let last = models.shown().len().saturating_sub(1);
        match key.code {
            KeyCode::Esc => {
                self.problem = None;
                let form = std::mem::take(&mut models.form);
                self.view = View::Connect(form);
            }
            KeyCode::Up => models.cursor = models.cursor.saturating_sub(1),
            KeyCode::Down => models.cursor = (models.cursor + 1).min(last),
            KeyCode::Enter => self.save(false),
            _ => {
                edit(&mut models.filter, key);
                models.cursor = 0;
            }
        }
        Step::Stay
    }

    /// The line below what was asked: what is going on, or what went wrong.
    fn status(&self) -> Vec<Line<'static>> {
        match (&self.work, &self.problem) {
            (
                Some(Work::Prepare {
                    progress, since, ..
                }),
                _,
            ) => vec![Line::styled(
                format!("{progress} {}s", since.elapsed().as_secs()),
                panel::muted(),
            )],
            (Some(Work::List(_)), _) => {
                vec![Line::styled("Looking for providers…", panel::muted())]
            }
            (Some(Work::Save(since, _)), _) => {
                let label = self.row().map(|row| row.label.clone()).unwrap_or_default();
                let seconds = match since.elapsed().as_secs() {
                    0 => String::new(),
                    seconds => format!(" {seconds}s"),
                };
                vec![Line::styled(
                    format!("Checking {label}…{seconds}"),
                    panel::muted(),
                )]
            }
            (None, Some(problem)) => problem
                .lines()
                .enumerate()
                .map(|(i, line)| {
                    let mark = if i == 0 { "✗ " } else { "  " };
                    Line::styled(format!("{mark}{line}"), Style::default().fg(view::ERROR))
                })
                .collect(),
            (None, None) => Vec::new(),
        }
    }

    /// The list, and which of its lines the cursor is on.
    fn rows(&self, width: usize) -> (Vec<Line<'static>>, usize) {
        let mut lines = Vec::new();
        let mut at = 0;
        let mut heading = "";
        let names = self
            .offer
            .providers
            .iter()
            .map(|row| row.label.chars().count());
        let column = names.max().unwrap_or(0).min(width / 2);
        for (i, row) in self.offer.providers.iter().enumerate() {
            if row.heading != heading {
                heading = &row.heading;
                if i > 0 {
                    lines.push(Line::raw(""));
                }
                lines.push(Line::styled(heading.to_string(), panel::title()));
            }
            let what = if row.found.is_empty() {
                &row.summary
            } else {
                &row.found
            };
            let chosen = i == self.cursor;
            if chosen {
                at = lines.len();
            }
            let mark = if chosen { "› " } else { "  " };
            let name = format!("{mark}{:<column$}  ", row.label);
            lines.push(if chosen {
                Line::styled(format!("{name}{what}"), panel::selected())
            } else {
                Line::from(vec![
                    Span::raw(name),
                    Span::styled(what.clone(), panel::muted()),
                ])
            });
        }
        (lines, at)
    }

    fn connect(&self, form: &Form, area: Rect) -> Vec<Line<'static>> {
        let Some(row) = self.row() else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        let width = usize::from(area.width).max(1);
        let field = |name: &str, input: &Input, here: bool, masked: bool| {
            let mark = if here { "> " } else { "  " };
            let style = if here { panel::title() } else { panel::muted() };
            let (left, right) = input.text().split_at(input.cursor());
            let show = |s: &str| {
                if masked {
                    "•".repeat(s.chars().count())
                } else {
                    view::display_input(s)
                }
            };
            let label = Span::styled(format!("{name:<9}{mark}"), style);
            let (mut left, right) = (show(left), show(right));
            if here && masked {
                // Leave room for the caret and an indication of any following text.
                let room = width.saturating_sub(label.width() + 1 + usize::from(!right.is_empty()));
                left = view::clip_columns(&left, room);
                let line = Line::from(vec![label, Span::raw(format!("{left}▏{right}"))]);
                return view::clip_line(line, width);
            }
            let cursor = if here { "▏" } else { "" };
            Line::from(vec![label, Span::raw(format!("{left}{cursor}{right}"))])
        };
        let note = |text: String| Line::styled(format!("{:11}{text}", ""), panel::muted());
        if row.address.is_some() {
            let address = field("Address", &form.address, form.on_address, false);
            let saved = note(format!("Saved in {}", self.offer.config_path));
            if form.on_address || !row.takes_key {
                lines.extend([address, saved, Line::raw("")]);
            } else {
                // Only count wrapped rows when the focused key must fit below them.
                lines.extend(view::wrap_line(address.clone(), width));
                lines.extend(view::wrap_line(saved, width));
                lines.push(Line::raw(""));
                if lines.len() >= usize::from(area.height) {
                    lines.clear();
                    if area.height > 1 {
                        lines.push(view::clip_line(address, width));
                    }
                }
            }
        }
        if row.takes_key {
            lines.push(field("API key", &form.key, !form.on_address, true));
            if row
                .address
                .as_deref()
                .is_some_and(|used| used != form.address.text().trim())
            {
                lines.push(note(
                    "Empty drops the stored key. An environment key still applies.".into(),
                ));
            } else if !row.key_found.is_empty() {
                lines.push(note(format!("Empty uses the {}", row.key_found)));
            } else if row.address.is_some() {
                lines.push(note("Only if the server wants one".into()));
            }
            if !row.key_url.is_empty() {
                lines.push(note(format!("Create one: {}", row.key_url)));
            }
            lines.push(note(format!("Stored in {}", self.offer.credentials_path)));
        }
        if !row.takes_key && row.address.is_none() && self.problem.is_none() {
            lines.extend(row.problem.lines().map(|line| Line::raw(line.to_string())));
        }
        lines
    }
}

fn edit(field: &mut Input, key: KeyEvent) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('u') if control => field.kill_to_start(),
        KeyCode::Char(c) if !control => field.insert(c),
        KeyCode::Backspace => field.backspace(),
        KeyCode::Delete => field.delete(),
        KeyCode::Left => field.left(),
        KeyCode::Right => field.right(),
        KeyCode::Home => field.home(),
        KeyCode::End => field.end(),
        _ => {}
    }
}

/// `lines` in `area`, scrolled so that line `at` shows.
fn scrolled(frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>, at: usize) {
    let height = area.height as usize;
    let top = (at + 2)
        .saturating_sub(height)
        .min(lines.len().saturating_sub(height));
    frame.render_widget(Paragraph::new(lines).scroll((top as u16, 0)), area);
}

impl Overlay for Setup {
    fn name(&self) -> &'static str {
        "setup"
    }

    fn size(&self) -> (u16, Option<u16>) {
        match &self.view {
            View::SignIn(sign_in) => sign_in.size(),
            _ => (84, Some(self.rows(84).0.len().max(12) as u16 + 8)),
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        if let View::SignIn(sign_in) = &mut self.view {
            return sign_in.draw(frame);
        }
        let label = self.row().map(|row| row.label.clone()).unwrap_or_default();
        let busy = matches!(self.work, Some(Work::Save(..) | Work::Prepare { .. }));
        let mut hints = match &self.view {
            _ if busy => vec![("Esc", "cancel")],
            View::List if self.row().is_none() => vec![("Esc", "close")],
            View::List | View::SignIn(_) => {
                let mut hints = vec![("↑↓", "choose"), ("Enter", "use")];
                if self.row().is_some_and(|row| row.ready) && self.editable() {
                    hints.push(("e", "change"));
                }
                let leave = if self.conversation.is_some() {
                    "close"
                } else {
                    "quit"
                };
                hints.push(("Esc", leave));
                hints
            }
            View::Requirements(lines) => {
                let install = lines
                    .iter()
                    .find(|line| !line.met)
                    .is_some_and(|line| line.installable);
                vec![
                    ("Enter", if install { "install" } else { "check again" }),
                    ("Esc", "back"),
                ]
            }
            View::Models(_) => vec![("type", "filter"), ("Enter", "use"), ("Esc", "back")],
            View::Connect(_) if !self.editable() => {
                vec![("Enter", "check again"), ("Esc", "back")]
            }
            View::Connect(_) => {
                let enter = if self.can_save_anyway() {
                    "retry"
                } else {
                    "check and start"
                };
                let mut hints = vec![("Enter", enter)];
                if self
                    .row()
                    .is_some_and(|row| row.takes_key && row.address.is_some())
                {
                    hints.push(("Tab", "next"));
                }
                hints.push(("Esc", "back"));
                hints
            }
        };
        let hints = if self.can_save_anyway() {
            // Four actions must still fit a 60-column terminal's 52-column card body.
            hints.insert(1, ("Ctrl-S", "save anyway"));
            panel::separated_hints(&hints, "  ")
        } else {
            panel::hints(&hints)
        };
        let (title, subtitle) = match &self.view {
            View::List | View::SignIn(_) => ("Set up a provider".to_string(), ""),
            View::Connect(_) => (label, "Set up a provider"),
            View::Requirements(_) => (label, "Requirements"),
            View::Models(_) => (label, "Choose a model"),
        };
        let area = panel::shell(frame, title, subtitle, hints);
        let status = self.status();
        // The status wraps; it is short, or worth the room.
        let width = area.width.max(1) as usize;
        let wrapped = |line: &Line| line.width().div_ceil(width).max(1);
        let rows = status.iter().map(wrapped).sum::<usize>() as u16;
        let mut below = rows.saturating_add(u16::from(rows > 0)).min(area.height);
        if matches!(self.view, View::Connect(_))
            && let Some(row) = self.row()
        {
            // Leave a row per field, without displacing the last line of a key-only error.
            let fields = u16::from(row.takes_key) + u16::from(row.address.is_some());
            below = below.min(area.height.saturating_sub(fields).max(1));
        }
        let top = Rect::new(area.x, area.y, area.width, area.height - below);
        match &self.view {
            View::List => {
                let (lines, at) = self.rows(width);
                scrolled(frame, top, lines, at);
            }
            View::Requirements(requirements) => {
                let mut lines = Vec::new();
                for item in requirements {
                    if item.met {
                        lines.extend(view::wrap_line(
                            Line::raw(format!("✓ {}", item.text)),
                            width,
                        ));
                        continue;
                    }
                    let missing = view::wrap_line(Line::raw(format!("✗ {}", item.text)), width);
                    let action: Vec<_> = item
                        .action
                        .lines()
                        .flat_map(|line| {
                            view::wrap_line(Line::styled(line.to_string(), panel::title()), width)
                        })
                        .collect();
                    let needed = missing.len() + action.len();
                    let error = if self.problem.is_some() {
                        ""
                    } else {
                        &item.error
                    };
                    if item.installable && !busy {
                        if needed + usize::from(!error.is_empty()) > top.height as usize
                            || top.width == 0
                            || item.action.trim().is_empty()
                            || action.iter().any(|line| line.width() > width)
                        {
                            self.install_shown = None;
                            frame.render_widget(ratatui::widgets::Clear, frame.area());
                            let mut message = "Enlarge terminal to confirm installation".to_owned();
                            let reason = self.problem.as_deref().unwrap_or(&item.error);
                            if !reason.is_empty() {
                                message.push_str(&format!("\n✗ {reason}"));
                            }
                            frame.render_widget(
                                Paragraph::new(message).wrap(Wrap { trim: false }),
                                frame.area(),
                            );
                            return;
                        }
                        let area = frame.area();
                        let shown = Some((area.width, area.height));
                        self.asks |= self.install_shown != shown;
                        self.install_shown = shown;
                    }
                    lines.extend(missing);
                    if !error.is_empty() {
                        let error =
                            Line::styled(error.to_owned(), Style::default().fg(view::ERROR));
                        let room = (top.height as usize).saturating_sub(needed);
                        lines.extend(view::wrap_line(error, width).into_iter().take(room));
                    }
                    lines.extend(action);
                    break;
                }
                // The first missing item and its action come before passed checks.
                let end = lines.len();
                scrolled(frame, top, lines, end);
            }
            View::Connect(form) => {
                let lines = self.connect(form, top);
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), top);
            }
            View::Models(models) => {
                let mut lines = vec![
                    Line::raw(format!("> {}▏", models.filter.text())),
                    Line::raw(""),
                ];
                for (i, model) in models.shown().into_iter().enumerate() {
                    let chosen = i == models.cursor;
                    let line = format!("{}{model}", if chosen { "› " } else { "  " });
                    lines.push(if chosen {
                        Line::styled(line, panel::selected())
                    } else {
                        Line::raw(line)
                    });
                }
                scrolled(frame, top, lines, models.cursor + 2);
            }
            View::SignIn(_) => {}
        }
        let bottom = Rect::new(
            area.x,
            area.bottom() - rows.min(below),
            area.width,
            rows.min(below),
        );
        frame.render_widget(Paragraph::new(status).wrap(Wrap { trim: false }), bottom);
    }

    fn key(&mut self, key: KeyEvent) -> Step {
        if let View::SignIn(sign_in) = &mut self.view {
            let step = sign_in.key(key);
            return self.signed_in(step);
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            return Step::Close;
        }
        if matches!(self.work, Some(Work::Save(..) | Work::Prepare { .. })) {
            // Esc can cancel the check, not a commit already in progress.
            if key.code == KeyCode::Esc {
                self.work = None;
            }
            return Step::Stay;
        }
        if control && key.code == KeyCode::Char('s') && self.can_save_anyway() {
            self.save(true);
            return Step::Stay;
        }
        match &self.view {
            View::List => self.list_key(key),
            View::Connect(_) => self.connect_key(key),
            View::Requirements(lines) => {
                match key.code {
                    KeyCode::Esc => {
                        self.view = View::List;
                        self.problem = None;
                    }
                    KeyCode::Enter => {
                        let install = lines
                            .iter()
                            .find(|line| !line.met)
                            .is_some_and(|line| line.installable);
                        if !install || (self.install_shown.is_some() && !self.asks) {
                            self.prepare(install);
                        }
                    }
                    _ => {}
                }
                Step::Stay
            }
            View::Models(_) => self.models_key(key),
            View::SignIn(_) => Step::Stay,
        }
    }

    fn paste(&mut self, text: &str) {
        let editable = self.work.is_none() && self.editable();
        match &mut self.view {
            View::SignIn(sign_in) => sign_in.paste(text),
            View::Connect(form) if editable => {
                let field = if form.on_address {
                    &mut form.address
                } else {
                    &mut form.key
                };
                // A key copied with its line end.
                field.insert_str(text.trim());
            }
            _ => {}
        }
    }

    fn resized(&mut self) {
        self.install_shown = None;
    }

    fn asks(&mut self) -> bool {
        let nested = match &mut self.view {
            View::SignIn(sign_in) => sign_in.asks(),
            _ => false,
        };
        std::mem::take(&mut self.asks) || nested
    }

    fn must_answer(&self) -> bool {
        !matches!(self.view, View::List)
    }

    fn changed(&mut self) -> BoxFuture<'_, Step> {
        Box::pin(async move {
            if let View::SignIn(sign_in) = &mut self.view {
                return sign_in.changed().await;
            }
            match &mut self.work {
                None => std::future::pending().await,
                Some(Work::List(list)) => {
                    let listed = list.await;
                    self.work = None;
                    match listed {
                        Ok(offer) => self.listed(offer),
                        Err(error) => self.problem = Some(format!("{error:#}")),
                    }
                    Step::Stay
                }
                Some(Work::Prepare {
                    stream, progress, ..
                }) => {
                    let next = tokio::select! {
                        result = stream.next() => result,
                        () = tokio::time::sleep(Duration::from_secs(1)) => return Step::Stay,
                    };
                    if let Some(Ok(update)) = &next
                        && !update.progress.is_empty()
                    {
                        *progress = update.progress.clone();
                    } else {
                        self.prepared(next);
                    }
                    Step::Stay
                }
                Some(Work::Save(_, save)) => tokio::select! {
                    saved = save => {
                        self.work = None;
                        self.saved(saved)
                    }
                    // The seconds it has taken.
                    () = tokio::time::sleep(Duration::from_secs(1)) => Step::Stay,
                },
            }
        })
    }
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
