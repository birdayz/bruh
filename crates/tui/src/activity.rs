//! What a script did, at a glance (RFC 0036): one row per activity group
//! core computed, in the transcript's own vocabulary — the `Explored` rows
//! of a direct command, its paths, ranges and patterns — instead of the
//! script's source and its calls one by one. Nothing here classifies: the
//! groups, their counts and their lists come from core
//! (`bruh_core::execution::activity`), sent as the result's
//! `pb::ScriptActivity`; the effects their rows summarize (commits, pushes,
//! tests, messages, skills, schedules) are the result's, as the protocol
//! carries them ([`Effects`]). The whole trace is one key away (Ctrl-O).

use bruh_core::tool::{CodeExecution, ExecutionCall};
use bruh_proto::pb;
use pb::activity_group::Kind;
use pb::test_report::Runner;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::command::Places;
use crate::result::Effects;
use crate::syntax::SyntaxPalette;
use crate::view::{ERROR, TOOL, clip, dim};

/// The verb column: the longest verb, `Committed`, and a space.
const VERB: usize = 10;
/// Where what hangs under a row starts: under its summary.
pub(crate) const HANG: usize = 4 + VERB;
/// Lines a row lists under it (actions, commands, commits, failed tests)
/// before it counts the rest.
const LISTED: usize = 4;
/// Widest a summary's own text (a command, a subject) is drawn.
const SUMMARY: usize = 96;

pub(crate) fn verb(kind: Kind) -> &'static str {
    match kind {
        Kind::KIND_EXPLORE => "Explored",
        Kind::KIND_EDIT => "Edited",
        Kind::KIND_COMMAND => "Ran",
        Kind::KIND_TEST => "Tested",
        Kind::KIND_COMMIT => "Committed",
        Kind::KIND_PUSH => "Pushed",
        Kind::KIND_MERGE => "Merged",
        Kind::KIND_MESSAGE => "Messaged",
        Kind::KIND_SPAWN => "Spawned",
        Kind::KIND_SKILL => "Loaded",
        Kind::KIND_SCHEDULE => "Scheduled",
        Kind::KIND_BROWSER => "Browsed",
        Kind::KIND_TOOL | Kind::KIND_UNSPECIFIED => "Called",
    }
}

/// A group's kind; none for one this side does not know, which is skipped.
pub(crate) fn kind(group: &pb::ActivityGroup) -> Option<Kind> {
    group
        .kind
        .as_known()
        .filter(|kind| *kind != Kind::KIND_UNSPECIFIED)
}

/// The groups of a script's activity this side knows, in the order core gave
/// them.
pub(crate) fn groups(effects: &Effects) -> impl Iterator<Item = &pb::ActivityGroup> {
    effects
        .activity
        .iter()
        .flat_map(|activity| &activity.groups)
        .filter(|group| kind(group).is_some())
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn s(n: usize, one: &str) -> String {
    plural(n, one, &format!("{one}s"))
}

fn red() -> Style {
    Style::default().fg(ERROR)
}

fn hash() -> Style {
    Style::default().fg(Color::Yellow)
}

/// Every group's rows, in the order core gave them.
pub(crate) fn rows(
    report: &CodeExecution,
    effects: &Effects,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    groups(effects)
        .flat_map(|group| group_rows(group, report, effects, places, syntax))
        .collect()
}

/// A row under a group's heading, at the summary column.
fn hang(spans: Vec<Span<'static>>) -> Line<'static> {
    let mut row = vec![Span::raw(" ".repeat(HANG))];
    row.extend(spans);
    Line::from(row)
}

/// `… 3 more files` under a list.
fn more(count: usize, what: &str) -> Option<Line<'static>> {
    (count > 0).then(|| hang(vec![Span::styled(format!("… {count} more {what}"), dim())]))
}

/// One group: its heading row (status, verb, summary), what it lists under
/// it, and the line that says what failed.
pub(crate) fn group_rows(
    group: &pb::ActivityGroup,
    report: &CodeExecution,
    effects: &Effects,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    let Some(kind) = kind(group) else {
        return Vec::new();
    };
    let calls: Vec<&ExecutionCall> = group
        .itemized
        .iter()
        .filter_map(|&at| report.calls.get(at as usize))
        .collect();
    let unsettled =
        |call: &&ExecutionCall| call.is_error && call.result.starts_with(crate::view::UNSETTLED);
    let glyph = if calls.iter().any(unsettled) {
        Span::styled("⏹", red())
    } else if group.failed > 0 {
        Span::styled("✘", red())
    } else {
        Span::raw(" ")
    };
    let (summary, mut listed, said) = summary(group, kind, &calls, report, effects, places, syntax);
    let mut heading = vec![
        Span::raw("  "),
        glyph,
        Span::raw(" "),
        Span::styled(format!("{:VERB$}", verb(kind)), Style::default().fg(TOOL)),
    ];
    heading.extend(summary);
    if group.failed > 0 && group.calls > 1 {
        heading.push(Span::styled(format!(" · {} failed", group.failed), red()));
    }
    let mut out = vec![crate::view::clip_line(
        Line::from(heading),
        crate::view::TOOL_OUTPUT_COLUMNS,
    )];
    out.append(&mut listed);
    // What failed, unless the row already listed it.
    if group.failed > 0 && !said {
        if let Some(call) = calls.iter().find(|call| call.is_error && !unsettled(call)) {
            if let Some(line) = failure_line(&crate::view::failure_text(&call.result)) {
                let mut spans = Vec::new();
                // Of several calls, which one it was.
                if group.calls > 1 && kind != Kind::KIND_COMMAND {
                    let mut which = crate::view::summarize(&call.name, &call.arguments, places);
                    if which.is_empty() {
                        which.clone_from(&call.name);
                    }
                    spans.push(Span::styled(format!("{}: ", clip(&which, 48)), dim()));
                }
                spans.push(Span::styled(clip(&line, SUMMARY), red()));
                out.push(hang(spans));
            }
        } else if calls.iter().any(unsettled) {
            out.push(hang(vec![Span::styled(
                "did not finish before the script ended",
                dim(),
            )]));
        }
    }
    out
}

/// The line of a failure that says what failed: the first that names an
/// error or a failure, else the first; never a bare `(exit N)`.
pub(crate) fn failure_line(text: &str) -> Option<String> {
    let text = crate::view::display_input(text);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !(line.starts_with("(exit ")
                    && line.ends_with(')')
                    && line[6..line.len() - 1]
                        .trim_start_matches('-')
                        .parse::<i64>()
                        .is_ok())
        })
        .collect();
    let names = |line: &&&str| {
        let lower = line.to_lowercase();
        lower.contains("error") || lower.contains("fail")
    };
    let panicked = |line: &&&str| line.contains("panicked");
    lines
        .iter()
        .find(names)
        .or_else(|| lines.iter().find(panicked))
        .or(lines.first())
        .map(|line| (*line).to_owned())
}

/// A group's summary spans, the rows it lists under its heading, and
/// whether those rows already say what failed.
fn summary(
    group: &pb::ActivityGroup,
    kind: Kind,
    calls: &[&ExecutionCall],
    report: &CodeExecution,
    effects: &Effects,
    places: &Places,
    syntax: &SyntaxPalette,
) -> (Vec<Span<'static>>, Vec<Line<'static>>, bool) {
    let mut listed = Vec::new();
    let mut said = false;
    let group_calls = group.calls as usize;
    let summary = match kind {
        Kind::KIND_EXPLORE => return explore(group, places, syntax),
        Kind::KIND_EDIT => {
            let files = &report.files;
            let added: usize = files.iter().map(|f| f.added).sum();
            let removed: usize = files.iter().map(|f| f.removed).sum();
            let (added_style, removed_style) = crate::execution::diff_stat_styles(syntax);
            let mut spans = match files.as_slice() {
                [file] if file.path.is_some() => {
                    vec![Span::raw(file.path.clone().unwrap_or_default())]
                }
                [] => vec![Span::raw(s(group_calls, "write"))],
                files => vec![Span::raw(s(files.len(), "file"))],
            };
            if !files.is_empty() {
                spans.push(Span::styled(format!(" +{added}"), added_style));
                spans.push(Span::styled(format!(" -{removed}"), removed_style));
            }
            spans
        }
        Kind::KIND_COMMAND => {
            let shown = group.commands.len() + group.commands_omitted as usize;
            match group.commands.as_slice() {
                [one] if group.calls <= 1 && group.commands_omitted == 0 => {
                    let mut spans = crate::command::command_line(&one.command, places, syntax);
                    if let Some(code) = one.exit.filter(|code| *code != 0) {
                        spans.push(Span::styled(format!(" · exit {code}"), dim()));
                    }
                    spans
                }
                commands => {
                    // Failures first in line for the rows shown, in order.
                    let mut picked: Vec<usize> = (0..commands.len())
                        .filter(|&i| commands[i].exit.is_some_and(|code| code != 0))
                        .take(LISTED)
                        .collect();
                    for i in 0..commands.len() {
                        if picked.len() >= LISTED {
                            break;
                        }
                        if !picked.contains(&i) {
                            picked.push(i);
                        }
                    }
                    picked.sort_unstable();
                    for &i in &picked {
                        let mut spans =
                            crate::command::command_line(&commands[i].command, places, syntax);
                        if let Some(code) = commands[i].exit.filter(|code| *code != 0) {
                            spans.push(Span::styled(format!(" · exit {code}"), red()));
                        }
                        listed.push(crate::view::clip_line(
                            hang(spans),
                            crate::view::TOOL_OUTPUT_COLUMNS,
                        ));
                    }
                    listed.extend(more(shown.saturating_sub(picked.len()), "commands"));
                    vec![Span::raw(s(group_calls.max(shown), "command"))]
                }
            }
        }
        Kind::KIND_TEST => {
            let reports = &effects.tests;
            if reports.is_empty() {
                vec![Span::raw(s(group_calls, "run"))]
            } else {
                let passed: usize = reports.iter().map(|r| r.passed as usize).sum();
                let failed: usize = reports.iter().map(|r| r.failed as usize).sum();
                let mut runners: Vec<&str> = Vec::new();
                for report in reports {
                    let name = runner(report.runner.as_known());
                    if !runners.contains(&name) {
                        runners.push(name);
                    }
                }
                let mut spans = vec![Span::raw(runners.join(", "))];
                if reports.len() > 1 {
                    spans.push(Span::styled(format!(" · {} runs", reports.len()), dim()));
                }
                spans.push(Span::raw(format!(" · {passed} passed")));
                if failed > 0 {
                    spans.push(Span::styled(format!(", {failed} failed"), red()));
                }
                let failures: Vec<_> = reports.iter().flat_map(|r| &r.failures).collect();
                let omitted: usize = reports.iter().map(|r| r.failures_omitted as usize).sum();
                for failure in failures.iter().take(LISTED) {
                    let mut row = vec![Span::styled(clip(&failure.name, SUMMARY), red())];
                    if let Some(line) = failure_line(&failure.message) {
                        row.push(Span::styled(format!(" · {}", clip(&line, SUMMARY)), dim()));
                    }
                    listed.push(crate::view::clip_line(
                        hang(row),
                        crate::view::TOOL_OUTPUT_COLUMNS,
                    ));
                }
                listed.extend(more(
                    failures.len().saturating_sub(LISTED) + omitted,
                    "failures",
                ));
                said = !failures.is_empty();
                spans
            }
        }
        Kind::KIND_COMMIT => {
            let commits = &effects.commits;
            match commits.as_slice() {
                [] => vec![Span::raw(s(group_calls, "commit"))],
                [one] => vec![
                    Span::styled(short(&one.hash), hash()),
                    Span::raw(format!(" {}", clip(&one.subject, SUMMARY))),
                ],
                commits => {
                    for commit in commits.iter().take(LISTED) {
                        listed.push(hang(vec![
                            Span::styled(short(&commit.hash), hash()),
                            Span::raw(format!(" {}", clip(&commit.subject, SUMMARY))),
                        ]));
                    }
                    listed.extend(more(commits.len().saturating_sub(LISTED), "commits"));
                    let mut branches: Vec<&str> = Vec::new();
                    for commit in commits {
                        let branch = commit.branch.as_deref().unwrap_or("");
                        if !branches.contains(&branch) {
                            branches.push(branch);
                        }
                    }
                    let mut spans = vec![Span::raw(s(commits.len(), "commit"))];
                    if let [branch] = branches.as_slice()
                        && !branch.is_empty()
                    {
                        spans.push(Span::styled(format!(" on {branch}"), dim()));
                    }
                    spans
                }
            }
        }
        Kind::KIND_PUSH => {
            let pushes = &effects.pushes;
            if pushes.is_empty() {
                vec![Span::raw(s(group_calls, "push"))]
            } else {
                let mut commits: Vec<&str> = Vec::new();
                for push in pushes {
                    for commit in &push.commits {
                        if !commits.contains(&commit.as_str()) {
                            commits.push(commit);
                        }
                    }
                }
                let count = commits.len()
                    + pushes
                        .iter()
                        .map(|p| p.commits_omitted as usize)
                        .sum::<usize>();
                let mut wheres: Vec<String> = Vec::new();
                for push in pushes {
                    let at = format!("{}/{}", push.remote, push.branch);
                    if !wheres.contains(&at) {
                        wheres.push(at);
                    }
                }
                let mut spans = vec![
                    Span::raw(format!("{} to ", s(count, "commit"))),
                    Span::raw(wheres.join(", ")),
                ];
                if let [push] = pushes.as_slice() {
                    let range = match &push.from {
                        Some(from) => format!(" {}..{}", short(from), short(&push.to)),
                        None => format!(" new branch at {}", short(&push.to)),
                    };
                    spans.push(Span::styled(range, dim()));
                }
                spans
            }
        }
        Kind::KIND_MERGE => vec![Span::raw(s(group_calls, "merge"))],
        Kind::KIND_MESSAGE => {
            use pb::__buffa::oneof::message_sent::To;
            let mut to: Vec<String> = Vec::new();
            for message in &effects.messages {
                let name = match &message.to {
                    Some(To::Agent(name)) => name.clone(),
                    Some(To::Session(session)) if !session.title.is_empty() => {
                        session.title.clone()
                    }
                    Some(To::Session(_)) | None => "a session".into(),
                };
                if !to.contains(&name) {
                    to.push(name);
                }
            }
            if to.is_empty() {
                vec![Span::raw(s(group_calls, "message"))]
            } else {
                let mut spans = vec![Span::raw(clip(&to.join(", "), SUMMARY))];
                if group.calls > 1 {
                    spans.push(Span::styled(
                        format!(" · {}", s(group_calls, "message")),
                        dim(),
                    ));
                }
                spans
            }
        }
        Kind::KIND_SPAWN => {
            let names: Vec<String> = calls
                .iter()
                .filter_map(|call| {
                    serde_json::from_str::<serde_json::Value>(&call.arguments)
                        .ok()?
                        .get("name")?
                        .as_str()
                        .map(str::to_owned)
                })
                .collect();
            let mut spans = vec![Span::raw(if names.is_empty() {
                s(group_calls, "agent")
            } else {
                clip(&names.join(", "), SUMMARY)
            })];
            if !names.is_empty() && group_calls > names.len() {
                spans.push(Span::styled(
                    format!(" · {} more", group_calls - names.len()),
                    dim(),
                ));
            }
            spans
        }
        Kind::KIND_SKILL => {
            let names: Vec<&str> = effects.skills.iter().map(|s| s.name.as_str()).collect();
            vec![Span::raw(if names.is_empty() {
                s(group_calls, "skill")
            } else {
                format!(
                    "skill{} {}",
                    if names.len() == 1 { "" } else { "s" },
                    clip(&names.join(", "), SUMMARY)
                )
            })]
        }
        Kind::KIND_SCHEDULE => match effects.schedules.as_slice() {
            [] => vec![Span::raw(s(group_calls, "change"))],
            [one] => vec![
                Span::styled(format!("{} ", action(one)), dim()),
                Span::raw(clip(&one.name, SUMMARY)),
            ],
            changes => vec![Span::raw(s(
                changes.len() + report.schedules_omitted,
                "change",
            ))],
        },
        Kind::KIND_BROWSER => {
            let pages = group.pages.len() + group.pages_omitted as usize;
            if pages == 0 {
                vec![Span::raw(s(group_calls, "action"))]
            } else {
                let mut hosts: Vec<&str> = Vec::new();
                for page in &group.pages {
                    let host = host(page);
                    if !hosts.contains(&host) {
                        hosts.push(host);
                    }
                }
                let mut shown = hosts.iter().take(3).copied().collect::<Vec<_>>().join(", ");
                if hosts.len() > 3 || group.pages_omitted > 0 {
                    shown.push_str(", …");
                }
                vec![
                    Span::raw(s(pages, "page")),
                    Span::styled(format!(" · {shown}"), dim()),
                ]
            }
        }
        Kind::KIND_TOOL | Kind::KIND_UNSPECIFIED => {
            let name = (!group.name.is_empty())
                .then(|| group.name.clone())
                .or_else(|| calls.first().map(|call| call.name.clone()))
                .unwrap_or_else(|| "tools".into());
            let mut spans = vec![Span::raw(name)];
            if group.calls > 1 {
                spans.push(Span::styled(format!(" ×{}", group.calls), dim()));
            }
            spans
        }
    };
    (summary, listed, said)
}

/// An `explore` group: one action is its summary; several are counted, then
/// listed under it as a direct command's `Explored` rows are.
fn explore(
    group: &pb::ActivityGroup,
    places: &Places,
    syntax: &SyntaxPalette,
) -> (Vec<Span<'static>>, Vec<Line<'static>>, bool) {
    use bruh_shell::Action;
    let actions: Vec<Action> = group.explore.iter().filter_map(explored).collect();
    // An action this side does not know is counted with the omitted.
    let omitted = group.explore_omitted as usize + (group.explore.len() - actions.len());
    if actions.is_empty() && omitted == 0 {
        // Only checks, such as a file's existence.
        return (
            vec![Span::raw(s(group.calls as usize, "call"))],
            Vec::new(),
            false,
        );
    }
    let rows = crate::command::action_rows(&actions, places, syntax);
    if rows.len() == 1 && omitted == 0 {
        let (verb, spans) = rows.into_iter().next().unwrap();
        let mut out = vec![Span::styled(format!("{verb} "), dim())];
        out.extend(spans);
        return (out, Vec::new(), false);
    }
    let mut files: Vec<&str> = Vec::new();
    let (mut searches, mut lists) = (0, 0);
    for action in &actions {
        match action {
            Action::Read { path, .. } | Action::Count { path } => {
                if !files.contains(&path.as_str()) {
                    files.push(path);
                }
            }
            Action::Search { .. } => searches += 1,
            Action::List { .. } => lists += 1,
        }
    }
    let mut parts = Vec::new();
    if !files.is_empty() {
        parts.push(s(files.len(), "file"));
    }
    if searches > 0 {
        parts.push(plural(searches, "search", "searches"));
    }
    if lists > 0 {
        parts.push(s(lists, "listing"));
    }
    let width = rows.iter().map(|(verb, _)| verb.len()).max().unwrap_or(0);
    let total = rows.len();
    let mut listed: Vec<Line<'static>> = rows
        .into_iter()
        .take(LISTED)
        .map(|(verb, spans)| {
            let mut row = vec![Span::styled(format!("{verb:width$} "), dim())];
            row.extend(spans);
            crate::view::clip_line(hang(row), crate::view::TOOL_OUTPUT_COLUMNS)
        })
        .collect();
    listed.extend(more(total.saturating_sub(LISTED) + omitted, "actions"));
    (vec![Span::raw(parts.join(", "))], listed, false)
}

/// An exploring action as the shell's parser names it, for the rows a direct
/// command's actions get; none for one this side does not know.
fn explored(action: &pb::ExploreAction) -> Option<bruh_shell::Action> {
    use bruh_shell::Action;
    use pb::__buffa::oneof::explore_action::Action as Sent;
    Some(match action.action.as_ref()? {
        Sent::Read(read) => Action::Read {
            path: read.path.clone(),
            lines: read.lines.clone(),
        },
        Sent::List(list) => Action::List {
            path: list.path.clone(),
            pattern: list.pattern.clone(),
        },
        Sent::Search(search) => Action::Search {
            pattern: search.pattern.clone(),
            paths: search.paths.clone(),
            glob: search.glob.clone(),
        },
        Sent::Count(count) => Action::Count {
            path: count.path.clone(),
        },
    })
}

/// What a schedule change did, as its row says it.
fn action(change: &pb::Schedule) -> &'static str {
    use pb::schedule::Action;
    match change.action.as_known() {
        Some(Action::ACTION_CREATED) => "created",
        Some(Action::ACTION_UPDATED) => "updated",
        Some(Action::ACTION_PAUSED) => "paused",
        Some(Action::ACTION_RESUMED) => "resumed",
        Some(Action::ACTION_DELETED) => "deleted",
        Some(Action::ACTION_UNSPECIFIED) | None => "changed",
    }
}

fn runner(runner: Option<Runner>) -> &'static str {
    match runner {
        Some(Runner::RUNNER_CARGO) => "cargo test",
        Some(Runner::RUNNER_NEXTEST) => "nextest",
        Some(Runner::RUNNER_GO) => "go test",
        Some(Runner::RUNNER_PYTEST) => "pytest",
        Some(Runner::RUNNER_JEST) => "jest",
        Some(Runner::RUNNER_VITEST) => "vitest",
        Some(Runner::RUNNER_BAZEL) => "bazel test",
        Some(Runner::RUNNER_UNSPECIFIED) | None => "tests",
    }
}

fn short(hash: &str) -> String {
    hash.chars().take(7).collect()
}

fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::tool::{
        ActivityCommand, ActivityGroup, ActivityKind, Commit, ExploreItem, MessageKind,
        MessageSent, MessageTarget, Push, ScriptActivity, TestFailure, TestReport, TestRunner,
        TestUnit, ToolPresentation,
    };
    use bruh_shell::Action;

    fn call(name: &str, arguments: &str, result: &str, is_error: bool) -> ExecutionCall {
        ExecutionCall {
            name: name.into(),
            computer: None,
            arguments: arguments.into(),
            result: result.into(),
            is_error,
            elapsed_ms: Some(3),
            images: 0,
        }
    }

    fn report(calls: Vec<ExecutionCall>, groups: Vec<ActivityGroup>) -> CodeExecution {
        CodeExecution {
            language: "typescript".into(),
            source: String::new(),
            value: None,
            logs: Vec::new(),
            error: None,
            calls,
            omitted: Default::default(),
            files: Vec::new(),
            commits: Vec::new(),
            pushes: Vec::new(),
            tests: Vec::new(),
            schedules: Vec::new(),
            schedules_omitted: 0,
            skills: Vec::new(),
            skills_omitted: 0,
            messages: Vec::new(),
            messages_omitted: 0,
            activity: Some(ScriptActivity { groups }),
        }
    }

    fn group(kind: ActivityKind, itemized: &[usize]) -> ActivityGroup {
        let mut group = ActivityGroup::new(kind);
        group.calls = itemized.len();
        group.itemized = itemized.to_vec();
        group
    }

    /// The rows of `report` as the host sends it: its activity and effects
    /// beside its presentation.
    fn text(report: &CodeExecution) -> Vec<String> {
        let places = Places {
            cwd: Some("/w".into()),
            ..Default::default()
        };
        let sent = crate::result::sent_script(report.clone());
        let Some(ToolPresentation::CodeExecution(read)) = crate::result::presentation(&sent) else {
            panic!("a script's presentation");
        };
        let effects = crate::result::effects(&sent);
        rows(&read, &effects, &places, &SyntaxPalette::default())
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    fn read(path: &str, lines: Option<&str>) -> ExploreItem {
        ExploreItem {
            action: Action::Read {
                path: path.into(),
                lines: lines.map(Into::into),
            },
            call: None,
        }
    }

    #[test]
    fn one_exploring_action_is_its_row_and_several_are_counted_then_listed() {
        let mut one = group(ActivityKind::Explore, &[0]);
        one.explore = vec![read("/w/src/a.rs", Some("1-20"))];
        assert_eq!(
            text(&report(vec![call("read", "{}", "", false)], vec![one])),
            ["    Explored  Read src/a.rs:1-20"]
        );
        let mut many = group(ActivityKind::Explore, &[0, 1, 2]);
        many.explore = vec![
            read("src/a.rs", Some("1-1")),
            read("src/a.rs", Some("2-2")),
            read("src/b.rs", None),
            ExploreItem {
                action: Action::Search {
                    pattern: "fn main".into(),
                    paths: vec!["src".into()],
                    glob: None,
                },
                call: None,
            },
            ExploreItem {
                action: Action::List {
                    path: Some("src".into()),
                    pattern: None,
                },
                call: None,
            },
            read("c.rs", None),
        ];
        many.explore_omitted = 2;
        assert_eq!(
            text(&report(Vec::new(), vec![many])),
            [
                "    Explored  3 files, 1 search, 1 listing",
                "              Read   src/a.rs:1-2",
                "                     src/b.rs",
                "              Search fn main in src",
                "              List   src",
                "              … 3 more actions",
            ]
        );
    }

    /// A group of a kind this side does not know is skipped, and so is one
    /// of no kind; an exploring action it does not know is counted with the
    /// omitted ones.
    #[test]
    fn an_activity_kind_or_action_this_side_does_not_know_is_skipped_and_counted() {
        let mut explore = group(ActivityKind::Explore, &[]);
        explore.calls = 4;
        explore.explore = vec![
            read("/w/src/a.rs", Some("1-20")),
            read("/w/src/b.rs", None),
            read("/w/src/c.rs", None),
        ];
        explore.explore_omitted = 1;
        let mut command = group(ActivityKind::Command, &[]);
        command.calls = 2;
        command.commands = vec![ActivityCommand {
            command: "cargo build".into(),
            exit: Some(0),
            call: None,
        }];
        let mut browser = group(ActivityKind::Browser, &[]);
        browser.calls = 1;
        browser.pages = vec!["https://example.com/".into()];
        let mut tool = group(ActivityKind::Tool, &[]);
        tool.calls = 3;
        tool.name = Some("zigbee.list_devices".into());
        let report = report(Vec::new(), vec![explore, command, browser, tool]);
        let sent = crate::result::sent_script(report);
        let Some(ToolPresentation::CodeExecution(read)) = crate::result::presentation(&sent) else {
            panic!("a script's presentation");
        };
        let mut effects = crate::result::effects(&sent);
        let activity = effects.activity.as_mut().unwrap();
        // From a newer sender: a kind this side does not know, one of no
        // kind, and an exploring action it cannot read.
        activity.groups[1].kind = buffa::EnumValue::Unknown(99);
        activity.groups[2].kind = Kind::KIND_UNSPECIFIED.into();
        activity.groups[0].explore[1].action = None;
        let kinds: Vec<_> = groups(&effects).filter_map(kind).collect();
        assert_eq!(kinds, [Kind::KIND_EXPLORE, Kind::KIND_TOOL]);
        let places = Places {
            cwd: Some("/w".into()),
            ..Default::default()
        };
        let rows: Vec<String> = rows(&read, &effects, &places, &SyntaxPalette::default())
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(
            rows.iter()
                .any(|row| row.trim_start().starts_with("Explored  2 files")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.trim() == "… 2 more actions"),
            "{rows:#?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("Called") && row.contains("zigbee.list_devices")),
            "{rows:#?}"
        );
        for gone in ["cargo build", "example.com", "Ran", "Browsed"] {
            assert!(!rows.iter().any(|row| row.contains(gone)), "{rows:#?}");
        }
    }

    #[test]
    fn a_failed_command_keeps_the_line_that_says_what_failed() {
        let calls = vec![call(
            "bash",
            r#"{"command":"cd /w && cargo build"}"#,
            "   Compiling demo\nerror[E0425]: cannot find value `x`\n(exit 101)",
            true,
        )];
        let mut ran = group(ActivityKind::Command, &[0]);
        ran.failed = 1;
        ran.commands = vec![ActivityCommand {
            command: "cd /w && cargo build".into(),
            exit: Some(101),
            call: Some(0),
        }];
        assert_eq!(
            text(&report(calls, vec![ran])),
            [
                "  ✘ Ran       cargo build · exit 101",
                "              error[E0425]: cannot find value `x`",
            ]
        );
    }

    #[test]
    fn several_commands_list_failures_first_in_line_and_count_the_rest() {
        let mut ran = group(ActivityKind::Command, &[]);
        ran.calls = 7;
        ran.failed = 1;
        ran.commands = (0..6)
            .map(|n| ActivityCommand {
                command: format!("echo {n}"),
                exit: Some(if n == 5 { 2 } else { 0 }),
                call: None,
            })
            .collect();
        ran.commands_omitted = 1;
        assert_eq!(
            text(&report(Vec::new(), vec![ran])),
            [
                "  ✘ Ran       7 commands · 1 failed",
                "              echo 0",
                "              echo 1",
                "              echo 2",
                "              echo 5 · exit 2",
                "              … 3 more commands",
            ]
        );
    }

    #[test]
    fn effects_are_summarized_from_the_presentation() {
        let calls = vec![
            call("bash", r#"{"command":"make test"}"#, "", true),
            call("bash", r#"{"command":"git commit"}"#, "", false),
            call("agents.spawn", r#"{"name":"helper","task":"t"}"#, "", false),
            call("agents.send", r#"{"to":"helper"}"#, "", false),
            call("zigbee.list", "{}", "", false),
            call("zigbee.list", "{}", "boom: device gone", true),
        ];
        let mut tested = group(ActivityKind::Test, &[0]);
        tested.failed = 1;
        let mut tool = group(ActivityKind::Tool, &[4, 5]);
        tool.name = Some("zigbee.list".into());
        tool.failed = 1;
        let mut report = report(
            calls,
            vec![
                tested,
                group(ActivityKind::Commit, &[1]),
                group(ActivityKind::Push, &[1]),
                group(ActivityKind::Spawn, &[2]),
                group(ActivityKind::Message, &[3]),
                tool,
            ],
        );
        report.tests = vec![TestReport {
            runner: TestRunner::Cargo,
            unit: TestUnit::Tests,
            passed: 2,
            failed: 1,
            skipped: 0,
            duration_ms: None,
            suites: Vec::new(),
            suites_omitted: 0,
            failures: vec![TestFailure {
                name: "tests::one".into(),
                suite: None,
                message: "thread 'tests::one' panicked at a.rs:9:5:\nassertion failed".into(),
            }],
            failures_omitted: 0,
            filtered: 0,
        }];
        report.commits = vec![Commit {
            hash: "a1b2c3d4e5".into(),
            branch: Some("main".into()),
            subject: "Keep the panel open".into(),
            body: String::new(),
            author: "A".into(),
            email: String::new(),
            date: String::new(),
            files: Vec::new(),
            files_omitted: 0,
            added: 0,
            removed: 0,
        }];
        report.pushes = vec![Push {
            remote: "origin".into(),
            branch: "main".into(),
            from: Some("0000000aaa".into()),
            to: "a1b2c3d4e5".into(),
            commits: vec!["a1b2c3d4e5".into()],
            commits_omitted: 0,
        }];
        report.messages = vec![MessageSent {
            to: MessageTarget::Agent("helper".into()),
            kind: MessageKind::Note,
            request: String::new(),
            body: "hi".into(),
            bytes: 2,
            awaited: false,
            outcome: None,
            handoff: None,
        }];
        assert_eq!(
            text(&report),
            [
                "  ✘ Tested    cargo test · 2 passed, 1 failed",
                "              tests::one · assertion failed",
                "    Committed a1b2c3d Keep the panel open",
                "    Pushed    1 commit to origin/main 0000000..a1b2c3d",
                "    Spawned   helper",
                "    Messaged  helper",
                "  ✘ Called    zigbee.list ×2 · 1 failed",
                "              zigbee.list: boom: device gone",
            ]
        );
    }

    #[test]
    fn a_call_cut_off_by_the_end_is_marked_not_finished() {
        let calls = vec![call(
            "bash",
            r#"{"command":"sleep 100"}"#,
            "[uncertain: operation did not settle before execution ended]",
            true,
        )];
        let mut ran = group(ActivityKind::Command, &[0]);
        ran.failed = 1;
        ran.commands = vec![ActivityCommand {
            command: "sleep 100".into(),
            exit: None,
            call: Some(0),
        }];
        assert_eq!(
            text(&report(calls, vec![ran])),
            [
                "  ⏹ Ran       sleep 100",
                "              did not finish before the script ended",
            ]
        );
    }

    #[test]
    fn the_failure_line_names_the_error_not_the_exit() {
        assert_eq!(
            failure_line("building\nwarning: x\nerror: it broke\n(exit 1)").as_deref(),
            Some("error: it broke")
        );
        assert_eq!(
            failure_line("just this\n(exit 2)").as_deref(),
            Some("just this")
        );
        assert_eq!(failure_line("(exit 2)"), None);
    }
}
