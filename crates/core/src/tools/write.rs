use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::resolve;
use crate::tool::{
    Async, BuiltinSettings, Concurrency, Diff, PresentationKind, PresentationLine, ScriptBinding,
    Tool, ToolCtx, ToolDef, ToolDoc, ToolOut, ToolPresentation, ToolRenderer,
};

#[derive(Deserialize)]
struct Args {
    path: String,
    content: String,
}

/// What `write` says when it overwrites an existing file
/// (`tools.write.existing`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WriteExisting {
    /// Overwrite and report the byte count, whatever the file held.
    Allow,
    /// Overwrite, and when most of the file's lines were already there, say
    /// how many changed and that `edit` would have sent only those.
    #[default]
    Warn,
}

/// An existing file shorter than this is rewritten without comment: a few
/// lines are as cheap to send whole as to edit.
const WARN_MIN_LINES: usize = 10;

#[derive(Default)]
pub struct Write {
    existing: WriteExisting,
}

impl Write {
    pub fn new(existing: WriteExisting) -> Self {
        Self { existing }
    }

    pub fn definition(&self) -> ToolDef {
        ToolDef::documented(
            "write",
            ToolDoc::new(
                "Write a file, creating parent directories and overwriting any existing content.",
            )
            .binding(ScriptBinding::new(
                "write",
                &["(path: string, content: string): Promise<string>"],
            ))
            .binding(
                ScriptBinding::new(
                    "write.json",
                    &["(path: string, value: unknown, opts?: { indent?: number }): Promise<string>"],
                )
                .summary("Write a value as JSON."),
            ),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "content": { "type": "string", "description": "Full file content." }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
            Async::Never,
            Concurrency::Exclusive,
        )
    }
}

#[async_trait]
impl Tool for Write {
    /// The whole content is in the call, so running it again leaves the file
    /// as it already is.
    fn effect(&self) -> crate::tool::Effect {
        crate::tool::Effect::Idempotent
    }

    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        Some(self)
    }

    fn files(&self) -> Option<&dyn crate::fs_op::FileSystem> {
        Some(&crate::fs_op::Local)
    }

    fn configure(
        &self,
        settings: &BuiltinSettings,
        def: &ToolDef,
    ) -> Option<(Arc<dyn Tool>, ToolDef)> {
        (settings.write != self.existing).then(|| {
            (
                Arc::new(Write::new(settings.write)) as Arc<dyn Tool>,
                def.clone(),
            )
        })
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

impl Write {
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
        let path = resolve(ctx, &args.path);
        if let Some(dir) = path.parent()
            && let Err(e) = computer.create_dir_all(dir).await
        {
            return ToolOut::err(format!(
                "{}: {}",
                dir.display(),
                crate::diagnostics::model_error(&e)
            ));
        }
        // What the file held, to compare: only when a warning could follow.
        let before = match self.existing {
            WriteExisting::Allow => None,
            WriteExisting::Warn => computer
                .read(&path)
                .await
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok()),
        };
        match computer.write(&path, args.content.as_bytes()).await {
            Ok(()) => {
                let mut text = format!("wrote {} ({} bytes)", path.display(), args.content.len());
                if let Some(note) = before.and_then(|b| mostly_unchanged(&b, &args.content)) {
                    text.push_str(". ");
                    text.push_str(&note);
                }
                ToolOut::ok(text)
            }
            Err(e) => ToolOut::err(format!(
                "{}: {}",
                path.display(),
                crate::diagnostics::model_error(&e)
            )),
        }
    }
}

/// The note for an overwrite that left most of the file's lines as they
/// were (more than four in five, of at least [`WARN_MIN_LINES`]): the model
/// sent the whole file to change a few lines, which `edit` does for the cost
/// of those lines alone.
fn mostly_unchanged(before: &str, after: &str) -> Option<String> {
    let old = super::edit::file_lines(before);
    if old.len() < WARN_MIN_LINES {
        return None;
    }
    if before == after {
        return Some(format!(
            "The file already had exactly this content ({} lines); nothing changed.",
            old.len()
        ));
    }
    let new = super::edit::file_lines(after);
    let same: usize = similar::capture_diff_slices(similar::Algorithm::Myers, &old, &new)
        .iter()
        .filter(|op| op.tag() == similar::DiffTag::Equal)
        .map(|op| op.old_range().len())
        .sum();
    if same * 5 <= old.len() * 4 {
        return None;
    }
    let (removed, added) = (old.len() - same, new.len() - same);
    Some(format!(
        "It overwrote an existing file that kept {same} of its {} lines; only {removed} \
         removed and {added} added lines changed. edit would have sent only those.",
        old.len()
    ))
}

impl ToolRenderer for Write {
    fn render(
        &self,
        args: &serde_json::Value,
        done: &crate::tool::Done,
    ) -> Option<ToolPresentation> {
        if done.is_error {
            return None;
        }
        let args: Args = serde_json::from_value(args.clone()).ok()?;
        let lines: Vec<_> = args.content.split('\n').collect();
        let added = lines.len();
        let line = |at: usize| PresentationLine {
            kind: PresentationKind::Added,
            text: lines[at].to_string(),
            line: Some(at + 1),
        };
        let mut shown: Vec<PresentationLine> = (0..added.min(12)).map(line).collect();
        if added > 16 {
            shown.truncate(12);
            shown.push(PresentationLine {
                kind: PresentationKind::Summary,
                text: format!("… {} lines omitted", added - 16),
                line: None,
            });
            shown.extend((added - 4..added).map(line));
        } else if added > 12 {
            shown.extend((12..added).map(line));
        }
        Some(ToolPresentation::Diff(Diff {
            added,
            removed: 0,
            lines: shown,
            path: Some(args.path),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use serde_json::json;

    fn lines(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    #[tokio::test]
    async fn warns_when_an_overwrite_keeps_most_lines() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", &lines(20));
        let content = lines(20).replace("line 7\n", "line seven\n");

        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "a.txt", "content": content }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "a.txt"), content, "the write still happens");
        assert!(
            out.text.ends_with(
                "It overwrote an existing file that kept 19 of its 20 lines; only 1 removed and \
                 1 added lines changed. edit would have sent only those."
            ),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn no_warning_for_a_real_rewrite_a_short_file_a_new_file_or_allow() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", &lines(20));
        let rewrite: String = (1..=20).map(|i| format!("other {i}\n")).collect();
        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "a.txt", "content": rewrite }),
        )
        .await;
        assert!(!out.text.contains("edit would"), "{}", out.text);

        write(&ctx, "short.txt", &lines(5));
        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "short.txt", "content": lines(5).replace("line 2", "two") }),
        )
        .await;
        assert!(!out.text.contains("edit would"), "{}", out.text);

        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "new.txt", "content": lines(20) }),
        )
        .await;
        assert!(!out.text.contains("edit would"), "{}", out.text);

        write(&ctx, "b.txt", &lines(20));
        let out = run(
            &Write::new(WriteExisting::Allow),
            &ctx,
            json!({ "path": "b.txt", "content": lines(20).replace("line 7", "seven") }),
        )
        .await;
        assert_eq!(out.text.lines().count(), 1, "{}", out.text);
        assert!(!out.text.contains("edit would"), "{}", out.text);
    }

    #[tokio::test]
    async fn says_so_when_an_overwrite_changes_nothing() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", &lines(12));
        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "a.txt", "content": lines(12) }),
        )
        .await;
        assert!(
            out.text.contains("already had exactly this content"),
            "{}",
            out.text
        );
    }

    #[test]
    fn configure_swaps_the_executor_only_when_the_setting_changes() {
        let def = Write::default().definition();
        assert!(
            Write::default()
                .configure(&BuiltinSettings::default(), &def)
                .is_none()
        );
        let allow = BuiltinSettings {
            write: WriteExisting::Allow,
            ..BuiltinSettings::default()
        };
        let (_tool, same) = Write::default().configure(&allow, &def).unwrap();
        assert_eq!(same.description, def.description);
    }

    #[tokio::test]
    async fn creates_a_file() {
        let (_d, ctx) = fixture();

        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "a.txt", "content": "hi" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("2 bytes"), "{}", out.text);
        assert_eq!(read(&ctx, "a.txt"), "hi");
    }

    #[test]
    fn renderer_bounds_a_large_write_and_keeps_its_total() {
        let content = (1..=20)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let shown = Write::default()
            .render(
                &json!({ "path": "a.txt", "content": content }),
                &crate::tool::Done::ok("wrote a.txt"),
            )
            .unwrap();
        let crate::tool::ToolPresentation::Diff(shown) = shown else {
            panic!("not a diff");
        };

        assert_eq!((shown.added, shown.removed), (20, 0));
        assert_eq!(shown.lines.len(), 17);
        assert_eq!(shown.lines[12].kind, PresentationKind::Summary);
        assert_eq!(shown.lines[12].text, "… 4 lines omitted");
        assert_eq!(shown.lines.last().unwrap().text, "line 20");
        assert_eq!(shown.lines.last().unwrap().line, Some(20));
        assert_eq!(shown.lines[0].line, Some(1));
        assert_eq!(shown.path.as_deref(), Some("a.txt"));
    }

    #[tokio::test]
    async fn creates_missing_parent_directories() {
        let (_d, ctx) = fixture();

        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "deep/er/still/a.txt", "content": "x" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "deep/er/still/a.txt"), "x");
    }

    #[tokio::test]
    async fn overwrites_completely_leaving_no_tail() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", "a very long previous body");

        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "a.txt", "content": "short" }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "a.txt"), "short");
    }

    #[tokio::test]
    async fn reports_byte_length_not_character_count() {
        let (_d, ctx) = fixture();

        // One crab, four bytes.
        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "a.txt", "content": "🦀" }),
        )
        .await;

        assert!(out.text.contains("4 bytes"), "{}", out.text);
    }

    #[tokio::test]
    async fn writing_over_a_directory_is_an_error_not_a_panic() {
        let (_d, ctx) = fixture();
        std::fs::create_dir(ctx.cwd.join("sub")).unwrap();

        let out = run(
            &Write::default(),
            &ctx,
            json!({ "path": "sub", "content": "x" }),
        )
        .await;

        assert!(out.is_error, "{}", out.text);
    }

    #[tokio::test]
    async fn rejects_malformed_arguments() {
        let (_d, ctx) = fixture();

        let out = run(&Write::default(), &ctx, json!({ "path": "a.txt" })).await;

        assert!(out.is_error);
        assert!(out.text.contains("bad arguments"), "{}", out.text);
    }
}
