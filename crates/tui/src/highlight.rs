//! Syntax colours for code a tool presentation shows.
//!
//! Core names only the file; which languages can be coloured, and how, is this
//! frontend's business. A snippet is a fragment of a file, so the parse is
//! approximate — tree-sitter recovers from the missing context well enough for
//! colour, and a language it cannot parse at all just stays uncoloured.

use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use ratatui::style::Style;
use ratatui::text::Span;
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

use crate::syntax::SyntaxPalette;
use bruh_proto::pb;

/// Capture names tree-sitter reports. It maps each query capture to the
/// longest of these that prefixes it, so the list only has to be as fine as the
/// groups a scheme is likely to tell apart. Neovim's names, plus the older ones
/// the grammars' own queries still use, which [`group`] renames.
const CAPTURES: &[&str] = &[
    "attribute",
    "boolean",
    "character",
    "comment",
    "comment.documentation",
    "constant",
    "constant.builtin",
    "constructor",
    "embedded",
    "emphasis",
    "escape",
    "function",
    "function.builtin",
    "function.call",
    "function.macro",
    "function.method",
    "keyword",
    "keyword.operator",
    "label",
    "markup.heading",
    "markup.italic",
    "markup.link",
    "markup.list",
    "markup.raw",
    "markup.strong",
    "module",
    "number",
    "operator",
    "property",
    "punctuation",
    "punctuation.bracket",
    "punctuation.delimiter",
    "punctuation.special",
    "string",
    "string.escape",
    "string.regexp",
    "string.special",
    "strong",
    "tag",
    "tag.attribute",
    "text.emphasis",
    "text.literal",
    "text.reference",
    "text.strong",
    "text.title",
    "text.uri",
    "type",
    "type.builtin",
    "variable",
    "variable.builtin",
    "variable.member",
    "variable.parameter",
];

/// The Neovim group a capture is coloured by.
fn group(capture: &str) -> String {
    let renamed = match capture {
        "text.title" => "markup.heading",
        "text.literal" => "markup.raw",
        "text.uri" => "markup.link",
        "emphasis" | "text.emphasis" => "markup.italic",
        "strong" | "text.strong" => "markup.strong",
        "text.reference" => "markup.link",
        "escape" => "string.escape",
        other => other,
    };
    format!("@{renamed}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Bash,
    C,
    Cpp,
    Css,
    Go,
    Html,
    Java,
    JavaScript,
    Json,
    Markdown,
    /// Markdown's inline grammar: emphasis, code spans, links. Reached only by
    /// injection from the block grammar, never from a file name.
    MarkdownInline,
    Proto,
    Python,
    Rust,
    Toml,
    Tsx,
    TypeScript,
    Yaml,
}

const LANGS: usize = 18;

fn lang(path: &str) -> Option<Lang> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let (_, ext) = name.rsplit_once('.')?;
    named(ext).filter(|lang| *lang != Lang::MarkdownInline)
}

/// A language by extension, by a Markdown fence's info string (`rust`,
/// `golang`, `shell`), or by the name an injection query asks for.
fn named(name: &str) -> Option<Lang> {
    Some(match name.to_ascii_lowercase().as_str() {
        "sh" | "bash" | "zsh" | "shell" | "console" => Lang::Bash,
        "c" | "h" => Lang::C,
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" | "c++" => Lang::Cpp,
        "css" => Lang::Css,
        "go" | "golang" => Lang::Go,
        "html" | "htm" => Lang::Html,
        "java" => Lang::Java,
        "js" | "mjs" | "cjs" | "jsx" | "javascript" => Lang::JavaScript,
        "json" | "jsonc" => Lang::Json,
        "md" | "markdown" => Lang::Markdown,
        "markdown_inline" => Lang::MarkdownInline,
        "proto" | "protobuf" | "proto3" => Lang::Proto,
        "py" | "pyi" | "python" => Lang::Python,
        "rs" | "rust" => Lang::Rust,
        "toml" => Lang::Toml,
        "tsx" => Lang::Tsx,
        "ts" | "mts" | "cts" | "typescript" => Lang::TypeScript,
        "yaml" | "yml" => Lang::Yaml,
        _ => return None,
    })
}

/// The block grammar's highlights, without colouring a fenced block as raw
/// text: that colour would sit under the fence's injected language and tint
/// everything it leaves uncoloured. Indented code, which has no language,
/// keeps it.
fn markdown_highlights() -> String {
    tree_sitter_md::HIGHLIGHT_QUERY_BLOCK.replace("  (fenced_code_block)\n", "")
}

/// The block grammar's injections, with paragraphs and fence bodies handed
/// over whole.
///
/// Without `include-children` the highlighter cuts every child node's range
/// out of the injected text. An `inline` node's children are what the inline
/// grammar needs to see, and a fence body's are pieces of its code, so either
/// parses as fragments and colours little. Helix patches the query the same way.
fn markdown_injections() -> &'static str {
    static QUERY: OnceLock<String> = OnceLock::new();
    QUERY.get_or_init(|| {
        tree_sitter_md::INJECTION_QUERY_BLOCK
            .replace(
                "(#set! injection.language \"markdown_inline\"))",
                "(#set! injection.language \"markdown_inline\")\n  (#set! injection.include-children))",
            )
            .replace(
                "(code_fence_content) @injection.content)",
                "(code_fence_content) @injection.content\n  (#set! injection.include-children))",
            )
    })
}

/// What the bash grammar's own query leaves out: a heredoc's closing word,
/// coloured as its opening one is, and the operators beside the few it names,
/// so `||` reads like `&&` and `2>&1` like `>`.
const BASH_HIGHLIGHTS: &str = r#"
(heredoc_end) @string
["||" "|&" ";;" "<<" "<<-" "<<<" ">&" "<&" "&>" "&>>" ">|"] @operator
"#;

/// Built once per language: compiling the queries is the expensive part.
fn config(lang: Lang) -> Option<&'static HighlightConfiguration> {
    static CONFIGS: [OnceLock<Option<HighlightConfiguration>>; LANGS] =
        [const { OnceLock::new() }; LANGS];
    CONFIGS[lang as usize]
        .get_or_init(|| {
            let js = tree_sitter_javascript::HIGHLIGHT_QUERY;
            let ts = tree_sitter_typescript::HIGHLIGHTS_QUERY;
            let (language, highlights, injections, locals) = match lang {
                Lang::Bash => (
                    tree_sitter_bash::LANGUAGE,
                    format!("{}\n{BASH_HIGHLIGHTS}", tree_sitter_bash::HIGHLIGHT_QUERY),
                    "",
                    "",
                ),
                Lang::C => (
                    tree_sitter_c::LANGUAGE,
                    tree_sitter_c::HIGHLIGHT_QUERY.to_string(),
                    "",
                    "",
                ),
                // Like TypeScript over JavaScript: C++'s query only adds to C's.
                Lang::Cpp => (
                    tree_sitter_cpp::LANGUAGE,
                    format!(
                        "{}\n{}",
                        tree_sitter_cpp::HIGHLIGHT_QUERY,
                        tree_sitter_c::HIGHLIGHT_QUERY
                    ),
                    "",
                    "",
                ),
                Lang::Css => (
                    tree_sitter_css::LANGUAGE,
                    tree_sitter_css::HIGHLIGHTS_QUERY.to_string(),
                    "",
                    "",
                ),
                Lang::Go => (
                    tree_sitter_go::LANGUAGE,
                    tree_sitter_go::HIGHLIGHTS_QUERY.to_string(),
                    "",
                    "",
                ),
                Lang::Html => (
                    tree_sitter_html::LANGUAGE,
                    tree_sitter_html::HIGHLIGHTS_QUERY.to_string(),
                    tree_sitter_html::INJECTIONS_QUERY,
                    "",
                ),
                Lang::Java => (
                    tree_sitter_java::LANGUAGE,
                    tree_sitter_java::HIGHLIGHTS_QUERY.to_string(),
                    "",
                    "",
                ),
                Lang::JavaScript => (
                    tree_sitter_javascript::LANGUAGE,
                    format!("{}\n{js}", tree_sitter_javascript::JSX_HIGHLIGHT_QUERY),
                    tree_sitter_javascript::INJECTIONS_QUERY,
                    tree_sitter_javascript::LOCALS_QUERY,
                ),
                Lang::Json => (
                    tree_sitter_json::LANGUAGE,
                    tree_sitter_json::HIGHLIGHTS_QUERY.to_string(),
                    "",
                    "",
                ),
                // The block grammar only finds headings, lists and fences; it injects
                // the inline grammar into each paragraph and a fence's own
                // language into its body.
                Lang::Markdown => (
                    tree_sitter_md::LANGUAGE,
                    markdown_highlights(),
                    markdown_injections(),
                    "",
                ),
                Lang::MarkdownInline => (
                    tree_sitter_md::INLINE_LANGUAGE,
                    tree_sitter_md::HIGHLIGHT_QUERY_INLINE.to_string(),
                    tree_sitter_md::INJECTION_QUERY_INLINE,
                    "",
                ),
                Lang::Proto => (
                    tree_sitter_proto::LANGUAGE,
                    include_str!("../queries/proto-highlights.scm").to_string(),
                    "",
                    "",
                ),
                Lang::Python => (
                    tree_sitter_python::LANGUAGE,
                    tree_sitter_python::HIGHLIGHTS_QUERY.to_string(),
                    "",
                    "",
                ),
                Lang::Rust => (
                    tree_sitter_rust::LANGUAGE,
                    tree_sitter_rust::HIGHLIGHTS_QUERY.to_string(),
                    tree_sitter_rust::INJECTIONS_QUERY,
                    "",
                ),
                Lang::Toml => (
                    tree_sitter_toml_ng::LANGUAGE,
                    tree_sitter_toml_ng::HIGHLIGHTS_QUERY.to_string(),
                    "",
                    "",
                ),
                // TypeScript's own query only adds to JavaScript's. Earlier
                // patterns win, so the TypeScript-specific ones go first.
                Lang::Tsx => (
                    tree_sitter_typescript::LANGUAGE_TSX,
                    format!(
                        "{ts}\n{}\n{js}",
                        tree_sitter_javascript::JSX_HIGHLIGHT_QUERY
                    ),
                    "",
                    tree_sitter_typescript::LOCALS_QUERY,
                ),
                Lang::TypeScript => (
                    tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
                    format!("{ts}\n{js}"),
                    "",
                    tree_sitter_typescript::LOCALS_QUERY,
                ),
                Lang::Yaml => (
                    tree_sitter_yaml::LANGUAGE,
                    tree_sitter_yaml::HIGHLIGHTS_QUERY.to_string(),
                    "",
                    "",
                ),
            };
            let mut config = HighlightConfiguration::new(
                language.into(),
                format!("{lang:?}"),
                &highlights,
                injections,
                locals,
            )
            .ok()?;
            config.configure(CAPTURES);
            Some(config)
        })
        .as_ref()
}

/// Start building, in the background, each grammar a restored transcript will
/// need: one at a time, on the thread drawing it, they are tens of
/// milliseconds each before the transcript can appear. Presentations are
/// coloured by their file's language, replies by their fences', shell
/// commands as bash.
pub fn prewarm<'a>(items: impl IntoIterator<Item = &'a pb::Entry>) {
    use crate::entry::{Kind, Role};
    use bruh_core::tool::ToolPresentation;
    let mut wanted = [false; LANGS];
    for item in items {
        let presentation = match &item.kind {
            Some(Kind::ToolResult(result)) => result
                .presentation_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<ToolPresentation>(json).ok()),
            _ => None,
        };
        match (&item.kind, presentation) {
            (_, Some(ToolPresentation::Diff(presentation))) => {
                let Some(lang) = presentation.path.as_deref().and_then(lang) else {
                    continue;
                };
                want(&mut wanted, lang);
                if lang == Lang::Markdown {
                    fences(
                        presentation.lines.iter().map(|line| line.text.as_str()),
                        &mut wanted,
                    );
                }
            }
            (Some(Kind::Message(message)), _) if crate::entry::role(message) == Role::Assistant => {
                fences(message.text.lines(), &mut wanted)
            }
            (Some(Kind::ToolCall(call)), _) if call.name == "bash" => want(&mut wanted, Lang::Bash),
            // A script's source is shown with its result.
            (_, Some(ToolPresentation::CodeExecution(report))) => {
                if let Some(lang) = named(&report.language) {
                    want(&mut wanted, lang);
                }
            }
            _ => {}
        }
    }
    for lang in ALL.into_iter().filter(|lang| wanted[*lang as usize]) {
        // Whoever needs it first waits for this build rather than repeating it.
        std::thread::spawn(move || config(lang));
    }
}

/// Start building the grammars nearly every transcript draws — its shell
/// commands and scripts — before there is a transcript to scan for them.
pub fn prewarm_tools() {
    for lang in [Lang::Bash, Lang::TypeScript] {
        std::thread::spawn(move || config(lang));
    }
}

fn want(wanted: &mut [bool; LANGS], lang: Lang) {
    wanted[lang as usize] = true;
    if lang == Lang::Markdown {
        // Paragraphs go to the inline grammar.
        wanted[Lang::MarkdownInline as usize] = true;
    }
}

/// The languages fences among `lines` name, by their info string's first word.
fn fences<'a>(lines: impl Iterator<Item = &'a str>, wanted: &mut [bool; LANGS]) {
    for line in lines {
        let line = line.trim_start();
        let Some(info) = line
            .strip_prefix("```")
            .or_else(|| line.strip_prefix("~~~"))
        else {
            continue;
        };
        let name = info
            .trim_start_matches(['`', '~'])
            .trim_start()
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '{'))
            .next()
            .unwrap_or_default();
        if let Some(lang) = named(name) {
            want(wanted, lang);
        }
    }
}

const ALL: [Lang; LANGS] = [
    Lang::Bash,
    Lang::C,
    Lang::Cpp,
    Lang::Css,
    Lang::Go,
    Lang::Html,
    Lang::Java,
    Lang::JavaScript,
    Lang::Json,
    Lang::Markdown,
    Lang::MarkdownInline,
    Lang::Proto,
    Lang::Python,
    Lang::Rust,
    Lang::Toml,
    Lang::Tsx,
    Lang::TypeScript,
    Lang::Yaml,
];

/// `source` split on `\n` into styled spans, one entry per line. `None` when the
/// file's language is unknown or the parse fails; the caller shows it plain.
pub fn lines(path: &str, source: &str, palette: &SyntaxPalette) -> Option<Vec<Vec<Span<'static>>>> {
    let runs = runs(lang(path)?, source)?;
    Some(
        source
            .split('\n')
            .zip(runs)
            .map(|(line, runs)| {
                let mut out = Vec::new();
                let mut at = 0;
                for (range, group) in runs {
                    push(&mut out, &line[at..range.start], Style::default());
                    push(&mut out, &line[range.clone()], palette.get(group));
                    at = range.end;
                }
                push(&mut out, &line[at..], Style::default());
                out
            })
            .collect(),
    )
}

type Runs = Vec<Vec<(Range<usize>, &'static str)>>;

/// Per `\n`-separated line of `source`, the byte ranges within the line that
/// a group colours, in order and never overlapping. Only the innermost group
/// counts, as in an editor.
fn runs(lang: Lang, source: &str) -> Option<Runs> {
    let root = config(lang)?;
    let mut highlighter = Highlighter::new();
    let events = highlighter
        .highlight(root, source.as_bytes(), None, None, |name| {
            named(name).and_then(config)
        })
        .ok()?;
    let mut out: Runs = vec![Vec::new()];
    let mut line_start = 0;
    let mut stack: Vec<&'static str> = Vec::new();
    for event in events {
        match event.ok()? {
            HighlightEvent::HighlightStart(h) => stack.push(groups()[h.0]),
            HighlightEvent::HighlightEnd => {
                stack.pop();
            }
            HighlightEvent::Source { start, end } => {
                let text = source.get(start..end)?;
                let mut at = start;
                for (i, piece) in text.split('\n').enumerate() {
                    if i > 0 {
                        out.push(Vec::new());
                        line_start = at;
                    }
                    if let Some(group) = stack.last()
                        && !piece.is_empty()
                    {
                        let range = at - line_start..at - line_start + piece.len();
                        out.last_mut().expect("never empty").push((range, *group));
                    }
                    at += piece.len() + 1;
                }
            }
        }
    }
    // A parse that stopped early would misalign every line after it.
    (out.len() == source.split('\n').count()).then_some(out)
}

/// Every capture's group name, for the life of the program: a highlighted
/// Markdown row keeps its group names, not colours, so a scheme change
/// repaints it.
fn groups() -> &'static [&'static str] {
    static GROUPS: OnceLock<Vec<&'static str>> = OnceLock::new();
    GROUPS.get_or_init(|| {
        CAPTURES
            .iter()
            .map(|capture| &*Box::leak(group(capture).into_boxed_str()))
            .collect()
    })
}

/// Fenced code in Markdown, by the fence's language name.
pub struct Fences {
    /// The last few blocks highlighted. A streaming reply renders the same
    /// block several times per delta — to verify a seal, and for the live tail
    /// — so without this a long block is parsed over and over.
    recent: Mutex<Vec<(u64, Arc<Runs>)>>,
}

pub static FENCES: Fences = Fences {
    recent: Mutex::new(Vec::new()),
};

impl bruh_md::Highlighter for Fences {
    fn highlight(&self, lang: &str, lines: &[&str]) -> Option<Runs> {
        let lang = named(lang).filter(|lang| *lang != Lang::MarkdownInline)?;
        let source = lines.join("\n");
        let key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            (lang as usize, &source).hash(&mut hasher);
            hasher.finish()
        };
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = recent.iter().position(|(k, _)| *k == key) {
            let hit = recent.remove(at);
            let runs = hit.1.as_ref().clone();
            recent.push(hit);
            return Some(runs);
        }
        drop(recent);
        let runs = runs(lang, &source)?;
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        if recent.len() >= 8 {
            recent.remove(0);
        }
        recent.push((key, Arc::new(runs.clone())));
        Some(runs)
    }
}

fn push(line: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if !text.is_empty() {
        line.push(Span::styled(text.to_string(), style));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarming_finds_the_languages_fences_name_as_the_renderer_does() {
        let mut wanted = [false; LANGS];
        let lines = [
            "```rust,ignore",
            "   ``` go title=\"x\"",
            "~~~python",
            "```{.java}",
            "```",
            "text ```c",
            "```markdown",
        ];
        fences(lines.into_iter(), &mut wanted);
        let found: Vec<_> = ALL
            .into_iter()
            .filter(|lang| wanted[*lang as usize])
            .collect();
        assert_eq!(
            found,
            [
                Lang::Go,
                Lang::Markdown,
                Lang::MarkdownInline,
                Lang::Python,
                Lang::Rust
            ]
        );
    }

    #[test]
    fn every_language_compiles_its_queries() {
        for (at, lang) in ALL.into_iter().enumerate() {
            // `ALL` is what prewarming walks, indexed as the configs are.
            assert_eq!(lang as usize, at, "{lang:?}");
            assert!(config(lang).is_some(), "{lang:?}");
        }
    }

    #[test]
    fn colours_a_rust_keyword_and_keeps_the_line_count() {
        let palette = SyntaxPalette::default();
        let shown = lines("src/m.rs", "fn main() {\n    let x = \"s\";\n}", &palette).unwrap();
        assert_eq!(shown.len(), 3);
        let keyword = shown[0].iter().find(|s| s.content == "fn").unwrap();
        assert_eq!(keyword.style, palette.get("@keyword"));
        let text: String = shown[1].iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "    let x = \"s\";");
    }

    #[test]
    fn markdown_colours_inline_markup_and_fenced_code_in_its_own_language() {
        let palette = SyntaxPalette::default();
        let source = "# Title\n\nSome `code` and **bold**.\n\n```rust\nfn main() {}\n```";
        let shown = lines("README.md", source, &palette).unwrap();
        let style = |row: usize, text: &str| {
            shown[row]
                .iter()
                .find(|span| span.content.contains(text))
                .map(|span| span.style)
        };
        assert_eq!(style(2, "code"), Some(palette.get("@markup.raw")));
        assert_eq!(style(2, "bold"), Some(palette.get("@markup.strong")));
        assert_eq!(style(5, "fn"), Some(palette.get("@keyword")));
        assert_eq!(style(5, "main"), Some(palette.get("@function")));
    }

    #[test]
    fn java_and_cpp_are_coloured() {
        let palette = SyntaxPalette::default();
        let src = "public void onQuery(String q) {\n    if (q != null) { return; }\n}";
        let shown = lines("Plan.java", src, &palette).unwrap();
        let keyword = palette.get("@keyword");
        assert!(
            shown[0]
                .iter()
                .any(|s| s.content == "public" && s.style == keyword)
        );
        assert!(
            shown[1]
                .iter()
                .any(|s| s.content == "if" && s.style == keyword)
        );
        let shown = lines("a.cpp", "namespace x { int f(); }", &palette).unwrap();
        assert!(
            shown[0]
                .iter()
                .any(|s| s.content == "namespace" && s.style == keyword)
        );
    }

    #[test]
    fn protobuf_is_coloured() {
        let palette = SyntaxPalette::default();
        let src = "syntax = \"proto3\";\n// A user.\nmessage User {\n  string name = 1;\n}";
        let shown = lines("api/v1/user.proto", src, &palette).unwrap();
        let style = |row: usize, text: &str| {
            shown[row]
                .iter()
                .find(|s| s.content == text)
                .map(|s| s.style)
        };
        assert_eq!(style(2, "message"), Some(palette.get("@keyword.type")));
        assert_eq!(style(2, "User"), Some(palette.get("@type")));
        assert_eq!(style(3, "string"), Some(palette.get("@type.builtin")));
        assert_eq!(style(3, "1"), Some(palette.get("@number")));
        assert_eq!(style(1, "// A user."), Some(palette.get("@comment")));
        assert_ne!(palette.get("@comment"), Style::default());
    }

    #[test]
    fn an_unknown_language_is_not_coloured() {
        let palette = SyntaxPalette::default();
        assert!(lines("notes.txt", "fn main() {}", &palette).is_none());
        assert!(lines("Makefile", "all:", &palette).is_none());
    }
}
