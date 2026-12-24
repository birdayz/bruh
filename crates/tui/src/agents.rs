//! Agents in the terminal: who they are at a glance, what they are doing now,
//! and a panel to act on them. See `docs/rfcs/0016-agents.md`.
//!
//! Every agent is a [`pb::AgentStatus`], as the conversation's host sends it
//! (RFC 0037): the functions here read its fields.

use std::path::Path;
use std::time::Duration;

use bruh_proto::pb;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::panel;
use crate::view::{self, AgentPalette, Places};

/// One of the session's agents, as the host reports it.
pub type Entry = pb::AgentStatus;

/// The agent the human talks to, as the protocol names it.
pub const ROOT: &str = "root";

/// A request, note, or reply from another agent on its first line, then the body.
pub struct Header<'a> {
    pub from: &'a str,
    pub request: Option<u64>,
    pub reply: bool,
    pub body: &'a str,
}

pub fn header(text: &str) -> Option<Header<'_>> {
    let (first, body) = text.split_once('\n').unwrap_or((text, ""));
    let inner = first.strip_prefix('[')?.strip_suffix(']')?;
    if let Some(rest) = inner.strip_prefix("request #") {
        let (id, from) = rest.split_once(" from ")?;
        return Some(Header {
            from,
            request: Some(id.parse().ok()?),
            reply: false,
            body,
        });
    }
    if let Some(from) = reply_from(inner) {
        return Some(Header {
            from,
            request: None,
            reply: true,
            body,
        });
    }
    let from = inner
        .strip_prefix("note from ")
        .or_else(|| inner.strip_prefix("session handoff from "))?;
    Some(Header {
        from,
        request: None,
        reply: false,
        body,
    })
}

/// NAME in `reply from NAME to #3, #4` or `reply from NAME` (a header without
/// its brackets), NAME an agent's name; `None` for anything else. The format
/// is the agents runtime's (`docs/specs/agents.md`).
fn reply_from(inner: &str) -> Option<&str> {
    let rest = inner.strip_prefix("reply from ")?;
    // Agent names have no spaces: what follows ` to #` is the request list.
    let from = match rest.split_once(" to #") {
        None => rest,
        Some((from, ids)) => {
            let numbered = ids
                .split(", #")
                .all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
            if !numbered {
                return None;
            }
            from
        }
    };
    // 1-32 lowercase letters, digits, `-` or `_`, starting with a letter.
    let named = !from.is_empty()
        && from.len() <= 32
        && from
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
        && from.as_bytes()[0].is_ascii_lowercase();
    named.then_some(from)
}

/// What an agent is doing, as its status says.
enum State<'a> {
    Idle,
    Running,
    /// Not running until the human speaks again, and why.
    Paused(&'a str),
}

fn state(entry: &Entry) -> State<'_> {
    match entry.state.as_known() {
        Some(pb::AgentState::AGENT_STATE_RUNNING) => State::Running,
        Some(pb::AgentState::AGENT_STATE_PAUSED) => State::Paused(&entry.paused_reason),
        _ => State::Idle,
    }
}

pub(crate) fn running(entry: &Entry) -> bool {
    matches!(state(entry), State::Running)
}

/// The step a running agent is on: as its status names it, or, from a host
/// that does not, as its phase says.
fn step(entry: &Entry) -> Option<pb::AgentLiveStep> {
    use pb::agent_live_step::Kind;
    let named = entry
        .live_step
        .as_option()
        .filter(|step| match step.kind.as_known() {
            None | Some(Kind::KIND_UNSPECIFIED) => false,
            Some(Kind::KIND_RETRY) => step.retry.is_set(),
            Some(Kind::KIND_PROGRESS) => step.progress.is_set(),
            Some(_) => true,
        });
    if let Some(step) = named {
        return Some(step.clone());
    }
    if !running(entry) {
        return None;
    }
    Some(match entry.phase.as_known() {
        Some(pb::Phase::PHASE_RUNNING_TOOLS) => pb::AgentLiveStep {
            kind: Kind::KIND_RUNNING_TOOLS.into(),
            running_tools: u32::from(activity(entry).is_some()),
            ..Default::default()
        },
        Some(pb::Phase::PHASE_CHECKING_STOP) => pb::AgentLiveStep {
            kind: Kind::KIND_CHECKING_STOP.into(),
            ..Default::default()
        },
        _ => pb::AgentLiveStep {
            kind: Kind::KIND_AWAITING_PROVIDER.into(),
            ..Default::default()
        },
    })
}

/// A retrying step's notice.
fn retry(step: &pb::AgentLiveStep) -> Option<&pb::RetryNotice> {
    (step.kind.as_known() == Some(pb::agent_live_step::Kind::KIND_RETRY))
        .then(|| step.retry.as_option())
        .flatten()
}

/// The call it is making now: its tool and arguments.
fn activity(entry: &Entry) -> Option<&pb::Call> {
    entry
        .activity
        .as_option()
        .filter(|call| !call.tool.is_empty())
}

/// How long it has been on its current step, while it is on one.
fn step_elapsed(entry: &Entry) -> Duration {
    Duration::from_millis(entry.step_elapsed_ms.unwrap_or(0))
}

/// How long its turn has run and the calls it made, while one runs.
fn turn(entry: &Entry) -> Option<(Duration, u32)> {
    entry
        .turn_elapsed_ms
        .map(|ms| (Duration::from_millis(ms), entry.turn_calls.unwrap_or(0)))
}

fn last_error(entry: &Entry) -> Option<&str> {
    (!entry.last_error.is_empty()).then_some(entry.last_error.as_str())
}

fn last_reply(entry: &Entry) -> Option<&str> {
    entry
        .last_reply
        .as_deref()
        .filter(|reply| !reply.is_empty())
}

fn cost(entry: &Entry) -> pb::Cost {
    entry.cost.as_option().cloned().unwrap_or_default()
}

/// `anthropic/work`: the provider an agent's model is from.
pub(crate) fn provider(id: Option<&pb::ProviderIdentity>) -> bruh_core::provider::ProviderId {
    id.map_or_else(
        || bruh_core::provider::ProviderId::default_instance("anthropic"),
        |id| bruh_core::provider::ProviderId::new(&id.r#type, &id.name),
    )
}

/// `waiting on task <id> for request #7`: the requests held for a task.
fn held(entry: &Entry) -> Option<String> {
    let task = entry.held_task.as_deref().filter(|task| !task.is_empty())?;
    Some(format!(
        "waiting on task {task} for {}",
        requests_named(&entry.held_requests)
    ))
}

/// `request #3`, `requests #3, #4`.
fn requests_named(ids: &[u64]) -> String {
    let list: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    let noun = if ids.len() == 1 {
        "request"
    } else {
        "requests"
    };
    format!("{noun} {}", list.join(", "))
}

/// The glyph for an agent's state in the status bar and panel.
fn glyph(entry: &Entry, frame: usize) -> &'static str {
    match state(entry) {
        State::Running => view::SPINNER[frame % view::SPINNER.len()],
        State::Idle => "·",
        State::Paused(_) => "‼",
    }
}

/// The status bar segment: every agent with its state, or a count when that
/// does not fit. Empty when there are none.
pub fn status_spans(
    entries: &[Entry],
    frame: usize,
    room: usize,
    palette: &AgentPalette,
) -> Vec<Span<'static>> {
    if entries.is_empty() {
        return Vec::new();
    }
    let named: usize = entries.iter().map(|e| e.name.chars().count() + 2).sum();
    if named <= room {
        let mut spans = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                glyph(entry, frame),
                Style::default().fg(palette.colour(&entry.name)),
            ));
            spans.push(Span::styled(
                entry.name.clone(),
                Style::default().fg(palette.colour(&entry.name)),
            ));
        }
        return spans;
    }
    let running = entries.iter().filter(|e| running(e)).count();
    let text = match (entries.len(), running) {
        (1, 0) => "1 agent".to_string(),
        (n, 0) => format!("{n} agents"),
        (n, r) => format!("{n} agents ({r} running)"),
    };
    if text.chars().count() > room {
        return Vec::new();
    }
    vec![Span::raw(text)]
}

/// How a running agent's current step reads in one line (without timing/counts).
pub(crate) fn live_step_spans(entry: &Entry, places: &Places) -> Vec<Span<'static>> {
    use pb::agent_live_step::Kind;
    let step = step(entry);
    if let Some(call) = activity(entry) {
        let mut spans = view::tool_heading(&call.tool, &call.args, places).spans;
        if let Some(step) = &step
            && step.kind.as_known() == Some(Kind::KIND_RUNNING_TOOLS)
            && step.running_tools > 1
        {
            spans.push(Span::styled(
                format!(" (+{})", step.running_tools - 1),
                view::dim(),
            ));
        }
        return spans;
    }
    let Some(step) = step else {
        return vec![Span::styled("awaiting provider", view::dim())];
    };
    match step.kind.as_known() {
        Some(Kind::KIND_RETRY) => {
            let retry = step.retry.as_option().cloned().unwrap_or_default();
            let summary = view::clip(retry.error.lines().next().unwrap_or_default().trim(), 60);
            let delay_s = bruh_core::fmt::tool_duration(Duration::from_millis(retry.delay_ms));
            let (attempt, max_retries) = (retry.attempt, retry.max_retries);
            let text = if summary.is_empty() {
                format!("retry {attempt}/{max_retries} in {delay_s}")
            } else {
                format!("retry {attempt}/{max_retries} in {delay_s} · {summary}")
            };
            vec![Span::styled(text, Style::default().fg(Color::Yellow))]
        }
        Some(Kind::KIND_REASONING) => {
            let text = if step.stream_bytes > 0 {
                format!("reasoning ({})", bruh_core::fmt::abbrev(step.stream_bytes))
            } else {
                "reasoning".into()
            };
            vec![Span::raw(text)]
        }
        Some(Kind::KIND_RESPONDING) => {
            let text = if step.stream_bytes > 0 {
                format!("responding ({})", bruh_core::fmt::abbrev(step.stream_bytes))
            } else {
                "responding".into()
            };
            vec![Span::raw(text)]
        }
        Some(Kind::KIND_PROGRESS) => {
            let progress = step.progress.as_option().cloned().unwrap_or_default();
            let (purpose, completed, total) =
                (progress.purpose, progress.completed, progress.total);
            let pct = (completed.min(total) as u128) * 100 / (total.max(1) as u128);
            vec![Span::styled(
                format!("{purpose} {pct}% ({completed}/{total})"),
                view::dim(),
            )]
        }
        Some(Kind::KIND_CHECKING_STOP) => vec![Span::styled("checking stop", view::dim())],
        Some(Kind::KIND_RUNNING_TOOLS) => vec![Span::styled(
            if step.running_tools > 1 {
                format!("running {} tools", step.running_tools)
            } else {
                "running tool".into()
            },
            view::dim(),
        )],
        _ => vec![Span::styled("awaiting provider", view::dim())],
    }
}

/// Step age and turn metadata for a running agent.
fn running_meta(entry: &Entry) -> String {
    let mut meta = String::new();
    match (step(entry).is_some(), turn(entry)) {
        (true, Some((turn_elapsed, _))) => {
            let step_elapsed = step_elapsed(entry);
            meta.push_str(&format!(
                " · {}",
                bruh_core::fmt::tool_duration(step_elapsed)
            ));
            if turn_elapsed.saturating_sub(step_elapsed) >= Duration::from_secs(2) {
                meta.push_str(&format!(
                    " · turn {}",
                    bruh_core::fmt::tool_duration(turn_elapsed)
                ));
            }
        }
        (true, None) => {
            meta.push_str(&format!(
                " · {}",
                bruh_core::fmt::tool_duration(step_elapsed(entry))
            ));
        }
        (false, Some((turn_elapsed, _))) => {
            meta.push_str(&format!(
                " · {}",
                bruh_core::fmt::tool_duration(turn_elapsed)
            ));
        }
        (false, None) => {}
    }
    if let Some((_, calls)) = turn(entry)
        && calls > 0
    {
        meta.push_str(&format!(
            " · {calls} {}",
            if calls == 1 { "tool" } else { "tools" }
        ));
    }
    let bg_tasks = entry.bg_tasks.unwrap_or(0);
    if bg_tasks > 0 {
        meta.push_str(&format!(" · {bg_tasks} bg"));
    }
    meta
}

/// One live row per running agent: who, and what it is doing now, drawn
/// by the same renderer as the transcript's tool calls.
pub fn strip(entries: &[Entry], frame: usize, places: &Places, width: usize) -> Vec<Line<'static>> {
    let name_width = entries
        .iter()
        .filter(|e| running(e))
        .map(|e| e.name.chars().count())
        .max()
        .unwrap_or(0);
    entries
        .iter()
        .filter(|entry| running(entry))
        .map(|entry| {
            let colour = places.agents.colour(&entry.name);
            let mut spans = vec![
                Span::styled(
                    format!("  {} ", view::SPINNER[frame % view::SPINNER.len()]),
                    Style::default().fg(colour),
                ),
                Span::styled(
                    format!("{:name_width$}  ", entry.name),
                    Style::default().fg(colour).add_modifier(Modifier::BOLD),
                ),
            ];
            spans.extend(live_step_spans(entry, places));
            let meta = running_meta(entry);
            if !meta.is_empty() {
                spans.push(Span::styled(meta, view::dim()));
            }
            view::clip_line(Line::from(spans), width)
        })
        .collect()
}

/// `12k in · 3k out`.
fn spend(entry: &Entry) -> String {
    let cost = cost(entry);
    let input = cost
        .fresh_input
        .saturating_add(cost.cached_input)
        .saturating_add(cost.cache_write);
    format!(
        "{} in · {} out",
        bruh_core::fmt::abbrev(input),
        bruh_core::fmt::abbrev(cost.output)
    )
}

/// What an agent is doing, in one cell.
fn activity_cell(entry: &Entry, places: &Places) -> Line<'static> {
    match state(entry) {
        State::Paused(why) => Line::styled(why.to_owned(), Style::default().fg(Color::Red)),
        State::Running => {
            let mut spans = live_step_spans(entry, places);
            if step(entry).is_some() {
                spans.push(Span::styled(
                    format!(" · {}", bruh_core::fmt::tool_duration(step_elapsed(entry))),
                    view::dim(),
                ));
            }
            Line::from(spans)
        }
        State::Idle => {
            if let Some(err) = last_error(entry) {
                let first = err.lines().next().unwrap_or_default().trim();
                return Line::styled(
                    format!("failed: {}", plain(first)),
                    Style::default().fg(Color::Red),
                );
            }
            match last_reply(entry) {
                Some(reply) => {
                    let first = reply
                        .lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty())
                        .unwrap_or("");
                    Line::styled(format!("“{}”", plain(first)), view::dim())
                }
                None => Line::styled("waiting for a message", view::dim()),
            }
        }
    }
}

/// The banner's word on the viewed agent: what it is doing, why it is paused
/// or failed, or how full its context is.
pub(crate) fn banner_spans(entry: &Entry, places: &Places) -> Vec<Span<'static>> {
    let red = Style::default().fg(Color::Red);
    match state(entry) {
        State::Running => {
            let mut spans = live_step_spans(entry, places);
            if step(entry).is_some() {
                spans.push(Span::styled(
                    format!(" · {}", bruh_core::fmt::tool_duration(step_elapsed(entry))),
                    view::dim(),
                ));
            }
            spans
        }
        State::Paused(why) => vec![Span::styled(
            format!("paused: {}", view::clip(why.trim(), 40)),
            red,
        )],
        State::Idle => {
            let context = cost(entry).context;
            if let Some(err) = last_error(entry) {
                vec![Span::styled(
                    format!(
                        "failed: {}",
                        view::clip(err.lines().next().unwrap_or_default().trim(), 40)
                    ),
                    red,
                )]
            } else if context > 0 {
                vec![Span::styled(
                    format!("idle · {} ctx", bruh_core::fmt::abbrev(context)),
                    view::dim(),
                )]
            } else {
                vec![Span::styled("idle", view::dim())]
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Panel {
    selected: usize,
    /// `d` pressed once: the name it would delete, until confirmed.
    confirm: Option<String>,
    pub notice: Option<String>,
}

pub(crate) enum Outcome {
    Stay,
    Close,
    /// Show this agent's conversation in the main view.
    View(String),
    Stop(String),
    Delete(String),
}

impl Panel {
    /// Open with `name` selected; the list's first row is the root.
    pub fn at(entries: &[Entry], name: &str) -> Self {
        Self {
            selected: entries.iter().position(|e| e.name == name).unwrap_or(0),
            ..Self::default()
        }
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame,
        entries: &[Entry],
        deleted: &[pb::DeletedAgent],
        places: &Places,
    ) {
        self.selected = self.selected.min(entries.len().saturating_sub(1));
        let tick = spinner_frame();
        let others: Vec<_> = entries.iter().filter(|e| e.name != ROOT).collect();
        let busy = others.iter().filter(|e| running(e)).count();
        let subtitle = self.notice.clone().unwrap_or_else(|| {
            if others.is_empty() {
                "none yet · the model creates them with the agents tool".into()
            } else {
                format!(
                    "{} {} · {busy} running",
                    others.len(),
                    if others.len() == 1 { "agent" } else { "agents" },
                )
            }
        });
        let hints: Vec<(&str, &str)> = match &self.confirm {
            Some(_) => vec![("d", "confirm delete"), ("any other key", "cancel")],
            None => {
                let mut h = vec![("↑↓/jk", "move")];
                if busy > 0 {
                    h.push(("r", "next running"));
                }
                h.extend([
                    ("Enter", "view"),
                    ("s", "stop turn"),
                    ("d", "delete"),
                    ("Esc/q/Ctrl-T", "close"),
                ]);
                h
            }
        };
        let area = panel::shell(
            frame,
            "Agents",
            panel::fit(&subtitle, frame.area().width),
            panel::hints(&hints),
        );
        let width = area.width.saturating_sub(6);
        // Tree guide (two columns a level), state glyph and space, the name.
        let name_width = entries
            .iter()
            .map(|e| 2 * e.depth as usize + 2 + e.name.chars().count())
            .max()
            .unwrap_or(6)
            .clamp(8, 32) as u16
            + 4;
        let columns = if width >= 100 {
            vec![
                ("AGENT", name_width),
                ("STATE", 9),
                ("MODEL", 18),
                ("SPENT", 18),
                ("ACTIVITY", width.saturating_sub(name_width + 45)),
            ]
        } else if width >= 60 {
            vec![
                ("AGENT", name_width),
                ("STATE", 9),
                ("ACTIVITY", width.saturating_sub(name_width + 9)),
            ]
        } else {
            vec![("AGENT", width.saturating_sub(9)), ("STATE", 9)]
        };
        let mut table_area = area;
        let footer_height = 5u16.min(area.height / 3);
        table_area.height = table_area.height.saturating_sub(footer_height);
        let rows: Vec<Vec<Line<'static>>> = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let guide = tree_guide(entries, i);
                let name = Line::from(vec![
                    Span::styled(guide, view::dim()),
                    Span::styled(
                        format!("{} ", glyph(entry, tick)),
                        Style::default().fg(places.agents.colour(&entry.name)),
                    ),
                    Span::styled(entry.name.clone(), places.agents.style(&entry.name)),
                ]);
                let word = match state(entry) {
                    State::Idle if held(entry).is_some() => "waiting",
                    State::Idle if !entry.answering.is_empty() => "queued",
                    State::Idle => "idle",
                    State::Running => "running",
                    State::Paused(_) => "paused",
                };
                vec![
                    name,
                    Line::raw(word),
                    Line::raw(entry.model.clone()),
                    Line::raw(spend(entry)),
                    if entry.name == ROOT && matches!(state(entry), State::Idle) {
                        Line::styled("your conversation", view::dim())
                    } else {
                        activity_cell(entry, places)
                    },
                ]
                .into_iter()
                .enumerate()
                .filter(|(column, _)| match columns.len() {
                    5 => true,
                    3 => matches!(column, 0 | 1 | 4),
                    _ => matches!(column, 0 | 1),
                })
                .map(|(_, cell)| cell)
                .collect()
            })
            .collect();
        if !rows.is_empty() {
            panel::table(frame, table_area, &columns, rows, self.selected);
        }
        let mut lines = Vec::new();
        if let Some(entry) = entries.get(self.selected) {
            let created = if entry.name == ROOT {
                "your conversation".to_string()
            } else {
                format!("created by {}", entry.parent)
            };
            let context = cost(entry).context;
            let ctx = if context > 0 {
                format!(" · {} ctx", bruh_core::fmt::abbrev(context))
            } else {
                String::new()
            };
            let mut first = vec![
                Span::styled(entry.name.clone(), places.agents.style(&entry.name)),
                Span::styled(
                    format!(
                        " · {created} · {}/{} · {} turns{ctx} · {}",
                        provider(entry.provider.as_option()),
                        entry.model,
                        entry.turns.unwrap_or(0),
                        view::pwd(Path::new(&entry.cwd), places.home.as_deref())
                    ),
                    view::dim(),
                ),
            ];
            if !entry.tools.is_empty() {
                first.push(Span::styled(
                    format!(" · tools: {}", entry.tools.join(", ")),
                    view::dim(),
                ));
            }
            lines.push(Line::from(first));
            if running(entry) {
                let mut now_spans = vec![Span::styled("Now: ", view::dim())];
                now_spans.extend(live_step_spans(entry, places));
                let meta = running_meta(entry);
                if !meta.is_empty() {
                    now_spans.push(Span::styled(meta, view::dim()));
                }
                lines.push(Line::from(now_spans));
                if let Some(retry) = step(entry).as_ref().and_then(retry)
                    && retry.error.chars().count() > 60
                {
                    let error = &retry.error;
                    lines.push(Line::styled(
                        format!("Error: {}", error.lines().next().unwrap_or_default().trim()),
                        Style::default().fg(Color::Yellow),
                    ));
                }
            } else if let Some(err) = last_error(entry) {
                lines.push(Line::styled(
                    format!(
                        "Last error: {}",
                        plain(err.lines().next().unwrap_or_default())
                    ),
                    Style::default().fg(Color::Red),
                ));
            }
            if !entry.answering.is_empty() {
                lines.push(Line::raw(format!(
                    "Answering: {}",
                    entry.answering.join(", ")
                )));
            }
            if let Some(held) = held(entry) {
                lines.push(Line::raw(format!("Held: {held}")));
            }
            if let Some(reply) = last_reply(entry) {
                let reply: Vec<&str> = reply.lines().filter(|l| !l.trim().is_empty()).collect();
                for (i, line) in reply.iter().take(2).enumerate() {
                    if lines.len() >= footer_height as usize {
                        break;
                    }
                    let prefix = if i == 0 {
                        "Last reply: "
                    } else {
                        "            "
                    };
                    lines.push(Line::styled(
                        format!("{prefix}{}", plain(line)),
                        view::dim(),
                    ));
                }
            }
        }
        if !deleted.is_empty() && lines.len() < footer_height as usize {
            let names: Vec<_> = deleted.iter().map(|agent| agent.name.as_str()).collect();
            lines.push(Line::styled(
                format!("Deleted: {}", names.join(", ")),
                view::dim(),
            ));
        }
        let lines: Vec<_> = lines
            .into_iter()
            .map(|line| fit_line(line, area.width as usize))
            .collect();
        let mut footer = area;
        footer.y = table_area.bottom();
        footer.height = footer_height;
        frame.render_widget(ratatui::widgets::Paragraph::new(lines), footer);
    }

    pub fn key(&mut self, key: KeyEvent, entries: &[Entry]) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(name) = self.confirm.take() {
            if key.code == KeyCode::Char('d') && !ctrl {
                return Outcome::Delete(name);
            }
            self.notice = None;
            return Outcome::Stay;
        }
        match key.code {
            KeyCode::Char('t' | 'c') if ctrl => Outcome::Close,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Left | KeyCode::Char('h') => {
                Outcome::Close
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                Outcome::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(entries.len().saturating_sub(1));
                Outcome::Stay
            }
            KeyCode::Char('r') => {
                if !entries.is_empty() {
                    let next = (1..=entries.len())
                        .map(|offset| (self.selected + offset) % entries.len())
                        .find(|&idx| running(&entries[idx]));
                    if let Some(idx) = next {
                        self.selected = idx;
                        self.notice = None;
                    } else {
                        self.notice = Some("no running agents".into());
                    }
                }
                Outcome::Stay
            }
            KeyCode::Enter => match entries.get(self.selected) {
                Some(entry) => Outcome::View(entry.name.clone()),
                None => Outcome::Stay,
            },
            KeyCode::Char('s' | 'd')
                if entries.get(self.selected).is_some_and(|e| e.name == ROOT) =>
            {
                self.notice = Some(if key.code == KeyCode::Char('s') {
                    "Esc in the root's view stops its turn".into()
                } else {
                    "the root is your conversation; it cannot be deleted".into()
                });
                Outcome::Stay
            }
            KeyCode::Char('s') => match entries.get(self.selected) {
                Some(entry) if running(entry) => Outcome::Stop(entry.name.clone()),
                Some(entry) => {
                    self.notice = Some(format!("{} is not running", entry.name));
                    Outcome::Stay
                }
                None => Outcome::Stay,
            },
            KeyCode::Char('d') => {
                let Some(entry) = entries.get(self.selected) else {
                    return Outcome::Stay;
                };
                let below = entries
                    .iter()
                    .filter(|e| descends(entries, &e.name, &entry.name))
                    .count();
                self.notice = Some(if below == 0 {
                    format!("delete {}? press d again", entry.name)
                } else {
                    format!(
                        "delete {} and the {below} {} it created? press d again",
                        entry.name,
                        if below == 1 { "agent" } else { "agents" }
                    )
                });
                self.confirm = Some(entry.name.clone());
                Outcome::Stay
            }
            _ => Outcome::Stay,
        }
    }
}

/// One line of Markdown as plain text, for cells too small for formatting:
/// emphasis and code markers dropped, the words kept.
fn plain(line: &str) -> String {
    line.replace("**", "").replace('`', "").replace("__", "")
}

fn descends(entries: &[Entry], name: &str, ancestor: &str) -> bool {
    let mut at = name;
    for _ in 0..=entries.len() {
        let Some(entry) = entries.iter().find(|e| e.name == at) else {
            return false;
        };
        if entry.parent == ancestor {
            return true;
        }
        at = &entry.parent;
    }
    false
}

/// `├ `, `│ └ `: where a row sits in the tree, from the rows around it.
fn tree_guide(entries: &[Entry], at: usize) -> String {
    let entry = &entries[at];
    if entry.name == ROOT {
        return String::new();
    }
    let mut guide = String::new();
    // For each ancestor level above this row's own, whether that ancestor has
    // a later sibling (a vertical line continues) or not (blank).
    let mut chain = Vec::new();
    let mut parent = entry.parent.as_str();
    while parent != ROOT {
        let Some(p) = entries.iter().position(|e| e.name == parent) else {
            break;
        };
        chain.push(p);
        parent = entries[p].parent.as_str();
    }
    for &ancestor in chain.iter().rev() {
        guide.push_str(if has_later_sibling(entries, ancestor) {
            "│ "
        } else {
            "  "
        });
    }
    guide.push_str(if has_later_sibling(entries, at) {
        "├ "
    } else {
        "└ "
    });
    guide
}

fn has_later_sibling(entries: &[Entry], at: usize) -> bool {
    entries[at + 1..]
        .iter()
        .any(|e| e.parent == entries[at].parent)
}

fn fit_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut used = 0;
    let mut spans = Vec::new();
    for span in line.spans {
        let w = unicode_width::UnicodeWidthStr::width(span.content.as_ref());
        if used + w <= width {
            used += w;
            spans.push(span);
        } else {
            spans.push(Span::styled(
                panel::fit(&span.content, (width - used) as u16),
                span.style,
            ));
            break;
        }
    }
    Line::from(spans)
}

pub fn spinner_frame() -> usize {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as usize
        / crate::SPINNER_FRAME.as_millis() as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, parent: &str, depth: u32, state: pb::AgentState) -> Entry {
        Entry {
            name: name.into(),
            parent: parent.into(),
            depth,
            state: state.into(),
            provider: pb::ProviderIdentity {
                r#type: "openai-compat".into(),
                name: "openai-compat".into(),
                ..Default::default()
            }
            .into(),
            model: "gpt-5.6-luna".into(),
            cwd: "/home/me/project".into(),
            ..Default::default()
        }
    }

    const IDLE: pb::AgentState = pb::AgentState::AGENT_STATE_IDLE;
    const RUNNING: pb::AgentState = pb::AgentState::AGENT_STATE_RUNNING;

    fn paused(name: &str, parent: &str, depth: u32, why: &str) -> Entry {
        let mut entry = entry(name, parent, depth, pb::AgentState::AGENT_STATE_PAUSED);
        entry.paused_reason = why.into();
        entry
    }

    fn call(tool: &str, args: &str) -> pb::Call {
        pb::Call {
            tool: tool.into(),
            args: args.into(),
            ..Default::default()
        }
    }

    fn tree() -> Vec<Entry> {
        let mut lead = entry("lead", "root", 1, RUNNING);
        lead.activity = call(
            "bash",
            r#"{"command":"cd /home/me/project && rg -n 'fn main' src"}"#,
        )
        .into();
        lead.turn_elapsed_ms = Some(0);
        lead.turn_calls = Some(3);
        let mut digger = entry("digger", "lead", 2, IDLE);
        digger.last_reply = Some("**80** `panic!` calls\nmore".into());
        let tests = paused("tests", "root", 1, "20 turns");
        vec![lead, digger, tests]
    }

    /// What the panel lists: the root first, then the tree.
    fn listed() -> Vec<Entry> {
        let mut root = entry("root", "", 0, IDLE);
        root.turns = Some(4);
        std::iter::once(root).chain(tree()).collect()
    }

    fn places() -> Places {
        Places {
            cwd: Some("/home/me/project".into()),
            home: Some("/home/me".into()),
            ..Default::default()
        }
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn panel_text(width: u16, height: u16, entries: &[Entry], selected: usize) -> String {
        let mut panel = Panel {
            selected,
            ..Default::default()
        };
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| panel.draw(frame, entries, &[], &places()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_strip_shows_what_each_running_agent_is_doing_now() {
        let rows = strip(&tree(), 0, &places(), 120);
        assert_eq!(rows.len(), 1, "only running agents get a row");
        let row = text(&rows[0]);
        assert!(row.starts_with("  ⠋ lead  Search fn main in src"), "{row}");
        assert!(row.ends_with(" · 3 tools"), "{row}");
    }

    #[test]
    fn agent_command_activity_uses_wide_terminals_and_clips_narrow_ones() {
        let command = "export PATH=$HOME/.bun/bin:$HOME/bin:$HOME/.local/go/bin:$HOME/go/bin:$PATH; sleep 3; k3d cluster delete conformance";
        let mut entries = tree();
        entries[0].activity =
            call("bash", &serde_json::json!({"command": command}).to_string()).into();
        let wide = strip(&entries, 0, &places(), 240).remove(0);
        assert!(text(&wide).contains(command), "{wide}");
        assert!(!text(&wide).contains('…'));
        let narrow = strip(&entries, 0, &places(), 60).remove(0);
        assert_eq!(narrow.width(), 60);
        assert!(text(&narrow).ends_with('…'));
    }

    #[test]
    fn the_status_segment_names_agents_or_counts_them() {
        let palette = AgentPalette::default();
        let named: String = status_spans(&tree(), 0, 80, &palette)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(named, "⠋lead ·digger ‼tests");
        let counted: String = status_spans(&tree(), 0, 20, &palette)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(counted, "3 agents (1 running)");
        assert!(status_spans(&tree(), 0, 5, &palette).is_empty());
        assert!(status_spans(&[], 0, 80, &palette).is_empty());
    }

    #[test]
    fn the_panel_draws_a_tree_with_activity_and_survives_tiny_terminals() {
        let wide = panel_text(140, 20, &listed(), 2);
        assert!(wide.contains("· root "), "the root is listed: {wide}");
        assert!(wide.contains("3 agents · 1 running"), "{wide}");
        // The running glyph is a live spinner.
        assert!(
            wide.lines()
                .any(|l| l.contains("├ ") && l.contains(" lead ")),
            "{wide}"
        );
        assert!(wide.contains("│ └ · digger"), "{wide}");
        assert!(wide.contains("└ ‼ tests"), "{wide}");
        assert!(wide.contains("Search fn main in src"), "{wide}");
        assert!(
            wide.contains("“80 panic! calls”"),
            "markdown is flattened: {wide}"
        );
        assert!(wide.contains("digger · created by lead"), "{wide}");
        let narrow = panel_text(50, 12, &listed(), 0);
        assert!(narrow.contains("lead"), "{narrow}");
        assert!(narrow.contains("root · your conversation"), "{narrow}");
        for (w, h) in [(1, 1), (10, 3), (30, 6)] {
            panel_text(w, h, &listed(), 2);
        }
        let empty = panel_text(80, 10, &listed()[..1], 0);
        assert!(empty.contains("none yet"), "{empty}");
        assert!(empty.contains("· root"), "{empty}");
    }

    #[test]
    fn deleting_asks_first_and_counts_what_goes_with_it() {
        let entries = listed();
        let mut panel = Panel::default();
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        // The root can be neither stopped nor deleted from here.
        assert!(matches!(panel.key(key('d'), &entries), Outcome::Stay));
        assert!(matches!(panel.key(key('d'), &entries), Outcome::Stay));
        assert!(
            panel
                .notice
                .as_deref()
                .unwrap()
                .contains("cannot be deleted")
        );
        assert!(matches!(panel.key(key('s'), &entries), Outcome::Stay));
        panel.key(key('j'), &entries);
        assert!(matches!(panel.key(key('d'), &entries), Outcome::Stay));
        assert_eq!(
            panel.notice.as_deref(),
            Some("delete lead and the 1 agent it created? press d again")
        );
        assert!(matches!(panel.key(key('d'), &entries), Outcome::Delete(n) if n == "lead"));
        assert!(matches!(panel.key(key('d'), &entries), Outcome::Stay));
        assert!(
            matches!(panel.key(key('x'), &entries), Outcome::Stay),
            "cancelled"
        );
        assert!(matches!(panel.key(key('s'), &entries), Outcome::Stop(n) if n == "lead"));
        assert!(matches!(
            panel.key(
                KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                &entries
            ),
            Outcome::Close
        ));
    }

    #[test]
    fn enter_views_the_selected_agent() {
        let entries = listed();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut panel = Panel::default();
        assert!(matches!(panel.key(enter, &entries), Outcome::View(n) if n == "root"));
        let mut panel = Panel::at(&entries, "digger");
        assert!(matches!(panel.key(enter, &entries), Outcome::View(n) if n == "digger"));
        panel.key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
            &entries,
        );
        assert!(matches!(panel.key(enter, &entries), Outcome::View(n) if n == "lead"));
        assert!(matches!(panel.key(enter, &[]), Outcome::Stay));
    }

    #[test]
    fn headers_name_their_sender() {
        let h = header("[request #3 from root]\nfind it").unwrap();
        assert_eq!((h.from, h.request, h.body), ("root", Some(3), "find it"));
        let h = header("[note from tests]\nred").unwrap();
        assert_eq!((h.from, h.request, h.body), ("tests", None, "red"));
        assert!(!h.reply);
        let h = header("[reply from tests]\nall green").unwrap();
        assert_eq!((h.from, h.request, h.body), ("tests", None, "all green"));
        assert!(h.reply);
        let h = header("[reply from tests to #3, #4]\nall green").unwrap();
        assert_eq!((h.from, h.request, h.body), ("tests", None, "all green"));
        assert!(h.reply);
        assert!(header("hello").is_none());
    }

    #[test]
    fn colours_come_from_the_palette_by_name() {
        let palette = AgentPalette::default();
        assert_eq!(palette.colour("root"), Color::Rgb(137, 221, 255));
        assert_eq!(palette.colour("explorer"), palette.colour("explorer"));
        let mut none = palette.clone();
        none.set_root([1, 2, 3]);
        none.set_pool([]);
        assert_eq!(none.colour("root"), Color::Rgb(1, 2, 3));
        assert_eq!(none.colour("explorer"), Color::Reset);
    }

    #[test]
    fn colours_follow_the_scheme_and_its_overrides() {
        use crate::view::SyntaxPalette;
        // The terminal's own colours: agents use them too, not fixed RGB.
        let ansi = AgentPalette::scheme(&SyntaxPalette::colorscheme("ansi").unwrap());
        assert_eq!(ansi.colour("root"), Color::Cyan);
        assert!(!matches!(ansi.colour("explorer"), Color::Rgb(..)));
        // Every scheme's pool leaves the root's colour to the root.
        for name in crate::syntax::COLORSCHEMES {
            let palette = AgentPalette::scheme(&SyntaxPalette::colorscheme(name).unwrap());
            for agent in ["a", "b", "c", "explorer", "tests", "lead", "review"] {
                assert_ne!(palette.colour(agent), palette.colour("root"), "{name}");
            }
        }
        // A highlight override reaches the agents that share its group.
        let mut syntax = SyntaxPalette::colorscheme("gruvbox").unwrap();
        syntax.set(
            "@operator",
            crate::syntax::Highlight {
                fg: Some([9, 9, 9]),
                ..Default::default()
            },
        );
        assert_eq!(
            AgentPalette::scheme(&syntax).colour("root"),
            Color::Rgb(9, 9, 9)
        );
    }

    #[test]
    fn strip_and_panel_surface_live_step_parallel_tools_retries_and_jump_to_running() {
        use pb::agent_live_step::Kind;
        let mut a = entry("a", "root", 1, IDLE);
        a.last_error = "429 quota exceeded".into();

        let mut b = entry("b", "root", 1, RUNNING);
        b.live_step = pb::AgentLiveStep {
            kind: Kind::KIND_RETRY.into(),
            retry: pb::RetryNotice {
                attempt: 3,
                max_retries: 6,
                delay_ms: 12_000,
                error: "429 Too Many Requests\nstack...".into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
        .into();
        b.step_elapsed_ms = Some(20_000);
        b.turn_elapsed_ms = Some(600_000);
        b.turn_calls = Some(77);
        b.bg_tasks = Some(1);

        let mut c = entry("c", "root", 1, RUNNING);
        c.activity = call(
            "read",
            &serde_json::json!({"path":"src/lib.rs"}).to_string(),
        )
        .into();
        c.live_step = pb::AgentLiveStep {
            kind: Kind::KIND_RUNNING_TOOLS.into(),
            running_tools: 3,
            ..Default::default()
        }
        .into();
        c.step_elapsed_ms = Some(3_000);
        c.turn_elapsed_ms = Some(90_000);
        c.turn_calls = Some(5);

        let rows = strip(&[a.clone(), b.clone(), c.clone()], 0, &places(), 200);
        assert_eq!(rows.len(), 2);
        let b_row = text(&rows[0]);
        assert!(
            b_row.contains("retry 3/6 in 12s · 429 Too Many Requests"),
            "{b_row}"
        );
        assert!(b_row.contains("turn 10m00s"), "{b_row}");
        assert!(b_row.contains("77 tools"), "{b_row}");
        assert!(b_row.contains("1 bg"), "{b_row}");
        let c_row = text(&rows[1]);
        assert!(c_row.contains("Read src/lib.rs (+2)"), "{c_row}");
        assert!(c_row.contains("turn 1m30s"), "{c_row}");

        let entries = vec![a, b, c];
        let panel_a = panel_text(140, 20, &entries, 0);
        assert!(panel_a.contains("failed: 429 quota exceeded"), "{panel_a}");
        assert!(
            panel_a.contains("Last error: 429 quota exceeded"),
            "{panel_a}"
        );
        let panel_b = panel_text(140, 20, &entries, 1);
        assert!(panel_b.contains("Now: retry 3/6 in 12s"), "{panel_b}");

        let mut panel = Panel::default();
        assert_eq!(panel.selected, 0);
        panel.key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &entries,
        );
        assert_eq!(panel.selected, 1);
        panel.key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &entries,
        );
        assert_eq!(panel.selected, 2);
        panel.key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &entries,
        );
        assert_eq!(panel.selected, 1);
    }
}
