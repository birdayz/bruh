//! Stdout renderer.
//!
//! One of several possible frontends and the dumbest one: it writes events to
//! the terminal in the order they arrive. The ratatui frontend will consume the
//! same event stream without the core knowing the difference.

use bruh_core::batch::Batch;
use bruh_core::event::{Event, EventRx};
use bruh_core::fmt;
use bruh_core::item::{Cost, Item, MessageOrigin, Role};
use bruh_core::tool::{CodeExecution, Done, OutputKind, ResultMetadata, ToolPresentation};
use std::io::Write;

const DIM: &str = "\x1b[2m";
const CYAN: &str = "\x1b[36m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

/// Remote diagnostic bodies are evidence, not terminal escape sequences.
/// Keep newlines/tabs; show other controls visibly. Spill files remain raw.
pub(crate) fn diagnostic_text(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            '\0'..='\u{1f}' => char::from_u32(0x2400 + c as u32).unwrap(),
            '\u{7f}' => '\u{2421}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

#[derive(PartialEq)]
enum Last {
    Nothing,
    Reasoning,
    Text,
    Block,
}

pub struct Renderer {
    last: Last,
    /// This round trip's calls that have not finished.
    batch: Batch,
    /// Parallel requests held until their own result can be printed with them.
    held_tool_starts: Vec<String>,
    show_reasoning: bool,
    /// Turn-scoped, not session-scoped: this renderer is built fresh per turn
    /// and the agent keeps the running total for the whole session.
    pub cost: Cost,
    #[cfg(test)]
    captured: Option<Vec<u8>>,
}

impl Renderer {
    pub fn new(show_reasoning: bool) -> Self {
        Renderer {
            last: Last::Nothing,
            batch: Batch::new(),
            held_tool_starts: Vec::new(),
            show_reasoning,
            cost: Cost::default(),
            #[cfg(test)]
            captured: None,
        }
    }

    #[cfg(test)]
    fn with_capture(show_reasoning: bool) -> Self {
        Renderer {
            captured: Some(Vec::new()),
            ..Self::new(show_reasoning)
        }
    }

    #[cfg(test)]
    fn captured(&self) -> &str {
        std::str::from_utf8(self.captured.as_deref().unwrap_or_default())
            .expect("renderer output is UTF-8")
    }

    fn emit(&mut self, args: std::fmt::Arguments<'_>) {
        #[cfg(test)]
        if let Some(buf) = &mut self.captured {
            let _ = buf.write_fmt(args);
            return;
        }
        print!("{args}");
    }

    fn emit_ln(&mut self, args: std::fmt::Arguments<'_>) {
        #[cfg(test)]
        if let Some(buf) = &mut self.captured {
            let _ = buf.write_fmt(args);
            buf.push(b'\n');
            return;
        }
        println!("{args}");
    }

    fn flush_out(&mut self) {
        #[cfg(test)]
        if self.captured.is_some() {
            return;
        }
        let _ = std::io::stdout().flush();
    }

    /// Flush a completed turn even if a background operation still owns a
    /// sender. Dropping the turn owner (e.g. on interruption) also ends it.
    pub async fn drain_turn(
        &mut self,
        mut rx: EventRx,
        mut ended: tokio::sync::oneshot::Receiver<()>,
    ) {
        loop {
            tokio::select! {
                biased;
                _ = &mut ended => {
                    rx.close();
                    break;
                }
                event = rx.recv() => match event {
                    Some(event) => self.on(event),
                    None => break,
                }
            }
        }
        self.drain(rx).await;
    }

    pub async fn drain(&mut self, mut rx: EventRx) {
        while let Some(ev) = rx.recv().await {
            self.on(ev);
        }
        self.flush_batch();
        self.end_line();
        self.flush_out();
    }

    pub fn print_items(&mut self, items: &[Item]) {
        for item in items {
            match item {
                Item::Message {
                    role: Role::User,
                    text,
                    origin,
                    ..
                } => {
                    self.switch(Last::Block);
                    let sanitized = diagnostic_text(text);
                    for (index, line) in sanitized.lines().enumerate() {
                        let prefix = if *origin == Some(MessageOrigin::Agent) {
                            ""
                        } else if index == 0 {
                            "> "
                        } else {
                            "  "
                        };
                        self.emit_ln(format_args!("{prefix}{line}"));
                    }
                }
                Item::Message {
                    role: Role::Assistant,
                    text,
                    ..
                } => {
                    self.switch(Last::Text);
                    let sanitized = diagnostic_text(text);
                    self.emit(format_args!("{sanitized}"));
                }
                Item::Reasoning { text, .. } if self.show_reasoning => {
                    self.switch(Last::Reasoning);
                    let sanitized = diagnostic_text(text);
                    self.emit(format_args!("{DIM}{sanitized}{RESET}"));
                }
                Item::ToolCall { name, args, .. } => self.print_start(name, args),
                Item::ToolResult {
                    output,
                    is_error,
                    presentation,
                    output_kind,
                    metadata,
                    ..
                } => self.print_output(
                    output,
                    *is_error,
                    presentation.as_ref(),
                    *output_kind,
                    metadata,
                ),
                Item::Reasoning { .. } => {}
            }
        }
        self.end_line();
        self.flush_out();
    }

    fn on(&mut self, ev: Event) {
        match ev {
            Event::ReasoningDelta(d) if self.show_reasoning => {
                self.switch(Last::Reasoning);
                let sanitized = diagnostic_text(&d);
                self.emit(format_args!("{DIM}{sanitized}{RESET}"));
            }
            Event::ReasoningDelta(_) => {}
            // Plain output prints a script's calls once, with its result.
            Event::NestedCall { .. } => {}
            Event::TextDelta(d) => {
                self.switch(Last::Text);
                let sanitized = diagnostic_text(&d);
                self.emit(format_args!("{sanitized}"));
            }
            Event::ToolStart { id, name, args, of } => {
                if of > 1 {
                    self.held_tool_starts.push(id.clone());
                } else {
                    self.print_start(&name, &args);
                }
                self.batch.start(id, name, args);
            }
            Event::ToolEnd {
                id,
                output,
                is_error,
                elapsed,
                presentation,
                output_kind,
                metadata,
            } => {
                self.batch.finish(&id, {
                    let mut done = Done::ok(output);
                    done.is_error = is_error;
                    done.presentation = presentation;
                    done.elapsed = elapsed;
                    done.output_kind = output_kind;
                    done.metadata = *metadata;
                    done
                });
                if let Some(call) = self.batch.take_finished(&id) {
                    if let Some(at) = self
                        .held_tool_starts
                        .iter()
                        .position(|held_id| held_id == &id)
                    {
                        self.held_tool_starts.remove(at);
                        self.print_start(&call.name, &call.args);
                    }
                    let done = call.done.expect("finished tool call has a result");
                    self.print_output(
                        &done.text,
                        done.is_error,
                        done.presentation.as_ref(),
                        done.output_kind,
                        &done.metadata,
                    );
                }
            }
            Event::Usage {
                usage,
                elapsed,
                ttft,
                ..
            } => {
                self.cost.record(usage);
                self.flush_batch();
                self.switch(Last::Block);
                self.emit_ln(format_args!(
                    "{DIM}  {}{RESET}",
                    fmt::step(&usage, elapsed, ttft)
                ));
            }
            Event::AuxiliaryUsage {
                usage,
                elapsed,
                ttft,
            } => {
                self.cost.record_auxiliary(usage);
                self.switch(Last::Block);
                self.emit_ln(format_args!(
                    "{DIM}  auxiliary: {}{RESET}",
                    fmt::step(&usage, elapsed, ttft)
                ));
            }
            // The plain renderer has no status line to put a phase in, and
            // narrating every transition into a pipe would be noise.
            Event::Phase(_)
            | Event::Delivery(_)
            | Event::ActionStarted(_)
            | Event::SettingsChanged(_)
            | Event::SessionNameChanged { .. } => {}
            Event::ActionFinished { result, .. } => {
                use bruh_core::action::Outcome;
                self.switch(Last::Block);
                match result {
                    Ok(Outcome::Effort {
                        settings, options, ..
                    }) => self.emit_ln(format_args!(
                        "effort: {}",
                        diagnostic_text(
                            settings
                                .effort
                                .or(options.default)
                                .as_deref()
                                .unwrap_or("default")
                        )
                    )),
                    Ok(Outcome::Selection(selection)) => self.emit_ln(format_args!(
                        "switched to {}/{}",
                        diagnostic_text(&selection.settings.provider.label()),
                        diagnostic_text(&selection.settings.model)
                    )),
                    Ok(Outcome::Resumed(resumed)) => {
                        self.emit_ln(format_args!(
                            "session {}",
                            diagnostic_text(&resumed.path.display().to_string())
                        ));
                        self.print_items(&resumed.items);
                    }
                    Ok(Outcome::Name(name)) => self.emit_ln(format_args!(
                        "session name: {}",
                        diagnostic_text(name.as_deref().unwrap_or("(unnamed)"))
                    )),
                    Ok(Outcome::Directory(moved)) => self.emit_ln(format_args!(
                        "{DIM}directory {}{RESET}",
                        diagnostic_text(&moved.cwd.display().to_string())
                    )),
                    Ok(Outcome::Compact(bruh_core::CompactionOutcome::Compacted {
                        before,
                        after,
                        introduced,
                    })) => {
                        self.print_items(&introduced);
                        self.emit_ln(format_args!(
                            "{DIM}compacted history: {before} items -> {after}{RESET}"
                        ));
                    }
                    Ok(Outcome::Compact(bruh_core::CompactionOutcome::NothingToCompact)) => {
                        self.emit_ln(format_args!("{DIM}nothing old enough to compact{RESET}"));
                    }
                    Err(error) => self.emit_ln(format_args!(
                        "{RED}error: {}{RESET}",
                        diagnostic_text(&error.to_string())
                    )),
                }
            }
            Event::Task {
                id,
                tool,
                state,
                result,
            } => {
                // Only endings, same as the TUI: `queued` and `running` are
                // bookkeeping about work the user just asked for.
                use bruh_core::task::State;
                if !matches!(state, State::Queued | State::Running) {
                    self.switch(Last::Block);
                    let duration = result
                        .as_ref()
                        .and_then(|done| done.elapsed)
                        .map(|elapsed| format!(" · {}", fmt::tool_duration(elapsed)))
                        .unwrap_or_default();
                    let tool = diagnostic_text(&tool);
                    self.emit_ln(format_args!(
                        "{DIM}task {id} {tool} {state}{duration}{RESET}"
                    ));
                    if let Some(out) = result {
                        if matches!(out.presentation, Some(ToolPresentation::CodeExecution(_))) {
                            self.emit_ln(format_args!(
                                "  {DIM}⎿ Code execution report ready · collect the task to view return, logs and activity{RESET}"
                            ));
                        } else {
                            self.print_output(
                                &out.text,
                                out.is_error,
                                out.presentation.as_ref(),
                                out.output_kind,
                                &out.metadata,
                            );
                        }
                    }
                }
            }
            Event::Retry {
                attempt,
                max_retries,
                delay,
                error,
                ..
            } => {
                self.switch(Last::Block);
                let formatted = diagnostic_text(&fmt::retry(attempt, max_retries, delay, &error));
                self.emit_ln(format_args!("{DIM}{formatted}{RESET}"));
            }
            Event::StopEvaluated {
                source, message, ..
            } => {
                self.switch(Last::Block);
                self.emit_ln(format_args!(
                    "{} check: {}",
                    diagnostic_text(&source),
                    diagnostic_text(&message)
                ));
            }
            Event::Notice { source, message } => {
                self.switch(Last::Block);
                self.emit_ln(format_args!(
                    "{DIM}{}: {}{RESET}",
                    diagnostic_text(&source),
                    diagnostic_text(&message)
                ));
            }
            Event::SessionSwitch(Some(progress)) => {
                if progress.phase == bruh_core::switching::SwitchPhase::Closing
                    && progress.processes + progress.active_agents > 0
                {
                    self.switch(Last::Block);
                    let secs = progress.remaining_ms.div_ceil(1000);
                    self.emit_ln(format_args!(
                        "{DIM}switching to {} — waiting for {} background job(s) ({secs}s){RESET}",
                        diagnostic_text(&progress.target_label),
                        progress.processes + progress.active_agents,
                    ));
                }
            }
            Event::SessionSwitch(None) => {}
            Event::Progress {
                purpose,
                completed,
                total,
            } => {
                self.switch(Last::Block);
                let formatted = diagnostic_text(&fmt::progress(&purpose, completed, total));
                self.emit_ln(format_args!("{DIM}{formatted}{RESET}"));
            }
            Event::Repaired(what) => {
                self.switch(Last::Block);
                self.emit_ln(format_args!(
                    "{DIM}repaired history: {}{RESET}",
                    diagnostic_text(&what)
                ));
            }
            Event::Error(e) => {
                self.flush_batch();
                self.switch(Last::Block);
                self.emit_ln(format_args!("{RED}error: {}{RESET}", diagnostic_text(&e)));
            }
            // Items carry no new information for a live terminal: the deltas
            // already showed them. They matter to a frontend that redraws.
            Event::Item(
                item @ Item::Message {
                    role: Role::User,
                    origin: Some(MessageOrigin::Agent),
                    ..
                },
            ) => self.print_items(&[item]),
            Event::Item(_) | Event::FinalResponse { .. } | Event::TurnEnd => {}
        }
        self.flush_out();
    }

    /// Close calls that will never produce a result. Their inputs were already
    /// printed, and completed outputs must not be repeated.
    fn flush_batch(&mut self) {
        for call in self.batch.drain() {
            if let Some(at) = self
                .held_tool_starts
                .iter()
                .position(|held_id| held_id == &call.id)
            {
                self.held_tool_starts.remove(at);
                self.print_start(&call.name, &call.args);
            }
            if let Some(done) = call.done {
                self.print_output(
                    &done.text,
                    done.is_error,
                    done.presentation.as_ref(),
                    done.output_kind,
                    &done.metadata,
                );
            } else {
                self.switch(Last::Block);
                self.emit_ln(format_args!("  {DIM}⎿ (no result){RESET}"));
            }
        }
    }

    fn print_start(&mut self, name: &str, args: &str) {
        self.switch(Last::Block);
        if name == "script"
            && let Ok(args) = serde_json::from_str::<serde_json::Value>(args)
            && let Some(source) = args.get("source").and_then(|s| s.as_str())
        {
            self.emit_ln(format_args!(
                "{CYAN}●{RESET} script {DIM}TypeScript · {} lines{RESET}",
                source.lines().count()
            ));
            for (index, line) in source.lines().take(12).enumerate() {
                self.emit_ln(format_args!(
                    "{DIM}  {:>2} │ {}{RESET}",
                    index + 1,
                    clip(line, 120)
                ));
            }
            if source.lines().count() > 12 {
                self.emit_ln(format_args!(
                    "{DIM}     … {} more lines{RESET}",
                    source.lines().count() - 12
                ));
            }
            return;
        }
        let summary = summarize(args);
        self.emit_ln(format_args!(
            "{CYAN}●{RESET} {}{}{DIM}{summary}{RESET}",
            tool_name(name, args),
            if summary.is_empty() { "" } else { " " },
        ));
    }

    fn print_output(
        &mut self,
        output: &str,
        is_error: bool,
        presentation: Option<&ToolPresentation>,
        output_kind: OutputKind,
        metadata: &ResultMetadata,
    ) {
        self.switch(Last::Block);
        if let Some(computer) = &metadata.computer {
            self.emit_ln(format_args!(
                "  {DIM}[computer: {}]{RESET}",
                diagnostic_text(computer)
            ));
        }
        for note in &metadata.notes {
            self.emit_ln(format_args!("  {DIM}{}{RESET}", diagnostic_text(note)));
        }
        if let Some(read) = &metadata.read {
            self.emit_ln(format_args!("  {DIM}{}{RESET}", read_range(read)));
        }
        if let Some(ToolPresentation::CodeExecution(report)) = presentation {
            self.emit_ln(format_args!("{}", execution_result(report)));
            return;
        }
        if output_kind != OutputKind::RawText
            && let Ok(receipt) = serde_json::from_str::<serde_json::Value>(output)
            && receipt.get("status").and_then(|status| status.as_str()) == Some("running")
            && let Some(id) = receipt.get("future_id")
        {
            let id = id
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| id.to_string());
            self.emit_ln(format_args!(
                "  {DIM}⎿ Running as task {} · collect when ready{RESET}",
                diagnostic_text(&id)
            ));
            return;
        }
        let colour = if is_error { RED } else { DIM };
        self.emit_ln(format_args!(
            "  {colour}⎿ {}{RESET}",
            first_lines(output, 3)
        ));
    }

    /// Keep a blank line between different kinds of output, and never inside
    /// one stream of deltas.
    fn switch(&mut self, next: Last) {
        if self.last != next {
            self.end_line();
            if self.last != Last::Nothing {
                self.emit_ln(format_args!(""));
            }
        }
        self.last = next;
    }

    fn end_line(&mut self) {
        if matches!(self.last, Last::Reasoning | Last::Text) {
            self.emit_ln(format_args!(""));
        }
        if self.last != Last::Nothing {
            self.last = Last::Block;
        }
    }
}

fn read_range(read: &bruh_core::tool::ReadMetadata) -> String {
    format!(
        "{}: returned bytes {}–{} of selected {}–{} · file {} bytes · starts at line {}",
        if read.truncated {
            "Read truncated"
        } else {
            "Read range"
        },
        read.start_byte,
        read.end_byte,
        read.start_byte,
        read.selected_end_byte,
        read.file_bytes,
        read.start_line,
    )
}

/// Code execution as it happened: the calls it made, its logs, then its
/// outcome. Plain output keeps the call list on purpose: it has no detail
/// view to open, so it prints what the terminal UI keeps behind Ctrl-O.
fn execution_result(report: &CodeExecution) -> String {
    let mut sections = Vec::new();
    let section = |heading: String, text: String| {
        let bounded = text
            .lines()
            .map(|line| clip(line, 120))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{heading}\n    {}", first_lines(&bounded, 12))
    };
    let total = report.calls.len() + report.omitted.calls;
    if total > 0 {
        let failed =
            report.calls.iter().filter(|call| call.is_error).count() + report.omitted.failed;
        let mut heading = format!(
            "  {DIM}⎿ {total} tool call{}{RESET}",
            if total == 1 { "" } else { "s" }
        );
        if failed > 0 {
            heading.push_str(&format!("{RED} · {failed} failed{RESET}"));
        }
        let mut rows = vec![heading];
        let skipped = |count: usize| {
            format!(
                "    {DIM}… {count} more call{}{RESET}",
                if count == 1 { "" } else { "s" }
            )
        };
        let mut next = 0;
        for index in fmt::sample_calls(&report.calls, 8, 3) {
            if index > next {
                rows.push(skipped(index - next));
            }
            rows.extend(nested_call(&report.calls[index]));
            next = index + 1;
        }
        if total > next {
            rows.push(skipped(total - next));
        }
        sections.push(rows.join("\n"));
    }
    if !report.logs.is_empty() {
        sections.push(section(
            format!("  {DIM}⎿ Logs{RESET}"),
            report.logs.join("\n"),
        ));
    }
    match &report.value {
        None | Some(serde_json::Value::Null) => {}
        Some(value) => sections.push(section(
            format!("  {DIM}⎿ Return value{RESET}"),
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| serde_json::to_string_pretty(value).unwrap_or_default()),
        )),
    }
    if let Some(error) = &report.error {
        sections.push(section(format!("  {RED}⎿ Error{RESET}"), error.clone()));
    }
    sections.join("\n")
}

/// One call a script made, as a tool call reads in this transcript.
fn nested_call(call: &bruh_core::tool::ExecutionCall) -> Vec<String> {
    let unsettled = call.is_error && call.result.starts_with("[uncertain:");
    let glyph = match (call.is_error, unsettled) {
        (_, true) => format!("{RED}⏹{RESET}"),
        (true, false) => format!("{RED}✘{RESET}"),
        (false, _) => format!("{CYAN}●{RESET}"),
    };
    let elapsed = call
        .elapsed_ms
        .map(|ms| format!("{} ", fmt::duration(std::time::Duration::from_millis(ms))))
        .unwrap_or_default();
    let computer = call
        .computer
        .as_deref()
        .filter(|computer| *computer != "local")
        .map(|computer| format!("[{}] ", diagnostic_text(computer)))
        .unwrap_or_default();
    let summary = summarize(&call.arguments);
    let mut rows = vec![format!(
        "    {glyph} {DIM}{elapsed}{computer}{RESET}{}{}{DIM}{summary}{RESET}",
        tool_name(&call.name, &call.arguments),
        if summary.is_empty() { "" } else { " " },
    )];
    if unsettled {
        rows.push(format!(
            "      {DIM}did not finish before the script ended{RESET}"
        ));
    } else if call.is_error {
        let text = serde_json::from_str::<serde_json::Value>(&call.result)
            .ok()
            .and_then(|value| {
                value
                    .get("text")
                    .and_then(|t| t.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| call.result.clone());
        rows.extend(
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .take(2)
                .map(|line| format!("      {RED}{}{RESET}", clip(line, 120))),
        );
    }
    rows
}

fn tool_name(name: &str, args: &str) -> String {
    let sudo = serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .is_some_and(|v| v.get("sudo").and_then(|v| v.as_bool()) == Some(true));
    if name == "bash" && sudo {
        "sudo bash".into()
    } else {
        diagnostic_text(name)
    }
}

/// Tool arguments as one short line. The full JSON is in the session file.
fn summarize(args: &str) -> String {
    let v: serde_json::Value = match serde_json::from_str(args) {
        Ok(v) => v,
        Err(_) => return clip(args, 80),
    };
    for key in ["command", "path", "file", "pattern"] {
        if let Some(s) = v.get(key).and_then(|v| v.as_str()) {
            return clip(s, 100);
        }
    }
    match v.as_object() {
        Some(fields) => clip(&fmt::arguments(fields), 100),
        None => clip(args, 80),
    }
}

fn first_lines(s: &str, n: usize) -> String {
    let s = diagnostic_text(s);
    let total = s.lines().count();
    let head: Vec<String> = s
        .lines()
        .take(n)
        .map(|line| bruh_tui::clip_columns(line, 120))
        .collect();
    let mut out = head.join("\n    ");
    if total > n {
        out.push_str(&format!("\n    … {} more lines", total - n));
    }
    if out.trim().is_empty() {
        "(no output)".to_string()
    } else {
        out
    }
}

fn clip(s: &str, n: usize) -> String {
    let s = diagnostic_text(&s.replace('\n', " "));
    if s.chars().count() <= n {
        return s;
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

/// The one line printed when a turn ends.
///
/// `26 steps · 62k ctx · 15k new + 697k cached · 9.6k out`. Every number here
/// was decided by `Cost`; all this does is choose words and drop the terms that
/// are zero. A frontend that starts adding these up is the bug coming back.
pub fn summary(cost: &Cost) -> String {
    fmt::turn(cost)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_lines_bounds_a_giant_compact_json_line() {
        let output = serde_json::json!({"payload": "x".repeat(100_000)}).to_string();
        let shown = first_lines(&output, 3);

        assert_eq!(shown.lines().count(), 1);
        assert_eq!(unicode_width::UnicodeWidthStr::width(shown.as_str()), 120);
        assert!(shown.starts_with(r#"{"payload":""#));
        assert!(shown.ends_with('…'));
        assert!(!shown.contains("Ctrl-R"));
    }

    #[test]
    fn first_lines_bounds_each_line_by_display_columns_and_keeps_line_count() {
        let wide = "界e\u{301}👩‍💻".repeat(10_000);
        let output = format!(
            "short first line\n{wide}\n{}\nfourth\nfifth",
            "y".repeat(10_000)
        );
        let shown = first_lines(&output, 3);
        let lines: Vec<_> = shown.lines().collect();

        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "short first line");
        assert_eq!(
            lines[1],
            format!("    {}界e\u{301}…", "界e\u{301}👩‍💻".repeat(23))
        );
        assert_eq!(lines[2], format!("    {}…", "y".repeat(119)));
        assert_eq!(lines[3], "    … 2 more lines");
        for line in &lines[1..3] {
            assert!(unicode_width::UnicodeWidthStr::width(&line[4..]) <= 120);
        }
        assert!(!shown.contains("Ctrl-R"));
    }

    #[test]
    fn first_lines_preserves_short_output() {
        assert_eq!(
            first_lines("one\ntwo\nthree\n", 3),
            "one\n    two\n    three"
        );
        assert_eq!(first_lines("", 3), "(no output)");
        assert_eq!(first_lines(" \n\t", 3), "(no output)");
        assert_eq!(first_lines(&"x".repeat(120), 3), "x".repeat(120));
    }

    #[test]
    fn diagnostic_bodies_cannot_execute_terminal_controls() {
        let raw = "HTTP 500\n\téchec\x1b[31m\x1b]52;c;payload\x07\u{9b}0m";
        let shown = diagnostic_text(raw);
        assert!(shown.starts_with("HTTP 500\n\téchec"));
        assert!(shown.contains("␛[31m"));
        assert!(shown.contains("␛]52;c;payload␇"));
        assert!(
            !shown
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
        );
    }

    #[test]
    fn read_range_distinguishes_complete_capped_and_selected_reads() {
        let mut read = bruh_core::tool::ReadMetadata {
            path: "a".into(),
            file_bytes: 100_001,
            total_lines: 1,
            start_line: 1,
            start_byte: 0,
            end_byte: 100_001,
            selected_end_byte: 100_001,
            truncated: false,
        };
        assert!(read_range(&read).starts_with("Read range:"));
        read.end_byte = 100_000;
        read.truncated = true;
        assert!(read_range(&read).starts_with("Read truncated:"));
        assert!(read_range(&read).contains("returned bytes 0–100000 of selected 0–100001"));
        read.start_byte = 50;
        read.end_byte = 100;
        read.selected_end_byte = 100;
        read.start_line = 2;
        read.truncated = false;
        let shown = read_range(&read);
        assert!(shown.contains("returned bytes 50–100 of selected 50–100"));
        assert!(shown.contains("file 100001 bytes"));
        assert!(!shown.contains("complete"));
    }

    #[test]
    fn retries_and_transport_fallbacks_close_the_previous_stream() {
        for reasoning in [false, true] {
            for fallback in [false, true] {
                let mut renderer = Renderer::new(true);
                renderer.on(if reasoning {
                    Event::ReasoningDelta("partial reasoning".into())
                } else {
                    Event::TextDelta("partial prose".into())
                });
                assert!(matches!(renderer.last, Last::Text | Last::Reasoning));
                renderer.on(if fallback {
                    Event::Notice {
                        source: "provider_retry".into(),
                        message: "switching transport".into(),
                    }
                } else {
                    Event::Retry {
                        attempt: 1,
                        max_retries: 5,
                        delay: std::time::Duration::from_millis(200),
                        error: "stream interrupted".into(),
                        reset_output: true,
                    }
                });
                assert!(matches!(renderer.last, Last::Block));
                assert_eq!(renderer.cost.steps, 0);
                renderer.on(Event::TextDelta("successful prose".into()));
                assert!(matches!(renderer.last, Last::Text));
            }
        }
    }

    #[test]
    fn an_elevated_bash_call_says_sudo() {
        assert_eq!(
            tool_name("bash", r#"{"command":"echo x","sudo":true}"#),
            "sudo bash"
        );
        assert_eq!(tool_name("bash", r#"{"command":"echo x"}"#), "bash");
    }

    #[test]
    fn renderer_neutralizes_escape_sequences_in_untrusted_text() {
        let payload = "\x1b]52;c;evil\x07\x1b[2A\x1b[2K\r\u{9b}31m";
        let mut renderer = Renderer::with_capture(true);
        renderer.on(Event::ReasoningDelta(format!("reason {payload}")));
        renderer.on(Event::TextDelta(format!("prose {payload}")));
        renderer.on(Event::ToolStart {
            id: "t1".into(),
            name: format!("mcp{payload}"),
            args: serde_json::json!({"command": format!("cmd {payload}")}).to_string(),
            of: 1,
        });
        renderer.on(Event::ToolEnd {
            id: "t1".into(),
            output: format!("out {payload}").into(),
            is_error: false,
            elapsed: None,
            presentation: None,
            output_kind: OutputKind::RawText,
            metadata: Box::new(ResultMetadata {
                computer: Some(format!("box{payload}")),
                notes: vec![format!("note {payload}")],
                ..Default::default()
            }),
        });
        renderer.on(Event::ToolStart {
            id: "t2".into(),
            name: "script".into(),
            args: serde_json::json!({"source": format!("log({payload:?})")}).to_string(),
            of: 1,
        });
        renderer.on(Event::ToolEnd {
            id: "t2".into(),
            output: Default::default(),
            is_error: false,
            elapsed: None,
            presentation: Some(ToolPresentation::CodeExecution(Box::new(CodeExecution {
                language: "typescript".into(),
                source: format!("log({payload:?})"),
                calls: vec![bruh_core::tool::ExecutionCall {
                    name: format!("nested{payload}"),
                    arguments: serde_json::json!({"command": payload}).to_string(),
                    result: format!("err {payload}"),
                    is_error: true,
                    elapsed_ms: None,
                    computer: Some(format!("vm{payload}")),
                    images: 0,
                }],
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
                logs: vec![format!("log {payload}")],
                value: Some(serde_json::json!(format!("ret {payload}"))),
                error: Some(format!("script err {payload}")),
            }))),
            output_kind: OutputKind::Json,
            metadata: Box::default(),
        });
        renderer.on(Event::Notice {
            source: format!("src{payload}"),
            message: format!("msg {payload}"),
        });
        renderer.on(Event::Error(format!("err {payload}")));
        renderer.on(Event::Retry {
            attempt: 1,
            max_retries: 2,
            delay: std::time::Duration::from_millis(10),
            error: format!("retry {payload}"),
            reset_output: false,
        });
        renderer.on(Event::StopEvaluated {
            source: format!("stop{payload}"),
            outcome: bruh_core::stop::StopOutcome::Continued,
            message: format!("why {payload}"),
        });
        renderer.on(Event::Progress {
            purpose: format!("prog{payload}"),
            completed: 1,
            total: 2,
        });
        renderer.on(Event::Repaired(format!("rep{payload}")));
        renderer.print_items(&[
            Item::user(format!("user {payload}")),
            Item::assistant(format!("assistant {payload}")),
            Item::Reasoning {
                text: format!("item reason {payload}"),
                opaque: None,
            },
        ]);
        renderer.end_line();

        let rendered = renderer.captured();
        // Strip only the renderer's own static SGR codes; no escape or control
        // character from untrusted content may survive.
        let without_sgr = rendered
            .replace(DIM, "")
            .replace(CYAN, "")
            .replace(RED, "")
            .replace(RESET, "");
        assert!(
            !without_sgr
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t'),
            "untrusted control survived into plain output: {without_sgr:?}"
        );
        assert!(without_sgr.contains("␛]52;c;evil␇"));
        assert!(without_sgr.contains("␛[2A␛[2K␍\u{fffd}31m"));
    }
}
