//! Code execution is one exchange: source, returned value, diagnostics, activity.
//! Bounds are display-only; the full literal result remains in the journal.
use bruh_core::tool::CodeExecution;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::command::Places;
use crate::result::Effects;
use crate::syntax::SyntaxPalette;
use crate::view::{TOOL, clip_line, dim};

const SOURCE_LINES: usize = 12;
const RESULT_LINES: usize = 12;
/// Call rows shown, at most this many of them failures.
const CALLS: usize = 8;
const FAILED_CALLS: usize = 3;
const WIDTH: usize = 120;

pub(crate) fn source_from_args(name: &str, args: &str) -> Option<String> {
    if name != "script" {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(args)
        .ok()?
        .get("source")?
        .as_str()
        .map(str::to_owned)
}

/// A script call's text blocks (its `text` argument): one dim row each,
/// `T.name · 12 lines`. The full text stays in the journal and Ctrl-R; what
/// the script wrote from it shows as diffs.
pub(crate) fn text_blocks_from_args(name: &str, args: &str) -> Vec<Line<'static>> {
    if name != "script" {
        return Vec::new();
    }
    let Ok(args) = serde_json::from_str::<serde_json::Value>(args) else {
        return Vec::new();
    };
    let Some(blocks) = args.get("text").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    blocks
        .iter()
        .map(|(name, text)| {
            let text = text.as_str().unwrap_or_default();
            let lines = text.lines().count();
            let row = format!(
                "       T.{name} · {lines} line{}",
                if lines == 1 { "" } else { "s" }
            );
            clip_line(Line::styled(row, dim()), WIDTH)
        })
        .collect()
}

pub(crate) fn source(source: &str, language: &str, palette: &SyntaxPalette) -> Vec<Line<'static>> {
    source_bounded(source, language, SOURCE_LINES, palette)
}

pub(crate) fn source_bounded(
    source: &str,
    language: &str,
    max_lines: usize,
    palette: &SyntaxPalette,
) -> Vec<Line<'static>> {
    let path = match language {
        "typescript" => "script.ts".to_string(),
        "javascript" => "script.js".to_string(),
        other => format!("script.{other}"),
    };
    let shown = source
        .lines()
        .take(max_lines)
        .map(|line| crate::view::clip(line, WIDTH))
        .collect::<Vec<_>>()
        .join("\n");
    let rows = crate::highlight::lines(&path, &shown, palette).unwrap_or_else(|| {
        shown
            .lines()
            .map(|line| vec![Span::raw(line.to_string())])
            .collect()
    });
    let mut out: Vec<_> = rows
        .into_iter()
        .enumerate()
        .map(|(i, spans)| {
            let mut row = vec![Span::styled(format!("    {:>2} │ ", i + 1), dim())];
            row.extend(spans);
            clip_line(Line::from(row), WIDTH)
        })
        .collect();
    if source.lines().count() > max_lines {
        out.push(Line::styled(
            format!("       … {} more lines", source.lines().count() - max_lines),
            dim(),
        ));
    }
    out
}

/// One titled block of literal text, bounded.
fn section(title: &str, text: &str, error: bool) -> Vec<Line<'static>> {
    let style = if error {
        Style::default().fg(Color::Red)
    } else {
        dim()
    };
    let rows = text
        .lines()
        .map(|line| vec![Span::styled(line.to_owned(), style)])
        .collect();
    titled(Line::styled(format!("  ⎿ {title}"), style), rows, style)
}

/// A heading and its rows behind a gutter, the rows bounded.
fn titled(
    heading: Line<'static>,
    rows: Vec<Vec<Span<'static>>>,
    gutter: Style,
) -> Vec<Line<'static>> {
    let total = rows.len();
    let mut out = vec![heading];
    for spans in rows.into_iter().take(RESULT_LINES) {
        let mut row = vec![Span::styled("    │ ", gutter)];
        row.extend(spans);
        out.push(clip_line(Line::from(row), WIDTH));
    }
    if total > RESULT_LINES {
        out.push(Line::styled(
            format!("    … {} more lines", total - RESULT_LINES),
            dim(),
        ));
    }
    out
}

/// A finished script's heading: `• script · 14 calls`, the
/// glyph `✘` when it failed. Its duration and computer are added after the
/// glyph, as for every tool.
pub(crate) fn heading(report: &CodeExecution, is_error: bool) -> Line<'static> {
    let (glyph, colour) = if is_error {
        ("✘", crate::view::ERROR)
    } else {
        ("•", TOOL)
    };
    let mut spans = vec![
        Span::styled(format!("  {glyph} "), Style::default().fg(colour)),
        Span::styled("script", dim()),
    ];
    let total = report.calls.len() + report.omitted.calls;
    if total > 0 {
        spans.push(Span::styled(
            format!(" · {total} call{}", if total == 1 { "" } else { "s" }),
            dim(),
        ));
    }
    Line::from(spans)
}

/// Widest value shown on one row instead of pretty-printed.
const COMPACT_VALUE: usize = 72;

/// JSON on one row with a space after separators: `{ "ok": true, "n": 4 }`.
fn compact_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Array(items) if items.is_empty() => "[]".into(),
        serde_json::Value::Object(fields) if fields.is_empty() => "{}".into(),
        serde_json::Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(compact_json)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        serde_json::Value::Object(fields) => format!(
            "{{ {} }}",
            fields
                .iter()
                .map(|(key, value)| format!(
                    "{}: {}",
                    serde_json::Value::String(key.clone()),
                    compact_json(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        scalar => scalar.to_string(),
    }
}

/// The calls a script made, in order: failures first in line for the rows
/// shown, the rest counted where they were left out.
fn calls(report: &CodeExecution, places: &Places) -> Vec<Line<'static>> {
    let total = report.calls.len() + report.omitted.calls;
    if total == 0 {
        return Vec::new();
    }
    let failed = report.calls.iter().filter(|call| call.is_error).count() + report.omitted.failed;
    let mut heading = vec![Span::styled(
        format!("  ⎿ {total} tool call{}", if total == 1 { "" } else { "s" }),
        dim(),
    )];
    if failed > 0 {
        heading.push(Span::styled(
            format!(" · {failed} failed"),
            Style::default().fg(Color::Red),
        ));
    }
    let mut out = vec![Line::from(heading)];
    // Repeats read as one row each, so the rows go further.
    let runs = crate::view::call_runs(&report.calls, places);
    let firsts: Vec<_> = runs
        .iter()
        .map(|&(start, _)| report.calls[start].clone())
        .collect();
    let shown = bruh_core::fmt::sample_calls(&firsts, CALLS, FAILED_CALLS);
    let skipped = |count: usize| {
        Line::styled(
            format!(
                "    … {count} more call{}",
                if count == 1 { "" } else { "s" }
            ),
            dim(),
        )
    };
    let mut next = 0;
    for run in shown {
        let (start, len) = runs[run];
        if start > next {
            out.push(skipped(start - next));
        }
        out.extend(
            crate::view::call_run_lines(&report.calls[start..start + len], places)
                .into_iter()
                .map(|line| clip_line(line, WIDTH)),
        );
        next = start + len;
    }
    if total > next {
        out.push(skipped(total - next));
    }
    out
}

/// Code execution as it happened: the calls it made, its logs, then its
/// outcome — the returned value, or the error that ended it.
pub(crate) fn diff_stat_styles(syntax: &SyntaxPalette) -> (Style, Style) {
    let added = syntax.get("Added");
    let removed = syntax.get("Removed");
    (
        if added == Style::default() {
            Style::default().fg(Color::Green)
        } else {
            added
        },
        if removed == Style::default() {
            Style::default().fg(Color::Red)
        } else {
            removed
        },
    )
}

pub(crate) fn result_with_syntax(
    report: &CodeExecution,
    effects: &Effects,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    // What its calls amounted to, one row per kind (RFC 0036); a report
    // without activity (none is made or restored without it now) lists
    // its calls.
    let mut out = match &effects.activity {
        Some(_) => crate::activity::rows(report, effects, places, syntax),
        None => calls(report, places),
    };
    let (added_style, removed_style) = diff_stat_styles(syntax);
    // What it did to files, one diff per file, as an edit shows its change.
    for diff in &report.files {
        out.push(Line::from(vec![
            Span::styled("  ⎿ ", dim()),
            Span::styled("✎ ", Style::default().fg(TOOL)),
            Span::styled(
                diff.path.clone().unwrap_or_default(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" +{}", diff.added), added_style),
            Span::styled(format!(" -{}", diff.removed), removed_style),
        ]));
        out.extend(crate::view::presentation_lines(diff, syntax));
    }
    // Logs and the returned value are the model's to read: a row each,
    // whole when they fit on it, the rest in Ctrl-O. The error that ended
    // the script is the reader's too.
    out.extend(logs_row(&report.logs));
    if let Some(returned) = &report.value {
        out.extend(value_row(returned, syntax));
    }
    if let Some(error) = &report.error {
        out.extend(section("Error", error, true));
    }
    out
}

/// `⎿ Logged text` when it is one short line, else how many lines.
fn logs_row(logs: &[String]) -> Option<Line<'static>> {
    if logs.is_empty() {
        return None;
    }
    let text = logs.join("\n");
    let lines = text.lines().count();
    if lines == 0 {
        return None;
    }
    let row = match text.lines().next() {
        Some(line) if lines == 1 && line.chars().count() <= COMPACT_VALUE => {
            format!("  ⎿ Logged {line}")
        }
        _ => format!(
            "  ⎿ Logged {lines} line{}",
            if lines == 1 { "" } else { "s" }
        ),
    };
    Some(clip_line(Line::styled(row, dim()), WIDTH))
}

/// `⎿ Returned { "ok": true }` when it fits on a row, else how many lines
/// it has. A script that returned nothing shows nothing.
fn value_row(value: &serde_json::Value, syntax: &SyntaxPalette) -> Option<Line<'static>> {
    let mut row = vec![Span::styled("  ⎿ Returned ", dim())];
    match value {
        serde_json::Value::Null => return None,
        serde_json::Value::String(text) => match text.lines().count() {
            0 => row.push(Span::styled("\"\"", dim())),
            1 if text.chars().count() <= COMPACT_VALUE => row.push(Span::raw(text.clone())),
            lines => row.push(Span::styled(
                format!("{lines} line{} of text", if lines == 1 { "" } else { "s" }),
                dim(),
            )),
        },
        value => {
            let compact = compact_json(value);
            if compact.chars().count() <= COMPACT_VALUE {
                match crate::highlight::lines("value.json", &compact, syntax)
                    .and_then(|rows| rows.into_iter().next())
                {
                    Some(spans) => row.extend(spans),
                    None => row.push(Span::raw(compact)),
                }
            } else {
                let lines = serde_json::to_string_pretty(value)
                    .unwrap_or_default()
                    .lines()
                    .count();
                row.push(Span::styled(format!("{lines} lines of JSON"), dim()));
            }
        }
    }
    Some(clip_line(Line::from(row), WIDTH))
}

/// `report`'s rows as the host sends it: its activity and effects beside
/// its presentation.
#[cfg(test)]
pub(crate) fn result(report: &CodeExecution, places: &Places) -> Vec<Line<'static>> {
    let sent = crate::result::sent_script(report.clone());
    let Some(bruh_core::tool::ToolPresentation::CodeExecution(read)) =
        crate::result::presentation(&sent)
    else {
        panic!("a script's presentation");
    };
    let effects = crate::result::effects(&sent);
    result_with_syntax(&read, &effects, places, &places.markdown.syntax)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::tool::{ExecutionCall, OmittedCalls};

    fn call(name: &str, arguments: &str, result: &str, is_error: bool) -> ExecutionCall {
        ExecutionCall {
            name: name.into(),
            computer: None,
            arguments: arguments.into(),
            result: result.into(),
            is_error,
            elapsed_ms: Some(12),
            images: 0,
        }
    }

    fn report(calls: Vec<ExecutionCall>) -> CodeExecution {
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
            activity: None,
        }
    }

    fn text(report: &CodeExecution) -> Vec<String> {
        result(report, &Places::default())
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn changed_files_show_as_diffs_after_the_calls() {
        use bruh_core::tool::{Diff, PresentationKind, PresentationLine};
        let line = |kind, text: &str, line| PresentationLine {
            kind,
            text: text.into(),
            line,
        };
        let mut report = report(vec![call(
            "fs.open",
            r#"{"path":"/w/a.ts"}"#,
            "\"ok\"",
            false,
        )]);
        report.files = vec![Diff {
            added: 1,
            removed: 1,
            lines: vec![
                line(PresentationKind::Hunk, "@@ -1,1 +1,1 @@", None),
                line(PresentationKind::Removed, "old", Some(1)),
                line(PresentationKind::Added, "new", Some(1)),
            ],
            path: Some("a.ts".into()),
        }];
        let mut edit = bruh_core::tool::ActivityGroup::new(bruh_core::tool::ActivityKind::Edit);
        edit.calls = 1;
        edit.itemized = vec![0];
        report.activity = Some(bruh_core::tool::ScriptActivity { groups: vec![edit] });
        let lines = text(&report);
        let at = lines
            .iter()
            .position(|l| l.contains("✎ a.ts +1 -1"))
            .expect("a file header");
        assert_eq!(lines[0], "    Edited    a.ts +1 -1", "{lines:#?}");
        assert!(at > 0, "{lines:#?}");
        assert!(lines[at..].iter().any(|l| l.contains("old")), "{lines:#?}");
        assert!(lines[at..].iter().any(|l| l.contains("new")), "{lines:#?}");

        // Full exchange: a heading counting the calls, no source (it is in
        // Ctrl-O), and diff rows carry DiffAdd/DiffDelete tints.
        report.source = (1..=10)
            .map(|n| format!("const line{n} = {n};"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut done = bruh_core::tool::Done::ok("{}");
        done.presentation = Some(bruh_core::tool::ToolPresentation::CodeExecution(Box::new(
            report,
        )));
        let exchange = crate::view::tool_exchange_lines(
            "script",
            r#"{"source":"x"}"#,
            &crate::result::sent(&done),
            &SyntaxPalette::default(),
            &Places::default(),
        );
        let heading = exchange[0].line.to_string();
        assert_eq!(heading, "  • script · 1 call", "{heading}");
        assert!(
            !exchange
                .iter()
                .any(|r| r.line.to_string().contains("const line"))
        );
        assert!(exchange.iter().any(|r| r.line.style.bg.is_some()));
    }

    /// A script with a presentation is its heading and what it did: its
    /// source and text blocks are in Ctrl-O. One without (an old result read
    /// back as text) still shows its source, its text blocks one row each.
    #[test]
    fn text_blocks_are_one_row_each_under_the_source() {
        let args = serde_json::json!({
            "source": "await write('a.md', T.doc);",
            "text": {"doc": "# Title\n\nRun `make`.\n", "one": "x"},
        })
        .to_string();
        let rows = |done: &bruh_core::tool::Done| -> Vec<String> {
            crate::view::tool_exchange_lines(
                "script",
                &args,
                &crate::result::sent(done),
                &SyntaxPalette::default(),
                &Places::default(),
            )
            .iter()
            .map(|row| row.line.to_string())
            .collect()
        };
        let mut done = bruh_core::tool::Done::ok("{}");
        done.presentation = Some(bruh_core::tool::ToolPresentation::CodeExecution(Box::new(
            CodeExecution {
                source: "await write('a.md', T.doc);".into(),
                ..report(Vec::new())
            },
        )));
        assert_eq!(rows(&done), ["  • script"]);
        let rows = rows(&bruh_core::tool::Done::ok("{}"));
        let source = rows
            .iter()
            .position(|row| row.contains("await write"))
            .expect("the source");
        let doc = rows
            .iter()
            .position(|row| row.contains("T.doc · 3 lines"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(source < doc, "{rows:#?}");
        assert!(
            rows.iter().any(|row| row.contains("T.one · 1 line")),
            "{rows:#?}"
        );
        assert!(!rows.iter().any(|row| row.contains("# Title")), "{rows:#?}");
        assert!(text_blocks_from_args("bash", &args).is_empty());
    }

    #[test]
    fn source_is_numbered_highlighted_and_bounded() {
        let code = "const answer: number = 42;\n".repeat(40);
        let lines = source(&code, "typescript", &SyntaxPalette::default());
        assert_eq!(lines.len(), SOURCE_LINES + 1);
        assert!(lines[0].to_string().contains("1 │ const answer"));
        assert!(lines[0].spans.iter().any(|span| span.style.fg.is_some()));
        assert_eq!(lines.last().unwrap().to_string().trim(), "… 28 more lines");
    }

    #[test]
    fn nested_calls_read_like_transcript_calls_one_level_in() {
        let report = report(vec![
            call(
                "calendar.get_holidays",
                // Alphabetical: the order is the same with or without
                // serde_json's `preserve_order`.
                r#"{"end_date":"2026-12-31","start_date":"2026-10-16"}"#,
                r#"{"holidays":[]}"#,
                false,
            ),
            call("bash", r#"{"command":"printf hello"}"#, r#""hello""#, false),
            call(
                "edit",
                r#"{"path":"src/main.rs","old":"a","new":"b"}"#,
                r#""ok""#,
                false,
            ),
            call(
                "read",
                r#"{"path":"/nonexistent/file.txt"}"#,
                "/nonexistent/file.txt: No such file or directory (os error 2)",
                true,
            ),
        ]);
        assert_eq!(
            text(&report),
            [
                "  ⎿ 4 tool calls · 1 failed",
                "    • 12ms calendar.get_holidays end_date=2026-12-31 start_date=2026-10-16",
                "    ❯ 12ms bash printf hello",
                "    ✎ 12ms edit src/main.rs",
                "    ✘ 12ms read /nonexistent/file.txt",
                "      /nonexistent/file.txt: No such file or directory (os error 2)",
            ]
        );
    }

    #[test]
    fn nested_computer_badges_and_legacy_failure_envelopes() {
        let mut failed = call(
            "read",
            r#"{"path":"x"}"#,
            r#"{"text":"[computer: literal]\nmissing","is_error":true}"#,
            true,
        );
        failed.computer = Some("devbox".into());
        failed.elapsed_ms = None;
        let mut report = report(vec![failed]);
        let lines = text(&report);
        assert_eq!(lines[1], "    ✘ ⌁devbox read x");
        assert_eq!(&lines[2..], ["      [computer: literal]", "      missing"]);
        report.calls[0].computer = Some("local".into());
        assert_eq!(text(&report)[1], "    ✘ read x");
    }

    #[test]
    fn a_call_cut_off_by_the_script_ending_is_marked_stopped() {
        let mut unsettled = call(
            "bash",
            r#"{"command":"sleep 100"}"#,
            "[uncertain: operation did not settle before execution ended]",
            true,
        );
        unsettled.elapsed_ms = None;
        let report = report(vec![unsettled]);
        let lines = text(&report);
        assert_eq!(lines[1], "    ⏹ bash sleep 100");
        assert_eq!(lines[2], "      did not finish before the script ended");
    }

    #[test]
    fn calls_then_logs_then_the_outcome() {
        let mut report = report(vec![call("read", r#"{"path":"x"}"#, "missing file", true)]);
        report.value = Some(serde_json::json!({"answer":42}));
        report.logs = vec!["hello".into()];
        report.error = Some("Error: bad\n at script.ts:2:4".into());
        let lines = text(&report);
        let at = |needle: &str| {
            lines
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle}: {lines:#?}"))
        };
        assert!(at("1 tool call · 1 failed") < at("⎿ Logged hello"));
        assert!(at("⎿ Logged hello") < at("⎿ Returned"));
        assert!(at("⎿ Returned") < at("⎿ Error"));
        for expected in ["missing file", "{ \"answer\": 42 }", "script.ts:2:4"] {
            at(expected);
        }
        // JSON is highlighted; a returned null is not shown at all.
        let lines = result(&report, &Places::default());
        let answer = lines
            .iter()
            .find(|l| l.to_string().contains("\"answer\""))
            .unwrap();
        assert!(answer.spans.iter().any(|span| span.style.fg.is_some()));
        report.value = Some(serde_json::Value::Null);
        report.error = None;
        assert!(!text(&report).iter().any(|line| line.contains("Returned")));
    }

    #[test]
    fn long_traces_keep_failures_in_view_and_count_the_rest() {
        let mut calls: Vec<_> = (0..40)
            .map(|i| {
                call(
                    "bash",
                    &format!(r#"{{"command":"echo {i}"}}"#),
                    r#""""#,
                    false,
                )
            })
            .collect();
        calls[23] = call("read", r#"{"path":"gone"}"#, "gone: not found", true);
        let mut report = report(calls);
        report.omitted = OmittedCalls {
            calls: 1500,
            failed: 2,
        };
        let lines = text(&report);
        assert_eq!(lines[0], "  ⎿ 1540 tool calls · 3 failed");
        assert_eq!(lines[1], "    ❯ 12ms bash echo 0");
        assert_eq!(lines[7], "    ❯ 12ms bash echo 6");
        assert_eq!(lines[8], "    … 16 more calls");
        assert_eq!(lines[9], "    ✘ 12ms read gone");
        assert_eq!(lines[10], "      gone: not found");
        assert_eq!(lines[11], "    … 1516 more calls");
        assert_eq!(lines.len(), 12);
    }

    #[test]
    fn repeated_calls_read_as_one_row_and_leave_room_for_the_rest() {
        let mut calls: Vec<_> = (0..20)
            .map(|n| {
                call(
                    "read",
                    &format!(r#"{{"path":"Cargo.toml","offset":{n}}}"#),
                    "ok",
                    false,
                )
            })
            .collect();
        calls.push(call("bash", r#"{"command":"cargo test"}"#, "ok", false));
        // A failure is never folded into the run before it.
        calls.push(call("read", r#"{"path":"Cargo.toml"}"#, "gone", true));
        calls.push(call("read", r#"{"path":"Cargo.toml"}"#, "ok", false));
        let lines = text(&report(calls));
        assert_eq!(
            lines,
            vec![
                "  ⎿ 23 tool calls · 1 failed",
                "    • 240ms read Cargo.toml ×20",
                "    ❯ 12ms bash cargo test",
                "    ✘ 12ms read Cargo.toml",
                "      gone",
                "    • 12ms read Cargo.toml",
            ]
        );
    }

    #[test]
    fn a_small_value_is_one_row_and_a_large_one_is_pretty() {
        let mut small = report(Vec::new());
        // Keys in order whether or not serde_json preserves it.
        small.value = Some(serde_json::json!({"crates": [1, 2], "none": {}, "ok": true}));
        assert_eq!(
            text(&small),
            vec![r#"  ⎿ Returned { "crates": [1, 2], "none": {}, "ok": true }"#]
        );
        let mut large = report(Vec::new());
        large.value = Some(serde_json::json!({"text": "x".repeat(80)}));
        assert_eq!(text(&large), ["  ⎿ Returned 3 lines of JSON"]);
        large.value = Some(serde_json::json!("one\ntwo"));
        large.logs = vec!["a".into(), "b".into()];
        assert_eq!(
            text(&large),
            ["  ⎿ Logged 2 lines", "  ⎿ Returned 2 lines of text"]
        );
        let long = "x".repeat(COMPACT_VALUE + 1);
        large.value = Some(serde_json::Value::String(long.clone()));
        large.logs = vec![long];
        assert_eq!(
            text(&large),
            ["  ⎿ Logged 1 line", "  ⎿ Returned 1 line of text"]
        );
        large.logs = vec![String::new()];
        large.value = None;
        assert!(text(&large).is_empty());
    }
}
