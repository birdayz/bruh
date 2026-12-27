use crate::ScriptError;
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_sourcemap::SourceMap;
use oxc_span::SourceType;
use oxc_transformer::{TransformOptions, Transformer};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Policy {
    errors: Vec<&'static str>,
}
/// Built-in modules besides Node's public built-ins.
const MODULES: [&str; 1] = ["bruh"];

impl Policy {
    fn check_module(&mut self, module: &str) {
        let local = module.starts_with("./")
            || module.starts_with("../")
            || module.starts_with('/')
            || crate::modules::file_specifier(module);
        if !local && !MODULES.contains(&module) && crate::realm::public_id(module).is_none() {
            self.errors.push(
                "Only imports from explicit local paths, bruh and Node's built-in modules are supported",
            );
        }
    }
}

impl<'a> Visit<'a> for Policy {
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        self.check_module(it.source.value.as_str());
        walk::walk_import_declaration(self, it);
    }
    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        self.check_module(it.source.value.as_str());
        walk::walk_export_all_declaration(self, it);
    }
    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        self.check_module(it.source.value.as_str());
        walk::walk_export_from_declaration(self, it);
    }
    fn visit_decorator(&mut self, _: &Decorator<'a>) {
        self.errors.push("Decorators are unsupported");
    }
    fn visit_ts_import_equals_declaration(&mut self, _: &TSImportEqualsDeclaration<'a>) {
        self.errors.push("TypeScript import equals is unsupported");
    }
    fn visit_ts_export_assignment(&mut self, _: &TSExportAssignment<'a>) {
        self.errors
            .push("TypeScript export assignment is unsupported");
    }
}
pub struct Transpiled {
    pub code: String,
    pub map: SourceMap<'static>,
    /// Columns added before the authored first line; see [`top_level_return`].
    pub line_one_shift: u32,
}

/// Finds a `return` outside every function.
#[derive(Default)]
struct TopLevelReturn {
    depth: usize,
    found: bool,
}
impl<'a> Visit<'a> for TopLevelReturn {
    fn visit_function(&mut self, it: &Function<'a>, flags: oxc_semantic::ScopeFlags) {
        self.depth += 1;
        walk::walk_function(self, it, flags);
        self.depth -= 1;
    }
    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        self.depth += 1;
        walk::walk_arrow_function_expression(self, it);
        self.depth -= 1;
    }
    fn visit_return_statement(&mut self, it: &ReturnStatement<'a>) {
        self.found |= self.depth == 0;
        walk::walk_return_statement(self, it);
    }
}

const RETURN_PREFIX: &str = "export default await (async () => {";

/// A script that returns at the top level, as code in many other hosts does,
/// returns its result: the body runs in an async function whose value is the
/// default export. Imports are hoisted, so moving them after the body changes
/// nothing, and the body keeps its line numbers. `None` when nothing returns.
fn top_level_return(
    source: &str,
    written: Option<Written<'_>>,
) -> Result<Option<(String, u32)>, ScriptError> {
    let allocator = Allocator::default();
    let options = oxc_parser::ParseOptions {
        allow_return_outside_function: true,
        ..Default::default()
    };
    let parsed = Parser::new(&allocator, source, SourceType::ts())
        .with_options(options)
        .parse();
    if !parsed.diagnostics.is_empty() {
        return Err(parse_error(
            source,
            "script.ts",
            &parsed.diagnostics,
            Origin::Entry,
            written,
        ));
    }
    let mut finder = TopLevelReturn::default();
    finder.visit_program(&parsed.program);
    if !finder.found {
        return Ok(None);
    }
    // Diagnose authored code before adding a wrapper or moving imports. In
    // particular, first-line redeclarations must not point into RETURN_PREFIX.
    let semantic = SemanticBuilder::new()
        .with_enum_eval(true)
        .build(&parsed.program);
    if !semantic.diagnostics.is_empty() {
        return Err(diagnostics_error(
            semantic
                .diagnostics
                .iter()
                .map(|e| render(e, source, written)),
        ));
    }
    let mut body: Vec<u8> = source.as_bytes().to_vec();
    if let Some(hashbang) = &parsed.program.hashbang {
        blank_statement(
            &mut body,
            hashbang.span.start as usize,
            hashbang.span.end as usize,
        );
    }
    let mut imports = Vec::new();
    for statement in &parsed.program.body {
        match statement {
            Statement::ImportDeclaration(import) => {
                let (start, end) = (import.span.start as usize, import.span.end as usize);
                imports.push(&source[start..end]);
                blank_statement(&mut body, start, end);
            }
            statement if statement.is_module_declaration() => {
                return Err(ScriptError(
                    "A top-level return is the script's result; it cannot be combined with export statements".into(),
                ));
            }
            _ => {}
        }
    }
    let body = String::from_utf8(body).expect("blanking statements keeps UTF-8 valid");
    let wrapped = format!("{RETURN_PREFIX}{body}\n}})();\n{}\n", imports.join("\n"));
    Ok(Some((wrapped, RETURN_PREFIX.len() as u32)))
}

/// Blank moved imports/hashbangs without changing byte offsets, UTF-16 source
/// columns, or any ECMAScript line terminator. One ASCII space per UTF-8 byte
/// would move columns after Unicode import bindings on the same authored line.
fn blank_statement(body: &mut [u8], start: usize, end: usize) {
    let text = std::str::from_utf8(&body[start..end]).expect("statement boundaries are UTF-8");
    let mut blank = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => blank.push(c),
            _ => blank.push_str(match c.len_utf8() {
                1 => " ",
                2 => "\u{a0}",
                3 => "\u{3000}",
                4 => "\u{a0}\u{a0}",
                _ => unreachable!(),
            }),
        }
    }
    body[start..end].copy_from_slice(blank.as_bytes());
}

/// Undo [`top_level_return`]'s first-line offset in mapped locations.
pub fn shift_line_one(error: ScriptError, shift: u32) -> ScriptError {
    if shift == 0 {
        return error;
    }
    let mut out = String::with_capacity(error.0.len());
    let mut rest = error.0.as_str();
    while let Some(index) = rest.find("script.ts:1:") {
        let (before, candidate) = rest.split_at(index);
        out.push_str(before);
        let after = &candidate["script.ts:1:".len()..];
        let location = stack_location(&candidate["script.ts:".len()..]);
        if location_start(&error.0[..error.0.len() - rest.len() + index])
            && let Some((_, column, consumed)) = location
        {
            out.push_str("script.ts:1:");
            out.push_str(&(column + 1).saturating_sub(shift).max(1).to_string());
            rest = &candidate["script.ts:".len() + consumed..];
        } else {
            out.push_str("script.ts:1:");
            rest = after;
        }
    }
    out.push_str(rest);
    ScriptError(out)
}

type Entries = VecDeque<(String, Arc<Transpiled>)>;

#[cfg(test)]
pub(crate) const CACHE_TEST_SOURCE: &str =
    "globalThis.hits = (globalThis.hits ?? 0) + 1; return globalThis.hits;";
#[cfg(test)]
pub(crate) static CACHE_TEST_TRANSPILES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Keep a few small successful entry transforms, not runtime state. A hit is
/// exact source text, never an import whose contents or path could have changed.

pub(crate) fn transpile_cached(source: &str) -> Result<Arc<Transpiled>, ScriptError> {
    static CACHE: Mutex<Entries> = Mutex::new(VecDeque::new());
    // Other concurrent tests must not evict the runtime-ownership fixture
    // between its two executions. It runs the same artifact path.
    #[cfg(test)]
    if source == CACHE_TEST_SOURCE {
        static TEST_CACHE: Mutex<Entries> = Mutex::new(VecDeque::new());
        return entry_artifact(&TEST_CACHE, source);
    }
    entry_artifact(&CACHE, source)
}

fn entry_artifact(cache: &Mutex<Entries>, source: &str) -> Result<Arc<Transpiled>, ScriptError> {
    const MAX_ENTRIES: usize = 8;
    const MAX_SOURCE_BYTES: usize = 16 * 1024;
    const MAX_CODE_BYTES: usize = 64 * 1024;

    if source.len() > MAX_SOURCE_BYTES {
        return transpile(source).map(Arc::new);
    }
    {
        let mut cache = cache.lock().unwrap();
        if let Some(at) = cache.iter().position(|(key, _)| key == source) {
            let entry = cache.remove(at).expect("located in the cache");
            let value = entry.1.clone();
            cache.push_back(entry);
            return Ok(value);
        }
    }
    let value = Arc::new(transpile(source)?);
    if value.code.len() <= MAX_CODE_BYTES {
        let mut cache = cache.lock().unwrap();
        if let Some(at) = cache.iter().position(|(key, _)| key == source) {
            cache.remove(at);
        }
        if cache.len() >= MAX_ENTRIES {
            cache.pop_front();
        }
        cache.push_back((source.to_owned(), value.clone()));
    }
    Ok(value)
}

#[cfg(test)]
#[test]
fn exact_entry_artifact_is_reused_and_large_or_failed_transforms_are_not_retained() {
    let cache = Mutex::new(VecDeque::new());
    let source = "const n: number = 3; return n;";
    let first = entry_artifact(&cache, source).unwrap();
    let second = entry_artifact(&cache, source).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    let changed = entry_artifact(&cache, &format!("\n{source}")).unwrap();
    assert!(!Arc::ptr_eq(&first, &changed));
    assert!(entry_artifact(&cache, "return [").is_err());
    let large = format!("/* {} */ return 1;", "x".repeat(16 * 1024));
    let first_large = entry_artifact(&cache, &large).unwrap();
    let second_large = entry_artifact(&cache, &large).unwrap();
    assert!(!Arc::ptr_eq(&first_large, &second_large));
    assert_eq!(cache.lock().unwrap().len(), 2);
}

pub fn transpile(source: &str) -> Result<Transpiled, ScriptError> {
    #[cfg(test)]
    if source == CACHE_TEST_SOURCE {
        CACHE_TEST_TRANSPILES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let kept = crate::template_text::keep_template_text(source);
    let written = kept.as_ref().map(|kept| Written {
        source,
        inserted: &kept.inserted,
    });
    let (kept_source, mut inserted) = match &kept {
        Some(kept) => (kept.source.as_str(), kept.inserted.clone()),
        None => (source, Vec::new()),
    };
    let rewritten = top_level_return(kept_source, written)?;
    let (compiled, line_one_shift, written) = match &rewritten {
        // Parse errors and the plain semantic pass were reported against the
        // body as written. compile's syntax-checking semantic pass and the
        // transformer see only the wrapped source; what they report there
        // is not mapped back.
        Some((wrapped, shift)) => (wrapped.as_str(), *shift, None),
        None => (kept_source, 0, written),
    };
    for offset in &mut inserted {
        *offset += line_one_shift;
    }
    compile(
        compiled,
        "script.ts",
        SourceType::ts(),
        line_one_shift,
        Origin::Entry,
        &inserted,
        written,
    )
}

/// The script as the model wrote it, for a compiled source that has
/// [`crate::template_text`]'s backslashes `inserted` (offsets in that source):
/// diagnostics show this text and its locations, never the backslashes.
#[derive(Clone, Copy)]
struct Written<'s> {
    source: &'s str,
    inserted: &'s [u32],
}

impl Written<'_> {
    fn offset(&self, offset: u32) -> u32 {
        offset - self.inserted.partition_point(|o| *o < offset) as u32
    }
    fn diagnostic(
        &self,
        diagnostic: &oxc_diagnostics::OxcDiagnostic,
    ) -> oxc_diagnostics::OxcDiagnostic {
        let labels: Vec<oxc_diagnostics::LabeledSpan> = diagnostic
            .labels
            .iter()
            .map(|label| {
                let start = self.offset(label.offset());
                let end = self.offset(label.offset() + label.len());
                let span = oxc_span::Span::new(start, end.max(start));
                let text = label.label().map(str::to_owned);
                if label.primary() {
                    oxc_diagnostics::LabeledSpan::new_primary_with_span(text, span)
                } else {
                    oxc_diagnostics::LabeledSpan::new_with_span(text, span)
                }
            })
            .collect();
        diagnostic.clone().with_labels(labels)
    }
}

/// A diagnostic rendered with the script as written when there is one.
fn render(
    diagnostic: &oxc_diagnostics::OxcDiagnostic,
    source: &str,
    written: Option<Written<'_>>,
) -> String {
    match written {
        Some(written) => written
            .diagnostic(diagnostic)
            .render_with_source_code(written.source),
        None => diagnostic.clone().render_with_source_code(source),
    }
}

/// Compile an imported ESM file without the inline entry's top-level return
/// extension. The name is also recorded verbatim in its source map. `script`
/// is the authored entry script, which may have written this file; a parse
/// error can then point at the escape the script's own literal consumed.
pub(crate) fn transpile_module(
    source: &str,
    name: &str,
    script: Option<&str>,
) -> Result<Transpiled, ScriptError> {
    let url = url::Url::parse(name).ok();
    let path = Path::new(url.as_ref().map_or(name, |url| url.path()));
    if !matches!(
        path.extension().and_then(std::ffi::OsStr::to_str),
        Some("ts" | "mts" | "js" | "mjs")
    ) {
        return Err(ScriptError(format!(
            "Only .ts, .mts, .js and .mjs modules are supported: {name}"
        )));
    }
    let source_type = SourceType::from_path(path)
        .map_err(|error| ScriptError(error.to_string()))?
        .with_module(true);
    compile(
        source,
        name,
        source_type,
        0,
        Origin::Imported(script),
        &[],
        None,
    )
}

/// What is being compiled: the inline entry script the model typed, or an
/// imported file, with the authored entry script that may have written it.
#[derive(Clone, Copy)]
enum Origin<'s> {
    Entry,
    Imported(Option<&'s str>),
}

fn compile(
    source: &str,
    name: &str,
    source_type: SourceType,
    line_one_shift: u32,
    origin: Origin<'_>,
    inserted: &[u32],
    written: Option<Written<'_>>,
) -> Result<Transpiled, ScriptError> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(parse_error(
            source,
            name,
            &parsed.diagnostics,
            origin,
            written,
        ));
    }
    let mut program = parsed.program;
    crate::shell_literals::keep_shell_backslashes(&allocator, &mut program, source, inserted);
    let mut policy = Policy::default();
    policy.visit_program(&program);
    if !policy.errors.is_empty() {
        return Err(diagnostics_error(
            policy.errors.iter().map(|error| (*error).to_owned()),
        ));
    }
    let semantic = SemanticBuilder::new()
        .with_enum_eval(true)
        .with_check_syntax_error(source_type.is_module())
        .build(&program);
    if !semantic.diagnostics.is_empty() {
        return Err(diagnostics_error(
            semantic
                .diagnostics
                .iter()
                .map(|e| render(e, source, written)),
        ));
    }
    let mut options = TransformOptions::default();
    // Runtime TS erases explicit types, not unused value imports: those still
    // evaluate dependencies and must retain ordinary ESM linking semantics.
    options.typescript.only_remove_type_imports = true;
    let transformed = Transformer::new(&allocator, Path::new(name), &options)
        .build_with_scoping(semantic.semantic.into_scoping(), &mut program);
    if !transformed.diagnostics.is_empty() {
        return Err(diagnostics_error(
            transformed
                .diagnostics
                .iter()
                .map(|e| render(e, source, written)),
        ));
    }
    let generated = Codegen::new()
        .with_options(CodegenOptions {
            source_map_path: Some(name.into()),
            // Deep statement chains must not expand quadratically in indentation.
            // Authored locations still come from the token source map.
            minify: true,
            ..CodegenOptions::default()
        })
        .build(&program);
    let map = generated
        .map
        .ok_or_else(|| ScriptError("compiler did not produce a source map".into()))?;
    Ok(Transpiled {
        code: generated.code,
        map: without_inserted(map.into_owned(), source, inserted),
        line_one_shift,
    })
}

/// A source map whose authored columns count the script as written: each
/// backslash [`crate::template_text`] inserted moves the rest of its line one
/// column right, and back again here.
fn without_inserted(map: SourceMap<'static>, source: &str, inserted: &[u32]) -> SourceMap<'static> {
    if inserted.is_empty() {
        return map;
    }
    // (line, UTF-16 column) of each inserted backslash, ascending.
    let mut places = Vec::with_capacity(inserted.len());
    let (mut line, mut column, mut next) = (0u32, 0u32, 0usize);
    let mut chars = source.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        while inserted.get(next).is_some_and(|o| *o as usize == i) {
            places.push((line, column));
            next += 1;
        }
        if next == inserted.len() {
            break;
        }
        match c {
            '\r' if chars.peek().is_some_and(|(_, c)| *c == '\n') => column += 1,
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => {
                line += 1;
                column = 0;
            }
            c => column += c.len_utf16() as u32,
        }
    }
    let mut parts = map.into_parts();
    parts.tokens = parts
        .tokens
        .iter()
        .map(|token| {
            let (line, column) = (token.get_src_line(), token.get_src_col());
            let before = places
                .iter()
                .filter(|(l, c)| *l == line && *c < column)
                .count() as u32;
            oxc_sourcemap::Token::new(
                token.get_dst_line(),
                token.get_dst_col(),
                line,
                column - before,
                token.get_source_id(),
                token.get_name_id(),
            )
        })
        .collect();
    parts.token_chunks = None;
    SourceMap::from_parts(parts)
}

fn parse_error(
    source: &str,
    name: &str,
    diagnostics: &[oxc_diagnostics::OxcDiagnostic],
    origin: Origin<'_>,
    written: Option<Written<'_>>,
) -> ScriptError {
    // Hints read the compiled source; what the model sees is the script as
    // written (`render`).
    // A precise parser suggestion beats a hint inferred from nearby source.
    let hint = diagnostics
        .first()
        .filter(|d| d.help.is_none())
        .and_then(|d| {
            let imported = match origin {
                Origin::Imported(script) => Some(script),
                Origin::Entry => None,
            };
            imported
                .and_then(|script| {
                    let label = d.labels.first()?;
                    generated_line_break(
                        source,
                        &d.message,
                        label.offset() as usize,
                        (label.offset() + label.len()) as usize,
                        script,
                    )
                })
                .map(std::borrow::Cow::Owned)
                .or_else(|| {
                    syntax_hint(
                        source,
                        &d.message,
                        d.labels.iter().map(|l| l.offset() as usize),
                    )
                    .map(std::borrow::Cow::Borrowed)
                })
        });
    let first_help_open = diagnostics
        .first()
        .is_some_and(|d| d.help.is_none() || is_semicolon_help(d));
    let hint = match (&hint, origin) {
        (None, Origin::Entry) if first_help_open => {
            backtick_hint(source, diagnostics, name, written)
        }
        (Some(h), Origin::Entry) if *h == BACKTICK || *h == UNCLOSED_TEMPLATE => {
            backtick_hint(source, diagnostics, name, written)
        }
        _ => None,
    }
    .map(std::borrow::Cow::Owned)
    .or(hint);
    let (source, diagnostics): (_, Vec<_>) = match written {
        Some(written) => (
            written.source,
            diagnostics.iter().map(|d| written.diagnostic(d)).collect(),
        ),
        None => (source, diagnostics.to_vec()),
    };
    let source = oxc_diagnostics::NamedSource::new(name, source);
    let mut hint = hint;
    diagnostics_error(diagnostics.iter().enumerate().map(|(index, diagnostic)| {
        let mut rendered = diagnostic.clone().render_with_source_code(source.clone());
        // Appended rather than rendered as the diagnostic's help, which the
        // renderer wraps, and may wrap between the two backslashes of \\n.
        if index == 0
            && let Some(hint) = hint.take()
        {
            if !rendered.ends_with('\n') {
                rendered.push('\n');
            }
            rendered.push_str("  help: ");
            rendered.push_str(&hint);
            rendered.push('\n');
        }
        rendered
    }))
}

fn is_semicolon_help(diagnostic: &oxc_diagnostics::OxcDiagnostic) -> bool {
    diagnostic
        .help
        .as_deref()
        .is_some_and(|help| help.starts_with("Try inserting a semicolon"))
}

const BACKTICK: &str = "A backtick inside a template literal ends it. If it belongs to the text, escape it as \\` or read the text from a file.";
const UNCLOSED_TEMPLATE: &str =
    "This template literal has no closing backtick. Check that the source is complete.";

/// Names the backtick that most likely ended a template literal early, by its
/// location in the script ([`crate::template_text::ended_by_backtick`]).
fn backtick_hint(
    source: &str,
    diagnostics: &[oxc_diagnostics::OxcDiagnostic],
    name: &str,
    written: Option<Written<'_>>,
) -> Option<String> {
    let offset = diagnostics.first()?.labels.first()?.offset() as usize;
    let (at, doubled) = crate::template_text::ended_by_backtick(source, offset)?;
    let (source, at) = match written {
        Some(written) => (written.source, written.offset(at as u32) as usize),
        None => (source, at),
    };
    let before = &source[..at];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or(before).chars().count() + 1;
    Some(if doubled {
        format!(
            "At {name}:{line}:{column}, \\\\` is a literal backslash followed by the backtick that \
             ends the template literal. For a backtick in the text, write \\` with one backslash."
        )
    } else {
        format!(
            "The backtick at {name}:{line}:{column} ends the template literal. If it belongs to the \
             text, escape it as \\` or read the text from a file."
        )
    })
}

/// The usual cause of a parse error in code that embeds text: a backtick or a
/// `${` in a template literal's content, or a newline in a quoted string.
fn syntax_hint(
    source: &str,
    message: &str,
    offsets: impl Iterator<Item = usize>,
) -> Option<&'static str> {
    const INTERPOLATION: &str = "${...} inside a template literal is JavaScript interpolation. \
        For a literal ${ (a shell variable, a format string) write \\${.";
    const QUOTE: &str = "Close the string with its opening quote. For multiline text, use a backtick template literal.";
    const TRIPLE_QUOTE: &str = "JavaScript has no triple-quoted strings. For multiline text, use a backtick template literal.";
    const ADJACENT_QUOTES: &str = "If this quote belongs to the string before it, escape it or use the other kind of quote around the string.";
    const ESCAPE: &str = "Double a literal backslash (for example, \\\\1). Shell backreferences can also use a tagged template, bash`...`.";
    if message == "Unterminated string" {
        return offsets
            .filter_map(|offset| source.get(..offset).zip(source.get(offset..)))
            .find_map(|(before, after)| match after.chars().next()? {
                '`' | '}' => Some(UNCLOSED_TEMPLATE),
                q @ ('\'' | '"') if before.chars().rev().take(2).eq([q, q]) => Some(TRIPLE_QUOTE),
                '\'' | '"' => Some(QUOTE),
                _ => None,
            });
    }
    // A closing backtick before EOF may be correct; keep the parser's
    // actual expectation (a parenthesis, brace, expression, etc.).
    if message.ends_with("found `EOF`") || message == "Unexpected end of file" {
        return None;
    }
    if message == "Bad escape sequence in untagged template literal" {
        return Some(ESCAPE);
    }
    for offset in offsets {
        let (Some(before), Some(after)) = (source.get(..offset), source.get(offset..)) else {
            continue;
        };
        if let Some(q @ ('\'' | '"')) = before.chars().next_back()
            && ((message.ends_with("found `string`") && after.starts_with(q))
                || message.ends_with("found `Identifier`"))
        {
            return Some(ADJACENT_QUOTES);
        }
        let trimmed = before.trim_end_matches([' ', '\t']);
        if trimmed.ends_with('`') && !trimmed.ends_with("\\`") {
            return Some(BACKTICK);
        }
        let line = before.rsplit('\n').next().unwrap_or(before);
        if let Some(open) = line.rfind("${")
            && !line[open..].contains('}')
        {
            return Some(INTERPOLATION);
        }
    }
    None
}

/// A file a script generated, whose quoted string or regular expression a line
/// break ends. A file cannot have been typed that way on purpose; the usual
/// cause is that the writing script's own string or template literal cooked an
/// escape such as \n into a real line break. When the entry script holds
/// exactly one literal that cooks to the text around the break, the hint names
/// that escape's position. Nothing is rewritten: the file stays as written.
fn generated_line_break(
    source: &str,
    message: &str,
    start: usize,
    end: usize,
    script: Option<&str>,
) -> Option<String> {
    let what = match (message, source.get(start..)?.chars().next()?) {
        ("Unterminated string", '\'' | '"') => "string",
        ("Unterminated regular expression", '/') => "regular expression",
        _ => return None,
    };
    // The lexer's span ends just past the line terminator it stopped at.
    let terminator = source.get(..end)?.chars().next_back()?;
    if !is_line_terminator(terminator) {
        return None;
    }
    let at = end - terminator.len_utf8();
    // The text a script's literal would have to keep: \n, \r or \r\n, ...
    let breaks = if source[at..].starts_with("\r\n") {
        "\r\n"
    } else {
        &source[at..end]
    };
    let named: String = breaks
        .chars()
        .map(|c| match c {
            '\n' => "\\n".to_owned(),
            '\r' => "\\r".to_owned(),
            other => format!("\\u{:04x}", u32::from(other)),
        })
        .collect();
    let (cause, escape) = match script.and_then(|script| written_escape(script, source, at)) {
        Some((line, column, written)) => (
            format!(
                "It was the {written} at script.ts:{line}:{column}: the script's literal \
                 turned that escape into a real line break when it wrote this file."
            ),
            written,
        ),
        None => (
            format!(
                "If a script wrote this file, an escape such as {named} in the script's own \
                 string or template literal became a real line break here."
            ),
            named.as_str(),
        ),
    };
    let doubled = escape.replace('\\', "\\\\");
    Some(format!(
        "A line break ends this {what}. {cause} Write {doubled} there, or write the file \
         text with String.raw`...`, so the file keeps the escape."
    ))
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The one-based line and column (in characters), and the text, of the escape
/// in `script` that cooks to the line break at byte `at` of `written`, if
/// exactly one literal of the script cooks to the text around it. A CRLF break
/// needs both characters escaped, and the text covers both.
fn written_escape<'s>(
    script: &'s str,
    written: &str,
    at: usize,
) -> Option<(usize, usize, &'s str)> {
    // Enough context on both sides to be unambiguous, never past another line.
    const CONTEXT: usize = 32;
    let line_start = written[..at]
        .char_indices()
        .rev()
        .find(|(_, c)| is_line_terminator(*c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let before: Vec<char> = written[line_start..at].chars().collect();
    let before = &before[before.len().saturating_sub(CONTEXT)..];
    let mut rest = written[at..].chars();
    let mut breaks: Vec<char> = rest.next().into_iter().collect();
    if breaks == ['\r'] && rest.clone().next() == Some('\n') {
        breaks.push(rest.next()?);
    }
    let after: Vec<char> = rest
        .take_while(|c| !is_line_terminator(*c))
        .take(CONTEXT)
        .collect();
    if before.len() + after.len() < 4 {
        return None;
    }
    let needle: Vec<char> = [before, &breaks, &after].concat();
    let allocator = Allocator::default();
    let options = oxc_parser::ParseOptions {
        allow_return_outside_function: true,
        ..Default::default()
    };
    let parsed = Parser::new(&allocator, script, SourceType::ts())
        .with_options(options)
        .parse();
    if !parsed.diagnostics.is_empty() {
        return None;
    }
    let mut literals = Literals {
        script,
        found: Vec::new(),
    };
    literals.visit_program(&parsed.program);
    let mut found = None;
    for (offset, raw) in literals.found {
        let cooked = cook(raw);
        for window in 0..=cooked.len().saturating_sub(needle.len()) {
            let Some(candidate) = cooked.get(window..window + needle.len()) else {
                break;
            };
            if !candidate.iter().map(|c| c.value).eq(needle.iter().copied()) {
                continue;
            }
            let escapes = &candidate[before.len()..before.len() + breaks.len()];
            if found.is_some() || !escapes.iter().all(|c| c.escaped) {
                return None;
            }
            let (first, last) = (escapes.first()?, escapes.last()?);
            found = Some(offset + first.raw.start..offset + last.raw.end);
        }
    }
    let found = found?;
    let text = script.get(found.clone())?;
    let preceding = script.get(..found.start)?;
    let line_start = preceding.rfind('\n').map_or(0, |i| i + 1);
    let line = preceding.matches('\n').count() + 1;
    let column = preceding[line_start..].chars().count() + 1;
    Some((line, column, text))
}

/// The raw text, and its byte offset in the script, of every string literal
/// and untagged template chunk, sliced from the script itself (a template's
/// parsed raw value drops the CR of a CRLF). A tagged template (`String.raw`,
/// `bash`) and a shell command template (whose `\n` the compiler keeps, see
/// [`crate::shell_literals`]) do not cook `\n` as an ordinary literal does.
struct Literals<'s> {
    script: &'s str,
    found: Vec<(usize, &'s str)>,
}
impl Literals<'_> {
    fn push(&mut self, start: u32, end: u32) {
        let (start, end) = (start as usize, end as usize);
        if let Some(raw) = self.script.get(start..end) {
            self.found.push((start, raw));
        }
    }
}
impl<'a> Visit<'a> for Literals<'_> {
    fn visit_string_literal(&mut self, it: &StringLiteral<'a>) {
        if it.span.size() >= 2 {
            self.push(it.span.start + 1, it.span.end - 1);
        }
    }
    fn visit_template_literal(&mut self, it: &TemplateLiteral<'a>) {
        for quasi in &it.quasis {
            self.push(quasi.span.start, quasi.span.end);
        }
        walk::walk_template_literal(self, it);
    }
    fn visit_tagged_template_expression(&mut self, it: &TaggedTemplateExpression<'a>) {
        self.visit_expression(&it.tag);
        for expression in &it.quasi.expressions {
            self.visit_expression(expression);
        }
    }
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if !crate::shell_literals::is_shell_callee(&it.callee) {
            return walk::walk_call_expression(self, it);
        }
        self.visit_expression(&it.callee);
        for (index, argument) in it.arguments.iter().enumerate() {
            match argument {
                Argument::TemplateLiteral(command) if index == 0 => {
                    for expression in &command.expressions {
                        self.visit_expression(expression);
                    }
                }
                Argument::ObjectExpression(object) if index == 0 => {
                    for property in &object.properties {
                        match property {
                            ObjectPropertyKind::ObjectProperty(p)
                                if p.key.static_name().is_some_and(|k| k == "command")
                                    && let Expression::TemplateLiteral(command) = &p.value =>
                            {
                                for expression in &command.expressions {
                                    self.visit_expression(expression);
                                }
                            }
                            property => self.visit_object_property_kind(property),
                        }
                    }
                }
                argument => self.visit_argument(argument),
            }
        }
    }
}

/// One character of a cooked literal and the raw text that produced it.
struct Cooked {
    value: char,
    raw: std::ops::Range<usize>,
    escaped: bool,
}

/// Cook a literal's raw text as JavaScript does, keeping for each character
/// the bytes of `raw` it came from and whether an escape produced it. Legacy
/// octal escapes are taken literally; that only costs a match, never a wrong one.
fn cook(raw: &str) -> Vec<Cooked> {
    let mut cooked = Vec::with_capacity(raw.len());
    let mut chars = raw.char_indices().peekable();
    let end = |chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>| {
        chars.peek().map_or(raw.len(), |(at, _)| *at)
    };
    while let Some((at, c)) = chars.next() {
        if c == '\r' {
            // A template normalizes CRLF and CR to LF.
            chars.next_if(|(_, c)| *c == '\n');
            let raw = at..end(&mut chars);
            cooked.push(Cooked {
                value: '\n',
                raw,
                escaped: false,
            });
            continue;
        }
        if c != '\\' {
            let raw = at..end(&mut chars);
            cooked.push(Cooked {
                value: c,
                raw,
                escaped: false,
            });
            continue;
        }
        let Some((_, e)) = chars.next() else { break };
        let hex = |chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>, n: usize| {
            let mut value = 0u32;
            for _ in 0..n {
                value = value * 16
                    + chars
                        .next_if(|(_, c)| c.is_ascii_hexdigit())?
                        .1
                        .to_digit(16)?;
            }
            Some(value)
        };
        let value = match e {
            'n' => Some('\n'),
            't' => Some('\t'),
            'r' => Some('\r'),
            'b' => Some('\u{8}'),
            'f' => Some('\u{c}'),
            'v' => Some('\u{b}'),
            '0' => Some('\0'),
            'x' => hex(&mut chars, 2).and_then(char::from_u32),
            'u' if chars.next_if(|(_, c)| *c == '{').is_some() => {
                let mut value = 0u32;
                while let Some((_, d)) = chars.next_if(|(_, c)| c.is_ascii_hexdigit()) {
                    value = value
                        .saturating_mul(16)
                        .saturating_add(d.to_digit(16).unwrap_or(0));
                }
                chars.next_if(|(_, c)| *c == '}');
                char::from_u32(value)
            }
            'u' => hex(&mut chars, 4).and_then(char::from_u32),
            // A line continuation cooks to nothing.
            '\r' => {
                chars.next_if(|(_, c)| *c == '\n');
                continue;
            }
            e if is_line_terminator(e) => continue,
            e => Some(e),
        };
        cooked.push(Cooked {
            value: value.unwrap_or('\u{fffd}'),
            raw: at..end(&mut chars),
            escaped: true,
        });
    }
    cooked
}

// Render lazily: formatting every diagnostic against a long source line can
// dwarf compilation itself. Count and UTF-8 byte bounds apply independently.
fn diagnostics_error(mut messages: impl ExactSizeIterator<Item = String>) -> ScriptError {
    const MAX_BYTES: usize = 16 * 1024;
    const TRUNCATED: &str = "\n[compiler diagnostics truncated]";
    let mut text = String::new();
    let mut clipped = false;
    for message in messages.by_ref().take(8) {
        if text.len() >= MAX_BYTES - TRUNCATED.len() {
            clipped = true;
            break;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        let available = (MAX_BYTES - TRUNCATED.len()).saturating_sub(text.len());
        if message.len() > available {
            text.push_str(&message[..message.floor_char_boundary(available)]);
            clipped = true;
            break;
        }
        text.push_str(&message);
    }
    if clipped || messages.len() > 0 {
        text.push_str(TRUNCATED);
    }
    ScriptError(text)
}

/// Remap QuickJS stack positions using compiler-generated token mappings. Both
/// QuickJS and authored diagnostics use one-based positions; source maps use
/// zero-based positions. Unknown locations are retained rather than guessed.
pub fn remap(error: ScriptError, map: &SourceMap<'_>) -> ScriptError {
    remap_module(error, map, "script.js", "script.ts")
}

/// Remap a named module, including when its canonical file URL is used for both
/// generated and authored names. Replacements are not scanned again.
pub(crate) fn remap_module(
    error: ScriptError,
    map: &SourceMap<'_>,
    generated_name: &str,
    authored_name: &str,
) -> ScriptError {
    let table = map.generate_lookup_table();
    let text = error.0;
    let mut result = String::with_capacity(text.len());
    let mut remaining = text.as_str();
    let needle = format!("{generated_name}:");
    while let Some(index) = remaining.find(&needle) {
        let (before, candidate) = remaining.split_at(index);
        result.push_str(before);
        let location = &candidate[needle.len()..];
        let mapped = if location_start(&text[..text.len() - remaining.len() + index]) {
            stack_location(location).and_then(|(line, column, consumed)| {
                map.lookup_token_approx(&table, line, column)
                    .filter(|token| token.get_source_id().is_some())
                    .map(|token| (token, consumed))
            })
        } else {
            None
        };
        if let Some((token, consumed)) = mapped {
            result.push_str(&format!(
                "{authored_name}:{}:{}",
                token.get_src_line() + 1,
                token.get_src_col() + 1
            ));
            remaining = &location[consumed..];
        } else {
            result.push_str(&needle);
            remaining = location;
        }
    }
    result.push_str(remaining);
    ScriptError(result)
}

// A filename must start at a frame/text boundary, not in another path or URL.
fn location_start(before: &str) -> bool {
    before
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '\'' | '"' | '`'))
}

/// Parse an entire one-based stack position; never remap a numeric prefix of a
/// malformed position. QuickJS sometimes omits the column, meaning column one.
fn stack_location(location: &str) -> Option<(u32, u32, usize)> {
    let line_len = location.bytes().take_while(u8::is_ascii_digit).count();
    let line = location[..line_len].parse::<u32>().ok()?.checked_sub(1)?;
    let tail = &location[line_len..];
    let (column, consumed) = if let Some(tail) = tail.strip_prefix(':') {
        let len = tail.bytes().take_while(u8::is_ascii_digit).count();
        let column = tail[..len].parse::<u32>().ok()?.checked_sub(1)?;
        (column, line_len + 1 + len)
    } else {
        (0, line_len)
    };
    if location[consumed..].chars().next().is_some_and(|c| {
        !c.is_whitespace() && !matches!(c, ')' | ']' | '}' | '\'' | '"' | '`' | ',')
    }) {
        return None;
    }
    Some((line, column, consumed))
}

/// Drop stack frames outside the authored script — the SDK's own and native
/// ones — when at least one authored frame remains to say where it failed.
pub fn authored_stack(error: ScriptError) -> ScriptError {
    authored_stack_modules(error, &[])
}

/// Retain imported file URL frames as well as named and anonymous inline entry
/// frames. Names must match entire filenames rather than suffixes of paths.
pub(crate) fn authored_stack_modules(error: ScriptError, names: &[&str]) -> ScriptError {
    let frame = |line: &str| line.trim_start().starts_with("at ");
    let needles: Vec<_> = std::iter::once("script.ts")
        .chain(names.iter().copied())
        .map(|name| format!("{name}:"))
        .collect();
    let authored = |line: &str| {
        needles.iter().any(|needle| {
            line.match_indices(needle.as_str())
                .any(|(index, _)| location_start(&line[..index]))
        })
    };
    if !error.0.lines().any(|line| frame(line) && authored(line)) {
        return error;
    }
    ScriptError(
        error
            .0
            .lines()
            .filter(|line| !frame(line) || authored(line))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

#[cfg(test)]
mod source_map_tests {
    use super::*;

    #[test]
    fn stacks_keep_authored_frames_only_when_there_are_some() {
        let error = "message 404 not found\n    at <anonymous> (eval_script:32:43)\n    at Promise (native)\n    at <anonymous> (script.ts:2:23)";
        assert_eq!(
            authored_stack(ScriptError(error.into())).0,
            "message 404 not found\n    at <anonymous> (script.ts:2:23)"
        );
        let internal = "boom\n    at call (eval_script:31:36)";
        assert_eq!(authored_stack(ScriptError(internal.into())).0, internal);
    }

    #[test]
    fn named_modules_use_the_file_language_and_strict_esm_syntax() {
        for extension in ["ts", "mts", "js", "mjs"] {
            let name = format!("file:///tmp/a%20directory/module.{extension}");
            let generated =
                transpile_module("export default await Promise.resolve(1);", &name, None)
                    .expect("all supported extensions are ESM");
            assert_eq!(generated.line_one_shift, 0);
            assert_eq!(
                generated.map.get_sources().collect::<Vec<_>>(),
                [name.as_str()]
            );
            for source in ["return 1;", "if (true) { return 1; }", "with ({}) {}"] {
                assert!(
                    transpile_module(source, &name, None).is_err(),
                    "{name}: {source}"
                );
            }
            let typescript = "enum Choice { One, Two }; export const value: Choice = Choice.Two;";
            if matches!(extension, "ts" | "mts") {
                let generated = transpile_module(typescript, &name, None).unwrap();
                assert!(!generated.code.contains("enum Choice"));
                assert!(!generated.code.contains(": Choice"));
            } else {
                assert!(transpile_module(typescript, &name, None).is_err(), "{name}");
            }
        }
        for name in [
            "dep.cjs", "dep.cts", "dep.jsx", "dep.tsx", "dep.json", "dep",
        ] {
            assert!(
                transpile_module("export default 1;", name, None).is_err(),
                "{name}"
            );
        }
        assert!(
            transpile("return import('./dep.ts');")
                .unwrap()
                .line_one_shift
                > 0
        );
    }

    #[test]
    fn local_and_builtin_imports_and_reexports_are_standard_esm() {
        for specifier in [
            "./dep.ts",
            "../dep.mts",
            "/tmp/dep.js",
            "file:///tmp/dep.mjs",
            "bruh",
            "node:fs",
            "fs",
        ] {
            for source in [
                format!("import '{specifier}';"),
                format!(
                    "import value, {{other as named}} from '{specifier}'; export {{value, named}};"
                ),
                format!("import * as value from '{specifier}'; export default value;"),
                format!("export {{value as other}} from '{specifier}';"),
                format!("export * from '{specifier}';"),
                format!("export * as all from '{specifier}';"),
            ] {
                assert!(transpile(&source).is_ok(), "{source}");
                assert!(
                    transpile_module(&source, "dep.mjs", None).is_ok(),
                    "{source}"
                );
            }
        }
        let source = "import type {T} from './types.ts'; export type {T} from '../types.mts'; export type * from '/tmp/types.ts'; export const value: T = 1;";
        assert!(transpile_module(source, "dep.ts", None).is_ok());
        // Resolution of dynamic specifiers, and import.meta values, belong to
        // the runtime. The compiler neither rejects nor rewrites them.
        let source = "const path = 'unsupported-package'; export default [import(path), import('https://example.org/dep.js'), import.meta.url];";
        let generated = transpile_module(source, "dep.mjs", None).unwrap();
        assert!(generated.code.contains("import(path)"));
        assert!(generated.code.contains("import.meta.url"));
    }

    #[test]
    fn unsupported_static_packages_and_schemes_are_rejected() {
        for specifier in [
            "left-pad",
            "@scope/package",
            "node:internal/util",
            "node:unknown",
            "https://example.org/dep.js",
            "data:text/javascript,export default 1",
            "npm:package",
            "jsr:@scope/package",
            "filex:/tmp/dep.ts",
        ] {
            for source in [
                format!("import '{specifier}';"),
                format!("import type {{T}} from '{specifier}';"),
                format!("export {{value}} from '{specifier}';"),
                format!("export * from '{specifier}';"),
            ] {
                for result in [
                    transpile(&source),
                    transpile_module(&source, "dep.ts", None),
                ] {
                    let error = result.err().expect("unsupported specifier accepted");
                    assert!(
                        error.0.contains("Only imports from explicit local paths"),
                        "{source}: {}",
                        error.0
                    );
                }
            }
        }
    }

    #[test]
    fn unsupported_language_extensions_still_fail_in_modules() {
        for (source, expected) in [
            ("export default <div/>;", None),
            ("@decorator class A {}", Some("Decorators are unsupported")),
            (
                "import fs = require('fs');",
                Some("TypeScript import equals is unsupported"),
            ),
            (
                "export = 1;",
                Some("TypeScript export assignment is unsupported"),
            ),
        ] {
            for result in [transpile(source), transpile_module(source, "dep.ts", None)] {
                let error = result.err().expect("unsupported syntax accepted");
                if let Some(expected) = expected {
                    assert!(error.0.contains(expected), "{source}: {}", error.0);
                }
            }
        }
    }

    #[test]
    fn named_modules_remap_file_urls_without_rescanning_replacements() {
        let name = "file:///tmp/a%20directory/dep.ts";
        let source = "enum Choice { One, Two }\n\nthrow new Error('failure');";
        let generated = transpile_module(source, name, None).unwrap();
        let token = generated
            .map
            .get_tokens()
            .find(|token| token.get_source_id().is_some() && token.get_src_line() == 2)
            .unwrap();
        let location = format!(
            "{name}:{}:{}",
            token.get_dst_line() + 1,
            token.get_dst_col() + 1
        );
        let authored = format!(
            "{name}:{}:{}",
            token.get_src_line() + 1,
            token.get_src_col() + 1
        );
        let error = ScriptError(format!(
            "failure\n    at named ({location})\n    at <anonymous> ({location})\n    at root (script.ts:1:5)"
        ));
        let mapped = remap_module(error, &generated.map, name, name).0;
        assert_eq!(mapped.matches(&authored).count(), 2, "{mapped}");
        assert!(mapped.contains("at root (script.ts:1:5)"));
        let mapped = remap_module(
            ScriptError(format!(
                "at named (generated.js:{}:{})",
                token.get_dst_line() + 1,
                token.get_dst_col() + 1
            )),
            &generated.map,
            "generated.js",
            name,
        )
        .0;
        assert_eq!(mapped, format!("at named ({authored})"));
        let no_column = remap_module(
            ScriptError(format!("at named ({name}:1)")),
            &generated.map,
            name,
            name,
        )
        .0;
        assert!(no_column.contains(&format!("{name}:1:")), "{no_column}");
    }

    #[test]
    fn url_path_boundaries_and_malformed_positions_are_preserved() {
        let generated = transpile("export default 1;").unwrap();
        for name in ["script.js", "file:///tmp/dep.ts"] {
            let unchanged = format!(
                "{name}:0:1 {name}:1:0 {name}:1: {name}:1:nope {name}:1:2oops {name}:1:2:3 {name}:1/other {name}:4294967296:1 {name}:1:4294967296 {name}:999999:1 other{name}:1:1 /other/{name}:1:1 file:///other/{name}:1:1 C:\\other\\{name}:1:1 {name}:{name}:1:1"
            );
            assert_eq!(
                remap_module(
                    ScriptError(unchanged.clone()),
                    &generated.map,
                    name,
                    "authored.ts"
                )
                .0,
                unchanged
            );
        }
    }

    #[test]
    fn imported_frames_and_named_root_frames_survive_stack_filtering() {
        let name = "file:///tmp/a%20directory/dep.ts";
        let error = format!(
            "failure\n    at internal (eval_script:1:1)\n    at imported ({name}:3:4)\n    at namedRoot (script.ts:2:5)\n    at native (native)\n    at foreign (file:///tmp/script.ts:2:5)"
        );
        assert_eq!(
            authored_stack_modules(ScriptError(error), &[name]).0,
            format!("failure\n    at imported ({name}:3:4)\n    at namedRoot (script.ts:2:5)")
        );
        let imported_only =
            format!("failure\n    at imported ({name}:3:4)\n    at native (native)");
        assert_eq!(
            authored_stack_modules(ScriptError(imported_only), &[name]).0,
            format!("failure\n    at imported ({name}:3:4)")
        );
    }

    #[test]
    fn inline_return_shift_does_not_change_imported_paths_or_malformed_frames() {
        let error = "at root (script.ts:1:20)\nat imported (file:///tmp/script.ts:1:20)\nat malformed (script.ts:1:20oops)\nat malformed (script.ts:1:)";
        assert_eq!(
            shift_line_one(ScriptError(error.into()), 10).0,
            "at root (script.ts:1:10)\nat imported (file:///tmp/script.ts:1:20)\nat malformed (script.ts:1:20oops)\nat malformed (script.ts:1:)"
        );
    }

    #[test]
    fn transformed_enum_and_multiline_throw_map_to_authored_tokens() {
        let source = "enum Choice { One, Two }\n\nconst pick: Choice = Choice.Two;\n\nthrow new Error(\n  'authored failure'\n);\n";
        let generated = transpile(source).unwrap();
        // Enums expand into several emitted statements; offsets are not constant.
        assert!(!generated.code.contains("enum Choice"));
        let token = generated
            .map
            .get_tokens()
            .find(|token| token.get_source_id().is_some() && token.get_src_line() == 4)
            .unwrap();
        let error = ScriptError(format!(
            "Error: authored failure\n    at <anonymous> (script.js:{}:{})\n    at native (bruh:1:1)",
            token.get_dst_line() + 1,
            token.get_dst_col() + 1
        ));
        let mapped = remap(error, &generated.map).0;
        assert!(mapped.contains("script.ts:5:"), "{mapped}");
        assert!(mapped.contains("bruh:1:1"));
        assert!(!mapped.contains("script.js:"));
    }

    #[test]
    fn host_call_site_and_multiple_stack_frames_are_mapped() {
        let source = "import {tools} from 'bruh';\n\nenum E { A, B }\n\nasync function nested() {\n  return await tools.call(\n    'work',\n    {value: E.A}\n  );\n}\nawait nested();\n";
        let generated = transpile(source).unwrap();
        let tokens: Vec<_> = [5, 10]
            .into_iter()
            .map(|line| {
                generated
                    .map
                    .get_tokens()
                    .find(|token| token.get_source_id().is_some() && token.get_src_line() == line)
                    .expect("authored call has a mapped token")
            })
            .collect();
        assert_eq!(tokens.len(), 2);
        for token in tokens {
            let location = format!(
                "script.js:{}:{}",
                token.get_dst_line() + 1,
                token.get_dst_col() + 1
            );
            let mapped = remap(
                ScriptError(format!(
                    "at nested ({location})\nat <anonymous> ({location})"
                )),
                &generated.map,
            )
            .0;
            let expected = format!(
                "script.ts:{}:{}",
                token.get_src_line() + 1,
                token.get_src_col() + 1
            );
            assert_eq!(mapped.matches(&expected).count(), 2, "{mapped}");
        }
    }

    #[test]
    fn invalid_locations_and_foreign_filenames_are_unchanged() {
        let generated = transpile("export default 1;").unwrap();
        let error = "script.js:0:1 script.js:999999:1 script.js:nope:3 otherscript.js:1:1";
        assert_eq!(remap(ScriptError(error.into()), &generated.map).0, error);
    }

    struct RejectHost;
    #[async_trait::async_trait]
    impl crate::Host for RejectHost {
        fn operations(&self) -> Vec<crate::Operation> {
            vec![crate::Operation {
                name: "reject".into(),
                description: "reject".into(),
                input_schema: serde_json::json!({"type":"object"}),
                output_schema: None,
                mcp: None,
            }]
        }
        async fn call(&self, _: &str, _: serde_json::Value) -> Result<serde_json::Value, String> {
            Err("host rejected".into())
        }
    }

    #[tokio::test]
    async fn runtime_throw_maps_past_transformed_enum_and_multiline_expression() {
        let source = "enum Choice { One, Two }\n\nconst pick: Choice = Choice.Two;\n\nthrow new Error(\n  'authored failure'\n);\n";
        let error = crate::execute(
            source,
            std::sync::Arc::new(RejectHost),
            crate::Limits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.0.contains("script.ts:5:"), "{}", error.0);
        assert!(!error.0.contains("script.js:"), "{}", error.0);
    }

    #[tokio::test]
    async fn runtime_host_failure_carries_authored_call_site() {
        let source = "import {tools} from 'bruh';\nenum Choice { One, Two }\n\nawait tools.reject(\n  {choice: Choice.Two}\n);\n";
        let error = crate::execute(
            source,
            std::sync::Arc::new(RejectHost),
            crate::Limits::default(),
        )
        .await
        .unwrap_err();
        assert!(error.0.contains("host rejected"), "{}", error.0);
        // QuickJS reports the call instruction at its final argument, which the
        // compiler maps to the authored multiline argument rather than its start.
        assert!(error.0.contains("script.ts:5:"), "{}", error.0);
    }

    #[test]
    fn diagnostics_are_lazy_bounded_and_utf8_safe() {
        let rendered = std::cell::Cell::new(0);
        let error = diagnostics_error((0..100).map(|n| {
            rendered.set(rendered.get() + 1);
            format!("diagnostic {n}")
        }));
        assert_eq!(rendered.get(), 8);
        assert!(error.0.contains("diagnostic 7"));
        assert!(!error.0.contains("diagnostic 8"));
        assert!(error.0.ends_with("[compiler diagnostics truncated]"));
        for message in ["é".repeat(20000), "a".repeat(16 * 1024 - 33)] {
            let error = diagnostics_error([message, "next".into()].into_iter());
            assert!(error.0.len() <= 16 * 1024, "{}", error.0.len());
            assert!(error.0.ends_with("[compiler diagnostics truncated]"));
        }
    }

    #[tokio::test]
    async fn repeated_policy_errors_are_bounded_before_effects() {
        let source = "import 'leftpad';".repeat(6000);
        let error = crate::execute(
            source,
            std::sync::Arc::new(RejectHost),
            crate::Limits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .0
                .contains("Only imports from explicit local paths, bruh and Node's built-in modules are supported"),
            "{}",
            &error.0[..error.0.len().min(500)]
        );
        assert!(error.0.ends_with("[compiler diagnostics truncated]"));
        assert!(error.0.len() <= 16 * 1024);
    }

    #[test]
    fn parse_diagnostics_distinguish_incomplete_and_mismatched_literals() {
        let cases = [
            (
                "return await bash`printf '%s' café",
                "no closing backtick",
            ),
            (
                "const x = 1;\nreturn `x = ${x} units",
                "no closing backtick",
            ),
            ("return 'line one\nline two", "opening quote"),
            (
                r#"return """first line
second line""""#,
                "no triple-quoted strings",
            ),
            (
                r#"return edit('note', 'owner's name', 'label');"#,
                "If this quote belongs",
            ),
            (
                r#"return edit('note', 'text''', 'label');"#,
                "If this quote belongs",
            ),
            (
                "return write('note', `email `name` to confirm`)",
                "The backtick at script.ts:1:29 ends the template literal",
            ),
        ];
        // An escape a template cannot hold is the command's, as written.
        assert!(transpile(r#"return bash(`echo \1`)"#).is_ok());
        for (source, hint) in cases {
            let error = transpile(source).err().expect("invalid source accepted");
            assert!(error.0.contains("script.ts:"), "{}", error.0);
            assert!(error.0.contains(hint), "source: {source}\n{}", error.0);
        }
        let error = transpile("console.log(await bash`printf '%s' café`")
            .err()
            .expect("invalid source accepted");
        assert!(
            error.0.contains("Expected `)` but found `EOF`"),
            "{}",
            error.0
        );
        assert!(!error.0.contains("backtick"), "{}", error.0);
    }

    #[test]
    fn parse_diagnostics_keep_the_parsers_own_help() {
        let error = transpile("return `flag: ${/x/gg}`")
            .err()
            .expect("invalid source accepted");
        assert!(
            error.0.contains("Remove the duplicated flag here"),
            "{}",
            error.0
        );
        assert!(!error.0.contains("interpolation"), "{}", error.0);
    }

    #[test]
    fn parse_diagnostics_name_the_imported_source() {
        let error = transpile_module(
            "const greeting = 1;\nexport default `hello",
            "dep.mjs",
            None,
        )
        .err()
        .expect("invalid source accepted");
        assert!(error.0.contains("dep.mjs:2:"), "{}", error.0);
        assert!(error.0.contains("export default `hello"), "{}", error.0);
    }

    /// The script's cooked text, as its longest literal would write it.
    fn written_by(script: &str) -> String {
        let allocator = Allocator::default();
        let options = oxc_parser::ParseOptions {
            allow_return_outside_function: true,
            ..Default::default()
        };
        let parsed = Parser::new(&allocator, script, SourceType::ts())
            .with_options(options)
            .parse();
        let mut literals = Literals {
            script,
            found: Vec::new(),
        };
        literals.visit_program(&parsed.program);
        let (offset, raw) = literals
            .found
            .into_iter()
            .max_by_key(|(_, raw)| raw.len())
            .unwrap();
        assert_eq!(&script[offset..offset + raw.len()], raw);
        cook(raw).into_iter().map(|c| c.value).collect()
    }

    #[test]
    fn a_line_break_a_script_wrote_into_a_string_points_at_its_escape() {
        // The TB4.1 smoke: \n and \t inside the template were cooked.
        let script = r"const dir = '/tmp';
await write(dir + '/align.mjs', BT import fs from 'node:fs';
export const pairs = fs.readFileSync('t.tsv', 'utf8').split('\n').map(l => l.split('\t'));
BT);
return import('/tmp/align.mjs');"
            .replace("BT ", "\x60")
            .replace("BT", "\x60");
        let written = written_by(&script);
        assert!(written.contains("split('\n')"), "{written}");
        let error = transpile_module(&written, "file:///tmp/align.mjs", Some(&script))
            .err()
            .expect("broken module accepted");
        assert!(error.0.contains("Unterminated string"), "{}", error.0);
        let flat = error.0.split_whitespace().collect::<Vec<_>>().join(" ");
        // Line 3, at the backslash of split('\n').
        let column = script.lines().nth(2).unwrap().find(r"\n").unwrap() + 1;
        assert!(
            flat.contains(&format!(r"It was the \n at script.ts:3:{column}:")),
            "{}",
            error.0
        );
        assert!(flat.contains(r"Write \\n there"), "{}", error.0);
        assert!(flat.contains("String.raw"), "{}", error.0);
        assert!(!flat.contains("opening quote"), "{}", error.0);

        // A regular expression broken the same way.
        let script = "write('s.mjs', \x60export const lines = text => text.split(/\\r?\\n/);\x60)";
        let written = written_by(script);
        let error = transpile_module(&written, "file:///tmp/s.mjs", Some(script))
            .err()
            .expect("broken module accepted");
        let flat = error.0.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("ends this regular expression"), "{}", error.0);
        assert!(
            flat.contains(r"It was the \r at script.ts:1:"),
            "{}",
            error.0
        );

        // The hint quotes the escape as the script wrote it.
        let script = r#"write('x.mjs', "export const nl = '\x0a';")"#;
        let written = written_by(script);
        let error = transpile_module(&written, "file:///tmp/x.mjs", Some(script))
            .err()
            .expect("broken module accepted");
        let flat = error.0.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains(r"It was the \x0a at script.ts:1:36:"),
            "{}",
            error.0
        );
        assert!(flat.contains(r"Write \\x0a there"), "{}", error.0);

        // An escaped CRLF is one break; the hint quotes and doubles both.
        let script = r"write('x.mjs', 'export const rows = text.split(\'\r\n\');')";
        let written = written_by(script);
        assert!(written.contains("split('\r\n')"), "{written}");
        let error = transpile_module(&written, "file:///tmp/x.mjs", Some(script))
            .err()
            .expect("broken module accepted");
        let flat = error.0.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains(r"It was the \r\n at script.ts:1:"),
            "{}",
            error.0
        );
        assert!(flat.contains(r"Write \\r\\n there"), "{}", error.0);

        // A script with CRLF line endings, and a multibyte character right
        // before the escape: positions come from the script's own bytes.
        let script = "await write('x.mjs', `x\r\nexport const r = 'é\\n';`);\r\n";
        let written = written_by(script);
        assert_eq!(written, "x\nexport const r = 'é\n';");
        let error = transpile_module(&written, "file:///tmp/x.mjs", Some(script))
            .err()
            .expect("broken module accepted");
        let flat = error.0.split_whitespace().collect::<Vec<_>>().join(" ");
        let column =
            script.lines().nth(1).unwrap().chars().count() - "\\n';`);".chars().count() + 1;
        assert!(
            flat.contains(&format!(r"It was the \n at script.ts:2:{column}:")),
            "{}",
            error.0
        );
    }

    #[test]
    fn a_line_break_in_an_imported_string_without_a_known_writer_names_the_usual_cause() {
        let module = "export const rows = text.split('\n').length;";
        let cases = [
            // Written elsewhere, or no entry script at all.
            None,
            Some("return import('./rows.mjs');"),
            // Two literals cook to the same text: no position is certain.
            Some(
                "write('a.mjs', \"export const rows = text.split('\\n').length;\"); write('b.mjs', \"export const rows = text.split('\\n').length;\");",
            ),
            // A real line break in the script is not a consumed escape.
            Some("write('rows.mjs', \x60export const rows = text.split('\n').length;\x60);"),
            // A shell command template keeps its \n (see shell_literals): the
            // shell, not the script's literal, made this line break.
            Some(
                "await bash(\x60printf '%s' \"export const rows = text.split('\\n').length;\" > rows.mjs\x60);",
            ),
            Some(
                "await bash({command: \x60printf '%s' \"export const rows = text.split('\\n').length;\" > rows.mjs\x60});",
            ),
            // String.raw keeps the escape; it cannot have written this.
            Some(
                "write('rows.mjs', String.raw\x60export const rows = text.split('\\n').length;\x60);",
            ),
            // The script does not parse: no position.
            Some("write('rows.mjs', \x60export const rows = text.split('\\n').length;\x60"),
        ];
        for script in cases {
            let error = transpile_module(module, "file:///tmp/rows.mjs", script)
                .err()
                .expect("broken module accepted");
            let flat = error.0.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                flat.contains(r"If a script wrote this file, an escape such as \n"),
                "{script:?}: {}",
                error.0
            );
            assert!(!flat.contains("script.ts:"), "{script:?}: {}", error.0);
        }
        // The inline script keeps its own hint: it was typed, not written.
        let error = transpile("return 'line one\nline two").err().unwrap();
        assert!(error.0.contains("opening quote"), "{}", error.0);
        assert!(!error.0.contains("wrote this file"), "{}", error.0);
        // Not a line break: an unterminated string at the end of the file.
        let error = transpile_module("export const a = 'open", "dep.mjs", Some(""))
            .err()
            .unwrap();
        assert!(!error.0.contains("line break"), "{}", error.0);
    }

    #[test]
    fn cooking_follows_javascript_escapes() {
        let cooked: String = cook("a\\x41\\u0042\\u{43}\\n\\t\\'\\\\\\\nz")
            .into_iter()
            .map(|c| c.value)
            .collect();
        assert_eq!(cooked, "aABC\n\t'\\z");
        let positions: Vec<_> = cook(r"a\nb\u{a}")
            .into_iter()
            .map(|c| (c.raw, c.escaped))
            .collect();
        assert_eq!(
            positions,
            [(0..1, false), (1..3, true), (3..4, false), (4..9, true)]
        );
    }

    #[test]
    fn parse_diagnostics_retain_source_excerpt() {
        let error = match transpile("const valid = 1;\nconst broken: = 2;") {
            Ok(_) => panic!("invalid source accepted"),
            Err(e) => e,
        };
        assert!(error.0.contains("const broken:"), "{}", error.0);
    }
}
