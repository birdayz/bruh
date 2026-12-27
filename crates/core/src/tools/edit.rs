use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::resolve;
use crate::tool::{
    Async, BuiltinSettings, Concurrency, Diff, PresentationKind, PresentationLine, Tool, ToolCtx,
    ToolDef, ToolOut, ToolPresentation, ToolRenderer,
};

mod patch;

#[derive(Deserialize)]
struct Args {
    path: Option<String>,
    old: Option<String>,
    new: Option<String>,
    #[serde(default)]
    replace_all: bool,
    #[serde(default, deserialize_with = "array_or_json_string")]
    edits: Option<Vec<One>>,
    patch: Option<String>,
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

/// A validated replacement of a byte span of the original file.
struct Replacement {
    start: usize,
    end: usize,
    new: String,
    /// Which edit, hunk or block produced it — an error has to be able to say.
    from: usize,
}

/// How `edit` addresses text and what it reports (`tools.edit.strategy`).
/// Both are designs worth keeping, chosen per model or benchmark arm; each
/// owns its documentation, its input forms and its result and error text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditStrategy {
    /// Exact substring replacement; a one-line result; a plain error on a
    /// miss.
    Exact,
    /// Exact substring replacement, or a Codex patch or SEARCH/REPLACE
    /// blocks; text found nowhere exactly may still match with its
    /// indentation shifted by one uniform offset when every line of `new`
    /// can move by it too, `new` re-indented alike;
    /// the result shows the changed lines with context, and a miss names the
    /// nearest match.
    #[default]
    ExactFeedback,
}

impl EditStrategy {
    fn style(self) -> &'static dyn Style {
        match self {
            EditStrategy::Exact => &Exact,
            EditStrategy::ExactFeedback => &ExactFeedback,
        }
    }

    /// The tool description: the strategy's summary, then its body.
    pub fn description(self) -> String {
        let style = self.style();
        format!("{} {}", style.summary(), style.body())
    }

    pub fn parameters(self) -> serde_json::Value {
        let old_doc = "Exact text to replace, including indentation. Use the smallest text that is unique: a wider match invites changes you did not intend.";
        let new_doc =
            "Replacement text. Identical to `old` except for what you are deliberately changing.";
        let mut parameters = serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                "old": { "type": "string", "description": format!("{old_doc} Omit when using `edits`.") },
                "new": { "type": "string", "description": format!("{new_doc} Omit when using `edits`.") },
                "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of requiring exactly one." },
                "edits": {
                    "type": "array",
                    "description": "Several replacements applied to this file at once. Every `old` is matched against the file as it was before the call, so plan them all from one read. All of them land or none do. Each is applied exactly as written: this tool finds and replaces text, it does not check that a replacement is the right one.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old": { "type": "string", "description": old_doc },
                            "new": { "type": "string", "description": new_doc },
                            "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of requiring exactly one." }
                        },
                        "required": ["old", "new"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["path"],
            "additionalProperties": false
        });
        if let Some(patch) = self.style().patch_doc() {
            parameters["properties"]["patch"] =
                serde_json::json!({ "type": "string", "description": patch });
            parameters["properties"]["path"]["description"] = serde_json::json!(
                "File path, absolute or relative to the working directory. With `patch` it may be omitted, since a patch names its files; given, every file the patch names must be this one, and SEARCH/REPLACE blocks that name no file apply to it."
            );
            if let Some(object) = parameters.as_object_mut() {
                object.remove("required");
            }
        }
        parameters
    }

    pub fn definition(self) -> ToolDef {
        ToolDef {
            name: "edit".into(),
            description: self.description(),
            parameters: self.parameters(),
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
        }
    }
}

/// What a strategy owns: its documentation, which inputs it takes, and how
/// it reports a result and a miss.
trait Style: Sync {
    /// One sentence: what the tool is, in any delivery form.
    fn summary(&self) -> &'static str;
    /// The rest of the description: how to call it, what it returns.
    fn body(&self) -> &'static str;
    /// The `patch` argument's description, when the strategy takes patches.
    fn patch_doc(&self) -> Option<&'static str> {
        None
    }
    /// The result for one edited file, below its summary line.
    fn edited(&self, summary: String, updated: &str, changed: &[(usize, usize)]) -> String;
    /// The error for text `old` that is not in the file. `what` names it
    /// (`old`, a hunk's lines) and `rule` says how it must match.
    fn not_found(&self, what: &str, rule: &str, content: &str, old: &str) -> String;
    /// How often text matched, at byte offsets `hits`, for an error.
    fn ambiguous(&self, content: &str, hits: &[usize]) -> String;
    /// Whether text that is not in the file may still match with its
    /// indentation shifted by one uniform offset ([`shifted`]).
    fn shifts(&self) -> bool {
        false
    }
}

const BODY: &str = "`old` must appear exactly once unless replace_all is set; add just enough \
     surrounding text to make it unique and no more, and keep `new` identical to `old` apart \
     from the part you actually mean to change. Several changes to one file belong in one call \
     via `edits`, each applied exactly as given and independently of the others. Changes to \
     several files are one call per file, all in the same response.";

/// Main's behaviour: substring replacement, one line back.
struct Exact;

impl Style for Exact {
    fn summary(&self) -> &'static str {
        "Replace exact strings in a file."
    }
    fn body(&self) -> &'static str {
        BODY
    }
    fn edited(&self, summary: String, _: &str, _: &[(usize, usize)]) -> String {
        summary
    }
    fn not_found(&self, what: &str, _: &str, _: &str, _: &str) -> String {
        format!("{what} not found")
    }
    fn ambiguous(&self, _: &str, hits: &[usize]) -> String {
        format!("{} times", hits.len())
    }
}

/// The changed lines on success, the nearest match on a miss, and patches.
struct ExactFeedback;

impl Style for ExactFeedback {
    fn summary(&self) -> &'static str {
        "Replace exact strings in a file; the result shows the changed lines, numbered with \
         context, so the file need not be read back."
    }
    fn body(&self) -> &'static str {
        concat!(
            "`old` must appear exactly once unless replace_all is set; add just enough \
             surrounding text to make it unique and no more, and keep `new` identical to `old` apart \
             from the part you actually mean to change. Several changes to one file belong in one call \
             via `edits`, each applied as given and independently of the others. Changes to \
             several files are one call per file, all in the same response, or one `patch`. ",
            "Text found nowhere exactly but once with every line's indentation shifted by the same \
             amount still matches; `new` is then re-indented by that amount and the result says so \
             (not when a line of `new` is shallower than `old`'s indentation). \
             A miss names the most similar lines in the file and what differs. `patch` instead takes \
             a Codex apply_patch body or aider SEARCH/REPLACE blocks."
        )
    }
    fn patch_doc(&self) -> Option<&'static str> {
        Some(
            "Instead of `old`/`new`/`edits`: a Codex apply_patch body (`*** Begin Patch`, then per \
             file `*** Update File: <path>` with `@@` hunks of ' ' context, '-' removed and '+' \
             added lines, `*** Add File: <path>` with '+' lines, or `*** Delete File: <path>`, \
             then `*** End Patch`; any number of files), or aider SEARCH/REPLACE blocks (a file \
             name line, `<<<<<<< SEARCH`, exact lines, `=======`, new lines, `>>>>>>> REPLACE`). \
             Each hunk's context and '-' lines, and each SEARCH text, must match exactly once \
             (a hunk after the previous one and after its `@@ <line>`, if given); a SEARCH text \
             may also match once with its indentation uniformly shifted, as `old` may. All files \
             land or none do.",
        )
    }
    fn edited(&self, summary: String, updated: &str, changed: &[(usize, usize)]) -> String {
        format!("{summary}\n{}", excerpt(updated, changed))
    }
    fn not_found(&self, what: &str, rule: &str, content: &str, old: &str) -> String {
        not_found(&format!("{what} not found; {rule}"), content, old)
    }
    fn ambiguous(&self, content: &str, hits: &[usize]) -> String {
        format!(
            "{} times, at lines {}",
            hits.len(),
            hit_lines(content, hits)
        )
    }
    fn shifts(&self) -> bool {
        true
    }
}

pub struct Edit {
    strategy: EditStrategy,
}

impl Default for Edit {
    fn default() -> Self {
        Self::new(EditStrategy::default())
    }
}

impl Edit {
    pub fn new(strategy: EditStrategy) -> Self {
        Self { strategy }
    }

    pub fn definition(&self) -> ToolDef {
        self.strategy.definition()
    }

    fn style(&self) -> &'static dyn Style {
        self.strategy.style()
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

    /// A new strategy replaces this one's part of the description, leaving
    /// what a wrapper appended, and its parameters.
    fn configure(
        &self,
        settings: &BuiltinSettings,
        def: &ToolDef,
    ) -> Option<(Arc<dyn Tool>, ToolDef)> {
        if settings.edit == self.strategy {
            return None;
        }
        let next = settings.edit;
        let mut def = def.clone();
        def.description = match def.description.strip_prefix(&self.strategy.description()) {
            Some(rest) => format!("{}{rest}", next.description()),
            None => next.description(),
        };
        let fresh = next.parameters();
        if let (Some(properties), Some(own)) = (
            def.parameters
                .get_mut("properties")
                .and_then(serde_json::Value::as_object_mut),
            fresh["properties"].as_object(),
        ) {
            properties.remove("patch");
            properties.extend(own.clone());
        }
        if let Some(object) = def.parameters.as_object_mut() {
            match fresh.get("required") {
                Some(required) => object.insert("required".into(), required.clone()),
                None => object.remove("required"),
            };
        }
        Some((Arc::new(Edit::new(next)), def))
    }

    async fn run_on_computer(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
        computer: &dyn crate::computer::Computer,
    ) -> Option<ToolOut> {
        Some(self.run_on(args, ctx, computer).await)
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        self.run_on(args, ctx, &crate::computer::Local).await
    }
}

/// A file change a patch has planned and checked, not yet made.
enum Planned {
    Write {
        path: PathBuf,
        content: String,
        create: bool,
        result: String,
    },
    Delete {
        path: PathBuf,
        result: String,
    },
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
        if let Some(patch) = &args.patch {
            if self.style().patch_doc().is_none() {
                return ToolOut::err(
                    "bad arguments: this edit takes `old`/`new` or `edits`; `patch` is not \
                     accepted — nothing was changed",
                );
            }
            if args.old.is_some() || args.new.is_some() || args.edits.is_some() || args.replace_all
            {
                return ToolOut::err(
                    "bad arguments: pass either `patch` or `old`/`new`/`edits`, not both — \
                     nothing was changed",
                );
            }
            return self.patch(args.path.as_deref(), patch, ctx, computer).await;
        }
        let Some(path) = args.path else {
            return ToolOut::err("bad arguments: missing `path`");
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

        let path = resolve(ctx, &path);
        let content = match read_text(computer, &path).await {
            Ok(c) => c,
            Err(e) => return ToolOut::err(e),
        };
        let (mut replacements, notes) = match self.plan(&content, &edits, &path, "`old`", at) {
            Ok(r) => r,
            Err(e) => return ToolOut::err(e),
        };
        let (updated, changed) = match apply(&content, &mut replacements, |i| format!("edits[{i}]"))
        {
            Ok(done) => done,
            Err(e) => return ToolOut::err(format!("{}: {e}", path.display())),
        };
        if updated == content {
            return ToolOut::err(unchanged(&path));
        }
        let first = first_lines(&content, &replacements, edits.len());
        let count = replacements.len();
        let summary = format!(
            "edited {} ({} replacement{}{}){}",
            path.display(),
            count,
            plural(count),
            if batched {
                format!(
                    " from {} edits, at line{} {}",
                    edits.len(),
                    plural(edits.len()),
                    joined(&first)
                )
            } else if count > 1 {
                format!(", first at line {}", first[0])
            } else {
                format!(" at line {}", first[0])
            },
            noted(&notes),
        );
        match computer.write(&path, updated.as_bytes()).await {
            Ok(()) => ToolOut::ok(self.style().edited(summary, &updated, &changed)),
            Err(e) => ToolOut::err(format!(
                "{}: {}",
                path.display(),
                crate::diagnostics::model_error(&e)
            )),
        }
    }

    /// Resolve every edit against the file as it was read. Matching against
    /// the result of an earlier edit would ask the model to predict a file
    /// state it has never seen. Besides the replacements, the notes the
    /// result must carry: how an edit that matched only with its
    /// indentation shifted was applied.
    fn plan(
        &self,
        content: &str,
        edits: &[One],
        path: &Path,
        what: &str,
        at: impl Fn(usize) -> String,
    ) -> Result<(Vec<Replacement>, Vec<String>), String> {
        let mut out = Vec::new();
        let mut notes = Vec::new();
        for (i, e) in edits.iter().enumerate() {
            if e.old.is_empty() {
                // `"".match_indices` yields a hit between every character, so
                // an empty `old` would splice `new` through the whole file.
                // Refuse it: the model wanted `write`.
                return Err(format!(
                    "{}old is empty; use `write` to replace a whole file",
                    at(i)
                ));
            }
            if e.old == e.new {
                return Err(format!("{}old and new are identical", at(i)));
            }
            let spans = occurrences(content, &e.old, e.replace_all);
            let hits: Vec<usize> = spans.iter().map(|s| s.0).collect();
            let mut rule = "it must match the file exactly, including whitespace".to_string();
            if hits.is_empty() && !e.replace_all && self.style().shifts() {
                match shifted(content, &e.old, &e.new) {
                    Shift::None => {}
                    Shift::Shallow { line, ours } => {
                        // A SEARCH/REPLACE block has no `old` or `new`.
                        let (new, old) = if what == "`old`" {
                            ("`new`", "old's")
                        } else {
                            ("the REPLACE text", "the SEARCH text's")
                        };
                        rule.push_str(&format!(
                            "; with its indentation shifted it matches at line {}, but {new} has \
                             a line shallower than {old} indentation ({ours}), so {new} cannot \
                             be shifted consistently and nothing was applied",
                            line + 1
                        ));
                    }
                    Shift::One(found) => {
                        notes.push(format!("{}{what} {}", at(i), found.note));
                        out.push(Replacement {
                            start: found.start,
                            end: found.end,
                            new: reline(
                                content,
                                (found.start, found.end),
                                &e.old,
                                &e.new,
                                &found.new,
                            ),
                            from: i,
                        });
                        continue;
                    }
                    Shift::Many(lines) => {
                        return Err(format!(
                            "{}{}: {what} not found; it must match the file exactly, including \
                             whitespace. With its indentation shifted it matches {} times, at \
                             lines {}, so nothing was applied; copy the file's indentation and \
                             add context to make it unique",
                            at(i),
                            path.display(),
                            lines.len(),
                            line_numbers(&lines)
                        ));
                    }
                }
            }
            match hits.len() {
                0 => {
                    return Err(format!(
                        "{}{}: {}",
                        at(i),
                        path.display(),
                        self.style().not_found(what, &rule, content, &e.old)
                    ));
                }
                n if n > 1 && !e.replace_all => {
                    return Err(format!(
                        "{}{}: {what} matches {}; add context to make it unique{}",
                        at(i),
                        path.display(),
                        self.style().ambiguous(content, &hits),
                        if what == "`old`" {
                            " or set replace_all"
                        } else {
                            ""
                        }
                    ));
                }
                _ => out.extend(spans.into_iter().map(|(start, end)| Replacement {
                    start,
                    end,
                    // A `\r` the model wrote is meant: its text goes in as written.
                    new: if e.old.contains('\r') || e.new.contains('\r') {
                        e.new.clone()
                    } else {
                        reline(content, (start, end), &e.old, &e.new, &e.new)
                    },
                    from: i,
                })),
            }
        }
        Ok((out, notes))
    }

    /// Apply a patch body: every file it names is planned and checked
    /// before any is written, so one bad hunk changes nothing.
    async fn patch(
        &self,
        path: Option<&str>,
        text: &str,
        ctx: &ToolCtx,
        computer: &dyn crate::computer::Computer,
    ) -> ToolOut {
        let parsed = match patch::parse(text) {
            Ok(p) => p,
            Err(e) => return ToolOut::err(format!("{e} — nothing was changed")),
        };
        let given = path.map(|p| resolve(ctx, p));
        let planned = match parsed {
            patch::Patch::Codex(ops) => self.plan_codex(ops, given, ctx, computer).await,
            patch::Patch::SearchReplace(blocks) => {
                self.plan_blocks(blocks, given, ctx, computer).await
            }
        };
        let planned = match planned.and_then(|p| nested(&p).map(|()| p)) {
            Ok(p) => p,
            Err(e) => return ToolOut::err(format!("{e} — nothing was changed")),
        };
        let mut done: Vec<String> = Vec::new();
        let mut results = Vec::new();
        for change in planned {
            let (path, outcome, result) = match change {
                Planned::Write {
                    path,
                    content,
                    create,
                    result,
                } => {
                    let outcome = async {
                        if let Some(dir) = path.parent() {
                            computer.create_dir_all(dir).await?;
                        }
                        if create {
                            computer.write_new(&path, content.as_bytes()).await
                        } else {
                            computer.write(&path, content.as_bytes()).await
                        }
                    }
                    .await;
                    (path, outcome, result)
                }
                Planned::Delete { path, result } => {
                    let outcome = computer.remove_file(&path).await;
                    (path, outcome, result)
                }
            };
            if let Err(e) = outcome {
                let applied = if done.is_empty() {
                    "nothing was changed".to_string()
                } else {
                    format!("already changed: {}", done.join(", "))
                };
                return ToolOut::err(format!(
                    "{}: {}; {applied}",
                    path.display(),
                    crate::diagnostics::model_error(&e)
                ));
            }
            done.push(path.display().to_string());
            results.push(result);
        }
        results.retain(|r: &String| !r.is_empty());
        ToolOut::ok(results.join("\n"))
    }

    async fn plan_codex(
        &self,
        ops: Vec<patch::FileOp>,
        given: Option<PathBuf>,
        ctx: &ToolCtx,
        computer: &dyn crate::computer::Computer,
    ) -> Result<Vec<Planned>, String> {
        let mut seen = std::collections::BTreeSet::new();
        let mut planned = Vec::new();
        for op in ops {
            let path = named(ctx, op.path(), given.as_deref())?;
            if !seen.insert(path.clone()) {
                return Err(format!(
                    "the patch names {} twice; put all its hunks in one `*** Update File` section",
                    path.display()
                ));
            }
            match op {
                patch::FileOp::Add { content, .. } => {
                    require_missing(computer, &path).await?;
                    let lines = file_lines(&content).len();
                    planned.push(Planned::Write {
                        result: format!(
                            "created {} ({lines} line{})",
                            path.display(),
                            plural(lines)
                        ),
                        path,
                        content,
                        create: true,
                    });
                }
                patch::FileOp::Delete { .. } => {
                    computer
                        .read(&path)
                        .await
                        .map_err(|e| file_error(&path, &e))?;
                    planned.push(Planned::Delete {
                        result: format!("deleted {}", path.display()),
                        path,
                    });
                }
                patch::FileOp::Update { move_to, hunks, .. } => {
                    let content = read_text(computer, &path).await?;
                    let mut replacements = self
                        .hunks(&content, &hunks)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    let (updated, changed) =
                        apply(&content, &mut replacements, |i| format!("hunk {}", i + 1))
                            .map_err(|e| format!("{}: {e}", path.display()))?;
                    let first = first_lines(&content, &replacements, hunks.len());
                    let target = match &move_to {
                        Some(to) => {
                            let to = resolve(ctx, to);
                            if !seen.insert(to.clone()) {
                                return Err(format!("the patch names {} twice", to.display()));
                            }
                            require_missing(computer, &to).await?;
                            to
                        }
                        None => path.clone(),
                    };
                    if target == path && updated == content {
                        return Err(unchanged(&path));
                    }
                    let count = replacements.len();
                    let mut summary = format!(
                        "edited {} ({} replacement{} from {} hunk{}, at line{} {})",
                        path.display(),
                        count,
                        plural(count),
                        hunks.len(),
                        plural(hunks.len()),
                        plural(first.len()),
                        joined(&first)
                    );
                    if count == 0 {
                        summary = format!("moved {} to {}", path.display(), target.display());
                    } else if target != path {
                        summary.push_str(&format!(", moved to {}", target.display()));
                    }
                    planned.push(Planned::Write {
                        result: if count == 0 {
                            summary
                        } else {
                            self.style().edited(summary, &updated, &changed)
                        },
                        path: target.clone(),
                        content: updated,
                        create: target != path,
                    });
                    if target != path {
                        planned.push(Planned::Delete {
                            path,
                            result: String::new(),
                        });
                    }
                }
            }
        }
        Ok(planned)
    }

    /// A hunk's context and removed lines, found once in the file after the
    /// previous hunk (or first after its `@@` line, which must itself be
    /// found once), become one replacement of those lines; the context lines
    /// keep the file's text, so a whitespace-tolerant match never rewrites
    /// them.
    fn hunks(&self, content: &str, hunks: &[patch::Hunk]) -> Result<Vec<Replacement>, String> {
        use patch::{Found, Kind};
        let raw = if content.is_empty() {
            Vec::new()
        } else {
            file_lines(content)
        };
        let mut lines: Vec<&str> = raw
            .iter()
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        // Byte span of each line's text, without its terminator.
        let mut spans = Vec::with_capacity(raw.len());
        let mut start = 0;
        for (raw, text) in raw.iter().zip(&lines) {
            spans.push((start, start + text.len()));
            start += raw.len() + 1;
        }
        // A BOM is no part of the first line, and stays where it is.
        if let Some(first) = lines.first_mut()
            && let Some(rest) = first.strip_prefix('\u{feff}')
        {
            *first = rest;
            spans[0].0 = '\u{feff}'.len_utf8();
        }
        let line_start = |i: usize| spans.get(i).map_or(content.len(), |s| s.0);
        let eol = match content.find('\n') {
            Some(i) if i > 0 && content.as_bytes()[i - 1] == b'\r' => "\r\n",
            _ => "\n",
        };
        let final_newline = content.ends_with('\n');
        // Line `i`'s own ending, or the file's where it has none.
        let ending = |i: usize| match &content[spans[i].1..line_start(i + 1)] {
            t if t.ends_with('\n') => t,
            _ => eol,
        };
        let mut out: Vec<Replacement> = Vec::new();
        let mut from = 0;
        for (h, hunk) in hunks.iter().enumerate() {
            let label = format!("hunk {}", h + 1);
            let after = |from: usize| {
                if from == 0 {
                    String::new()
                } else {
                    format!(" after line {from}")
                }
            };
            if let Some(anchor) = &hunk.context {
                match patch::seek(&lines, &[anchor.as_str()], from, false) {
                    Found::At(i) => from = i + 1,
                    Found::Missing => {
                        return Err(format!(
                            "{label}: its `@@ {anchor}` line is not in the file{}",
                            after(from)
                        ));
                    }
                    Found::Ambiguous(hits) => {
                        return Err(format!(
                            "{label}: its `@@ {anchor}` line matches {} times{}, at lines {}; \
                             name a line that is unique",
                            hits.len(),
                            after(from),
                            line_numbers(&hits)
                        ));
                    }
                }
            }
            let mut lines_of: Vec<(Kind, &str)> =
                hunk.lines.iter().map(|(k, l)| (*k, l.as_str())).collect();
            let mut old = hunk.old();
            if old.is_empty() {
                // Pure insertion: after the `@@` line, or at the end of the
                // file when there is none.
                let at = if hunk.context.is_some() {
                    from
                } else {
                    lines.len()
                };
                let near = at.checked_sub(1).map_or(eol, ending);
                let added: Vec<&str> = lines_of.iter().map(|(_, l)| *l).collect();
                let text = added.join(near);
                out.push(if at < lines.len() {
                    Replacement {
                        start: spans[at].0,
                        end: spans[at].0,
                        new: format!("{text}{near}"),
                        from: h,
                    }
                } else if content.is_empty() || final_newline {
                    Replacement {
                        start: content.len(),
                        end: content.len(),
                        new: format!("{text}{near}"),
                        from: h,
                    }
                } else {
                    Replacement {
                        start: content.len(),
                        end: content.len(),
                        new: format!("{near}{text}"),
                        from: h,
                    }
                });
                continue;
            }
            let mut found = patch::seek(&lines, &old, from, hunk.end_of_file);
            // Codex retries without a trailing blank line, which models add.
            // Only a context line: a blank line to remove must be there.
            if found == Found::Missing
                && let Some(at) = lines_of.iter().rposition(|(k, _)| *k != Kind::Added)
                && lines_of[at] == (Kind::Context, "")
            {
                old.pop();
                lines_of.remove(at);
                found = patch::seek(&lines, &old, from, hunk.end_of_file);
            }
            let at = match found {
                Found::At(at) => at,
                // An `@@` line is how the format disambiguates: the hunk is
                // the first match after it, as Codex's instructions say.
                Found::Ambiguous(hits) if hunk.context.is_some() => hits[0],
                Found::Missing => {
                    return Err(format!(
                        "{label}: {}",
                        self.style().not_found(
                            "its context and '-' lines",
                            "they must match lines of the file, apart from surrounding \
                             whitespace and typographic punctuation",
                            content,
                            &old.join("\n")
                        )
                    ));
                }
                Found::Ambiguous(hits) => {
                    return Err(format!(
                        "{label}: its context and '-' lines match {} times{}, at lines {}; add \
                         context lines, or an `@@` line naming the enclosing function or class",
                        hits.len(),
                        after(from),
                        line_numbers(&hits)
                    ));
                }
            };
            // The hunk's lines with their endings. A context line keeps the
            // file's; an added one takes that of the line it replaces, or
            // else of the line before it.
            let mut new = String::new();
            let mut index = at;
            let mut near = at.checked_sub(1).map_or(eol, ending);
            let mut last_ending = 0;
            for (kind, text) in &lines_of {
                let (text, end) = match kind {
                    Kind::Context => {
                        near = ending(index);
                        index += 1;
                        (lines[index - 1], near)
                    }
                    Kind::Removed => {
                        near = ending(index);
                        index += 1;
                        continue;
                    }
                    Kind::Added => (*text, near),
                };
                new.push_str(text);
                new.push_str(end);
                last_ending = end.len();
            }
            let last = at + old.len() - 1;
            let end = line_start(last + 1);
            let mut start = spans[at].0;
            // Whether the file ends in a newline stays as it is.
            if end == content.len() && !final_newline {
                if !new.is_empty() {
                    new.truncate(new.len() - last_ending);
                } else if at > 0 {
                    match out.last_mut() {
                        // The hunk before wrote the line before, and its ending.
                        Some(before) if before.end == start && before.new.ends_with('\n') => {
                            before.new.pop();
                            if before.new.ends_with('\r') {
                                before.new.pop();
                            }
                        }
                        _ => start = spans[at - 1].1,
                    }
                }
            }
            out.push(Replacement {
                start,
                end,
                new,
                from: h,
            });
            from = last + 1;
        }
        Ok(out)
    }

    /// SEARCH/REPLACE blocks, grouped by file, as exact edits against each
    /// file as it was read.
    async fn plan_blocks(
        &self,
        blocks: Vec<patch::Block>,
        given: Option<PathBuf>,
        ctx: &ToolCtx,
        computer: &dyn crate::computer::Computer,
    ) -> Result<Vec<Planned>, String> {
        let mut files: Vec<(PathBuf, Vec<(usize, patch::Block)>)> = Vec::new();
        for (i, block) in blocks.into_iter().enumerate() {
            let path = match (&block.path, &given) {
                (Some(name), _) => named(ctx, name, given.as_deref())?,
                (None, Some(given)) => given.clone(),
                (None, None) => {
                    return Err(format!(
                        "SEARCH/REPLACE block {} names no file; put its path on the line \
                         before `<<<<<<< SEARCH`, or pass `path`",
                        i + 1
                    ));
                }
            };
            match files.iter_mut().find(|(p, _)| *p == path) {
                Some((_, list)) => list.push((i, block)),
                None => files.push((path, vec![(i, block)])),
            }
        }
        let mut planned = Vec::new();
        for (path, blocks) in files {
            let label = |i: usize| format!("SEARCH/REPLACE block {}: ", i + 1);
            let content = match computer.read(&path).await {
                Ok(bytes) => {
                    Some(String::from_utf8(bytes).map_err(|e| file_error(&path, &e.into()))?)
                }
                Err(e)
                    if crate::computer::is_not_found(&e)
                        && blocks.iter().all(|(_, b)| b.search.is_empty()) =>
                {
                    require_missing(computer, &path).await?;
                    None
                }
                Err(e) => return Err(file_error(&path, &e)),
            };
            let Some(content) = content else {
                // A new file: aider writes the REPLACE text of empty SEARCH blocks.
                let content: String = blocks.iter().map(|(_, b)| b.replace.as_str()).collect();
                let lines = file_lines(&content).len();
                planned.push(Planned::Write {
                    result: format!("created {} ({lines} line{})", path.display(), plural(lines)),
                    path,
                    content,
                    create: true,
                });
                continue;
            };
            let mut edits = Vec::new();
            let mut appended = Vec::new();
            for (i, block) in &blocks {
                let (mut search, mut replace) = (block.search.clone(), block.replace.clone());
                if search.is_empty() {
                    let end = content.len();
                    if !replace.contains('\r') {
                        replace = reline(&content, (end, end), "", &replace, &replace);
                    }
                    appended.push((*i, replace));
                    continue;
                }
                // The file's last line may lack the newline every SEARCH line has.
                if !content.ends_with('\n')
                    && occurrences(&content, &search, true).is_empty()
                    && let Some(s) = search.strip_suffix('\n')
                {
                    let s = s.strip_suffix('\r').unwrap_or(s);
                    if occurrences(&content, s, false)
                        .last()
                        .is_some_and(|&(_, end)| end == content.len())
                    {
                        search = s.to_string();
                        if let Some(r) = replace.strip_suffix('\n') {
                            replace = r.strip_suffix('\r').unwrap_or(r).to_string();
                        }
                    }
                }
                edits.push((
                    *i,
                    One {
                        old: search,
                        new: replace,
                        replace_all: false,
                    },
                ));
            }
            let ones: Vec<One> = edits
                .iter()
                .map(|(_, e)| One {
                    old: e.old.clone(),
                    new: e.new.clone(),
                    replace_all: false,
                })
                .collect();
            let (mut replacements, notes) =
                self.plan(&content, &ones, &path, "the SEARCH text", |k| {
                    label(edits[k].0)
                })?;
            for (i, text) in appended {
                replacements.push(Replacement {
                    start: content.len(),
                    end: content.len(),
                    new: text,
                    from: ones.len() + i,
                });
            }
            let numbered = |k: usize| {
                edits
                    .get(k)
                    .map_or(k.saturating_sub(ones.len()), |(i, _)| *i)
            };
            let (updated, changed) = apply(&content, &mut replacements, |k| {
                format!("SEARCH/REPLACE blocks {}", numbered(k) + 1)
            })
            .map_err(|e| format!("{}: {e}", path.display()))?;
            if updated == content {
                return Err(unchanged(&path));
            }
            let count = replacements.len();
            let lines: Vec<usize> = replacements
                .iter()
                .map(|r| line_at(&content, r.start))
                .collect();
            let summary = format!(
                "edited {} ({} replacement{} from {} block{}, at line{} {}){}",
                path.display(),
                count,
                plural(count),
                blocks.len(),
                plural(blocks.len()),
                plural(lines.len()),
                joined(&lines),
                noted(&notes)
            );
            planned.push(Planned::Write {
                result: self.style().edited(summary, &updated, &changed),
                path,
                content: updated,
                create: false,
            });
        }
        Ok(planned)
    }
}

/// The file a patch names, which must be `given` when there is one.
fn named(ctx: &ToolCtx, name: &str, given: Option<&Path>) -> Result<PathBuf, String> {
    let path = resolve(ctx, name);
    match given {
        Some(given) if path != given && !given.ends_with(name) => Err(format!(
            "the patch names {name}, but `path` is {}; leave `path` out for a patch of other \
             or several files",
            given.display()
        )),
        Some(given) => Ok(given.to_path_buf()),
        None => Ok(path),
    }
}

async fn read_text(
    computer: &dyn crate::computer::Computer,
    path: &Path,
) -> Result<String, String> {
    async { String::from_utf8(computer.read(path).await?).map_err(anyhow::Error::from) }
        .await
        .map_err(|e| file_error(path, &e))
}

fn file_error(path: &Path, error: &anyhow::Error) -> String {
    format!(
        "{}: {}",
        path.display(),
        crate::diagnostics::model_error(error)
    )
}

async fn require_missing(
    computer: &dyn crate::computer::Computer,
    path: &Path,
) -> Result<(), String> {
    if computer
        .entry_exists(path)
        .await
        .map_err(|e| file_error(path, &e))?
    {
        Err(format!("{}: destination already exists", path.display()))
    } else {
        Ok(())
    }
}

fn unchanged(path: &Path) -> String {
    format!(
        "{}: the edits leave the file as it is; nothing to change",
        path.display()
    )
}

/// A patch cannot write a file and another one inside it: the second write
/// would fail after the first had happened.
fn nested(planned: &[Planned]) -> Result<(), String> {
    let writes = || {
        planned.iter().filter_map(|change| match change {
            Planned::Write { path, .. } => Some(path),
            Planned::Delete { .. } => None,
        })
    };
    for outer in writes() {
        if let Some(inner) = writes().find(|p| *p != outer && p.starts_with(outer)) {
            return Err(format!(
                "the patch writes {} as a file and {} inside it",
                outer.display(),
                inner.display()
            ));
        }
    }
    Ok(())
}

/// The byte spans of `old` in `content`. A line break of an `old` written
/// without `\r` matches `\r\n` too. With `all`, the matches `replace_all`
/// replaces; without, every position `old` starts at, so that overlapping
/// matches are not taken for one.
fn occurrences(content: &str, old: &str, all: bool) -> Vec<(usize, usize)> {
    // Where in the view a `\r` was taken out.
    let mut removed = Vec::new();
    let view: std::borrow::Cow<str> = if old.contains('\r') || !content.contains("\r\n") {
        content.into()
    } else {
        for (i, (at, _)) in content.match_indices("\r\n").enumerate() {
            removed.push(at - i);
        }
        content.replace("\r\n", "\n").into()
    };
    let mut starts = Vec::new();
    if all {
        starts.extend(view.match_indices(old).map(|(at, _)| at));
    } else {
        let step = old.chars().next().map_or(1, char::len_utf8);
        let mut from = 0;
        while let Some(at) = view.get(from..).and_then(|rest| rest.find(old)) {
            starts.push(from + at);
            from += at + step;
        }
    }
    let original = |at: usize| at + removed.partition_point(|&r| r < at);
    starts
        .into_iter()
        .map(|at| (original(at), original(at + old.len())))
        .collect()
}

/// `text`, which replaces `span` of `content`, with line breaks as the file
/// has them there. A line `new` keeps from the start or end of `old` keeps
/// its own ending, also in a file that mixes them.
fn reline(content: &str, span: (usize, usize), old: &str, new: &str, text: &str) -> String {
    if !content.contains("\r\n") {
        return text.to_string();
    }
    let ending = |line: &str| if line.ends_with("\r\n") { "\r\n" } else { "\n" };
    let breaks: Vec<&str> = content[span.0..span.1]
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(ending)
        .collect();
    // With no break replaced: that of the line the text is on, or, on the
    // last line, of the one before.
    let around = || {
        let next = content[span.1..].find('\n').map(|at| span.1 + at);
        next.or_else(|| content[..span.0].rfind('\n'))
            .map_or("\n", |at| ending(&content[..=at]))
    };
    let old: Vec<&str> = old.split('\n').collect();
    let new: Vec<&str> = new.split('\n').collect();
    let kept_after = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let lines: Vec<&str> = text.split('\n').collect();
    let count = lines.len() - 1;
    let mut out = String::with_capacity(text.len() + count);
    for (i, line) in lines.iter().enumerate() {
        if i == count {
            out.push_str(line);
            break;
        }
        out.push_str(line.strip_suffix('\r').unwrap_or(line));
        // Counted from the end for the lines kept there, else from the start.
        let same = if i + kept_after > count {
            breaks.len().checked_sub(count - i)
        } else {
            Some(i)
        };
        out.push_str(
            same.and_then(|k| breaks.get(k))
                .or(breaks.last())
                .copied()
                .unwrap_or_else(around),
        );
    }
    out
}

/// Check `replacements` for overlap, then apply them: the new text, and
/// where each replacement landed in it. `name` says which edit an index is.
fn apply(
    content: &str,
    replacements: &mut [Replacement],
    name: impl Fn(usize) -> String,
) -> Result<(String, Vec<(usize, usize)>), String> {
    // Overlap is only possible between edits: the matches one edit replaces
    // never overlap.
    replacements.sort_by_key(|r| (r.start, r.end));
    for pair in replacements.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if b.start < a.end {
            return Err(format!(
                "{} and {} overlap; the result would depend on which was applied first",
                name(a.from),
                name(b.from)
            ));
        }
    }
    // Where each replacement lands in the new file, front to back: every
    // earlier replacement shifts it by its change in length. The result
    // shows these regions, so the model need not read the file back.
    let mut changed = Vec::with_capacity(replacements.len());
    let mut shift = 0isize;
    for r in replacements.iter() {
        let start = r.start.checked_add_signed(shift).unwrap_or(r.start);
        changed.push((start, start + r.new.len()));
        shift += r.new.len() as isize - (r.end - r.start) as isize;
    }
    // Back to front, so a replacement that changes length cannot invalidate
    // the offsets of the edits not yet applied.
    let mut updated = content.to_string();
    for r in replacements.iter().rev() {
        updated.replace_range(r.start..r.end, &r.new);
    }
    Ok((updated, changed))
}

/// Where each edit's first match starts, in edit order. The result text
/// carries it: the model learns where its change landed, and the renderer,
/// which only ever sees request and response, can number the lines it shows.
fn first_lines(content: &str, replacements: &[Replacement], edits: usize) -> Vec<usize> {
    (0..edits)
        .map(|i| {
            let start = replacements
                .iter()
                .find(|r| r.from == i)
                .map_or(0, |r| r.start);
            line_at(content, start)
        })
        .collect()
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn joined(numbers: &[usize]) -> String {
    numbers
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// 1-based line numbers of 0-based line indices, the first ten.
fn line_numbers(indices: &[usize]) -> String {
    let mut shown: Vec<String> = indices
        .iter()
        .take(10)
        .map(|i| (i + 1).to_string())
        .collect();
    if indices.len() > 10 {
        shown.push(format!("… ({} more)", indices.len() - 10));
    }
    shown.join(", ")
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
        if let Some(text) = &args.patch {
            return render_patch(text, args.path);
        }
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
            path: args.path,
        };
        for (at, edit) in edits.iter().enumerate() {
            let base = bases.as_ref().and_then(|b| b[at]);
            append_diff(&mut presentation, &edit.old, &edit.new, base);
        }
        Some(ToolPresentation::Diff(presentation))
    }
}

/// A patch of one file as a diff of its hunks or blocks; a patch of several
/// files has no single diff and shows as its result text.
fn render_patch(text: &str, path: Option<String>) -> Option<ToolPresentation> {
    let mut presentation = Diff {
        added: 0,
        removed: 0,
        lines: Vec::new(),
        path: None,
    };
    match patch::parse(text).ok()? {
        patch::Patch::Codex(ops) => {
            let [op] = ops.as_slice() else {
                return None;
            };
            presentation.path = Some(op.path().to_string());
            match op {
                patch::FileOp::Update { hunks, .. } => {
                    for hunk in hunks {
                        let new: Vec<&str> = hunk
                            .lines
                            .iter()
                            .filter(|(k, _)| *k != patch::Kind::Removed)
                            .map(|(_, l)| l.as_str())
                            .collect();
                        append_line_diff(&mut presentation, &hunk.old(), &new, None);
                    }
                }
                patch::FileOp::Add { content, .. } => {
                    append_line_diff(&mut presentation, &[], &file_lines(content), None);
                }
                patch::FileOp::Delete { .. } => return None,
            }
        }
        patch::Patch::SearchReplace(blocks) => {
            let first = blocks.first()?.path.clone().or(path);
            if blocks.iter().any(|b| b.path.is_some() && b.path != first) {
                return None;
            }
            presentation.path = first;
            for block in &blocks {
                append_diff(
                    &mut presentation,
                    block.search.strip_suffix('\n').unwrap_or(&block.search),
                    block.replace.strip_suffix('\n').unwrap_or(&block.replace),
                    None,
                );
            }
        }
    }
    Some(ToolPresentation::Diff(presentation))
}

/// The line numbers the result text reports, one per edit in edit order.
/// `None` for a result that predates them or does not have one per edit.
/// Only the first line is the summary; the excerpt below it is file text.
fn reported_lines(text: &str, edits: usize) -> Option<Vec<usize>> {
    let text = text.lines().next()?;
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

/// Unchanged lines shown around each changed region of a result.
const CONTEXT: usize = 3;
/// A changed region longer than this shows only its head and tail: the model
/// wrote those lines and needs to see where they landed, not all of them again.
const CHANGED_SHOWN: usize = 12;
/// Most file lines one result or error shows.
const EXCERPT_LINES: usize = 60;
/// Characters of one line shown before it is clipped.
const LINE_CHARS: usize = 200;
/// Differing lines a not-found error describes.
const NOTES: usize = 6;
/// Line-pair comparisons the nearest-match search may make; beyond it a
/// not-found error just says so.
const SEARCH_BUDGET: usize = 4_000_000;

/// A file's lines, without the empty one after a final newline.
pub(super) fn file_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.len() > 1 && lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// The 1-based line that byte `offset` of `text` is on.
fn line_at(text: &str, offset: usize) -> usize {
    // The last byte of a changed range can be inside a UTF-8 character.
    // Rounding down to its start cannot skip a newline.
    let end = text.floor_char_boundary(offset);
    text[..end].matches('\n').count() + 1
}

/// The lines of the matches, for an ambiguous `old`: the model picks one and
/// widens `old` there, instead of searching the file for them.
fn hit_lines(content: &str, hits: &[usize]) -> String {
    let mut shown: Vec<String> = hits
        .iter()
        .take(10)
        .map(|&h| line_at(content, h).to_string())
        .collect();
    if hits.len() > 10 {
        shown.push(format!("… ({} more)", hits.len() - 10));
    }
    shown.join(", ")
}

fn clip(line: &str) -> String {
    match line.char_indices().nth(LINE_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_string(),
    }
}

/// `numbers` (1-based, ascending) of `lines` in `cat -n` style, `…` for a gap.
fn numbered(lines: &[&str], numbers: impl IntoIterator<Item = usize>) -> String {
    let numbers: Vec<usize> = numbers
        .into_iter()
        .filter(|&n| n >= 1 && n <= lines.len())
        .collect();
    let width = numbers.last().map_or(1, |n| n.to_string().len());
    let mut out = Vec::new();
    let mut prev: Option<usize> = None;
    for (shown, &n) in numbers.iter().enumerate() {
        if shown == EXCERPT_LINES {
            out.push(format!(
                "… ({} more lines not shown)",
                numbers.len() - shown
            ));
            break;
        }
        if prev.is_some_and(|p| n > p + 1) {
            out.push("…".to_string());
        }
        out.push(format!("{n:>width$}\t{}", clip(lines[n - 1])));
        prev = Some(n);
    }
    out.join("\n")
}

/// The changed regions of the new file, `changed` as byte ranges into it,
/// numbered and with [`CONTEXT`] lines around each.
fn excerpt(updated: &str, changed: &[(usize, usize)]) -> String {
    let lines = file_lines(updated);
    let total = lines.len();
    let mut show = std::collections::BTreeSet::new();
    for &(start, end) in changed {
        let first = line_at(updated, start).min(total);
        let last = if end > start {
            line_at(updated, end - 1)
        } else {
            first
        }
        .min(total);
        show.extend(first.saturating_sub(CONTEXT).max(1)..first);
        show.extend(last + 1..=(last + CONTEXT).min(total));
        if last - first + 1 > CHANGED_SHOWN {
            show.extend(first..first + CHANGED_SHOWN / 2);
            show.extend(last + 1 - CHANGED_SHOWN / 4..=last);
        } else {
            show.extend(first..=last);
        }
    }
    numbered(&lines, show)
}

/// Sorted character bigrams of a line, for a similarity score.
fn bigrams(line: &str) -> Vec<(char, char)> {
    let chars: Vec<char> = line.chars().collect();
    let mut out: Vec<(char, char)> = chars.windows(2).map(|w| (w[0], w[1])).collect();
    if out.is_empty() {
        out.extend(chars.first().map(|&c| (c, c)));
    }
    out.sort_unstable();
    out
}

fn common(a: &[(char, char)], b: &[(char, char)]) -> usize {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                n += 1;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

/// Whether line `i` of a `k`-line `old` matches file line `file` as far as
/// a substring can: `old` may start mid-line and end mid-line.
fn line_matches(i: usize, k: usize, old: &str, file: &str) -> bool {
    old == file
        || (k == 1 && file.contains(old))
        || (k > 1 && i == 0 && file.ends_with(old))
        || (k > 1 && i == k - 1 && file.starts_with(old))
}

fn no_space(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// How alike line `i` of `old` and a file line are, from 0 to 1. Whitespace
/// differences score high: they are the usual reason for a miss.
fn line_score(
    i: usize,
    k: usize,
    old: &str,
    file: &str,
    ob: &[(char, char)],
    fb: &[(char, char)],
) -> f64 {
    if line_matches(i, k, old, file) {
        return 1.0;
    }
    if old.trim() == file.trim() {
        return 0.9;
    }
    if no_space(old) == no_space(file) {
        return 0.85;
    }
    if ob.is_empty() || fb.is_empty() {
        return 0.0;
    }
    let shared = common(ob, fb) as f64;
    // A first, last or only line may be a fragment of the file's line: score
    // how much of it the file line contains, not how alike the two are.
    let fragment = k == 1 || i == 0 || i == k - 1;
    let score = if fragment {
        shared / ob.len() as f64
    } else {
        2.0 * shared / (ob.len() + fb.len()) as f64
    };
    0.8 * score
}

fn indent(line: &str) -> String {
    let lead: Vec<char> = line
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    if lead.is_empty() {
        return "no indentation".into();
    }
    let count = |c: char| lead.iter().filter(|&&l| l == c).count();
    let name = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    match (count(' '), count('\t')) {
        (s, 0) => name(s, "space"),
        (0, t) => name(t, "tab"),
        (s, t) => format!("{} and {}", name(t, "tab"), name(s, "space")),
    }
}

/// What differs between a line of `old` and the file's line, in a few words.
fn difference(old: &str, file: &str) -> String {
    if file.trim_end_matches('\r') == old && file.ends_with('\r') {
        return "the file has CRLF line endings".into();
    }
    if old.trim_start() == file.trim_start() {
        return format!(
            "indentation: the file has {} where old has {}",
            indent(file),
            indent(old)
        );
    }
    if old.trim_end() == file.trim_end() {
        return "trailing whitespace differs".into();
    }
    if no_space(old) == no_space(file) {
        return "whitespace inside the line differs".into();
    }
    let (o, f): (Vec<char>, Vec<char>) = (old.chars().collect(), file.chars().collect());
    let prefix = o.iter().zip(&f).take_while(|(a, b)| a == b).count();
    let suffix = o[prefix..]
        .iter()
        .rev()
        .zip(f[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let part = |s: &[char]| -> String {
        let text: String = s.iter().take(60).collect();
        if s.len() > 60 {
            format!("{text}…")
        } else {
            text
        }
    };
    let (o, f) = (
        part(&o[prefix..o.len() - suffix]),
        part(&f[prefix..f.len() - suffix]),
    );
    match (o.is_empty(), f.is_empty()) {
        (true, _) => format!("the file has `{f}` that old lacks"),
        (_, true) => format!("old has `{o}` that the file lacks"),
        _ => format!("the file has `{f}` where old has `{o}`"),
    }
}

/// The notes of [`Edit::plan`] on lines of their own below the summary line,
/// which must stay first: the renderer reads its line numbers.
fn noted(notes: &[String]) -> String {
    notes.iter().map(|n| format!("\n{n}")).collect()
}

/// Text `old` that matched only with its indentation shifted.
struct Shifted {
    start: usize,
    end: usize,
    /// `new`, re-indented by the same offset.
    new: String,
    /// How it matched, for the result: `matched with its indentation shifted …`.
    note: String,
}

enum Shift {
    None,
    One(Shifted),
    /// Several regions match, at these 0-based lines: nothing is applied.
    Many(Vec<usize>),
    /// One region matches, at this 0-based line, but a line of `new` is
    /// shallower than `old`'s common indentation (`ours`, in words), so
    /// `new` cannot be shifted consistently: nothing is applied.
    Shallow {
        line: usize,
        ours: String,
    },
}

fn blank(line: &str) -> bool {
    line.trim_matches([' ', '\t']).is_empty()
}

/// A line's leading spaces and tabs.
fn lead(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// The leading whitespace every non-blank line shares; `None` without one.
fn common_lead<'a>(lines: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut common: Option<&str> = None;
    for line in lines.into_iter().filter(|l| !blank(l)) {
        let own = lead(line);
        common = Some(match common {
            None => own,
            Some(c) => {
                &c[..c
                    .bytes()
                    .zip(own.bytes())
                    .take_while(|(a, b)| a == b)
                    .count()]
            }
        });
    }
    common
}

/// Find `old` with its indentation shifted by one offset for the whole block.
///
/// Models copy a block one level too deep or too shallow (most often from a
/// rendering that indents the text it shows, such as a script's YAML-like
/// result): every line differs from the file by the same leading whitespace,
/// and the relative indentation is right. Region and `old` are compared with
/// their common leading whitespace removed; blank lines match blank lines. A
/// first line without indentation may start mid-line, as an exact `old` may,
/// and a last line may end mid-line. `new` is re-indented the same way:
/// `old`'s common indentation becomes the file's on every non-blank line,
/// which must all start with it ([`Shift::Shallow`] otherwise).
fn shifted(content: &str, old: &str, new: &str) -> Shift {
    let mut want: Vec<&str> = old.split('\n').collect();
    let whole_lines = want.len() > 1 && want.last() == Some(&"");
    if whole_lines {
        want.pop();
    }
    let k = want.len();
    // Lines are compared without their line ending, so an `old` written with
    // `\r\n` matches too.
    for (i, line) in want.iter_mut().enumerate() {
        if i + 1 < k || whole_lines {
            *line = line.strip_suffix('\r').unwrap_or(line);
        }
    }
    // Starts mid-line: `old` begins at text, not at indentation.
    let fragment = k > 1 && !blank(want[0]) && lead(want[0]).is_empty();
    let body = usize::from(fragment);
    let Some(ours) = common_lead(want[body..].iter().copied()) else {
        return Shift::None;
    };
    let mut starts = Vec::new();
    let mut raw = Vec::new();
    let mut at = 0;
    for line in content.split('\n') {
        starts.push(at);
        raw.push(line);
        at += line.len() + 1;
    }
    if content.ends_with('\n') {
        starts.pop();
        raw.pop();
    }
    let lines: Vec<&str> = raw
        .iter()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if k > lines.len() || lines.len().saturating_mul(k) > SEARCH_BUDGET {
        return Shift::None;
    }
    let mut found: Vec<(usize, &str)> = Vec::new();
    'window: for j in 0..=lines.len() - k {
        let window = &lines[j..j + k];
        if fragment && !(window[0].len() > want[0].len() && window[0].ends_with(want[0])) {
            continue;
        }
        if whole_lines && j + k == lines.len() && !content.ends_with('\n') {
            continue;
        }
        if (body..k).any(|i| blank(want[i]) != blank(window[i])) {
            continue;
        }
        let Some(theirs) = common_lead(window[body..].iter().copied()) else {
            continue;
        };
        if theirs == ours {
            continue;
        }
        for i in body..k {
            if blank(want[i]) {
                continue;
            }
            let (o, f) = (&want[i][ours.len()..], &window[i][theirs.len()..]);
            let ends_mid_line = k > 1 && i == k - 1 && !whole_lines && f.starts_with(o);
            if o != f && !ends_mid_line {
                continue 'window;
            }
        }
        found.push((j, theirs));
    }
    let (j, theirs) = match found.as_slice() {
        [] => return Shift::None,
        [one] => *one,
        many => return Shift::Many(many.iter().map(|(j, _)| j + body).collect()),
    };
    let last = j + k - 1;
    let start = starts[j]
        + if fragment {
            lines[j].len() - want[0].len()
        } else {
            0
        };
    let end = if whole_lines {
        starts[last] + raw[last].len() + 1
    } else if blank(want[k - 1]) {
        starts[last] + lines[last].len()
    } else {
        starts[last] + theirs.len() + want[k - 1].len() - ours.len()
    };
    // Every non-blank line of `new` moves by the same offset, so its
    // relative indentation is kept. A line shallower than `old`'s common
    // indentation cannot move with the rest: kept in place it would detach
    // the lines after it from their block, moved by part of the offset it
    // would change the structure. Either is a guess, so nothing is applied.
    let mut lines_new = Vec::new();
    let pieces: Vec<&str> = new.split('\n').collect();
    for (n, line) in pieces.iter().enumerate() {
        // `reline` gives every line break the file's ending.
        let line = if n + 1 < pieces.len() {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        };
        if (n == 0 && fragment) || blank(line) {
            lines_new.push(line.to_string());
        } else if let Some(rest) = line.strip_prefix(ours) {
            lines_new.push(format!("{theirs}{rest}"));
        } else {
            return Shift::Shallow {
                line: j + body,
                ours: indent(ours),
            };
        }
    }
    // A count of spaces only when both are spaces; a mixed indentation's
    // byte difference is no number of spaces.
    let spaces = |s: &str| s.bytes().all(|b| b == b' ');
    let note = if spaces(ours) && spaces(theirs) {
        format!(
            "matched with its indentation shifted by {:+} spaces: the file has {} where it has \
             {}; `new` was re-indented the same way",
            theirs.len() as isize - ours.len() as isize,
            indent(theirs),
            indent(ours)
        )
    } else {
        format!(
            "matched with its indentation shifted: the file has {} where it has {}; `new` was \
             re-indented the same way",
            indent(theirs),
            indent(ours)
        )
    };
    Shift::One(Shifted {
        start,
        end,
        new: lines_new.join("\n"),
        note,
    })
}

/// The error for an `old` that is not in the file: where the most similar
/// lines are, what differs line by line, and those lines as they are, so the
/// model can correct `old` without reading the file again.
fn not_found(head: &str, content: &str, old: &str) -> String {
    let mut file = file_lines(content);
    if !old.contains('\r') {
        for line in &mut file {
            *line = line.strip_suffix('\r').unwrap_or(line);
        }
    }
    let mut want: Vec<&str> = old.split('\n').collect();
    if want.len() > 1 && want.last() == Some(&"") {
        want.pop();
    }
    let k = want.len();
    if k > file.len() || file.len().saturating_mul(k) > SEARCH_BUDGET {
        return head.into();
    }
    let fb: Vec<_> = file.iter().map(|l| bigrams(l.trim())).collect();
    let wb: Vec<_> = want.iter().map(|l| bigrams(l.trim())).collect();
    let mut best = (0.0, 0);
    for j in 0..=file.len() - k {
        let score: f64 = (0..k)
            .map(|i| line_score(i, k, want[i], file[j + i], &wb[i], &fb[j + i]))
            .sum();
        if score > best.0 {
            best = (score, j);
        }
    }
    let (score, at) = best;
    if score / (k as f64) < 0.5 {
        return format!("{head}, and no lines in the file are similar to it");
    }
    let differing: Vec<usize> = (0..k)
        .filter(|&i| !line_matches(i, k, want[i], file[at + i]))
        .collect();
    let span = if k == 1 {
        format!("line {}", at + 1)
    } else {
        format!("lines {}-{}", at + 1, at + k)
    };
    let mut out = format!("{head}. The most similar text is at {span}:");
    for &i in differing.iter().take(NOTES) {
        out.push_str(&format!(
            "\n  line {}: {}",
            at + i + 1,
            difference(want[i], file[at + i])
        ));
    }
    if differing.len() > NOTES {
        out.push_str(&format!(
            "\n  … {} more lines differ",
            differing.len() - NOTES
        ));
    }
    if differing.is_empty() {
        out.push_str(
            "\n  the line breaks differ (a newline `old` has or lacks at its start or end)",
        );
    }
    // The file's text to copy from: all of it when short, else the lines
    // that differ.
    let shown: Vec<usize> = if k <= 10 {
        (at + 1..=at + k).collect()
    } else {
        differing.iter().take(NOTES).map(|i| at + i + 1).collect()
    };
    out.push('\n');
    out.push_str(&numbered(&file, shown));
    out
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use serde_json::json;

    const SRC: &str = "fn main() {\n    println!(\"a\");\n    println!(\"b\");\n}\n";

    fn exact() -> Edit {
        Edit::new(EditStrategy::Exact)
    }

    #[tokio::test]
    async fn exact_strategy_reports_one_line_and_plain_errors() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &exact(),
            &ctx,
            json!({ "path": "m.rs", "old": "println!(\"a\")", "new": "println!(\"z\")" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text.lines().count(), 1, "{}", out.text);
        assert!(
            out.text.ends_with("(1 replacement at line 2)"),
            "{}",
            out.text
        );

        let missing = run(
            &exact(),
            &ctx,
            json!({ "path": "m.rs", "old": "println!(\"q\")", "new": "x" }),
        )
        .await;
        assert!(missing.is_error);
        assert!(
            missing.text.ends_with(": `old` not found"),
            "{}",
            missing.text
        );

        let twice = run(
            &exact(),
            &ctx,
            json!({ "path": "m.rs", "old": "println!", "new": "print!" }),
        )
        .await;
        assert!(twice.is_error);
        assert!(
            twice.text.ends_with(
                ": `old` matches 2 times; add context to make it unique or set replace_all"
            ),
            "{}",
            twice.text
        );
    }

    #[tokio::test]
    async fn exact_strategy_refuses_a_patch_and_does_not_advertise_one() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);
        let def = exact().definition();
        assert!(def.parameters["properties"].get("patch").is_none());
        assert_eq!(def.parameters["required"], json!(["path"]));
        assert!(
            def.description
                .starts_with("Replace exact strings in a file. ")
        );

        let out = run(
            &exact(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: m.rs\n-}\n+} // end\n*** End Patch" }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("`patch` is not accepted"), "{}", out.text);
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[test]
    fn feedback_strategy_documents_the_excerpt_and_patches() {
        let def = Edit::default().definition();
        assert!(
            def.parameters["properties"]["patch"]["description"]
                .as_str()
                .unwrap()
                .contains("*** Begin Patch")
        );
        assert!(def.parameters.get("required").is_none());
        assert!(
            def.description.contains("changed lines"),
            "{}",
            def.description
        );
    }

    #[test]
    fn configure_switches_strategy_and_keeps_what_a_wrapper_added() {
        let feedback = Edit::default();
        let mut def = feedback.definition();
        def.description
            .push_str("\nRuns on this agent's attached computer.");
        def.parameters["properties"]["computer"] = json!({ "type": "string" });
        let same = BuiltinSettings::default();
        assert!(feedback.configure(&same, &def).is_none());

        let settings = BuiltinSettings {
            edit: EditStrategy::Exact,
            ..BuiltinSettings::default()
        };
        let (_tool, exact_def) = feedback.configure(&settings, &def).unwrap();
        assert_eq!(
            exact_def.description,
            format!(
                "{}\nRuns on this agent's attached computer.",
                EditStrategy::Exact.description()
            )
        );
        assert!(exact_def.parameters["properties"].get("patch").is_none());
        assert!(exact_def.parameters["properties"].get("computer").is_some());
        assert_eq!(exact_def.parameters["required"], json!(["path"]));

        // And back.
        let (_tool, back) = Edit::new(EditStrategy::Exact)
            .configure(&same, &exact_def)
            .unwrap();
        assert_eq!(back.description, def.description);
        assert_eq!(back.parameters, def.parameters);
    }

    const PY: &str = "def a():\n    x = 1\n    return x\n\n\ndef b():\n    x = 1\n    return x\n";

    #[tokio::test]
    async fn a_codex_patch_applies_several_hunks_and_shows_each() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: m.py\n@@ def a():\n-    x = 1\n+    x = 2\n@@ def b():\n     x = 1\n-    return x\n+    return x + 1\n*** End Patch\n" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.py"),
            "def a():\n    x = 2\n    return x\n\n\ndef b():\n    x = 1\n    return x + 1\n"
        );
        let first = out.text.lines().next().unwrap();
        assert!(
            first.ends_with("(2 replacements from 2 hunks, at lines 2, 7)"),
            "{}",
            out.text
        );
        assert!(out.text.contains("2\t    x = 2"), "{}", out.text);
        assert!(out.text.contains("8\t    return x + 1"), "{}", out.text);
    }

    #[tokio::test]
    async fn an_ambiguous_hunk_is_reported_not_guessed() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "patch": "*** Begin Patch\n*** Update File: m.py\n@@\n     x = 1\n-    return x\n+    return 0\n*** End Patch" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text
                .contains("hunk 1: its context and '-' lines match 2 times, at lines 2, 7"),
            "{}",
            out.text
        );
        assert!(out.text.ends_with("nothing was changed"), "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), PY);
    }

    #[tokio::test]
    async fn a_hunk_that_misses_names_the_nearest_lines() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: m.py\n@@ def b():\n-    x = 3\n+    x = 4\n*** End Patch" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text
                .contains("hunk 1: its context and '-' lines not found"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("the file has `1` where old has `3`"),
            "{}",
            out.text
        );
        assert_eq!(read(&ctx, "m.py"), PY);
    }

    #[tokio::test]
    async fn whitespace_tolerant_context_keeps_the_file_text() {
        let (_d, ctx) = fixture();
        write(&ctx, "t.txt", "keep  \nold\nkeep too\n");
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: t.txt\n keep\n-old\n+new\n keep too\n*** End Patch" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "t.txt"), "keep  \nnew\nkeep too\n");
    }

    #[tokio::test]
    async fn a_patch_keeps_crlf_line_endings() {
        let (_d, ctx) = fixture();
        write(&ctx, "w.bat", "a\r\nb\r\nc\r\n");
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: w.bat\n a\n-b\n+b1\n+b2\n c\n*** End Patch" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "w.bat"), "a\r\nb1\r\nb2\r\nc\r\n");
    }

    #[tokio::test]
    async fn insertion_deletion_and_end_of_file_hunks() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: m.py\n@@ def a():\n+    \"\"\"A.\"\"\"\n@@ def b():\n-    x = 1\n-    return x\n+    pass\n*** End of File\n*** End Patch" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.py"),
            "def a():\n    \"\"\"A.\"\"\"\n    x = 1\n    return x\n\n\ndef b():\n    pass\n"
        );

        write(&ctx, "d.txt", "one\ntwo\nthree\n");
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: d.txt\n one\n-two\n three\n*** End Patch" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "d.txt"), "one\nthree\n");
    }

    #[tokio::test]
    async fn a_multi_file_patch_adds_updates_and_deletes() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        write(&ctx, "gone.txt", "bye\n");
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Add File: pkg/new.py\n+print('hi')\n*** Update File: m.py\n@@ def a():\n-    x = 1\n+    x = 9\n*** Delete File: gone.txt\n*** End Patch" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "pkg/new.py"), "print('hi')\n");
        assert!(read(&ctx, "m.py").starts_with("def a():\n    x = 9\n"));
        assert!(!ctx.cwd.join("gone.txt").exists());
        assert!(out.text.contains("created "), "{}", out.text);
        assert!(out.text.contains("deleted "), "{}", out.text);
    }

    #[tokio::test]
    async fn add_and_move_refuse_existing_destinations_before_changing_any_file() {
        let (_d, ctx) = fixture();
        write(&ctx, "old.txt", "keep\n");
        write(&ctx, "source.txt", "source\n");
        for operation in [
            "*** Add File: old.txt\n+new",
            "*** Update File: source.txt\n*** Move to: old.txt",
        ] {
            let out = run(
                &Edit::default(),
                &ctx,
                json!({ "patch": format!("*** Begin Patch\n*** Add File: fresh.txt\n+fresh\n{operation}\n*** End Patch") }),
            )
            .await;
            assert!(out.is_error, "{}", out.text);
            assert!(out.text.contains("old.txt"), "{}", out.text);
            assert_eq!(read(&ctx, "old.txt"), "keep\n");
            assert_eq!(read(&ctx, "source.txt"), "source\n");
            assert!(!ctx.cwd.join("fresh.txt").exists());
        }
    }

    #[tokio::test]
    async fn patch_creation_refuses_a_dangling_symlink() {
        let (_d, ctx) = fixture();
        let link = ctx.cwd.join("link");
        crate::tools::test_fs::symlink("target.txt", &link);
        write(&ctx, "source.txt", "keep\n");
        for patch in [
            "*** Begin Patch\n*** Add File: link\n+new\n*** End Patch",
            "*** Begin Patch\n*** Add File: fresh.txt\n+fresh\n*** Update File: source.txt\n*** Move to: link\n*** End Patch",
            "link\n<<<<<<< SEARCH\n=======\nnew\n>>>>>>> REPLACE\n",
        ] {
            let out = run(&Edit::default(), &ctx, json!({ "patch": patch })).await;
            assert!(out.is_error, "{}", out.text);
            assert!(
                out.text.contains("destination already exists"),
                "{}",
                out.text
            );
            assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("target.txt"));
            assert!(!ctx.cwd.join("target.txt").exists());
            assert!(!ctx.cwd.join("fresh.txt").exists());
            assert_eq!(read(&ctx, "source.txt"), "keep\n");
        }
    }

    #[tokio::test]
    async fn destination_probe_errors_abort_patch_planning() {
        let (_d, ctx) = fixture();
        crate::tools::test_fs::symlink("loop", &ctx.cwd.join("loop"));
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Add File: fresh.txt\n+fresh\n*** Add File: loop/child\n+child\n*** End Patch" }),
        )
        .await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("loop/child"), "{}", out.text);
        assert!(!ctx.cwd.join("fresh.txt").exists());
    }

    #[tokio::test]
    async fn local_patch_creation_cannot_overwrite_a_destination_appearing_after_planning() {
        use crate::computer::{Computer, ExecOutput, ExecRequest, Local};

        struct CreateDuringApply(PathBuf);
        #[async_trait]
        impl Computer for CreateDuringApply {
            async fn read(&self, path: &Path) -> anyhow::Result<Vec<u8>> {
                Local.read(path).await
            }
            async fn entry_exists(&self, path: &Path) -> anyhow::Result<bool> {
                Local.entry_exists(path).await
            }
            async fn write(&self, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
                Local.write(path, bytes).await
            }
            async fn write_new(&self, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
                Local.write_new(path, bytes).await
            }
            async fn create_dir_all(&self, path: &Path) -> anyhow::Result<()> {
                Local.create_dir_all(path).await?;
                Ok(std::fs::write(&self.0, b"other writer\n")?)
            }
            async fn exec(&self, _: ExecRequest) -> anyhow::Result<ExecOutput> {
                panic!("a local edit should not run a command")
            }
        }

        for patch in [
            "*** Begin Patch\n*** Add File: dest.txt\n+new\n*** End Patch",
            "*** Begin Patch\n*** Update File: source.txt\n*** Move to: dest.txt\n*** End Patch",
            "dest.txt\n<<<<<<< SEARCH\n=======\nnew\n>>>>>>> REPLACE\n",
        ] {
            let (_d, ctx) = fixture();
            write(&ctx, "source.txt", "keep\n");
            let target = CreateDuringApply(ctx.cwd.join("dest.txt"));
            let ToolOut::Done(out) = Edit::default()
                .run_on(json!({ "patch": patch }), &ctx, &target)
                .await
            else {
                panic!("edit should be synchronous");
            };
            assert!(out.is_error, "{}", out.text);
            assert_eq!(read(&ctx, "dest.txt"), "other writer\n");
            assert_eq!(read(&ctx, "source.txt"), "keep\n");
        }
    }

    #[tokio::test]
    async fn empty_search_refuses_invalid_utf8_before_changing_any_file() {
        let (_d, ctx) = fixture();
        let path = ctx.cwd.join("binary.txt");
        let original = b"a\xffb\n";
        std::fs::write(&path, original).unwrap();
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "fresh.txt\n<<<<<<< SEARCH\n=======\nfresh\n>>>>>>> REPLACE\nbinary.txt\n<<<<<<< SEARCH\n=======\nnew\n>>>>>>> REPLACE\n" }),
        )
        .await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("binary.txt"), "{}", out.text);
        assert_eq!(std::fs::read(path).unwrap(), original);
        assert!(!ctx.cwd.join("fresh.txt").exists());
    }

    #[tokio::test]
    async fn empty_search_refuses_a_write_only_file() {
        let (_d, ctx) = fixture();
        write(&ctx, "secret.txt", "keep\n");
        let path = ctx.cwd.join("secret.txt");
        crate::tools::test_fs::chmod(&path, 0o200);
        // A privileged runner can still read mode-0200 files.
        let Err(error) = std::fs::read(&path) else {
            return;
        };
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "secret.txt", "patch": "<<<<<<< SEARCH\n=======\nnew\n>>>>>>> REPLACE\n" }),
        )
        .await;
        crate::tools::test_fs::chmod(&path, 0o600);
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("secret.txt"), "{}", out.text);
        assert_eq!(read(&ctx, "secret.txt"), "keep\n");
    }

    #[tokio::test]
    async fn a_patch_moves_a_file_with_or_without_hunks() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", "one\ntwo\n");
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n@@\n-two\n+2\n*** End Patch" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "b.txt"), "one\n2\n");
        assert!(!ctx.cwd.join("a.txt").exists());
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: b.txt\n*** Move to: c.txt\n*** End Patch" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.starts_with("moved "), "{}", out.text);
        assert_eq!(read(&ctx, "c.txt"), "one\n2\n");
    }

    #[tokio::test]
    async fn one_bad_file_in_a_patch_changes_none() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: m.py\n@@ def a():\n-    x = 1\n+    x = 9\n*** Update File: missing.py\n-a\n+b\n*** Add File: new.py\n+x\n*** End Patch" }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("missing.py"), "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), PY);
        assert!(!ctx.cwd.join("new.py").exists());
    }

    #[tokio::test]
    async fn a_patch_for_another_file_than_path_is_refused() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        write(&ctx, "n.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "patch": "*** Begin Patch\n*** Update File: n.py\n-def a():\n+def z():\n*** End Patch" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text.contains("the patch names n.py, but `path` is"),
            "{}",
            out.text
        );
        assert_eq!(read(&ctx, "n.py"), PY);
    }

    #[tokio::test]
    async fn malformed_patch_text_is_an_error_naming_the_line() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "*** Begin Patch\n*** Update File: m.py\n@@\n-    x = 1\noops\n*** End Patch" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text.contains("line 5: `oops` is not a hunk line"),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn search_replace_blocks_match_as_exact_substrings() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        write(&ctx, "w.bat", "a\r\nb\r\n");
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "m.py\n```python\n<<<<<<< SEARCH\ndef a():\n    x = 1\n=======\ndef a():\n    x = 5\n>>>>>>> REPLACE\n```\n\nw.bat\n<<<<<<< SEARCH\na\nb\n=======\na\nc\n>>>>>>> REPLACE\n" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(read(&ctx, "m.py").starts_with("def a():\n    x = 5\n    return x\n"));
        assert_eq!(read(&ctx, "w.bat"), "a\r\nc\r\n");
        assert!(out.text.contains("from 1 block, at line 1"), "{}", out.text);
    }

    #[tokio::test]
    async fn search_replace_with_path_and_no_names_and_an_ambiguous_block() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "patch": "<<<<<<< SEARCH\n    return x\n=======\n    return -x\n>>>>>>> REPLACE\n" }),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.text.contains("SEARCH/REPLACE block 1: ")
                && out.text.contains(
                    "the SEARCH text matches 2 times, at lines 3, 8; add context to make it unique"
                ),
            "{}",
            out.text
        );
        assert_eq!(read(&ctx, "m.py"), PY);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "<<<<<<< SEARCH\nx\n=======\ny\n>>>>>>> REPLACE\n" }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("names no file"), "{}", out.text);
    }

    #[tokio::test]
    async fn an_empty_search_creates_a_new_file() {
        let (_d, ctx) = fixture();
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "patch": "new.txt\n<<<<<<< SEARCH\n=======\nhello\n>>>>>>> REPLACE\n" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "new.txt"), "hello\n");
    }

    #[tokio::test]
    async fn patch_beside_old_new_is_refused() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", PY);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "old": "x", "new": "y", "patch": "<<<<<<< SEARCH\nx\n=======\ny\n>>>>>>> REPLACE\n" }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("not both"), "{}", out.text);
    }

    #[test]
    fn a_one_file_patch_renders_as_a_diff() {
        let args = json!({ "patch": "*** Begin Patch\n*** Update File: m.py\n@@\n a\n-b\n+c\n*** End Patch" });
        let shown = Edit::default()
            .render(&args, &crate::tool::Done::ok("edited m.py"))
            .unwrap();
        let shown = shown.diff().unwrap();
        assert_eq!(shown.path.as_deref(), Some("m.py"));
        assert_eq!((shown.added, shown.removed), (1, 1));
    }

    /// Model answers from the edit-format benchmark (evals/edit-formats on
    /// research/edit-formats) that its harness graded exact, applied through
    /// `patch`: each must produce the file the case expects, byte for byte.
    /// `BRUH_EDIT_CORPUS` names a fuller corpus of the same shape.
    #[tokio::test]
    async fn applies_the_edit_format_corpus() {
        let path = std::env::var("BRUH_EDIT_CORPUS").unwrap_or_else(|_| {
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/tools/edit/testdata/edit-formats.json"
            )
            .into()
        });
        let corpus: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let cases = corpus["cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        let mut failed = Vec::new();
        for case in cases {
            let (_d, ctx) = fixture();
            let file = case["path"].as_str().unwrap();
            let target = ctx.cwd.join(file);
            let original = corpus["fixtures"][case["file"].as_str().unwrap()]
                .as_str()
                .unwrap();
            let expected = &case["expected"];
            let keep_end = expected["keep_end"].as_u64().unwrap() as usize;
            let expected = format!(
                "{}{}{}",
                &original[..expected["keep_start"].as_u64().unwrap() as usize],
                expected["middle"].as_str().unwrap(),
                &original[original.len() - keep_end..]
            );
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, original).unwrap();
            let out = run(
                &Edit::default(),
                &ctx,
                json!({ "path": file, "patch": case["answer"] }),
            )
            .await;
            let name = format!("{} {} {}", case["format"], case["model"], case["id"]);
            if out.is_error {
                failed.push(format!("{name}: {}", out.text));
            } else if std::fs::read_to_string(&target).unwrap() != expected {
                failed.push(format!("{name}: wrong content"));
            }
        }
        assert!(
            failed.is_empty(),
            "{} of {} failed:\n{}",
            failed.len(),
            cases.len(),
            failed.join("\n")
        );
    }

    #[tokio::test]
    async fn replaces_a_unique_string() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit::default(),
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

    #[tokio::test]
    async fn result_numbers_a_replacement_ending_in_a_multibyte_character() {
        let (_d, ctx) = fixture();
        let prefix = "theorem example :\n  a ∧\n  b ∧\n  c ∧\n";
        let suffix = "\n\n-- next\n";
        let old = "  d := by\n  decide";
        let new = "  d :=\n  ⟨by decide, by decide, by decide, by decide⟩";
        write(&ctx, "m.lean", &format!("{prefix}{old}{suffix}"));
        let args = json!({ "path": "m.lean", "edits": [{ "old": old, "new": new }] });

        let out = run(&Edit::default(), &ctx, args).await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.lean"), format!("{prefix}{new}{suffix}"));
        assert_eq!(
            out.text.lines().skip(1).collect::<Vec<_>>(),
            [
                "2\t  a ∧",
                "3\t  b ∧",
                "4\t  c ∧",
                "5\t  d :=",
                "6\t  ⟨by decide, by decide, by decide, by decide⟩",
                "7\t",
                "8\t-- next",
            ]
        );
    }

    #[tokio::test]
    async fn result_newline_at_end_of_utf8_replacement_does_not_add_a_changed_line() {
        let (_d, ctx) = fixture();
        let context = "é".repeat(LINE_CHARS);
        let suffix = "α\nβ\nγ\nδ\n";
        write(&ctx, "m.txt", &format!("{context}界\n⟨old⟩\n{suffix}"));
        let args = json!({ "path": "m.txt", "old": "⟨old⟩\n", "new": "🦀\n" });

        let out = run(&Edit::default(), &ctx, args).await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), format!("{context}界\n🦀\n{suffix}"));
        assert_eq!(
            out.text.split_once('\n').unwrap().1,
            format!("1\t{context}…\n2\t🦀\n3\tα\n4\tβ\n5\tγ")
        );
    }

    #[test]
    fn renderer_keeps_every_change_and_only_three_context_lines() {
        let old = "a\nb\nc\nd\nold one\nold two\ne\nf\ng\nh";
        let new = "a\nb\nc\nd\nnew one\nnew two\ne\nf\ng\nh";
        let shown = Edit::default()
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
        let shown = Edit::default()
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

        let out = run(&Edit::default(), &ctx, args.clone()).await;

        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text
                .lines()
                .next()
                .unwrap()
                .ends_with("(2 replacements from 2 edits, at lines 4, 2)"),
            "{}",
            out.text
        );
        let shown = Edit::default().render(&args, &out).unwrap();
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
            &Edit::default(),
            &ctx,
            json!({ "path": "m.txt", "old": "a", "new": "z", "replace_all": true }),
        )
        .await;

        assert!(
            out.text
                .lines()
                .next()
                .unwrap()
                .ends_with("(2 replacements, first at line 2)"),
            "{}",
            out.text
        );
    }

    /// Twenty numbered lines, `l1` to `l20`.
    fn twenty() -> String {
        (1..=20).map(|n| format!("l{n}\n")).collect()
    }

    #[tokio::test]
    async fn result_shows_the_changed_lines_numbered_with_context() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", &twenty());

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.txt", "old": "l10\n", "new": "ten\nTEN\n" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            out.text,
            format!(
                "edited {} (1 replacement at line 10)\n\
                 \x207\tl7\n 8\tl8\n 9\tl9\n10\tten\n11\tTEN\n12\tl11\n13\tl12\n14\tl13",
                ctx.cwd.join("m.txt").display()
            )
        );
    }

    #[tokio::test]
    async fn result_numbers_batched_edits_in_the_new_file_and_marks_gaps() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", &twenty());
        let args = json!({ "path": "m.txt", "edits": [
            { "old": "l18\n", "new": "" },
            { "old": "l2\n", "new": "a\nb\n" },
        ]});

        let out = run(&Edit::default(), &ctx, args.clone()).await;

        assert!(!out.is_error, "{}", out.text);
        let excerpt: Vec<&str> = out.text.lines().skip(1).collect();
        // The insertion at line 2 pushes everything after it down a line, so
        // the deletion of `l18` lands between line 18 (l17) and 19 (l19).
        assert_eq!(
            excerpt,
            [
                " 1\tl1", " 2\ta", " 3\tb", " 4\tl3", " 5\tl4", " 6\tl5", "…", "16\tl15",
                "17\tl16", "18\tl17", "19\tl19", "20\tl20"
            ]
        );
        // The renderer still reads the lines from the summary, not the excerpt.
        assert!(Edit::default().render(&args, &out).is_some());
    }

    #[tokio::test]
    async fn result_shows_only_head_and_tail_of_a_long_replacement() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.txt", "start\nX\nend\n");
        let body: String = (1..=40).map(|n| format!("n{n}\n")).collect();

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.txt", "old": "X\n", "new": body }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        let excerpt: Vec<&str> = out.text.lines().skip(1).collect();
        assert_eq!(
            excerpt,
            [
                " 1\tstart",
                " 2\tn1",
                " 3\tn2",
                " 4\tn3",
                " 5\tn4",
                " 6\tn5",
                " 7\tn6",
                "…",
                "39\tn38",
                "40\tn39",
                "41\tn40",
                "42\tend"
            ]
        );
    }

    #[tokio::test]
    async fn not_found_names_the_nearest_lines_and_an_indentation_difference() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.rs", "old": "\tprintln!(\"a\");\n  println!(\"b\");", "new": "x" }),
        )
        .await;

        assert!(out.is_error);
        assert_eq!(
            out.text,
            format!(
                "{}: `old` not found; it must match the file exactly, including whitespace. \
                 The most similar text is at lines 2-3:\n\
                 \x20 line 2: indentation: the file has 4 spaces where old has 1 tab\n\
                 \x20 line 3: indentation: the file has 4 spaces where old has 2 spaces\n\
                 2\t    println!(\"a\");\n3\t    println!(\"b\");",
                ctx.cwd.join("m.rs").display()
            )
        );
        assert_eq!(read(&ctx, "m.rs"), SRC);
    }

    #[tokio::test]
    async fn not_found_names_a_changed_token() {
        let (_d, ctx) = fixture();
        write(
            &ctx,
            "m.py",
            "def f(x):\n    total = x + 1\n    return total\n",
        );

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "edits": [
                { "old": "def f", "new": "def g" },
                { "old": "    total = x + 2\n    return total", "new": "    return x" },
            ]}),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.starts_with("edits[1]: "), "{}", out.text);
        assert!(
            out.text
                .contains("at lines 2-3:\n  line 2: the file has `1` where old has `2`\n"),
            "{}",
            out.text
        );
        assert!(
            out.text
                .ends_with("2\t    total = x + 1\n3\t    return total"),
            "{}",
            out.text
        );
        assert_eq!(
            read(&ctx, "m.py"),
            "def f(x):\n    total = x + 1\n    return total\n"
        );
    }

    #[tokio::test]
    async fn not_found_says_when_nothing_is_similar() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.rs", "old": "zzqq", "new": "x" }),
        )
        .await;

        assert!(out.is_error);
        assert!(
            out.text.ends_with("no lines in the file are similar to it"),
            "{}",
            out.text
        );
    }

    /// Run one call on a file of `before`; return the result and the file.
    async fn edited(before: &str, mut args: serde_json::Value) -> (bool, String, String) {
        let (_d, ctx) = fixture();
        write(&ctx, "f", before);
        if args.get("patch").is_none() {
            args["path"] = json!("f");
        }
        let out = run(&Edit::default(), &ctx, args).await;
        (out.is_error, out.text, read(&ctx, "f"))
    }

    fn update(hunk: &str) -> serde_json::Value {
        json!({ "patch": format!("*** Begin Patch\n*** Update File: f\n{hunk}\n*** End Patch") })
    }

    #[tokio::test]
    async fn overlapping_matches_are_not_unique() {
        for args in [
            json!({ "old": "ana", "new": "x" }),
            json!({ "patch": "f\n<<<<<<< SEARCH\na\na\n=======\nx\n>>>>>>> REPLACE\n" }),
        ] {
            let before = if args.get("patch").is_some() {
                "a\na\na\n"
            } else {
                "banana"
            };
            let (failed, text, after) = edited(before, args).await;
            assert!(failed && text.contains("matches 2 times"), "{text}");
            assert_eq!(after, before);
        }
        // `replace_all` replaces what `str::replace` would.
        let (failed, text, after) = edited(
            "banana",
            json!({ "old": "ana", "new": "x", "replace_all": true }),
        )
        .await;
        assert!(!failed, "{text}");
        assert_eq!(after, "bxna");
    }

    #[tokio::test]
    async fn lf_text_takes_the_line_endings_of_what_it_replaces() {
        for (before, old, new, expected) in [
            ("a\r\nb\r\n", "a", "aa\nnext", "aa\r\nnext\r\nb\r\n"),
            ("a\r\nb", "b", "b\nc", "a\r\nb\r\nc"),
            (
                "\u{feff}alpha\r\nbeta\r\n",
                "alpha\nbeta",
                "alpha\ngamma",
                "\u{feff}alpha\r\ngamma\r\n",
            ),
            // Mixed: the lines kept at either end keep their own.
            (
                "a\nb\r\nc\n",
                "a\nb\nc\n",
                "a\nB\nB2\nc\n",
                "a\nB\r\nB2\nc\n",
            ),
            ("a\r\nb\nc\n", "b\nc", "B\nc", "a\r\nB\nc\n"),
            ("a\r\nb\n", "a\nb\n", "x\na\nb\n", "x\r\na\r\nb\n"),
            // A `\r` the model wrote is meant.
            ("a\r\nb\r\n", "a\r\n", "a\n", "a\nb\r\n"),
            ("a\r\nb\n", "b", "b\r\nc", "a\r\nb\r\nc\n"),
            ("a\nb\r\n", "a", "a\r\nc", "a\r\nc\nb\r\n"),
        ] {
            let (failed, text, after) = edited(before, json!({ "old": old, "new": new })).await;
            assert!(!failed, "{text}");
            assert_eq!(after, expected, "{before:?} {old:?} {new:?}");
        }
    }

    #[tokio::test]
    async fn search_blocks_at_the_end_of_a_crlf_file() {
        for (before, block, expected) in [
            ("a\r\nb", "b\n=======\nc\n", "a\r\nc"),
            ("a\r\n", "=======\nx\n", "a\r\nx\r\n"),
        ] {
            let patch = format!("f\n<<<<<<< SEARCH\n{block}>>>>>>> REPLACE\n");
            let (failed, text, after) = edited(before, json!({ "patch": patch })).await;
            assert!(!failed, "{text}");
            assert_eq!(after, expected, "{before:?} {block:?}");
        }
    }

    #[tokio::test]
    async fn hunks_leave_context_lines_byte_for_byte() {
        for (before, hunk, expected) in [
            (
                "first\r\nmid\ntail\n",
                "@@\n first\n mid\n-tail\n+end",
                "first\r\nmid\nend\n",
            ),
            // The last lines go: the context before keeps its ending.
            ("a\r\nb\nc\n", "@@\n a\n-b", "a\r\nc\n"),
            ("x\r\na\r\nb", "@@\n a\n-b", "x\r\na"),
            ("a\nb", "@@\n-a\n+A\n@@\n-b", "A"),
            ("a\r\nb", "@@\n-a\n+A\n@@\n-b", "A"),
            ("a\nb\r\nc\n", "@@ b\n+x", "a\nb\r\nx\r\nc\n"),
            // The blank context line a model adds at the end is dropped.
            (
                "alpha\nmiddle\n",
                "@@\n-alpha\n+beta\n middle\n ",
                "beta\nmiddle\n",
            ),
            ("a\r\nb", "@@\n b\n+c", "a\r\nb\r\nc"),
            ("\u{feff}a\r\nb\r\n", "@@\n-a\n+A\n b", "\u{feff}A\r\nb\r\n"),
        ] {
            let (failed, text, after) = edited(before, update(hunk)).await;
            assert!(!failed, "{text}");
            assert_eq!(after, expected, "{before:?} {hunk:?}");
        }
    }

    #[tokio::test]
    async fn a_blank_line_to_remove_must_be_there() {
        let before = "alpha\nmiddle\n";
        let (failed, text, after) = edited(before, update("@@\n-alpha\n-\n+beta")).await;
        assert!(failed, "{text}");
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn a_call_that_leaves_the_file_as_it_is_fails() {
        let cancel = json!({ "edits": [
            { "old": "a", "new": "ab" },
            { "old": "bc", "new": "c" },
        ] });
        let blocks = json!({ "patch": "f\n<<<<<<< SEARCH\nx\n=======\nx\ny\n>>>>>>> REPLACE\n<<<<<<< SEARCH\ny\n=======\n>>>>>>> REPLACE\n" });
        for (before, args) in [
            ("abc", cancel),
            ("x\ny\n", blocks),
            ("abc", update("@@\n-abc\n+abc")),
        ] {
            let (failed, text, after) = edited(before, args).await;
            assert!(failed && text.contains("nothing to change"), "{text}");
            assert_eq!(after, before);
        }
    }

    #[tokio::test]
    async fn a_patch_cannot_write_a_file_and_one_inside_it() {
        for patch in [
            "*** Begin Patch\n*** Add File: p\n+one\n*** Add File: p/child\n+two\n*** End Patch",
            "*** Begin Patch\n*** Add File: p/child\n+two\n*** Add File: p\n+one\n*** End Patch",
            "p\n<<<<<<< SEARCH\n=======\none\n>>>>>>> REPLACE\np/child\n<<<<<<< SEARCH\n=======\ntwo\n>>>>>>> REPLACE\n",
        ] {
            let (_d, ctx) = fixture();
            let out = run(&Edit::default(), &ctx, json!({ "patch": patch })).await;
            assert!(
                out.is_error && out.text.contains("inside it"),
                "{}",
                out.text
            );
            assert!(!ctx.cwd.join("p").exists());
        }
    }

    #[tokio::test]
    async fn not_found_does_not_blame_crlf_line_endings() {
        let (failed, text, _) = edited(
            "one\r\ntwo\r\nthree\r\n",
            json!({ "old": "one\ntwoo", "new": "x" }),
        )
        .await;
        assert!(failed);
        assert!(
            text.contains("line 2: old has `o`") && !text.contains("CRLF"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn ambiguous_match_lists_the_lines() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.rs", "old": "println!", "new": "x" }),
        )
        .await;

        assert!(out.is_error);
        assert!(
            out.text.contains("matches 2 times, at lines 2, 3;"),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
        // accept this and silently reindent the file. The exact strategy
        // refuses it; the default takes it as a uniform shift only out loud.
        let out = run(
            &exact(),
            &ctx,
            json!({ "path": "m.rs", "old": "\tprintln!(\"a\");", "new": "x" }),
        )
        .await;

        assert!(out.is_error);
        assert_eq!(read(&ctx, "m.rs"), SRC);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.rs", "old": "\tprintln!(\"a\");", "new": "\tprintln!(\"z\");" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text
                .contains("shifted: the file has 4 spaces where it has 1 tab"),
            "{}",
            out.text
        );
        assert_eq!(read(&ctx, "m.rs"), SRC.replace("\"a\"", "\"z\""));
    }

    #[tokio::test]
    async fn a_block_one_level_too_deep_matches_shifted_and_new_follows() {
        let (_d, ctx) = fixture();
        let src = "class A:\n    def f(self):\n        x = 1\n\n        return x\n";
        write(&ctx, "m.py", src);

        // As copied from a rendering that indents by two: every line two deeper.
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py",
                "old": "      def f(self):\n          x = 1\n\n          return x\n",
                "new": "      def f(self):\n          x = 2\n          if x:\n              x += 1\n\n          return x\n" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.py"),
            "class A:\n    def f(self):\n        x = 2\n        if x:\n            x += 1\n\n        return x\n"
        );
        let mut lines = out.text.lines();
        assert!(
            lines.next().unwrap().ends_with("(1 replacement at line 2)"),
            "{}",
            out.text
        );
        assert_eq!(
            lines.next().unwrap(),
            "`old` matched with its indentation shifted by -2 spaces: the file has 4 spaces \
             where it has 6 spaces; `new` was re-indented the same way"
        );
        assert!(out.text.contains("3\t        x = 2"), "{}", out.text);
    }

    #[tokio::test]
    async fn a_yaml_block_too_shallow_matches_shifted() {
        let (_d, ctx) = fixture();
        let src = "jobs:\n  build:\n    steps:\n      - uses: a@v1\n      - run: make\n";
        write(&ctx, "ci.yml", src);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "ci.yml",
                "old": "- uses: a@v1\n- run: make",
                "new": "- uses: a@v2\n- run: make\n- run: make test" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "ci.yml"),
            "jobs:\n  build:\n    steps:\n      - uses: a@v2\n      - run: make\n      - run: make test\n"
        );
        assert!(out.text.contains("shifted by +6 spaces"), "{}", out.text);
    }

    #[tokio::test]
    async fn go_tabs_shift_by_a_tab_and_spaces_take_the_files_tabs() {
        let (_d, ctx) = fixture();
        let src = "func f() {\n\tif ok {\n\t\treturn 1\n\t}\n\treturn 0\n}\n";
        write(&ctx, "m.go", src);

        // One tab too deep.
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.go",
                "old": "\t\tif ok {\n\t\t\treturn 1\n\t\t}",
                "new": "\t\tif ok && ready {\n\t\t\treturn 1\n\t\t}" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.go"),
            "func f() {\n\tif ok && ready {\n\t\treturn 1\n\t}\n\treturn 0\n}\n"
        );
        assert!(
            out.text
                .contains("shifted: the file has 1 tab where it has 2 tabs"),
            "{}",
            out.text
        );

        // Spaces for the common indentation, the file's tabs for the relative
        // indentation: the file's tab replaces the spaces.
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.go",
                "old": "    if ok && ready {\n    \treturn 1\n    }",
                "new": "    if ok {\n    \treturn 2\n    }" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.go"), src.replace("return 1", "return 2"));
        assert!(
            out.text
                .contains("the file has 1 tab where it has 4 spaces"),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn a_relative_indentation_that_differs_is_not_a_shift() {
        let (_d, ctx) = fixture();
        let src = "func f() {\n\tif ok {\n\t\treturn 1\n\t}\n}\n";
        write(&ctx, "m.go", src);

        // Spaces throughout where the file has tabs: one tab is not four
        // spaces inside the block, so nothing is guessed.
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.go",
                "old": "    if ok {\n        return 1\n    }",
                "new": "    if ok {\n        return 2\n    }" }),
        )
        .await;
        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.contains("The most similar text is at lines 2-4"),
            "{}",
            out.text
        );
        assert_eq!(read(&ctx, "m.go"), src);

        // Mixed shifts: one line two deeper, the next four.
        let py = "def f():\n    a = 1\n    b = 2\n";
        write(&ctx, "m.py", py);
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "old": "      a = 1\n        b = 2", "new": "x" }),
        )
        .await;
        assert!(out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), py);
    }

    #[tokio::test]
    async fn an_ambiguous_shifted_match_applies_nothing_and_names_the_lines() {
        let (_d, ctx) = fixture();
        let src = "def f():\n    x = 1\n    return x\n\ndef g():\n    x = 1\n    return x\n";
        write(&ctx, "m.py", src);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "old": "        x = 1\n        return x", "new": "        return 1" }),
        )
        .await;

        assert!(out.is_error);
        assert!(
            out.text.ends_with(
                "`old` not found; it must match the file exactly, including whitespace. With \
                 its indentation shifted it matches 2 times, at lines 2, 6, so nothing was \
                 applied; copy the file's indentation and add context to make it unique"
            ),
            "{}",
            out.text
        );
        assert_eq!(read(&ctx, "m.py"), src);
    }

    #[tokio::test]
    async fn a_shifted_match_keeps_a_mid_line_start_and_end() {
        let (_d, ctx) = fixture();
        let src = "fn f() {\n    let v = vec![\n        1,\n        2,\n    ]; // end\n}\n";
        write(&ctx, "m.rs", src);

        // Starts after the indentation and `let`, ends before the comment;
        // the lines between are two too deep.
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.rs",
                "old": "v = vec![\n          1,\n          2,\n      ];",
                "new": "v = vec![\n          1,\n      ];" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.rs"),
            "fn f() {\n    let v = vec![\n        1,\n    ]; // end\n}\n"
        );
    }

    #[tokio::test]
    async fn a_shifted_match_keeps_crlf() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", "if a:\r\n    if b:\r\n        go()\r\n");

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py",
                "old": "      if b:\n          go()",
                "new": "      if b:\n          go()\n      done()" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "m.py"),
            "if a:\r\n    if b:\r\n        go()\r\n    done()\r\n"
        );
    }

    #[tokio::test]
    async fn the_exact_strategy_does_not_shift() {
        let (_d, ctx) = fixture();
        let src = "def f():\n    return 1\n";
        write(&ctx, "m.py", src);

        let out = run(
            &exact(),
            &ctx,
            json!({ "path": "m.py", "old": "      return 1", "new": "      return 2" }),
        )
        .await;

        assert!(out.is_error);
        assert!(out.text.ends_with(": `old` not found"), "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), src);
    }

    #[tokio::test]
    async fn a_search_block_matches_shifted() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", "def f():\n    return 1\n");

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py",
                "patch": "<<<<<<< SEARCH\n        return 1\n=======\n        return 2\n>>>>>>> REPLACE\n" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), "def f():\n    return 2\n");
        assert!(
            out.text
                .contains("SEARCH/REPLACE block 1: the SEARCH text matched with its indentation shifted by -4 spaces"),
            "{}",
            out.text
        );

        // A CRLF file: the block's lines match it, and are written with CRLF.
        write(
            &ctx,
            "w.py",
            "def f():\r\n    a = 1\r\n\r\n    return a\r\n",
        );
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "w.py",
                "patch": "<<<<<<< SEARCH\n        a = 1\n\n        return a\n=======\n        a = 2\n\n        return a\n>>>>>>> REPLACE\n" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            read(&ctx, "w.py"),
            "def f():\r\n    a = 2\r\n\r\n    return a\r\n"
        );
    }

    #[tokio::test]
    async fn replace_all_is_not_shifted() {
        let (_d, ctx) = fixture();
        let src = "def f():\n    return 1\n";
        write(&ctx, "m.py", src);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "old": "      return 1", "new": "      return 2", "replace_all": true }),
        )
        .await;

        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("`old` not found"), "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), src);
    }

    #[tokio::test]
    async fn a_shifted_edit_in_a_batch_lands_beside_an_exact_one() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.py", "import os\n\ndef f():\n    return 1\n");

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py", "edits": [
                { "old": "import os", "new": "import sys" },
                { "old": "      return 1", "new": "      return 2" },
            ]}),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), "import sys\n\ndef f():\n    return 2\n");
        assert_eq!(
            out.text.lines().nth(1).unwrap(),
            "edits[1]: `old` matched with its indentation shifted by -2 spaces: the file has 4 \
             spaces where it has 6 spaces; `new` was re-indented the same way"
        );
    }

    #[tokio::test]
    async fn a_new_that_cannot_be_reindented_applies_nothing() {
        let (_d, ctx) = fixture();
        let src = "func f() {\n\tif ok {\n\t\treturn 1\n\t}\n}\n";
        write(&ctx, "m.go", src);

        // `old` shifts the file's tab to 4 spaces, but a line of `new` is
        // indented 2 spaces: less than `old`'s, in spaces where the file
        // has tabs. No width of tabs stands for it.
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.go",
                "old": "    if ok {\n    \treturn 1\n    }",
                "new": "    if ok {\n    \treturn 1\n    }\n  done()" }),
        )
        .await;

        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains(&shallow(2, "4 spaces")), "{}", out.text);
        assert!(
            out.text.contains("The most similar text is at lines 2-4"),
            "{}",
            out.text
        );
        assert_eq!(read(&ctx, "m.go"), src);
    }

    #[tokio::test]
    async fn a_search_block_shallower_than_its_search_text_names_the_block_texts() {
        let (_d, ctx) = fixture();
        let src = "def f():\n    if a:\n        x = 1\n    return x\n";
        write(&ctx, "m.py", src);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py",
                "patch": "<<<<<<< SEARCH\n      if a:\n          x = 1\n=======\n      if a:\n          x = 1\n  y = 2\n>>>>>>> REPLACE\n" }),
        )
        .await;

        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.starts_with("SEARCH/REPLACE block 1: "),
            "{}",
            out.text
        );
        assert!(
            out.text.contains(
                "with its indentation shifted it matches at line 2, but the REPLACE text has a \
                 line shallower than the SEARCH text's indentation (6 spaces), so the REPLACE \
                 text cannot be shifted consistently and nothing was applied"
            ),
            "{}",
            out.text
        );
        assert!(!out.text.contains("`new`"), "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), src);
    }

    /// The refusal for a `new` with a line shallower than `old`'s indentation.
    fn shallow(at: usize, ours: &str) -> String {
        format!(
            "with its indentation shifted it matches at line {at}, but `new` has a line \
             shallower than old's indentation ({ours}), so `new` cannot be shifted \
             consistently and nothing was applied. The most similar text"
        )
    }

    #[tokio::test]
    async fn a_new_line_shallower_than_old_refuses_a_deeper_file() {
        let (_d, ctx) = fixture();
        // Copied one level too shallow (the file is 4 deeper), and `new` adds
        // a method at `old`'s outer level, column 0. Kept there it would end
        // both classes; moved by the offset the rest would have to follow.
        let src = "class C:\n    class D:\n        def f(self):\n            return x\n        def h(self):\n            pass\n";
        write(&ctx, "m.py", src);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py",
                "old": "    def f(self):\n        return x",
                "new": "    def f(self):\n        return x\n\ndef g(self):\n    return y" }),
        )
        .await;

        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains(&shallow(3, "4 spaces")), "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), src);

        // Without the shallow line the same `old` applies.
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py",
                "old": "    def f(self):\n        return x",
                "new": "    def f(self):\n        return y" }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), src.replace("return x", "return y"));
    }

    #[tokio::test]
    async fn a_new_line_shallower_than_old_refuses_a_shallower_file() {
        let (_d, ctx) = fixture();
        // Copied two too deep, and `new` adds a line 4 shallower than
        // `old`: moved by the offset it would land at the module level and
        // cut `return x` off from `f`.
        let src = "def f():\n    if a:\n        x = 1\n    return x\n";
        write(&ctx, "m.py", src);

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.py",
                "old": "      if a:\n          x = 1",
                "new": "      if a:\n          x = 1\n  y = 2" }),
        )
        .await;

        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains(&shallow(2, "6 spaces")), "{}", out.text);
        assert_eq!(read(&ctx, "m.py"), src);

        // A preprocessor line at the margin is shallower too.
        write(&ctx, "m.c", "void f() {\n  decode();\n}\n");
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.c",
                "old": "    decode();",
                "new": "#ifdef FAST\n    decode_fast();\n#else\n    decode();\n#endif" }),
        )
        .await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains(&shallow(2, "4 spaces")), "{}", out.text);
        assert_eq!(read(&ctx, "m.c"), "void f() {\n  decode();\n}\n");
    }

    #[tokio::test]
    async fn a_mixed_indentation_is_not_reported_as_spaces() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.c", "int f() {\n\t    return 1;\n}\n");

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.c", "old": "        return 1;", "new": "        return 2;" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.c"), "int f() {\n\t    return 2;\n}\n");
        assert!(
            out.text.contains(
                "matched with its indentation shifted: the file has 1 tab and 4 spaces where it \
                 has 8 spaces"
            ),
            "{}",
            out.text
        );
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.rs", "old": "a" }),
        )
        .await;
        assert!(out.is_error);
        assert!(out.text.contains("bad arguments"), "{}", out.text);

        // Wrong type for a field.
        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.rs", "old": 3, "new": "b" }),
        )
        .await;
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn batch_applies_every_edit_in_one_call() {
        let (_d, ctx) = fixture();
        write(&ctx, "m.rs", SRC);

        let out = run(
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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
            &Edit::default(),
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

        let out = run(
            &Edit::default(),
            &ctx,
            json!({ "path": "m.txt", "edits": [] }),
        )
        .await;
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
            &Edit::default(),
            &ctx,
            json!({ "path": abs.to_str().unwrap(), "old": "🦀", "new": "crab" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "m.txt"), "héllo crab wörld");
    }
}
