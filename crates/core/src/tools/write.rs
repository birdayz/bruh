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
    content: String,
}

pub struct Write;

impl Write {
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "write".into(),
            description:
                "Write a file, creating parent directories and overwriting any existing content."
                    .into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "content": { "type": "string", "description": "Full file content." }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
        }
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
        match computer.write(&path, args.content.as_bytes()).await {
            Ok(()) => ToolOut::ok(format!(
                "wrote {} ({} bytes)",
                path.display(),
                args.content.len()
            )),
            Err(e) => ToolOut::err(format!(
                "{}: {}",
                path.display(),
                crate::diagnostics::model_error(&e)
            )),
        }
    }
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

    #[tokio::test]
    async fn creates_a_file() {
        let (_d, ctx) = fixture();

        let out = run(&Write, &ctx, json!({ "path": "a.txt", "content": "hi" })).await;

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
        let shown = Write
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
            &Write,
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

        let out = run(&Write, &ctx, json!({ "path": "a.txt", "content": "short" })).await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(read(&ctx, "a.txt"), "short");
    }

    #[tokio::test]
    async fn reports_byte_length_not_character_count() {
        let (_d, ctx) = fixture();

        // One crab, four bytes.
        let out = run(&Write, &ctx, json!({ "path": "a.txt", "content": "🦀" })).await;

        assert!(out.text.contains("4 bytes"), "{}", out.text);
    }

    #[tokio::test]
    async fn writing_over_a_directory_is_an_error_not_a_panic() {
        let (_d, ctx) = fixture();
        std::fs::create_dir(ctx.cwd.join("sub")).unwrap();

        let out = run(&Write, &ctx, json!({ "path": "sub", "content": "x" })).await;

        assert!(out.is_error, "{}", out.text);
    }

    #[tokio::test]
    async fn rejects_malformed_arguments() {
        let (_d, ctx) = fixture();

        let out = run(&Write, &ctx, json!({ "path": "a.txt" })).await;

        assert!(out.is_error);
        assert!(out.text.contains("bad arguments"), "{}", out.text);
    }
}
