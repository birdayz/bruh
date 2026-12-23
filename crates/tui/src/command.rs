//! A shell command, drawn as what it did rather than how it was typed.
//!
//! The bash tool presents a command as the `cd` it began with and, when it
//! only read, listed and searched, those actions ([`Command`]). Here that
//! becomes rows: one heading, and for a command that did several things, one
//! row per thing under it. The command line itself is gone from the
//! transcript only when every program in it was understood; anything else
//! keeps the line, minus a `cd` into where the session already is.

use bruh_core::tool::Command;
use bruh_proto::pb;
use bruh_shell::{Action, Shell};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::path::{Component, Path, PathBuf};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

mod oneliner;

use crate::view::{ERROR, SyntaxPalette, TOOL, TOOL_OUTPUT_LINES, clip, tool_end};

/// Where the session is, so paths can be shown relative to it.
#[derive(Debug, Clone, Default)]
pub struct Places {
    pub cwd: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// How agents named in a call are coloured.
    pub agents: crate::view::AgentPalette,
    /// How an agent's reply, which is Markdown, is drawn.
    pub markdown: crate::view::MarkdownPalette,
}

impl Places {
    /// The directory a command moved into, resolved and compared with the
    /// session's: `Here` when it is the same, `Below` with the part to prefix
    /// relative paths with, `Elsewhere` to say where it ran.
    fn locate(&self, cd: Option<&str>) -> Located {
        let Some(cd) = cd else {
            return Located::Here;
        };
        let expanded = match (cd.strip_prefix('~'), &self.home) {
            (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
                home.join(rest.trim_start_matches('/'))
            }
            _ => PathBuf::from(cd),
        };
        let absolute = match &self.cwd {
            Some(cwd) if expanded.is_relative() => cwd.join(&expanded),
            _ => expanded,
        };
        let absolute = normalize(&absolute);
        let Some(cwd) = &self.cwd else {
            return Located::Elsewhere(self.shorten(&absolute));
        };
        match absolute.strip_prefix(cwd) {
            Ok(rest) if rest.as_os_str().is_empty() => Located::Here,
            Ok(rest) => Located::Below(rest.display().to_string()),
            Err(_) => Located::Elsewhere(self.shorten(&absolute)),
        }
    }

    /// An absolute path relative to the session when it is inside it, from
    /// `~` when it is inside home; any other path as written.
    fn path(&self, path: &str) -> String {
        if !path.starts_with('/') {
            return path.to_string();
        }
        let absolute = normalize(Path::new(path));
        if let Some(cwd) = &self.cwd
            && let Ok(rest) = absolute.strip_prefix(cwd)
            && !rest.as_os_str().is_empty()
        {
            return rest.display().to_string();
        }
        self.shorten(&absolute)
    }

    fn shorten(&self, path: &Path) -> String {
        crate::view::pwd(path, self.home.as_deref())
    }
}

enum Located {
    Here,
    Below(String),
    Elsewhere(String),
}

/// `a/./b/../c` as `a/c`, without touching the filesystem: the command ran
/// somewhere else, maybe on another computer.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// The command line with a `cd` into the session's directory removed, and a
/// note of where it ran when that was somewhere else.
pub fn summary(shell: &Shell, places: &Places) -> (String, Option<String>) {
    match places.locate(shell.cd.as_deref()) {
        Located::Here => (shell.command.clone(), None),
        Located::Below(dir) | Located::Elsewhere(dir) => (shell.command.clone(), Some(dir)),
    }
}

/// Keep enough shell text to see past environment setup. Live rows are fitted
/// to their actual viewport separately; settled previews wrap in scrollback.
/// Huge inline scripts still have a bounded preview, not pages of headings.
pub(crate) fn preview(command: &str) -> String {
    crate::view::clip_columns(&command.replace('\n', " "), COMMAND_COLUMNS)
}

/// Most lines of a command drawn under its heading; the journal keeps the rest.
const COMMAND_LINES: usize = 12;

/// The widest a command line is drawn. Settled rows wrap in scrollback; this
/// keeps a huge inline script from dominating it.
const COMMAND_COLUMNS: usize = 512;

/// A command as written, coloured as bash in the configured scheme: the spans
/// that follow the tool name on its heading, and a row under the heading for
/// each later line, so a heredoc or a loop reads as it was typed. A long
/// one-liner is a row per command, cut where bash separates them.
pub(crate) fn command_rows(
    command: &str,
    syntax: &SyntaxPalette,
) -> (Vec<Span<'static>>, Vec<Line<'static>>) {
    let command = command.trim_end_matches(['\n', '\r']);
    let (total, lines) = match oneliner::rows(command) {
        Some(rows) => {
            // The one-liner's own colours, cut at the breaks: every row is a
            // slice of it, so its bytes keep the colour they had on one line.
            let shown = &rows[..rows.len().min(COMMAND_LINES)];
            let end = shown.last().map_or(0, |row| row.end);
            let line = Line::from(coloured(&[&command[..end]], syntax).concat());
            let lines = shown
                .iter()
                .map(|row| crate::view::slice_line(&line, row.start, row.end).spans)
                .collect();
            (rows.len(), lines)
        }
        None => {
            let source: Vec<&str> = command
                .split('\n')
                .take(COMMAND_LINES)
                .map(|line| fit(line, COMMAND_COLUMNS + 1))
                .collect();
            (command.split('\n').count(), coloured(&source, syntax))
        }
    };
    let mut lines = lines.into_iter().map(|spans| {
        let line = Line::from(crate::view::expand_tabs(spans));
        crate::view::clip_line(line, COMMAND_COLUMNS).spans
    });
    let first = lines.next().unwrap_or_default();
    let mut rows: Vec<Line<'static>> = lines
        .map(|spans| {
            let mut row = vec![Span::styled("  │ ", dim())];
            row.extend(spans);
            Line::from(row)
        })
        .collect();
    if total > COMMAND_LINES {
        let hidden = total - COMMAND_LINES;
        let noun = if hidden == 1 { "line" } else { "lines" };
        rows.push(Line::styled(format!("  │ … {hidden} more {noun}"), dim()));
    }
    (first, rows)
}

/// A command on one row, for a heading that cannot have rows under it: its
/// lines joined with spaces, as [`preview`] does, and still coloured.
pub(crate) fn command_inline(command: &str, syntax: &SyntaxPalette) -> Vec<Span<'static>> {
    let command = command.trim_end_matches(['\n', '\r']);
    // Only as much of the command as can fill the ceiling is worth parsing.
    let mut source = Vec::new();
    let mut used = 0;
    for line in command.split('\n') {
        if used > COMMAND_COLUMNS {
            break;
        }
        let line = fit(line, COMMAND_COLUMNS + 1);
        used += line.width() + 1;
        source.push(line);
    }
    let mut spans = Vec::new();
    for (i, line) in coloured(&source, syntax).into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        spans.extend(line);
    }
    let line = Line::from(crate::view::expand_tabs(spans));
    crate::view::clip_line(line, COMMAND_COLUMNS).spans
}

/// Lines of shell source as spans in the scheme's bash colours. Text the
/// grammar does not capture keeps the terminal's own colour, as code does in
/// an edit; a source the grammar cannot colour at all is shown plain.
fn coloured(lines: &[&str], syntax: &SyntaxPalette) -> Vec<Vec<Span<'static>>> {
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    crate::highlight::lines("command.sh", &lines.join("\n"), syntax).unwrap_or_else(|| {
        lines
            .iter()
            .map(|line| vec![Span::raw(line.to_string())])
            .collect()
    })
}

/// The longest prefix of `s` at most `columns` wide, in whole graphemes.
fn fit(s: &str, columns: usize) -> &str {
    // No character is wider than its UTF-8 encoding is long.
    if s.len() <= columns {
        return s;
    }
    let mut used = 0;
    for (at, grapheme) in s.grapheme_indices(true) {
        used += grapheme.width();
        if used > columns {
            return &s[..at];
        }
    }
    s
}

/// A finished command and its result, heading first. The heading has no
/// duration yet; the caller adds it, as for every tool.
pub fn exchange(
    name: &str,
    command: &Command,
    result: &pb::ToolResult,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    if let Some((heading, rows, failed)) = explored(command, result, places, syntax) {
        let mut out = vec![heading];
        out.extend(rows);
        // What went wrong is worth its lines; what was read is not.
        if failed {
            let hooked = out.len() > 1;
            out.extend(failure(&result.output, hooked));
        }
        return out;
    }
    let (glyph, colour) = if result.is_error {
        ("✘", ERROR)
    } else {
        ("❯", TOOL)
    };
    let (rest, elsewhere) = summary(&command.shell, places);
    let (shown, rows) = command_rows(&rest, syntax);
    let mut heading = vec![
        Span::styled(format!("  {glyph} "), Style::default().fg(colour)),
        Span::styled(name.to_string(), dim()),
        Span::raw(" "),
    ];
    heading.extend(shown);
    if let Some(dir) = elsewhere {
        heading.push(Span::styled(format!(" · in {dir}"), dim()));
    }
    let mut out = vec![Line::from(heading)];
    out.extend(rows);
    out.extend(tool_end(&result.output, result.is_error, TOOL_OUTPUT_LINES));
    out
}

/// Rows for an exploring command: a heading naming the one thing it did, or
/// `Explored` above one row per thing, and whether it failed. `None` when it
/// did more than explore.
fn explored(
    command: &Command,
    result: &pb::ToolResult,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Option<(Line<'static>, Vec<Line<'static>>, bool)> {
    if command.shell.actions.is_empty() {
        return None;
    }
    let actions = &merge(&command.shell.actions);
    // A command run somewhere else says where once, above its rows; a single
    // action is clearer with the directory in its path.
    let (prefix, elsewhere) = match places.locate(command.shell.cd.as_deref()) {
        Located::Here => (None, None),
        Located::Below(dir) => (Some(dir), None),
        Located::Elsewhere(dir) if single_place(actions) => (Some(dir), None),
        Located::Elsewhere(dir) => (None, Some(dir)),
    };
    let path = |p: &str| -> String {
        let shown = match &prefix {
            Some(dir) if !p.starts_with('/') && !p.starts_with('~') => {
                places.path(&format!("{dir}/{}", p.trim_start_matches("./")))
            }
            _ => places.path(p),
        };
        shorten(&shown, PATH)
    };
    let failed = command.exit.filter(|_| result.is_error);
    // grep and rg exit 1 when they find nothing, which is an answer.
    let no_match = failed == Some(1)
        && command.output_lines == 0
        && actions
            .iter()
            .all(|a| matches!(a, Action::Search { .. } | Action::List { .. }));
    let glyph = if result.is_error && !no_match {
        Span::styled("✘", Style::default().fg(ERROR))
    } else {
        Span::styled("❯", Style::default().fg(TOOL))
    };

    let mut meta = Vec::new();
    if let Some(dir) = &elsewhere {
        meta.push(format!("in {dir}"));
    }
    if no_match {
        meta.push("no matches".to_string());
    } else if let Some(code) = failed {
        meta.push(format!("exit {code}"));
    } else if result.is_error {
        meta.push("failed".to_string());
    } else if let Some(count) = worth_counting(actions, command.output_lines) {
        meta.push(count);
    }

    let mut heading = vec![Span::raw("  "), glyph, Span::raw(" ")];
    let mut rows = Vec::new();
    let base = prefix.as_deref();
    if let [action] = actions.as_slice() {
        let (verb, spans) = describe(action, &path, base, syntax);
        heading.push(Span::styled(verb, verb_style()));
        heading.push(Span::raw(" "));
        heading.extend(spans);
    } else {
        heading.push(Span::styled("Explored", verb_style()));
        let width = actions.iter().map(|a| verb(a).len()).max().unwrap_or(0);
        let mut previous = None;
        for (i, action) in actions.iter().enumerate() {
            let (verb, spans) = describe(action, &path, base, syntax);
            let shown = if previous == Some(verb) { "" } else { verb };
            previous = Some(verb);
            let mut row = vec![
                Span::styled(if i == 0 { "  ⎿ " } else { "    " }, dim()),
                Span::styled(format!("{shown:width$} "), verb_style()),
            ];
            row.extend(spans);
            rows.push(Line::from(row));
        }
    }
    for part in meta {
        heading.push(Span::styled(format!(" · {part}"), dim()));
    }
    Some((Line::from(heading), rows, result.is_error && !no_match))
}

/// A script's exploring actions (RFC 0036), as rows of verb and what it
/// acted on: the verb once for a run of the same verb, neighbouring reads of
/// one file and searches for one pattern merged, paths relative to the
/// session. Core has already joined each path to its command's `cd`.
pub(crate) fn action_rows(
    actions: &[Action],
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<(&'static str, Vec<Span<'static>>)> {
    let path = |p: &str| shorten(&places.path(p), PATH);
    let mut previous = None;
    let mut merged = merge(actions);
    for action in &mut merged {
        if let Action::Read {
            lines: Some(ranges),
            ..
        } = action
        {
            *ranges = tidy_ranges(ranges);
        }
    }
    merged
        .iter()
        .map(|action| {
            let (verb, spans) = describe(action, &path, None, syntax);
            let shown = if previous == Some(verb) { "" } else { verb };
            previous = Some(verb);
            (shown, spans)
        })
        .collect()
}

/// Most line ranges of one file a script's row spells out.
const RANGES: usize = 3;

/// Ranges of one file as few as they are: a loop reading `1-1,2-2,3-3`
/// read `1-3`. Past [`RANGES`] the rest are counted. Anything that is not
/// a list of `N` and `N-M` is left as written.
fn tidy_ranges(ranges: &str) -> String {
    let mut parsed: Vec<(usize, usize)> = Vec::new();
    for part in ranges.split(',') {
        let (from, to) = part.split_once('-').unwrap_or((part, part));
        match (from.trim().parse::<usize>(), to.trim().parse::<usize>()) {
            (Ok(from), Ok(to)) if from <= to => parsed.push((from, to)),
            _ => return ranges.to_string(),
        }
    }
    parsed.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::new();
    for (from, to) in parsed {
        match joined.last_mut() {
            Some(last) if from <= last.1 + 1 => last.1 = last.1.max(to),
            _ => joined.push((from, to)),
        }
    }
    let shown: Vec<String> = joined
        .iter()
        .take(RANGES)
        .map(|&(from, to)| {
            if from == to {
                from.to_string()
            } else {
                format!("{from}-{to}")
            }
        })
        .collect();
    let mut out = shown.join(",");
    if joined.len() > RANGES {
        out.push_str(&format!(" +{} ranges", joined.len() - RANGES));
    }
    out
}

/// A command a script ran, as the transcript shows a command line: without
/// a `cd` into the session's directory, coloured as bash, on one row, and
/// where it ran when that was elsewhere.
pub(crate) fn command_line(
    command: &str,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Span<'static>> {
    let (rest, elsewhere) = summary(&bruh_shell::describe(command), places);
    let mut spans = command_inline(&rest, syntax);
    if let Some(dir) = elsewhere {
        spans.push(Span::styled(format!(" · in {dir}"), dim()));
    }
    spans
}

/// Longest a path or pattern is shown in a compact exploration summary.
const PATH: usize = 72;
const PATTERN: usize = 60;

fn verb_style() -> Style {
    Style::default().fg(TOOL)
}

fn verb(action: &Action) -> &'static str {
    match action {
        Action::Read { .. } => "Read",
        Action::List { .. } => "List",
        Action::Search { .. } => "Search",
        Action::Count { .. } => "Count",
    }
}

/// What a command in flight is doing, as its first action and how many more
/// follow: `Read src/a.rs:1-40 +2`. `None` when it is not exploration.
pub fn intent(shell: &Shell, places: &Places) -> Option<Vec<Span<'static>>> {
    let actions = merge(&shell.actions);
    let first = actions.first()?;
    let prefix = match places.locate(shell.cd.as_deref()) {
        Located::Here => None,
        Located::Below(dir) | Located::Elsewhere(dir) => Some(dir),
    };
    let path = |p: &str| -> String {
        let shown = match &prefix {
            Some(dir) if !p.starts_with('/') && !p.starts_with('~') => {
                places.path(&format!("{dir}/{}", p.trim_start_matches("./")))
            }
            _ => places.path(p),
        };
        shorten(&shown, PATH)
    };
    let syntax = SyntaxPalette::default();
    let (verb, spans) = describe(first, &path, prefix.as_deref(), &syntax);
    let mut out = vec![Span::styled(format!("{verb} "), verb_style())];
    out.extend(spans);
    if actions.len() > 1 {
        out.push(Span::styled(format!(" +{}", actions.len() - 1), dim()));
    }
    Some(out)
}

/// Whether an action names at most one place, so the directory it ran in
/// can be folded into that place rather than said separately.
fn single_place(actions: &[Action]) -> bool {
    match actions {
        [Action::Search { paths, .. }] => paths.len() <= 1,
        [_] => true,
        _ => false,
    }
}

/// Neighbouring actions that differ only in where: one file read in several
/// ranges, one pattern searched for in several places — as a `for` loop over
/// directories writes it.
fn merge(actions: &[Action]) -> Vec<Action> {
    let mut out: Vec<Action> = Vec::new();
    for action in actions {
        match (out.last_mut(), action) {
            (
                Some(Action::Read {
                    path,
                    lines: Some(ranges),
                }),
                Action::Read {
                    path: next,
                    lines: Some(more),
                },
            ) if path == next => {
                ranges.push(',');
                ranges.push_str(more);
            }
            (
                Some(Action::Search {
                    pattern,
                    paths,
                    glob,
                }),
                Action::Search {
                    pattern: next,
                    paths: more,
                    glob: other,
                },
            ) if pattern == next && glob == other && !paths.is_empty() && !more.is_empty() => {
                paths.extend(more.iter().cloned());
            }
            _ => out.push(action.clone()),
        }
    }
    out
}

/// One action as its verb and what it acted on. `base` is the directory an
/// action without a path ran in, when that is not the session's.
fn describe(
    action: &Action,
    path: &dyn Fn(&str) -> String,
    base: Option<&str>,
    syntax: &SyntaxPalette,
) -> (&'static str, Vec<Span<'static>>) {
    let pattern = |p: &str| Span::styled(clip(p, PATTERN), syntax.get("@string"));
    let spans = match action {
        Action::Read { path: p, lines } => {
            let mut spans = vec![Span::raw(path(p))];
            match lines.as_deref() {
                None => {}
                Some(range) if range.starts_with(|c: char| c.is_ascii_digit()) => {
                    spans.push(Span::styled(format!(":{range}"), syntax.get("@number")));
                }
                Some(range) => {
                    spans.push(Span::styled(format!(" {range}"), syntax.get("@number")));
                }
            }
            spans
        }
        Action::List {
            path: p,
            pattern: wanted,
        } => {
            let here = || base.map_or_else(|| ".".into(), |b| shorten(b, PATH));
            let mut spans = vec![Span::raw(p.as_deref().map_or_else(here, path))];
            if let Some(wanted) = wanted {
                spans.push(Span::styled(" for ", dim()));
                spans.push(pattern(wanted));
            }
            spans
        }
        Action::Search {
            pattern: wanted,
            paths,
            glob,
        } => {
            let mut spans = vec![pattern(wanted)];
            if !paths.is_empty() {
                spans.push(Span::styled(" in ", dim()));
                let shown: Vec<String> = paths.iter().map(|p| path(p)).collect();
                spans.push(Span::raw(shown.join(", ")));
            } else if let Some(base) = base {
                spans.push(Span::styled(" in ", dim()));
                spans.push(Span::raw(shorten(base, PATH)));
            }
            if let Some(glob) = glob {
                spans.push(Span::styled(format!(" ({glob})"), dim()));
            }
            spans
        }
        Action::Count { path: p } => vec![Span::raw(path(p))],
    };
    (verb(action), spans)
}

/// The number of lines printed, unless a single read's range already says it.
fn worth_counting(actions: &[Action], printed: usize) -> Option<String> {
    if let [
        Action::Read {
            lines: Some(range), ..
        },
    ] = actions
        && let Some((from, to)) = range.split_once('-')
        && let (Ok(from), Ok(to)) = (from.parse::<usize>(), to.parse::<usize>())
        && to >= from
        && to - from + 1 == printed
    {
        return None;
    }
    Some(lines(printed))
}

/// The end of a failed command's output, where the complaint is: stderr comes
/// after stdout, and the exit status is already in the heading. An ending
/// that says more than its code (`(exit 137, killed by SIGKILL)`, an
/// out-of-memory note) is kept: the heading has only the code.
fn failure(text: &str, hooked: bool) -> Vec<Line<'static>> {
    let text = crate::view::display_input(text);
    let mut lines: Vec<&str> = text.lines().collect();
    let bare_exit = |line: &str| {
        line.strip_prefix("(exit ")
            .and_then(|rest| rest.strip_suffix(')'))
            .map(|rest| rest.strip_suffix(", no output").unwrap_or(rest))
            .is_some_and(|code| code.trim_start_matches('-').parse::<u32>().is_ok())
    };
    if lines.last().is_some_and(|l| bare_exit(l)) {
        lines.pop();
    }
    let style = Style::default().fg(ERROR);
    let skipped = lines.len().saturating_sub(TOOL_OUTPUT_LINES);
    let mut out = Vec::new();
    // Under rows that already hang from the heading, the hook is taken.
    let hook = if hooked { "    " } else { "  ⎿ " };
    if skipped > 0 {
        let noun = if skipped == 1 { "line" } else { "lines" };
        out.push(Line::styled(
            format!("{hook}… {skipped} earlier {noun}"),
            style,
        ));
    }
    for (i, line) in lines[skipped..].iter().enumerate() {
        let prefix = if i == 0 && skipped == 0 { hook } else { "    " };
        let preview = crate::view::clip_columns(line, crate::view::TOOL_OUTPUT_COLUMNS);
        out.push(Line::styled(format!("{prefix}{preview}"), style));
    }
    if lines[skipped..]
        .iter()
        .any(|line| line.width() > crate::view::TOOL_OUTPUT_COLUMNS)
    {
        out.push(Line::styled(
            "    … long lines clipped · Ctrl-R for full output",
            style,
        ));
    }
    out
}

/// A long path with its middle left out: the first directory and the file
/// say where it is; the ones between are what a narrow terminal can spare.
fn shorten(path: &str, max: usize) -> String {
    if path.chars().count() <= max {
        return path.to_string();
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 3 {
        return clip(path, max);
    }
    let width = |s: &str| s.chars().count();
    let mut tail = vec![parts[parts.len() - 1]];
    let mut used = width(parts[0]) + width("/…/") + width(tail[0]);
    for part in parts[1..parts.len() - 1].iter().rev() {
        if used + width(part) + 1 > max {
            break;
        }
        used += width(part) + 1;
        tail.insert(0, part);
    }
    format!("{}/…/{}", parts[0], tail.join("/"))
}

fn lines(n: usize) -> String {
    match n {
        0 => "no output".to_string(),
        1 => "1 line".to_string(),
        n => format!("{n} lines"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places() -> Places {
        Places {
            cwd: Some("/home/me/project".into()),
            home: Some("/home/me".into()),
            ..Default::default()
        }
    }

    #[test]
    fn failure_bounds_long_lines_but_keeps_the_tail_and_error_style() {
        let text = format!(
            "omitted\n{}\ncomplaint\nlast\n(exit 1)",
            "界".repeat(10_000)
        );
        let rows = failure(&text, false);
        assert!(
            rows.iter()
                .all(|row| row.width() <= crate::view::TOOL_OUTPUT_COLUMNS + 4)
        );
        assert!(rows.iter().all(|row| row.style.fg == Some(ERROR)));
        let shown = rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("… 1 earlier line"));
        assert!(shown.contains("complaint\n    last"));
        assert!(shown.contains("Ctrl-R for full output"));
        assert!(!shown.contains("omitted"));
        assert!(!shown.contains("(exit 1)"));
    }

    /// The heading has the code; an ending that explains it is still shown.
    #[test]
    fn failure_keeps_an_ending_that_says_why() {
        let shown = |text: &str| {
            failure(text, false)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let oom = "(exit 137, killed by SIGKILL; likely out of memory: the kernel's OOM killer \
                   killed 1 process while it ran)";
        assert!(shown(&format!("building\n{oom}")).contains("likely out of memory"));
        assert!(shown("Killed\n(exit 137, killed by SIGKILL)").contains("killed by SIGKILL"));
        assert!(!shown("complaint\n(exit 2)").contains("(exit 2)"));
        assert!(!shown("(exit 2, no output)").contains("(exit 2"));
        assert!(shown("(exit 137, killed by SIGKILL, no output)").contains("killed by SIGKILL"));
    }

    #[test]
    fn command_previews_keep_the_action_after_environment_setup_but_bound_inline_scripts() {
        let command = "export PATH=$HOME/.bun/bin:$HOME/bin:$HOME/.local/go/bin:$HOME/go/bin:$PATH; sleep 3; k3d cluster delete conformance; k3d cluster create conformance --agents 3";
        assert_eq!(preview(command), command);
        assert_eq!(preview("one\ntwo"), "one two");
        use unicode_width::UnicodeWidthStr;
        let long = preview(&format!("echo {}", "日本語".repeat(1000)));
        assert!(long.width() <= 512);
        assert!(long.ends_with('…'));
        assert!(long.chars().count() > 100);
    }

    #[test]
    fn coloured_commands_keep_the_preview_text_and_its_bounds() {
        let syntax = SyntaxPalette::default();
        let text = |spans: &[Span]| spans.iter().map(|s| s.content.as_ref()).collect::<String>();
        let huge = format!("echo {}", "日本語".repeat(1000));
        let many = (0..400)
            .map(|n| format!("echo {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        for command in [huge.as_str(), many.as_str(), "a\nb", "ls -la"] {
            assert_eq!(text(&command_inline(command, &syntax)), preview(command));
        }
        let (first, rows) = command_rows(&huge, &syntax);
        assert_eq!(text(&first), preview(&huge));
        assert!(rows.is_empty());
        let (first, rows) = command_rows(&many, &syntax);
        assert_eq!(text(&first), "echo 0");
        assert_eq!(rows.len(), COMMAND_LINES);
        assert_eq!(rows[COMMAND_LINES - 1].to_string(), "  │ … 388 more lines");
        // Something the grammar cannot colour is still shown as written.
        let (first, _) = command_rows("echo ${", &syntax);
        assert_eq!(text(&first), "echo ${");
    }

    #[test]
    fn a_split_one_liner_keeps_the_colours_it_has_on_one_line() {
        let syntax = SyntaxPalette::default();
        let command = r#"cd "$HOME/src" && cargo build -p bruh-tui 2>&1 | tail -5; git commit -m "a; b" || echo 'failed' & wait # done"#;
        let ranges = oneliner::rows(command).unwrap();
        // Byte by byte, the style each has unsplit.
        let mut unsplit = Vec::new();
        for span in command_inline(command, &syntax) {
            unsplit.extend(std::iter::repeat_n(span.style, span.content.len()));
        }
        assert_eq!(unsplit.len(), command.len());

        let (first, rows) = command_rows(command, &syntax);
        let mut shown = vec![first];
        for row in rows {
            let mut spans = row.spans;
            assert_eq!(spans.remove(0).content, "  │ ");
            shown.push(spans);
        }
        assert_eq!(shown.len(), ranges.len());
        assert_eq!(shown.len(), 5);
        for (spans, range) in shown.iter().zip(&ranges) {
            let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(text, command[range.clone()]);
            let mut at = range.start;
            for span in spans {
                for _ in 0..span.content.len() {
                    assert_eq!(span.style, unsplit[at], "byte {at} of {command:?}");
                    at += 1;
                }
            }
        }
        let style = |row: usize, text: &str| {
            shown[row]
                .iter()
                .find(|s| s.content == text)
                .unwrap_or_else(|| panic!("{text:?} not in {:?}", shown[row]))
                .style
        };
        assert_eq!(style(1, "cargo"), syntax.get("@function"));
        assert_eq!(style(2, "\"a; b\""), syntax.get("@string"));
        assert_eq!(style(2, "||"), syntax.get("@operator"));
        assert_eq!(style(4, "wait"), syntax.get("@function"));
        assert_eq!(style(4, "# done"), syntax.get("@comment"));
        // Separators end their rows, coloured as they are on one line.
        for (row, separator) in [(0, "&&"), (1, ";"), (2, "||"), (3, "&")] {
            let last = shown[row].last().unwrap();
            assert!(last.content.ends_with(separator), "{:?}", shown[row]);
            assert_eq!(last.style, unsplit[ranges[row].end - 1]);
        }
    }

    #[test]
    fn a_split_one_liner_shows_twelve_rows_and_counts_the_rest() {
        let syntax = SyntaxPalette::default();
        let command = (1..=15)
            .map(|n| format!("echo {n}"))
            .collect::<Vec<_>>()
            .join("; ");
        assert!(command.width() > oneliner::SPLIT_COLUMNS);
        let (first, rows) = command_rows(&command, &syntax);
        assert_eq!(
            first.iter().map(|s| s.content.as_ref()).collect::<String>(),
            "echo 1;"
        );
        assert_eq!(rows.len(), COMMAND_LINES);
        assert_eq!(rows[COMMAND_LINES - 2].to_string(), "  │ echo 12;");
        assert_eq!(rows[COMMAND_LINES - 1].to_string(), "  │ … 3 more lines");
        // The single-row form shows it as written.
        let inline: String = command_inline(&command, &syntax)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(inline, command);
    }

    #[test]
    fn a_cd_is_located_against_the_session() {
        let p = places();
        assert!(matches!(p.locate(None), Located::Here));
        assert!(matches!(p.locate(Some("/home/me/project")), Located::Here));
        assert!(matches!(p.locate(Some("/home/me/project/")), Located::Here));
        assert!(matches!(p.locate(Some("~/project")), Located::Here));
        assert!(matches!(p.locate(Some(".")), Located::Here));
        assert!(matches!(p.locate(Some("crates/core")), Located::Below(d) if d == "crates/core"));
        assert!(
            matches!(p.locate(Some("/home/me/other")), Located::Elsewhere(d) if d == "~/other")
        );
        assert!(matches!(p.locate(Some("/etc")), Located::Elsewhere(d) if d == "/etc"));
        assert!(matches!(p.locate(Some("..")), Located::Elsewhere(d) if d == "~"));
    }

    #[test]
    fn neighbouring_reads_of_a_file_and_searches_for_a_pattern_merge() {
        let read = |path: &str, lines: &str| Action::Read {
            path: path.into(),
            lines: Some(lines.into()),
        };
        let search = |path: &str| Action::Search {
            pattern: "p".into(),
            paths: vec![path.into()],
            glob: None,
        };
        assert_eq!(
            merge(&[read("a", "1-5"), read("a", "9-12"), read("b", "1-2")]),
            [read("a", "1-5,9-12"), read("b", "1-2")]
        );
        assert_eq!(
            merge(&[search("x"), search("y")]),
            [Action::Search {
                pattern: "p".into(),
                paths: vec!["x".into(), "y".into()],
                glob: None,
            }]
        );
    }

    #[test]
    fn a_scripts_line_ranges_are_as_few_as_they_are() {
        assert_eq!(tidy_ranges("1-1,2-2,3-3,7-9"), "1-3,7-9");
        assert_eq!(tidy_ranges("5,1-2,3"), "1-3,5");
        assert_eq!(tidy_ranges("1,3,5,7,9"), "1,3,5 +2 ranges");
        assert_eq!(tidy_ranges("1-5,$"), "1-5,$");
    }

    #[test]
    fn long_paths_lose_their_middle() {
        assert_eq!(shorten("src/a.rs", 72), "src/a.rs");
        assert_eq!(
            shorten(
                "fdb-record-layer/core/src/main/java/com/apple/foundationdb/Queue.java",
                42
            ),
            "fdb-record-layer/…/foundationdb/Queue.java"
        );
    }

    #[test]
    fn a_count_is_shown_unless_the_range_says_it() {
        let read = |lines: Option<&str>| Action::Read {
            path: "a".into(),
            lines: lines.map(Into::into),
        };
        assert_eq!(worth_counting(&[read(Some("1-125"))], 125), None);
        assert_eq!(
            worth_counting(&[read(Some("1-240"))], 100).as_deref(),
            Some("100 lines")
        );
        assert_eq!(
            worth_counting(&[read(None)], 84).as_deref(),
            Some("84 lines")
        );
    }

    #[test]
    fn absolute_paths_are_shown_from_the_session_or_home() {
        let p = places();
        assert_eq!(p.path("/home/me/project/src/a.rs"), "src/a.rs");
        assert_eq!(p.path("/home/me/notes.md"), "~/notes.md");
        assert_eq!(p.path("/etc/hosts"), "/etc/hosts");
        assert_eq!(p.path("src/a.rs"), "src/a.rs");
    }
}
