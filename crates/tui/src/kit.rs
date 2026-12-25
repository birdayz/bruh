//! Building blocks for other terminal frontends: the full-screen renderers
//! (`--renderer fullscreen-*`) draw the same rows the inline terminal does,
//! in their own chrome. Everything here is a re-export or a thin wrapper over
//! this crate's own rendering; nothing renders twice.

use bruh_core::tool::{CodeExecution, ExecutionCall};
use bruh_proto::pb;
use ratatui::text::Line;

pub use crate::command::Places;
pub use crate::entry::{Kind as EntryKind, Origin, Role, is_human_input, message, origin, role};
pub use crate::output::{LinkRange, OutputRow};
pub use crate::result::{Effects, effects, elapsed, metadata, presentation};
pub use crate::syntax::SyntaxPalette;
pub use crate::tokens::{since as cost_since, timing as step_timing};
pub use crate::view::{
    Activity, MarkdownPalette, Palette, Status, assistant_line, clip_columns, display_input,
    md_line_with_palette, md_lines_with_palette, note, phase, phase_label, pwd, step_usage,
    tool_exchange_lines, turn_footer, wrap_line, wrap_row,
};
pub use crate::view::{ERROR, TOOL, USER, error, startup};

/// The fenced-code highlighter Markdown rendering uses, for a streaming
/// [`bruh_md::Doc`].
pub fn fences() -> &'static dyn bruh_md::Highlighter {
    &crate::highlight::FENCES
}

/// Compile the grammars `items` will need, in the background.
pub fn prewarm<'a>(items: impl IntoIterator<Item = &'a pb::Entry>) {
    crate::highlight::prewarm(items);
}

/// The full-width status bar, as the inline terminal draws it.
pub fn status_line(
    status: &Status,
    activity: Activity,
    pwd: &str,
    width: usize,
    palette: &Palette,
    context_known: bool,
    offline: bool,
) -> Line<'static> {
    crate::view::status_with_context(
        status,
        activity,
        pwd,
        width,
        palette,
        context_known,
        offline,
    )
}

/// A call still running: its heading with spinner frame `frame`, and the
/// rows of its command.
pub fn tool_running(name: &str, args: &str, frame: usize, places: &Places) -> Vec<Line<'static>> {
    crate::view::tool_running(name, args, frame, places)
}

/// A finished script's heading: `• script · 14 calls`.
pub fn script_heading(report: &CodeExecution, is_error: bool) -> Line<'static> {
    crate::execution::heading(report, is_error)
}

/// What a script did (RFC 0036): its activity rows, diffs, logs, value and
/// error.
pub fn script_result(
    report: &CodeExecution,
    effects: &Effects,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    crate::execution::result_with_syntax(report, effects, places, syntax)
}

/// One call a script made, drawn as the transcript draws a call, one level in.
pub fn script_call(call: &ExecutionCall, places: &Places) -> Vec<Line<'static>> {
    crate::view::nested_call_lines(call, places)
}

/// A call from the call log (`ListExecutionCalls`), as an itemized one.
pub fn logged_call(call: &pb::ExecutionCall) -> ExecutionCall {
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

/// A script's source, numbered and highlighted.
pub fn script_source(source: &str, syntax: &SyntaxPalette) -> Vec<Line<'static>> {
    crate::execution::source(source, "typescript", syntax)
}
