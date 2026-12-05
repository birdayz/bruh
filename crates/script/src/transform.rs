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
use std::path::Path;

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
fn top_level_return(source: &str) -> Result<Option<(String, u32)>, ScriptError> {
    let allocator = Allocator::default();
    let options = oxc_parser::ParseOptions {
        allow_return_outside_function: true,
        ..Default::default()
    };
    let parsed = Parser::new(&allocator, source, SourceType::ts())
        .with_options(options)
        .parse();
    if !parsed.diagnostics.is_empty() {
        return Err(parse_error(source, "script.ts", &parsed.diagnostics));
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
                .map(|e| e.clone().render_with_source_code(source)),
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

pub fn transpile(source: &str) -> Result<Transpiled, ScriptError> {
    let rewritten = top_level_return(source)?;
    let (source, line_one_shift) = match &rewritten {
        Some((wrapped, shift)) => (wrapped.as_str(), *shift),
        None => (source, 0),
    };
    compile(source, "script.ts", SourceType::ts(), line_one_shift)
}

/// Compile an imported ESM file without the inline entry's top-level return
/// extension. The name is also recorded verbatim in its source map.
pub(crate) fn transpile_module(source: &str, name: &str) -> Result<Transpiled, ScriptError> {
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
    compile(source, name, source_type, 0)
}

fn compile(
    source: &str,
    name: &str,
    source_type: SourceType,
    line_one_shift: u32,
) -> Result<Transpiled, ScriptError> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.diagnostics.is_empty() {
        return Err(parse_error(source, name, &parsed.diagnostics));
    }
    let mut program = parsed.program;
    crate::shell_literals::keep_shell_backslashes(&allocator, &mut program);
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
                .map(|e| e.clone().render_with_source_code(source)),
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
                .map(|e| e.clone().render_with_source_code(source)),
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
        map: map.into_owned(),
        line_one_shift,
    })
}

fn parse_error(
    source: &str,
    name: &str,
    diagnostics: &[oxc_diagnostics::OxcDiagnostic],
) -> ScriptError {
    // A precise parser suggestion beats a hint inferred from nearby source.
    let hint = diagnostics
        .first()
        .filter(|d| d.help.is_none())
        .and_then(|d| {
            syntax_hint(
                source,
                &d.message,
                d.labels.iter().map(|l| l.offset() as usize),
            )
        });
    let source = oxc_diagnostics::NamedSource::new(name, source);
    diagnostics_error(diagnostics.iter().enumerate().map(|(index, diagnostic)| {
        let mut diagnostic = diagnostic.clone();
        if index == 0
            && let Some(hint) = hint
        {
            diagnostic = diagnostic.with_help(hint);
        }
        diagnostic.render_with_source_code(source.clone())
    }))
}

/// The usual cause of a parse error in code that embeds text: a backtick or a
/// `${` in a template literal's content, or a newline in a quoted string.
fn syntax_hint(
    source: &str,
    message: &str,
    offsets: impl Iterator<Item = usize>,
) -> Option<&'static str> {
    const BACKTICK: &str = "A backtick inside a template literal ends it. If it belongs to the text, escape it as \\` or read the text from a file.";
    const INTERPOLATION: &str = "${...} inside a template literal is JavaScript interpolation. \
        For a literal ${ (a shell variable, a format string) write \\${.";
    const QUOTE: &str = "Close the string with its opening quote. For multiline text, use a backtick template literal.";
    const UNCLOSED_TEMPLATE: &str =
        "This template literal has no closing backtick. Check that the source is complete.";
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
            let generated = transpile_module("export default await Promise.resolve(1);", &name)
                .expect("all supported extensions are ESM");
            assert_eq!(generated.line_one_shift, 0);
            assert_eq!(
                generated.map.get_sources().collect::<Vec<_>>(),
                [name.as_str()]
            );
            for source in ["return 1;", "if (true) { return 1; }", "with ({}) {}"] {
                assert!(transpile_module(source, &name).is_err(), "{name}: {source}");
            }
            let typescript = "enum Choice { One, Two }; export const value: Choice = Choice.Two;";
            if matches!(extension, "ts" | "mts") {
                let generated = transpile_module(typescript, &name).unwrap();
                assert!(!generated.code.contains("enum Choice"));
                assert!(!generated.code.contains(": Choice"));
            } else {
                assert!(transpile_module(typescript, &name).is_err(), "{name}");
            }
        }
        for name in [
            "dep.cjs", "dep.cts", "dep.jsx", "dep.tsx", "dep.json", "dep",
        ] {
            assert!(
                transpile_module("export default 1;", name).is_err(),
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
                assert!(transpile_module(&source, "dep.mjs").is_ok(), "{source}");
            }
        }
        let source = "import type {T} from './types.ts'; export type {T} from '../types.mts'; export type * from '/tmp/types.ts'; export const value: T = 1;";
        assert!(transpile_module(source, "dep.ts").is_ok());
        // Resolution of dynamic specifiers, and import.meta values, belong to
        // the runtime. The compiler neither rejects nor rewrites them.
        let source = "const path = 'unsupported-package'; export default [import(path), import('https://example.org/dep.js'), import.meta.url];";
        let generated = transpile_module(source, "dep.mjs").unwrap();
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
                for result in [transpile(&source), transpile_module(&source, "dep.ts")] {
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
            for result in [transpile(source), transpile_module(source, "dep.ts")] {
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
        let generated = transpile_module(source, name).unwrap();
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
                "return await bash.text`printf '%s' café",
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
                "backtick inside",
            ),
            (r#"return bash(`echo \1`)"#, "tagged template"),
        ];
        for (source, hint) in cases {
            let error = transpile(source).err().expect("invalid source accepted");
            assert!(error.0.contains("script.ts:"), "{}", error.0);
            assert!(error.0.contains(hint), "source: {source}\n{}", error.0);
        }
        let error = transpile("console.log(await bash.text`printf '%s' café`")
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
        let error = transpile_module("const greeting = 1;\nexport default `hello", "dep.mjs")
            .err()
            .expect("invalid source accepted");
        assert!(error.0.contains("dep.mjs:2:"), "{}", error.0);
        assert!(error.0.contains("export default `hello"), "{}", error.0);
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
