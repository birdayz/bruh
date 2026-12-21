use async_trait::async_trait;
use serde::Deserialize;

use super::resolve;
use crate::tool::{
    Async, Concurrency, Diff, PresentationKind, PresentationLine, Tool, ToolCtx, ToolDef, ToolOut,
    ToolPresentation, ToolRenderer,
};

#[derive(Deserialize)]
struct Args {
    path: String,
    old: Option<String>,
    new: Option<String>,
    #[serde(default)]
    replace_all: bool,
    #[serde(default, deserialize_with = "array_or_json_string")]
    edits: Option<Vec<One>>,
}

/// Accept `edits` as an array or as a JSON string containing one.
///
/// Some models send the array serialized. Rejecting it costs a round trip to
/// tell the model something it can already see, and the intent is unambiguous.
fn array_or_json_string<'de, D>(d: D) -> Result<Option<Vec<One>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => {
            serde_json::from_str(&s).map(Some).map_err(D::Error::custom)
        }
        other => serde_json::from_value(other)
            .map(Some)
            .map_err(D::Error::custom),
    }
}

/// One replacement. The single-argument form is this with the fields inlined.
#[derive(Deserialize)]
struct One {
    old: String,
    new: String,
    #[serde(default)]
    replace_all: bool,
}

/// A validated replacement, resolved to a span of the original file.
struct Span {
    start: usize,
    end: usize,
    /// Which `edits[i]` produced it — an error has to be able to say.
    from: usize,
}

pub struct Edit;

impl Edit {
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "edit".into(),
            description: "Replace exact strings in a file. `old` must appear exactly once unless \
         replace_all is set; add just enough surrounding text to make it unique \
         and no more, and keep `new` identical to `old` apart from the part you \
         actually mean to change. Several changes to one file belong in one call \
         via `edits`, each applied exactly as given and independently of the \
         others. Changes to several files are one call per file, all in the same \
         response."
                .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "old": { "type": "string", "description": "Exact text to replace, including indentation. Use the smallest text that is unique: a wider match invites changes you did not intend. Omit when using `edits`." },
                    "new": { "type": "string", "description": "Replacement text. Identical to `old` except for what you are deliberately changing. Omit when using `edits`." },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of requiring exactly one." },
                    "edits": {
                        "type": "array",
                        "description": "Several replacements applied to this file at once. Every `old` is matched against the file as it was before the call, so plan them all from one read. All of them land or none do. Each is applied exactly as written: this tool finds and replaces text, it does not check that a replacement is the right one.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old": { "type": "string", "description": "Exact text to replace, including indentation. Use the smallest text that is unique: a wider match invites changes you did not intend." },
                                "new": { "type": "string", "description": "Replacement text. Identical to `old` except for what you are deliberately changing." },
                                "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of requiring exactly one." }
                            },
                            "required": ["old", "new"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
        }
    }
}

#[async_trait]
impl Tool for Edit {
    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        Some(self)
    }

    fn files(&self) -> Option<&dyn crate::fs_op::FileSystem> {
        Some(&crate::fs_op::Local)
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        self.run_on(args, ctx, &crate::computer::Local).await
    }
}

impl Edit {
    /// Run the shared tool semantics against a selected computer.
    pub async fn run_on(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
        computer: &dyn crate::computer::Computer,
    ) -> ToolOut {
        let args: Args = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolOut::err(format!("bad arguments: {e}")),
        };
        // Two shapes, one code path below. Mixing them is refused rather than
        // resolved: a model half-migrating between the shapes would otherwise
        // have an edit silently dropped and be told the call succeeded, and
        // plan its next turn against a file state that never existed.
        // Everything else in this tool is all-or-nothing and loud about it.
        let batched = args.edits.is_some();
        if batched && (args.old.is_some() || args.new.is_some()) {
            return ToolOut::err(
                "bad arguments: pass either `old`/`new` or `edits`, not both — \
                 nothing was changed",
            );
        }
        if batched && args.replace_all {
            return ToolOut::err(
                "bad arguments: `replace_all` is per edit inside `edits`, not \
                 alongside it — nothing was changed",
            );
        }
        let edits = match args.edits {
            Some(e) if e.is_empty() => return ToolOut::err("bad arguments: `edits` is empty"),
            Some(e) => e,
            None => match (args.old, args.new) {
                (Some(old), Some(new)) => vec![One {
                    old,
                    new,
                    replace_all: args.replace_all,
                }],
                _ => return ToolOut::err("bad arguments: need `old` and `new`, or `edits`"),
            },
        };
        // `edits[2]:` only when there is a batch to index into.
        let at = |i: usize| {
            if batched {
                format!("edits[{i}]: ")
            } else {
                String::new()
            }
        };

        let path = resolve(ctx, &args.path);
        let content = match async {
            String::from_utf8(computer.read(&path).await?).map_err(anyhow::Error::from)
        }
        .await
        {
            Ok(c) => c,
            Err(e) => {
                return ToolOut::err(format!(
                    "{}: {}",
                    path.display(),
                    crate::diagnostics::model_error(&e)
                ));
            }
        };

        // Resolve every edit against the file as it was read. Matching against
        // the result of an earlier edit would ask the model to predict a file
        // state it has never seen.
        let mut spans: Vec<Span> = Vec::new();
        for (i, e) in edits.iter().enumerate() {
            if e.old.is_empty() {
                // `"".match_indices` yields a hit between every character, so
                // an empty `old` would splice `new` through the whole file.
                // Refuse it: the model wanted `write`.
                return ToolOut::err(format!(
                    "{}old is empty; use `write` to replace a whole file",
                    at(i)
                ));
            }
            if e.old == e.new {
                return ToolOut::err(format!("{}old and new are identical", at(i)));
            }
            let hits: Vec<usize> = content.match_indices(&e.old).map(|(o, _)| o).collect();
            match hits.len() {
                0 => {
                    return ToolOut::err(format!("{}{}: `old` not found", at(i), path.display()));
                }
                n if n > 1 && !e.replace_all => {
                    return ToolOut::err(format!(
                        "{}{}: `old` matches {n} times; add context to make it unique or set replace_all",
                        at(i),
                        path.display()
                    ));
                }
                _ => spans.extend(hits.into_iter().map(|start| Span {
                    start,
                    end: start + e.old.len(),
                    from: i,
                })),
            }
        }

        // Overlap is only possible between edits: `match_indices` within one
        // edit never returns overlapping hits.
        spans.sort_by_key(|s| s.start);
        for pair in spans.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if b.start < a.end {
                return ToolOut::err(format!(
                    "{}: edits[{}] and edits[{}] overlap; the result would depend on \
                     which was applied first",
                    path.display(),
                    a.from,
                    b.from
                ));
            }
        }

        // Where each edit's first match starts, in edit order. The result text
        // carries it: the model learns where its change landed, and the
        // renderer, which only ever sees request and response, can number the
        // lines it shows.
        let first_lines: Vec<usize> = (0..edits.len())
            .map(|i| {
                let start = spans.iter().find(|s| s.from == i).map_or(0, |s| s.start);
                content[..start].matches('\n').count() + 1
            })
            .collect();

        // Back to front, so a replacement that changes length cannot invalidate
        // the offsets of the edits not yet applied.
        let replacements = spans.len();
        let mut updated = content;
        for s in spans.iter().rev() {
            updated.replace_range(s.start..s.end, &edits[s.from].new);
        }

        match computer.write(&path, updated.as_bytes()).await {
            Ok(()) => ToolOut::ok(format!(
                "edited {} ({} replacement{}{})",
                path.display(),
                replacements,
                if replacements == 1 { "" } else { "s" },
                if batched {
                    format!(
                        " from {} edits, at line{} {}",
                        edits.len(),
                        if edits.len() == 1 { "" } else { "s" },
                        first_lines
                            .iter()
                            .map(usize::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                } else if replacements > 1 {
                    format!(", first at line {}", first_lines[0])
                } else {
                    format!(" at line {}", first_lines[0])
                }
            )),
            Err(e) => ToolOut::err(format!(
                "{}: {}",
                path.display(),
                crate::diagnostics::model_error(&e)
            )),
        }
    }
}

impl ToolRenderer for Edit {
    fn render(
        &self,
        args: &serde_json::Value,
        done: &crate::tool::Done,
    ) -> Option<ToolPresentation> {
        if done.is_error {
            return None;
        }
        let args: Args = serde_json::from_value(args.clone()).ok()?;
        let edits = match args.edits {
            Some(edits) => edits,
            None => vec![One {
                old: args.old?,
                new: args.new?,
                replace_all: args.replace_all,
            }],
        };
        let bases = bases(&edits, &done.text);
        let mut presentation = Diff {
            added: 0,
            removed: 0,
            lines: Vec::new(),
            path: Some(args.path),
        };
        for (at, edit) in edits.iter().enumerate() {
            let base = bases.as_ref().and_then(|b| b[at]);
            append_diff(&mut presentation, &edit.old, &edit.new, base);
        }
        Some(ToolPresentation::Diff(presentation))
    }
}

/// The line numbers the result text reports, one per edit in edit order.
/// `None` for a result that predates them or does not have one per edit.
fn reported_lines(text: &str, edits: usize) -> Option<Vec<usize>> {
    let at = text.rfind(" at line")?;
    let rest = text[at + " at line".len()..].trim_start_matches('s');
    let rest = rest.trim_start().split(')').next()?;
    let lines: Vec<usize> = rest
        .split(',')
        .map(|n| n.trim().parse().ok())
        .collect::<Option<_>>()?;
    (lines.len() == edits).then_some(lines)
}

/// Where each edit's lines start in the old and the new file, when that can be
/// known from the request and response alone.
///
/// The new file's numbering shifts by every earlier edit that changed the line
/// count. A `replace_all` edit that does is unknowable (how many matches were
/// before this one?), and so is a tie on one line where the order within the
/// line would decide it; both give up on numbering rather than guess.
fn bases(edits: &[One], text: &str) -> Option<Vec<Option<(usize, usize)>>> {
    let lines = reported_lines(text, edits.len())?;
    let delta =
        |e: &One| e.new.matches('\n').count() as isize - e.old.matches('\n').count() as isize;
    if edits.iter().any(|e| e.replace_all && delta(e) != 0) {
        return None;
    }
    let mut out = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let mut shift = 0isize;
        for (j, other) in edits.iter().enumerate() {
            if j == i || delta(other) == 0 {
                continue;
            }
            if lines[j] == lines[i] {
                return None;
            }
            if lines[j] < lines[i] {
                shift += delta(other);
            }
        }
        out.push((!edit.replace_all).then(|| {
            let old = lines[i];
            (old, old.checked_add_signed(shift).unwrap_or(old))
        }));
    }
    Some(out)
}

/// One edit as diff hunks. Lines are diffed within the edit, so unchanged lines
/// inside a large `old`/`new` pair show as context, not a removal and re-add.
/// `base` is where `old` and `new` start in their files; without it the hunk
/// header counts from the start of the snippet and lines stay unnumbered.
fn append_diff(out: &mut Diff, old: &str, new: &str, base: Option<(usize, usize)>) {
    let old: Vec<&str> = old.split('\n').collect();
    let new: Vec<&str> = new.split('\n').collect();
    append_line_diff(out, &old, &new, base);
}

/// Hunks with three lines of context between two line lists, appended to
/// `out` with its counts; `base` numbers them as in [`append_diff`].
pub(crate) fn append_line_diff(
    out: &mut Diff,
    old: &[&str],
    new: &[&str],
    base: Option<(usize, usize)>,
) {
    use similar::DiffTag;
    let ops = similar::capture_diff_slices(similar::Algorithm::Myers, old, new);
    let (old_base, new_base) = base.unwrap_or((1, 1));
    let number = |at: usize, from: usize| base.map(|_| from + at);
    for group in similar::group_diff_ops(ops, 3) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let (old_start, new_start) = (first.old_range().start, first.new_range().start);
        let (old_end, new_end) = (last.old_range().end, last.new_range().end);
        out.lines.push(PresentationLine {
            kind: PresentationKind::Hunk,
            text: format!(
                "@@ -{},{} +{},{} @@",
                old_base + old_start,
                old_end - old_start,
                new_base + new_start,
                new_end - new_start
            ),
            line: None,
        });
        for op in &group {
            let (tag, old_range, new_range) = op.as_tag_tuple();
            if tag == DiffTag::Equal {
                out.lines
                    .extend(old_range.zip(new_range).map(|(o, n)| PresentationLine {
                        kind: PresentationKind::Context,
                        text: old[o].to_string(),
                        line: number(n, new_base),
                    }));
                continue;
            }
            out.removed += old_range.len();
            out.added += new_range.len();
            out.lines.extend(old_range.map(|o| PresentationLine {
                kind: PresentationKind::Removed,
                text: old[o].to_string(),
                line: number(o, old_base),
            }));
            out.lines.extend(new_range.map(|n| PresentationLine {
                kind: PresentationKind::Added,
                text: new[n].to_string(),
                line: number(n, new_base),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use serde_json::json;

    const SRC: &str = "fn main() {\n    println!(\"a\");\n    println!(\"b\");\n}\n";

    #[tokio::test]
    async fn replaces_a_unique_string() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.rs", "old": "println!(\"a\")", "new": "println!(\"z\")" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("1 replacement"), "{}", out.text);
        assert_eq!(
            read(&ctx, "m.rs"),
            "fn main() {\n    println!(\"z\");\n    println!(\"b\");\n}\n"
        );
    }

    #[test]
    fn renderer_keeps_every_change_and_only_three_context_lines() {
        let old = "a\nb\nc\nd\nold one\nold two\ne\nf\ng\nh";
        let new = "a\nb\nc\nd\nnew one\nnew two\ne\nf\ng\nh";
        let shown = Edit
            .render(
                &json!({ "path": "m.rs", "old": old, "new": new }),
                &crate::tool::Done::ok("edited m.rs"),
            )
            .unwrap();
        let crate::tool::ToolPresentation::Diff(shown) = shown else {
            panic!("not a diff");
        };

        assert_eq!((shown.added, shown.removed), (2, 2));
        let lines: Vec<_> = shown.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            lines,
            [
                "@@ -2,8 +2,8 @@",
                "b",
                "c",
                "d",
                "old one",
                "old two",
                "new one",
                "new two",
                "e",
                "f",
                "g",
            ]
        );
        assert!(!lines.contains(&"a"));
        assert!(!lines.contains(&"h"));
        assert!(shown.lines.iter().all(|line| line.line.is_none()));
    }

    #[test]
    fn renderer_keeps_unchanged_lines_inside_an_edit_as_context() {
        let old = "one\nsame\nsame\ntwo";
        let new = "ONE\nsame\nsame\nTWO";
        let shown = Edit
            .render(
                &json!({ "path": "m.rs", "old": old, "new": new }),
                &crate::tool::Done::ok("edited m.rs (1 replacement at line 10)"),
            )
            .unwrap();
        let crate::tool::ToolPresentation::Diff(shown) = shown else {
            panic!("not a diff");
        };

        assert_eq!((shown.added, shown.removed), (2, 2));
        let lines: Vec<_> = shown
            .lines
            .iter()
            .map(|line| (line.kind, line.text.as_str(), line.line))
            .collect();
        use PresentationKind::*;
        assert_eq!(
            lines,
            [
                (Hunk, "@@ -10,4 +10,4 @@", None),
                (Removed, "one", Some(10)),
                (Added, "ONE", Some(10)),
                (Context, "same", Some(11)),
                (Context, "same", Some(12)),
                (Removed, "two", Some(13)),
                (Added, "TWO", Some(13)),
            ]
        );
        assert_eq!(shown.path.as_deref(), Some("m.rs"));
    }

    #[tokio::test]
    async fn result_reports_where_each_edit_landed_and_the_renderer_numbers_it() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "a\nb\nc\nd\ne\n");
        let args = json!({ "path": "m.txt", "edits": [
            { "old": "d", "new": "D" },
            { "old": "b", "new": "b1\nb2" },
        ]});

        let out = run(&Edit, &ctx, args.clone()).await;

        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text
                .ends_with("(2 replacements from 2 edits, at lines 4, 2)"),
            "{}",
            out.text
        );
        let shown = Edit.render(&args, &out).unwrap();
        let shown = shown.diff().unwrap();
        let numbered: Vec<_> = shown
            .lines
            .iter()
            .filter(|line| line.kind != PresentationKind::Hunk)
            .map(|line| (line.text.as_str(), line.line))
            .collect();
        // `d` moved down a line in the new file: the second edit, above it,
        // turned one line into two.
        assert_eq!(
            numbered,
            [
                ("d", Some(4)),
                ("D", Some(5)),
                ("b", Some(2)),
                ("b1", Some(2)),
                ("b2", Some(3)),
            ]
        );
    }

    #[tokio::test]
    async fn replace_all_reports_its_first_match() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "x\na\nb\na\n");

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.txt", "old": "a", "new": "z", "replace_all": true }),
        )
        .await;

        assert!(
            out.text.ends_with("(2 replacements, first at line 2)"),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn preserves_the_rest_of_the_file_byte_for_byte() {
        let (_d, ctx) = fixture();
        // No trailing newline, CRLF in the middle, tabs: all of it must survive.
        let body = "one\r\n\ttwo\nthree";
        write(&ctx, "m.txt", body);

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.txt", "old": "two", "new": "TWO" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), "one\r\n\tTWO\nthree");
    }

    #[tokio::test]
    async fn matches_multiline_text_including_indentation() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "old": "    println!(\"a\");\n    println!(\"b\");\n",
                "new": "    println!(\"only\");\n",
            }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.rs"),
            "fn main() {\n    println!(\"only\");\n}\n"
        );
    }

    #[tokio::test]
    async fn refuses_an_ambiguous_match_and_changes_nothing() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.rs", "old": "println!", "new": "eprintln!" }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("matches 2 times"), "{}", out.text);
        // The file is the real assertion: a refused edit must not be a partial one.
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[tokio::test]
    async fn replace_all_takes_every_occurrence() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "old": "println!",
                "new": "eprintln!",
                "replace_all": true,
            }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("2 replacements"), "{}", out.text);
        assert_eq!(read(&ctx, "m.rs").matches("eprintln!").count(), 2);
        assert_eq!(read(&ctx, "m.rs").matches("\nprintln!").count(), 0);
    }

    #[tokio::test]
    async fn reports_a_missing_string_without_touching_the_file() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.rs", "old": "nowhere", "new": "x" }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("not found"), "{}", out.text);
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[tokio::test]
    async fn tab_indent_does_not_match_space_indent() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        // Right text, wrong whitespace. A fuzzy matcher would "helpfully"
        // accept this and silently reindent the file.
        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.rs", "old": "\tprintln!(\"a\");", "new": "x" }),
        )
        .await;

        assert!(out.is_error);
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[tokio::test]
    async fn matching_is_substring_not_line_anchored() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        // Two spaces where the file has four. This matches — the last two of
        // the four, plus the rest — and replaces only what was named, leaving
        // the leading two spaces in place. Documented because it surprises: the
        // tool anchors nothing, it is `str::replace` with a uniqueness check.
        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.rs", "old": "  println!(\"a\");", "new": "X" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.rs"),
            "fn main() {\n  X\n    println!(\"b\");\n}\n"
        );
    }

    #[tokio::test]
    async fn replaces_once_even_when_new_contains_old() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "value");

        // The naive "replace until no matches remain" loop never terminates here.
        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.txt", "old": "value", "new": "value + value" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), "value + value");
    }

    #[tokio::test]
    async fn empty_new_deletes() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "keep\nDROP\nkeep2\n");

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.txt", "old": "DROP\n", "new": "" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), "keep\nkeep2\n");
    }

    #[tokio::test]
    async fn refuses_an_empty_old() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "abc");

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.txt", "old": "", "new": "X", "replace_all": true }),
        )
        .await;

        assert!(out.is_error, "empty `old` must be refused");
        assert_eq!(read(&ctx, "m.txt"), "abc");
    }

    #[tokio::test]
    async fn refuses_a_no_op() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "abc");

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "m.txt", "old": "abc", "new": "abc" }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("identical"), "{}", out.text);
    }

    #[tokio::test]
    async fn reports_a_missing_file_as_an_error_not_a_panic() {
        let (_d, ctx) = fixture();

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": "nope.rs", "old": "a", "new": "b" }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("nope.rs"), "{}", out.text);
    }

    #[tokio::test]
    async fn rejects_malformed_arguments() {
        let (_d, ctx) = fixture();

        // `new` missing entirely — the model does this.
        let out = run(&Edit, &ctx, json!({ "path": "m.rs", "old": "a" })).await;
        assert!(out.is_error);
        assert!(out.text.contains("bad arguments"), "{}", out.text);

        // Wrong type for a field.
        let out = run(&Edit, &ctx, json!({ "path": "m.rs", "old": 3, "new": "b" })).await;
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn batch_applies_every_edit_in_one_call() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "edits": [
                    { "old": "println!(\"a\")", "new": "println!(\"x\")" },
                    { "old": "println!(\"b\")", "new": "println!(\"y\")" },
                ],
            }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.rs"),
            "fn main() {\n    println!(\"x\");\n    println!(\"y\");\n}\n"
        );
    }

    #[tokio::test]
    async fn batch_matches_against_the_original_not_the_running_result() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "aaa\nbbb\n");

        // The first edit lengthens the file well before the second one's match.
        // Applied front to back against a mutating buffer, the second edit's
        // offset would have moved.
        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.txt",
                "edits": [
                    { "old": "aaa", "new": "aaaaaaaaaaaaaaaaaaaa" },
                    { "old": "bbb", "new": "B" },
                ],
            }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), "aaaaaaaaaaaaaaaaaaaa\nB\n");
    }

    #[tokio::test]
    async fn batch_refuses_overlapping_edits_and_changes_nothing() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "abcdef");

        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.txt",
                "edits": [
                    { "old": "abcd", "new": "X" },
                    { "old": "cdef", "new": "Y" },
                ],
            }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("overlap"), "{}", out.text);
        // Both indices, so the model knows which two to reconsider.
        assert!(out.text.contains("edits[0]"), "{}", out.text);
        assert!(out.text.contains("edits[1]"), "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), "abcdef");
    }

    #[tokio::test]
    async fn one_bad_edit_rejects_the_whole_batch() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        // The first edit is fine. A partially applied batch would leave the
        // file in a state neither the model nor the user asked for.
        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "edits": [
                    { "old": "println!(\"a\")", "new": "println!(\"x\")" },
                    { "old": "nowhere", "new": "y" },
                ],
            }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("edits[1]"), "{}", out.text);
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[tokio::test]
    async fn batch_reports_an_ambiguous_edit_by_index() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "edits": [
                    { "old": "fn main", "new": "fn run" },
                    { "old": "println!", "new": "eprintln!" },
                ],
            }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("edits[1]"), "{}", out.text);
        assert!(out.text.contains("matches 2 times"), "{}", out.text);
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[tokio::test]
    async fn batch_honours_replace_all_per_edit() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "edits": [
                    { "old": "println!", "new": "eprintln!", "replace_all": true },
                    { "old": "fn main", "new": "fn run" },
                ],
            }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.rs"),
            "fn run() {\n    eprintln!(\"a\");\n    eprintln!(\"b\");\n}\n"
        );
        assert!(out.text.contains("3 replacements"), "{}", out.text);
    }

    #[tokio::test]
    async fn accepts_edits_sent_as_a_json_string() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        // Models do this. Refusing it costs a round trip to report something
        // the model can already see.
        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "edits": "[{\"old\": \"println!(\\\"a\\\")\", \"new\": \"println!(\\\"x\\\")\"}]",
            }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.rs"),
            "fn main() {\n    println!(\"x\");\n    println!(\"b\");\n}\n"
        );
    }

    #[tokio::test]
    async fn refuses_both_shapes_at_once_and_changes_nothing() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        // A model half-migrating between the shapes. Resolving this silently
        // drops one of its edits and reports success.
        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "old": "fn main", "new": "fn run",
                "edits": [{ "old": "println!(\"a\")", "new": "println!(\"x\")" }],
            }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.contains("not both"), "{}", out.text);
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[tokio::test]
    async fn refuses_top_level_replace_all_beside_edits() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit,
            &ctx,
            json!({
                "path": "m.rs",
                "replace_all": true,
                "edits": [{ "old": "println!", "new": "eprintln!" }],
            }),
        )
        .await;

        assert!(out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[tokio::test]
    async fn an_empty_edits_array_is_a_bad_argument() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "abc");

        let out = run(&Edit, &ctx, json!({ "path": "m.txt", "edits": [] })).await;
        assert!(out.is_error);
        assert!(out.text.contains("bad arguments"), "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), "abc");
    }

    #[tokio::test]
    async fn handles_absolute_paths_and_utf8() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "héllo 🦀 wörld");
        let abs = ctx.cwd.join("m.txt");

        let out = run(
            &Edit,
            &ctx,
            json!({ "path": abs.to_str().unwrap(), "old": "🦀", "new": "crab" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), "héllo crab wörld");
    }
}
