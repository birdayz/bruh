//! Ctrl-O: a script's whole trace, kept off the append-only primary screen.
//!
//! The transcript draws a script as what it did (RFC 0036 § The terminal);
//! this is the rest, nothing summarized away: its source and text blocks,
//! every activity row opened to the calls behind it with their arguments and
//! results, the calls past the itemized prefix paged in from the call log,
//! its diffs, logs, returned value and error. The latest script first;
//! ←/→ go to earlier and later ones.
use super::*;
use bruh_core::tool::{CodeExecution, ExecutionCall};
use bruh_proto::pb;
use futures_util::future::BoxFuture;
use ratatui::style::Style;

/// A finished script, as the detail view needs it.
pub(crate) struct ScriptRun {
    /// Its own call id, which its calls are logged under; empty when not
    /// known (a background task's result).
    pub id: String,
    pub report: CodeExecution,
    /// What its calls amounted to and the effects its rows summarize, as the
    /// result carries them beside its report.
    pub effects: crate::result::Effects,
    pub elapsed: Option<Duration>,
    pub is_error: bool,
}

/// A script's run when `result` is a script's: what the detail view keeps
/// of a finished call. `id` is the call id its calls are logged under
/// ([`logged_under`]).
pub(crate) fn run(id: String, result: &pb::ToolResult) -> Option<Arc<ScriptRun>> {
    match crate::result::presentation(result)? {
        bruh_core::tool::ToolPresentation::CodeExecution(report) => Some(Arc::new(ScriptRun {
            id,
            report: *report,
            effects: crate::result::effects(result),
            elapsed: crate::result::elapsed(result),
            is_error: result.is_error,
        })),
        _ => None,
    }
}

/// The call id a result's script calls are logged under: its own when it
/// is a `script` call; none for a `tasks` collect of a background script,
/// whose calls are logged under the call that started it.
pub(crate) fn logged_under(name: &str, id: &str) -> String {
    if name == "script" {
        id.to_owned()
    } else {
        String::new()
    }
}

/// Calls a page asks the call log for.
const PAGE: usize = 200;

/// The calls of the selected script past its itemized prefix, as far as they
/// have been paged in.
#[derive(Default)]
struct Paged {
    calls: Vec<pb::ExecutionCall>,
    loading: bool,
    error: Option<String>,
    /// Bumped on every change, so the laid-out rows know to change.
    revision: u64,
}

fn heading(title: &str) -> Line<'static> {
    Line::styled(title.to_string(), panel::title())
}

fn literal(text: &str, indent: usize, style: Style) -> Vec<Line<'static>> {
    let pad = " ".repeat(indent);
    view::display_input(text)
        .split('\n')
        .map(|line| Line::styled(format!("{pad}{line}"), style))
        .collect()
}

/// A call opened: its row, then its arguments and its result whole.
fn call_lines(call: &ExecutionCall, places: &command::Places) -> Vec<Line<'static>> {
    let mut out = view::nested_call_lines(call, places);
    out.truncate(1);
    let label = |text: &str| Line::styled(format!("        {text}"), view::dim());
    out.push(label("arguments"));
    let arguments = serde_json::from_str::<serde_json::Value>(&call.arguments)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| call.arguments.clone());
    out.extend(literal(&arguments, 10, Style::default()));
    out.push(label(if call.is_error { "error" } else { "result" }));
    if call.result.is_empty() {
        out.push(Line::styled("          (no output)", view::dim()));
    } else {
        let style = if call.is_error {
            Style::default().fg(view::ERROR)
        } else {
            Style::default()
        };
        // A tool's text result is kept as the JSON string it was.
        let text = match serde_json::from_str::<serde_json::Value>(&call.result) {
            Ok(serde_json::Value::String(text)) => text,
            _ => view::failure_text(&call.result),
        };
        out.extend(literal(&text, 10, style));
    }
    out
}

/// A call from the call log, as the rows of the itemized ones draw it.
fn logged(call: &pb::ExecutionCall) -> ExecutionCall {
    ExecutionCall {
        name: call.name.clone(),
        computer: call.computer.clone(),
        arguments: call.arguments.clone(),
        result: call.result.clone(),
        is_error: call.is_error,
        elapsed_ms: call.elapsed_ms,
        images: 0,
    }
}

/// Everything about one script, top to bottom.
fn detail(
    run: &ScriptRun,
    args: &str,
    paged: &Paged,
    places: &command::Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    let report = &run.report;
    let mut out = vec![heading("Source")];
    out.extend(execution::source_bounded(
        &report.source,
        &report.language,
        usize::MAX,
        syntax,
    ));
    if let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(args)
        && let Some(serde_json::Value::Object(blocks)) = fields.get("text")
    {
        for (name, text) in blocks {
            let text = text.as_str().unwrap_or_default();
            out.push(Line::default());
            let lines = text.lines().count();
            out.push(Line::styled(
                format!(
                    "T.{name} · {lines} line{}",
                    if lines == 1 { "" } else { "s" }
                ),
                panel::title(),
            ));
            out.extend(literal(text, 4, Style::default()));
        }
    }
    let total = report.calls.len() + report.omitted.calls;
    let groups: Vec<&pb::ActivityGroup> = activity::groups(&run.effects).collect();
    if !groups.is_empty() {
        out.push(Line::default());
        out.push(heading(&format!(
            "What it did · {total} call{}",
            if total == 1 { "" } else { "s" }
        )));
        for group in groups {
            out.extend(activity::group_rows(
                group,
                report,
                &run.effects,
                places,
                syntax,
            ));
            for &at in &group.itemized {
                if let Some(call) = report.calls.get(at as usize) {
                    out.extend(call_lines(call, places));
                }
            }
            let past = (group.calls as usize).saturating_sub(group.itemized.len());
            if past > 0 {
                out.push(Line::styled(
                    format!(
                        "    … {past} more past the first {} calls, in order below",
                        report.calls.len()
                    ),
                    view::dim(),
                ));
            }
        }
    } else if !report.calls.is_empty() {
        out.push(Line::default());
        out.push(heading(&format!("Calls · {total}")));
        for call in &report.calls {
            out.extend(call_lines(call, places));
        }
    }
    if report.omitted.calls > 0 {
        let first = report.calls.len();
        out.push(Line::default());
        out.push(heading(&format!(
            "Calls {}–{total}, from the call log",
            first + 1
        )));
        for call in &paged.calls {
            let mut lines = call_lines(&logged(call), places);
            if call.bare {
                lines.truncate(1);
                lines.push(Line::styled(
                    "        recorded without its arguments and result: the call log was full",
                    view::dim(),
                ));
            }
            if let Some(row) = lines.first_mut() {
                row.spans.push(Span::styled(
                    format!(" · #{}", call.ordinal + 1),
                    view::dim(),
                ));
            }
            out.extend(lines);
        }
        let left = report.omitted.calls.saturating_sub(paged.calls.len());
        if paged.loading {
            out.push(Line::styled("    loading…", view::dim()));
        } else if let Some(error) = &paged.error {
            out.push(Line::styled(
                format!("    Could not load the remaining calls: {error}"),
                Style::default().fg(view::ERROR),
            ));
        } else if left > 0 && run.id.is_empty() {
            out.push(Line::styled(
                format!(
                    "    {left} more call{} · a background task's calls are not paged here",
                    if left == 1 { "" } else { "s" }
                ),
                view::dim(),
            ));
        } else if left > 0 {
            out.push(Line::styled(
                format!(
                    "    {left} more call{} · m loads the next {}",
                    if left == 1 { "" } else { "s" },
                    left.min(PAGE)
                ),
                Style::default().fg(panel::ACCENT),
            ));
        }
    }
    if !report.files.is_empty() {
        out.push(Line::default());
        out.push(heading("Changes"));
        let (added, removed) = execution::diff_stat_styles(syntax);
        for diff in &report.files {
            out.push(Line::from(vec![
                Span::styled("✎ ", Style::default().fg(view::TOOL)),
                Span::raw(diff.path.clone().unwrap_or_default()),
                Span::styled(format!(" +{}", diff.added), added),
                Span::styled(format!(" -{}", diff.removed), removed),
            ]));
            out.extend(view::presentation_lines(diff, syntax));
        }
    }
    if !report.logs.is_empty() {
        out.push(Line::default());
        out.push(heading("Logs"));
        out.extend(literal(&report.logs.join("\n"), 2, Style::default()));
    }
    if let Some(value) = report.value.as_ref().filter(|value| !value.is_null()) {
        out.push(Line::default());
        out.push(heading("Returned"));
        let text = match value {
            serde_json::Value::String(text) => text.clone(),
            value => serde_json::to_string_pretty(value).unwrap_or_default(),
        };
        out.extend(literal(&text, 2, Style::default()));
    }
    if let Some(error) = &report.error {
        out.push(Line::default());
        out.push(heading("Error"));
        out.extend(literal(error, 2, Style::default().fg(view::ERROR)));
    }
    out
}

/// The scripts among a transcript's outputs, oldest first.
fn scripts(outputs: &[Arc<outputs::Output>]) -> Vec<Arc<outputs::Output>> {
    outputs
        .iter()
        .filter(|output| output.script.is_some())
        .cloned()
        .collect()
}

struct Viewer {
    selected: usize,
    offset: usize,
    paged: Paged,
    /// What the rows were laid out from: the script, the width, the page.
    source: Option<(Arc<outputs::Output>, usize, u64)>,
    rows: Vec<Line<'static>>,
}

impl Default for Viewer {
    fn default() -> Self {
        Self {
            selected: usize::MAX,
            offset: 0,
            paged: Paged::default(),
            source: None,
            rows: Vec::new(),
        }
    }
}

impl Viewer {
    fn render(
        &mut self,
        frame: &mut ratatui::Frame,
        scripts: &[Arc<outputs::Output>],
        places: &command::Places,
        syntax: &SyntaxPalette,
    ) -> usize {
        self.selected = self.selected.min(scripts.len().saturating_sub(1));
        let output = scripts.get(self.selected);
        let subtitle = output
            .and_then(|output| output.script.as_ref())
            .map_or_else(String::new, |run| {
                let total = run.report.calls.len() + run.report.omitted.calls;
                let mut parts = vec![
                    format!("{} / {}", self.selected + 1, scripts.len()),
                    if run.is_error {
                        "✘ failed"
                    } else {
                        "✔ done"
                    }
                    .to_string(),
                ];
                if let Some(elapsed) = run.elapsed {
                    parts.push(bruh_core::fmt::duration(elapsed));
                }
                parts.push(format!("{total} call{}", if total == 1 { "" } else { "s" }));
                panel::fit(&parts.join(" · "), frame.area().width)
            });
        let more = output
            .and_then(|output| output.script.as_ref())
            .is_some_and(|run| {
                !run.id.is_empty() && run.report.omitted.calls > self.paged.calls.len()
            });
        let mut hints = vec![("←/→", "script"), ("↑/↓ PgUp/PgDn", "scroll")];
        if more {
            hints.push(("m", "more calls"));
        }
        hints.push(("Esc/q/Ctrl-O", "close"));
        let area = panel::shell(frame, "Script detail", subtitle, panel::hints(&hints));
        let width = usize::from(area.width).max(1);
        let fresh = match (&self.source, output) {
            (Some((old, w, revision)), Some(new)) => {
                Arc::ptr_eq(old, new) && *w == width && *revision == self.paged.revision
            }
            (None, None) => !self.rows.is_empty(),
            _ => false,
        };
        if !fresh {
            self.rows = match output {
                Some(output) => {
                    let run = output.script.as_ref().expect("only scripts are listed");
                    detail(run, &output.args, &self.paged, places, syntax)
                        .into_iter()
                        .flat_map(|line| view::wrap_line(line, width))
                        .collect()
                }
                None => vec![view::note("No finished scripts.")],
            };
            self.source = output.map(|output| (output.clone(), width, self.paged.revision));
        }
        let height = usize::from(area.height);
        self.offset = self.offset.min(self.rows.len().saturating_sub(height));
        frame.render_widget(
            Paragraph::new(
                self.rows
                    .iter()
                    .skip(self.offset)
                    .take(height)
                    .cloned()
                    .collect::<Vec<_>>(),
            ),
            area,
        );
        height.max(1)
    }

    /// Another script: its own trace, from its top.
    fn select(&mut self, selected: usize) {
        if selected != self.selected {
            self.selected = selected;
            self.offset = 0;
            let revision = self.paged.revision + 1;
            self.paged = Paged {
                revision,
                ..Paged::default()
            };
        }
    }

    /// What a key does: close, ask for more calls, or move.
    fn key(&mut self, key: KeyEvent, page: usize, count: usize) -> Step {
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('o' | 'c')))
        {
            return Step::Close;
        }
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => self.select(self.selected.saturating_sub(1)),
            KeyCode::Right | KeyCode::Char('l') => {
                self.select(self.selected.saturating_add(1).min(count.saturating_sub(1)));
            }
            KeyCode::Up | KeyCode::Char('k') => self.offset = self.offset.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.offset = self.offset.saturating_add(1),
            KeyCode::PageUp => self.offset = self.offset.saturating_sub(page),
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.offset = self.offset.saturating_add(page)
            }
            KeyCode::Home | KeyCode::Char('g') => self.offset = 0,
            KeyCode::End | KeyCode::Char('G') => self.offset = usize::MAX,
            KeyCode::Char('m') => return Step::More,
            _ => {}
        }
        Step::Stay
    }

    fn loaded(&mut self, page: Result<pb::ListExecutionCallsResponse>) {
        self.paged.loading = false;
        self.paged.revision += 1;
        match page {
            Ok(page) => {
                if page.calls.is_empty() {
                    self.paged.error = Some("the call log has no more of its calls".into());
                }
                self.paged.calls.extend(page.calls);
            }
            Err(error) => self.paged.error = Some(format!("{error:#}")),
        }
    }
}

enum Step {
    Stay,
    More,
    Close,
}

impl Ui {
    /// Where this transcript's script calls are paged from, and the request
    /// for the next page of `run`'s.
    fn call_page(
        &self,
        run: &ScriptRun,
        offset: usize,
    ) -> Result<BoxFuture<'static, Result<pb::ListExecutionCallsResponse>>, &'static str> {
        if run.id.is_empty() {
            return Err("a background task's calls are not paged here");
        }
        // The terminal's connection always pages them.
        let calls: Arc<dyn link::ExecutionCalls> = match &self.opts.execution_calls {
            Some(calls) => calls.clone(),
            None => return Err("this terminal pages no calls"),
        };
        let agent = self.viewing.as_ref().map(|view| view.name.clone());
        let journal = match &agent {
            Some(name) => self
                .opts
                .agents
                .as_ref()
                .and_then(|agents| agents.entry(name))
                .and_then(|entry| entry.journal)
                .filter(|journal| !journal.is_empty())
                .map(std::path::PathBuf::from),
            None => self.inbox.session_path(),
        };
        Ok(calls.page(link::CallsRequest {
            agent,
            journal,
            call_id: run.id.clone(),
            offset: run.report.calls.len() + offset,
            limit: PAGE,
            expected_total: run.report.calls.len() + run.report.omitted.calls,
        }))
    }

    pub(super) async fn show_scripts(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
    ) -> Result<()> {
        // History restored without being laid out still has its outputs.
        let mut earlier = self.transcript.take_outputs();
        if !earlier.is_empty() {
            earlier.append(&mut self.tool_transcript.outputs);
            self.tool_transcript.outputs = earlier;
        }
        {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let mut viewer = Viewer::default();
            let mut fetch: Option<BoxFuture<'static, Result<pb::ListExecutionCallsResponse>>> =
                None;
            let mut changes = self.opts.agents.as_ref().map(|agents| agents.subscribe());
            self.refresh_view(width);
            loop {
                let mut page = 1;
                let listed = scripts(self.viewed_outputs());
                let places = self
                    .viewing
                    .as_ref()
                    .map_or(&self.tool_transcript, |view| &view.tools)
                    .places()
                    .clone();
                let syntax = places.markdown.syntax.clone();
                paint_panel(&mut term, |frame| {
                    page = viewer.render(frame, &listed, &places, &syntax);
                })?;
                let event = tokio::select! {
                    wake = self.panel_wake(keys, width) => match wake? {
                        PanelWake::Terminal(event) => event,
                        PanelWake::Turn => continue,
                    },
                    Some(()) = agent_news(&mut changes) => {
                        self.refresh_view(width);
                        continue;
                    }
                    page = async { fetch.as_mut().expect("guarded").await }, if fetch.is_some() => {
                        fetch = None;
                        viewer.loaded(page);
                        continue;
                    }
                };
                let key = match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => key,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break,
                };
                let before = viewer.selected;
                let step = viewer.key(key, page, listed.len());
                if viewer.selected != before {
                    // A page on its way is the other script's.
                    fetch = None;
                }
                match step {
                    Step::Close => break,
                    Step::Stay => {}
                    Step::More => {
                        let run = listed
                            .get(viewer.selected)
                            .and_then(|output| output.script.as_ref());
                        if let Some(run) = run
                            && fetch.is_none()
                            && viewer.paged.error.is_none()
                            && run.report.omitted.calls > viewer.paged.calls.len()
                        {
                            match self.call_page(run, viewer.paged.calls.len()) {
                                Ok(next) => {
                                    fetch = Some(next);
                                    viewer.paged.loading = true;
                                }
                                Err(why) => viewer.paged.error = Some(why.into()),
                            }
                            viewer.paged.revision += 1;
                        }
                    }
                }
            }
        }
        self.refit_with_keys(screen, keys).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::entries;
    use bruh_core::tool::{ActivityGroup, ActivityKind, ScriptActivity};

    /// A call the call log sent, read but not opened by the host.
    fn sent_call(ordinal: u32, arguments: &str, result: &str) -> pb::ExecutionCall {
        pb::ExecutionCall {
            name: "read".into(),
            arguments: arguments.into(),
            result: result.into(),
            ordinal,
            ..Default::default()
        }
    }
    use ratatui::backend::TestBackend;

    fn call(n: usize) -> ExecutionCall {
        ExecutionCall {
            name: "bash".into(),
            computer: None,
            arguments: format!(r#"{{"command":"echo {n}"}}"#),
            result: format!(r#"{{"exitCode":0,"stdout":"out-{n}"}}"#),
            is_error: false,
            elapsed_ms: None,
            images: 0,
        }
    }

    fn output(id: &str, source: &str, calls: usize, omitted: usize) -> Arc<outputs::Output> {
        let mut group = ActivityGroup::new(ActivityKind::Command);
        group.calls = calls + omitted;
        group.itemized = (0..calls).collect();
        let report = CodeExecution {
            language: "typescript".into(),
            source: source.into(),
            value: Some(serde_json::json!({"ok": true})),
            logs: vec!["a log line".into()],
            error: None,
            calls: (0..calls).map(call).collect(),
            omitted: bruh_core::tool::OmittedCalls {
                calls: omitted,
                failed: 0,
            },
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
            activity: Some(ScriptActivity {
                groups: vec![group],
            }),
        };
        Arc::new(outputs::Output {
            name: "script".into(),
            args: serde_json::json!({"source": source, "text": {"doc": "block text"}}).to_string(),
            text: String::new(),
            is_error: false,
            // As the host sends it: its activity beside the report.
            script: Some({
                let mut done = bruh_core::tool::Done::ok("");
                done.presentation = Some(bruh_core::tool::ToolPresentation::CodeExecution(
                    Box::new(report),
                ));
                done.elapsed = Some(Duration::from_millis(1200));
                run(id.into(), &crate::result::sent(&done)).expect("a script")
            }),
        })
    }

    fn screen(viewer: &mut Viewer, scripts: &[Arc<outputs::Output>]) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 60)).unwrap();
        terminal
            .draw(|frame| {
                viewer.render(
                    frame,
                    scripts,
                    &command::Places::default(),
                    &SyntaxPalette::default(),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Everything is there: source, text blocks, each call with its
    /// arguments and result, logs and the returned value.
    #[test]
    fn the_detail_holds_everything_the_rows_summarize() {
        let scripts = vec![output("a", "await bash`echo 0`;", 2, 0)];
        let shown = screen(&mut Viewer::default(), &scripts);
        for expected in [
            "Script detail",
            "1 / 1 · ✔ done · 1.2s · 2 calls",
            "1 │ await bash`echo 0`;",
            "T.doc · 1 line",
            "block text",
            "What it did · 2 calls",
            "Ran       2 commands",
            "❯ bash echo 1",
            "\"command\": \"echo 1\"",
            "out-1",
            "Logs",
            "a log line",
            "Returned",
            "\"ok\": true",
        ] {
            assert!(shown.contains(expected), "missing {expected}:\n{shown}");
        }
        assert!(!shown.contains("more calls"), "{shown}");
    }

    /// Calls past the itemized prefix are promised, then paged in, each
    /// numbered among all the script's calls.
    #[test]
    fn calls_past_the_prefix_page_in_from_the_call_log() {
        let scripts = vec![output("a", "x", 1, 3)];
        let mut viewer = Viewer::default();
        let shown = screen(&mut viewer, &scripts);
        assert!(shown.contains("Calls 2–4, from the call log"), "{shown}");
        assert!(
            shown.contains("3 more calls · m loads the next 3"),
            "{shown}"
        );
        assert!(shown.contains("m more calls"), "{shown}");
        assert!(matches!(
            viewer.key(KeyCode::Char('m').into(), 10, 1),
            Step::More
        ));
        viewer.paged.loading = true;
        viewer.paged.revision += 1;
        assert!(screen(&mut viewer, &scripts).contains("loading…"));
        let logged = |ordinal: u32| sent_call(ordinal, r#"{"path":"z"}"#, "\"zzz\"");
        let bare = pb::ExecutionCall {
            bare: true,
            arguments_bytes: Some(12),
            result_bytes: Some(5),
            ..sent_call(3, "", "")
        };
        viewer.loaded(Ok(pb::ListExecutionCallsResponse {
            calls: (1..3).map(logged).chain([bare]).collect(),
            total: 3,
            unrecorded: 0,
            ..Default::default()
        }));
        let shown = screen(&mut viewer, &scripts);
        assert!(shown.contains("• read z · #3"), "{shown}");
        assert!(
            shown.contains("recorded without its arguments and result: the call log was full"),
            "{shown}"
        );
        assert!(!shown.contains("m loads"), "{shown}");
        // A page that fails says why, where the calls would be.
        viewer.paged = Paged::default();
        viewer.loaded(Err(anyhow::anyhow!("no log here")));
        assert!(
            screen(&mut viewer, &scripts)
                .contains("Could not load the remaining calls: no log here")
        );
    }

    /// A collected background script's calls are logged under the call
    /// that started it, not the `tasks` call: nothing to page by.
    #[test]
    fn only_a_script_calls_own_id_pages_its_calls() {
        assert_eq!(logged_under("script", "c1"), "c1");
        assert_eq!(logged_under("tasks", "c2"), "");
        // Through the transcript's outputs, as Ctrl-O lists them.
        let report = output("x", "y", 1, 3)
            .script
            .as_ref()
            .unwrap()
            .report
            .clone();
        let presentation = bruh_core::tool::ToolPresentation::CodeExecution(Box::new(report));
        let items: Vec<bruh_core::Item> = [("s", "script"), ("t", "tasks")]
            .into_iter()
            .flat_map(|(id, name)| {
                [
                    bruh_core::Item::ToolCall {
                        id: id.into(),
                        name: name.into(),
                        args: "{}".into(),
                        opaque: None,
                    },
                    bruh_core::Item::ToolResult {
                        id: id.into(),
                        output: String::new(),
                        is_error: false,
                        presentation: Some(presentation.clone()),
                        output_kind: Default::default(),
                        metadata: Default::default(),
                        synthetic: None,
                        elapsed: None,
                        images: Vec::new(),
                    },
                ]
            })
            .collect();
        let ids: Vec<String> = view::tool_outputs(&entries(&items))
            .iter()
            .map(|output| output.script.as_ref().unwrap().id.clone())
            .collect();
        assert_eq!(ids, ["s", ""]);
        // A collected background script says why it is not paged, and
        // offers no key for it.
        let mut background = output("", "z", 1, 3);
        Arc::get_mut(&mut background).unwrap().name = "tasks".into();
        let shown = screen(&mut Viewer::default(), &[background]);
        assert!(
            shown.contains("3 more calls · a background task's calls are not paged here"),
            "{shown}"
        );
        assert!(!shown.contains("m more calls"), "{shown}");
    }

    /// The latest script first; ←/→ move between them, each from its top,
    /// with nothing paged in for another script.
    #[test]
    fn arrows_move_between_scripts_and_close_keys_close() {
        let scripts = vec![output("a", "first()", 1, 0), output("b", "second()", 1, 5)];
        let mut viewer = Viewer::default();
        assert!(screen(&mut viewer, &scripts).contains("second()"));
        assert_eq!(viewer.selected, 1);
        viewer.paged.calls.push(sent_call(1, "{}", ""));
        viewer.offset = 3;
        viewer.key(KeyCode::Left.into(), 10, 2);
        assert_eq!((viewer.selected, viewer.offset), (0, 0));
        assert!(viewer.paged.calls.is_empty());
        assert!(screen(&mut viewer, &scripts).contains("first()"));
        for close in [
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            KeyCode::Esc.into(),
            KeyCode::Char('q').into(),
        ] {
            assert!(matches!(viewer.key(close, 10, 2), Step::Close));
        }
        assert!(screen(&mut Viewer::default(), &[]).contains("No finished scripts."));
        let mut ui = crate::tests::ui(false);
        ui.input.insert_str("keep this draft");
        let open = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(matches!(ui.key(open), Action::Scripts));
        assert_eq!(ui.input.text(), "keep this draft");
        assert!(matches!(Ui::command(":scripts"), Action::Scripts));
        let live = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert!(matches!(ui.key(live), Action::Live));
    }
}
