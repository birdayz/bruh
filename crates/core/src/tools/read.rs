use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use base64::Engine;
use serde::Deserialize;

use super::resolve;
use crate::computer::image_media_type;
use crate::item::Image;
use crate::tool::{
    Async, Command, Concurrency, Done, ReadMetadata, ScriptBinding, Tool, ToolCtx, ToolDef,
    ToolDoc, ToolOut, ToolPresentation, ToolRenderer,
};

/// The text cap when configuration says nothing (`tools.read_max_bytes`).
pub const DEFAULT_MAX_BYTES: usize = 150_000;

/// The live cap. Process-wide like the configuration that sets it; each read
/// loads it once, so a reload never changes a read already under way.
static LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_BYTES);

/// Apply an accepted `tools.read_max_bytes`. Zero is not a cap; it is ignored.
pub fn set_max_bytes(bytes: usize) {
    if bytes > 0 {
        LIMIT.store(bytes, Ordering::Relaxed);
    }
}

pub fn max_bytes() -> usize {
    LIMIT.load(Ordering::Relaxed)
}
/// The largest image file attached. What reaches the model is fitted by the
/// agent whatever this is (`crate::images`); the bound is on decoding work.
const MAX_IMAGE_BYTES: usize = 20_000_000;

#[derive(Deserialize)]
struct Args {
    path: String,
    /// 1-based first line to return.
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

pub struct Read;

impl Read {
    pub fn definition(&self) -> ToolDef {
        ToolDef::documented(
            "read",
            ToolDoc::new("Read exact UTF-8 text or inspect an image.")
                .body(
                    "Text preserves line endings and final-newline state; offset and limit \
                     select lines. Read metadata reports byte ranges and truncation; incomplete \
                     reads must not be used as a whole file. PNG, JPEG, WebP and GIF files are \
                     returned as image attachments.",
                )
                .binding(
                    ScriptBinding::new(
                        "read",
                        &["(path: string, opts?: { offset?: number; limit?: number }): Promise<{ text: string; read: { truncated: boolean } }>"],
                    )
                    .summary("Read a text file, or look at an image.")
                    .body(
                        "offset (1-based line) and limit select lines; read.truncated says the \
                         text stopped at the read cap. An image (PNG, JPEG, WebP, GIF) resolves to \
                         its description and the picture is shown to you with the script's result, \
                         whether or not you return it, even when the script throws: this is how \
                         you look at a rendered plot, frame or screenshot.",
                    ),
                )
                .binding(
                    ScriptBinding::new(
                        "read.text",
                        &["(path: string, opts?: { offset?: number; limit?: number; allowTruncated?: boolean }): Promise<string>"],
                    )
                    .summary("The whole file as a string; past the read cap it throws unless allowTruncated."),
                )
                .binding(
                    ScriptBinding::new("read.json", &["(path: string): Promise<any>"])
                        .summary("Parse a JSON file."),
                )
                .binding(
                    ScriptBinding::new("read.lines", &["(path: string): Promise<string[]>"])
                        .summary("The file as lines, without line endings."),
                ),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "offset": { "type": "integer", "description": "1-based line to start at." },
                    "limit": { "type": "integer", "description": "Maximum number of lines to return." }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            Async::Never,
            Concurrency::Parallel,
        )
    }
}

#[async_trait]
impl Tool for Read {
    fn effect(&self) -> crate::tool::Effect {
        crate::tool::Effect::ReadOnly
    }

    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        Some(self)
    }

    fn files(&self) -> Option<&dyn crate::fs_op::FileSystem> {
        Some(&crate::fs_op::Local)
    }

    async fn run_on_computer(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
        computer: &dyn crate::computer::Computer,
    ) -> Option<ToolOut> {
        Some(self.run_on(args, ctx, computer).await)
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "anyOf": [
                // An image: the attachment is beside the value, which says so.
                {"type": "string"},
                {
                    "type": "object",
                    "properties": {
                        "text": {"type": "string"},
                        "read": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "file_bytes": {"type": "integer", "minimum": 0},
                                "total_lines": {"type": "integer", "minimum": 0},
                                "start_line": {"type": "integer", "minimum": 1},
                                "start_byte": {"type": "integer", "minimum": 0, "description": "Inclusive original-file byte offset; a whole-file read starts at zero."},
                                "end_byte": {"type": "integer", "minimum": 0, "description": "Exclusive original-file byte offset. A whole-file read also ends at file_bytes."},
                                "selected_end_byte": {"type": "integer", "minimum": 0, "description": "End of the requested line range before the byte cap."},
                                "truncated": {"type": "boolean", "description": "The byte cap cut the selected range. False does not imply whole-file content when offset/limit selected a window."}
                            },
                            "required": ["path", "file_bytes", "total_lines", "start_line", "start_byte", "end_byte", "selected_end_byte", "truncated"],
                            "additionalProperties": false
                        }
                    },
                    "required": ["text", "read"],
                    "additionalProperties": false
                }
            ]
        }))
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        self.run_on(args, ctx, &crate::computer::Local).await
    }
}

impl Read {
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
        let limit = max_bytes();
        let outcome = match computer
            .read_window(&path, args.offset, args.limit, limit, MAX_IMAGE_BYTES)
            .await
        {
            Ok(crate::computer::ReadOutcome::Bytes(bytes))
                if image_media_type(&bytes).is_none() =>
            {
                crate::computer::read_window_from_reader(
                    std::io::Cursor::new(&bytes),
                    Some(bytes.len() as u64),
                    args.offset,
                    args.limit,
                    limit,
                    MAX_IMAGE_BYTES,
                )
            }
            other => other,
        };
        let bytes = match outcome {
            Ok(crate::computer::ReadOutcome::Window {
                text,
                file_bytes,
                total_lines,
                start_line,
                start_byte,
                end_byte,
                selected_end_byte,
                truncated,
            }) => {
                return ToolOut::Done(Done::raw_text(
                    text,
                    ReadMetadata {
                        path: path.to_string_lossy().into_owned(),
                        file_bytes,
                        total_lines,
                        start_line,
                        start_byte,
                        end_byte,
                        selected_end_byte,
                        truncated,
                    },
                ));
            }
            Ok(crate::computer::ReadOutcome::Bytes(bytes)) => bytes,
            Err(e) => {
                return ToolOut::err(format!(
                    "{}: {}",
                    path.display(),
                    crate::diagnostics::model_error(&e)
                ));
            }
        };
        let media_type = image_media_type(&bytes).expect("non-image Bytes became Window");
        if let Err(e) = crate::computer::check_image_size(bytes.len() as u64, MAX_IMAGE_BYTES) {
            return ToolOut::err(format!(
                "{}: {}",
                path.display(),
                crate::diagnostics::model_error(&e)
            ));
        }
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        ToolOut::Done(
            Done::ok(format!(
                "Image file attached: {} ({media_type}, {} bytes)",
                path.display(),
                bytes.len()
            ))
            .with_images(vec![Image {
                media_type: media_type.into(),
                data,
            }]),
        )
    }
}

/// A read is drawn as one, like a `sed -n` or `cat` through bash: the file and
/// range, and how many lines came back. Gutters are a frontend projection.
impl ToolRenderer for Read {
    fn render(&self, args: &serde_json::Value, done: &Done) -> Option<ToolPresentation> {
        // An attached image says so in one line already.
        if !done.images.is_empty() {
            return None;
        }
        let args: Args = serde_json::from_value(args.clone()).ok()?;
        let lines = match (args.offset, args.limit) {
            (None, None) => None,
            (offset, Some(limit)) => {
                let start = offset.unwrap_or(1).max(1);
                Some(format!(
                    "{start}-{}",
                    start.saturating_add(limit.max(1) - 1)
                ))
            }
            (Some(offset), None) => Some(format!("{}-end", offset.max(1))),
        };
        let text = if done.output_kind.is_text() {
            // Compatibility for old numbered/truncated results only.
            match done.text.rfind("\n\n[truncated: ") {
                Some(at) => &done.text[..at],
                None => &done.text,
            }
        } else {
            &done.text
        };
        Some(ToolPresentation::Command(Command {
            shell: bruh_shell::Shell {
                cd: None,
                command: String::new(),
                actions: vec![bruh_shell::Action::Read {
                    path: args.path,
                    lines,
                }],
            },
            output_lines: if done.is_error {
                0
            } else {
                text.lines().count()
            },
            exit: None,
            commits: Vec::new(),
            pushes: Vec::new(),
            tests: None,
        }))
    }
}

#[cfg(test)]
mod fidelity_tests;

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn returns_exact_text_with_line_metadata() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", "alpha\nbeta\n");

        let out = run(&Read, &ctx, json!({ "path": "a.txt" })).await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "alpha\nbeta\n");
        assert_eq!(out.metadata.read.as_ref().unwrap().total_lines, 2);
    }

    #[tokio::test]
    async fn offset_and_limit_select_a_window() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", "1\n2\n3\n4\n5\n");

        let out = run(
            &Read,
            &ctx,
            json!({ "path": "a.txt", "offset": 2, "limit": 2 }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "2\n3\n");
        let read = out.metadata.read.as_ref().unwrap();
        assert_eq!((read.start_byte, read.end_byte), (2, 6));
        assert_eq!(read.start_line, 2);
    }

    #[tokio::test]
    async fn offset_zero_is_treated_as_one() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", "x\ny\n");

        // Models produce 0 for "the start" often enough that clamping beats
        // an error message.
        let out = run(&Read, &ctx, json!({ "path": "a.txt", "offset": 0 })).await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "x\ny\n");
    }

    #[tokio::test]
    async fn an_offset_past_the_end_returns_empty_with_explicit_range() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", "one\ntwo\n");

        let out = run(&Read, &ctx, json!({ "path": "a.txt", "offset": 99 })).await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.is_empty());
        let read = out.metadata.read.as_ref().unwrap();
        assert_eq!(read.total_lines, 2);
        assert_eq!((read.start_byte, read.end_byte), (8, 8));
        assert!(!read.truncated);
    }

    #[tokio::test]
    async fn an_empty_file_is_not_an_error() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", "");

        let out = run(&Read, &ctx, json!({ "path": "a.txt" })).await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.is_empty());
        assert_eq!(out.metadata.read.as_ref().unwrap().file_bytes, 0);
    }

    #[tokio::test]
    async fn a_missing_file_is_an_error_carrying_the_path() {
        let (_d, ctx) = fixture();

        let out = run(&Read, &ctx, json!({ "path": "gone.txt" })).await;

        assert!(out.is_error);
        assert!(out.text.contains("gone.txt"), "{}", out.text);
    }

    #[tokio::test]
    async fn a_directory_is_an_error_not_a_panic() {
        let (_d, ctx) = fixture();
        std::fs::create_dir(ctx.cwd.join("sub")).unwrap();

        let out = run(&Read, &ctx, json!({ "path": "sub" })).await;

        assert!(out.is_error, "{}", out.text);
    }

    #[tokio::test]
    async fn rejects_malformed_arguments() {
        let (_d, ctx) = fixture();

        let out = run(&Read, &ctx, json!({})).await;

        assert!(out.is_error);
        assert!(out.text.contains("bad arguments"), "{}", out.text);
    }

    #[tokio::test]
    async fn a_file_without_a_trailing_newline_keeps_its_last_line() {
        let (_d, ctx) = fixture();
        write(&ctx, "a.txt", "last");

        let out = run(&Read, &ctx, json!({ "path": "a.txt" })).await;

        assert_eq!(out.text, "last");
    }

    #[test]
    fn detects_supported_images_by_magic_bytes() {
        assert_eq!(
            image_media_type(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(image_media_type(b"\xff\xd8\xffrest"), Some("image/jpeg"));
        assert_eq!(image_media_type(b"RIFF1234WEBPrest"), Some("image/webp"));
        assert_eq!(image_media_type(b"GIF87arest"), Some("image/gif"));
        assert_eq!(image_media_type(b"GIF89arest"), Some("image/gif"));
        assert_eq!(image_media_type(b"ordinary text"), None);
    }

    #[tokio::test]
    async fn an_image_is_returned_as_an_attachment_using_its_bytes_not_extension() {
        let (_d, ctx) = fixture();
        let bytes = b"\x89PNG\r\n\x1a\nimage bytes";
        std::fs::write(ctx.cwd.join("not-an-image.txt"), bytes).unwrap();

        let out = run(
            &Read,
            &ctx,
            json!({ "path": "not-an-image.txt", "offset": 99, "limit": 0 }),
        )
        .await;

        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("Image file attached"), "{}", out.text);
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].media_type, "image/png");
        assert_eq!(
            out.images[0].data,
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
    }

    #[tokio::test]
    async fn an_oversized_image_is_refused_without_an_attachment() {
        let (_d, ctx) = fixture();
        let mut bytes = vec![0; MAX_IMAGE_BYTES + 1];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        std::fs::write(ctx.cwd.join("large.png"), bytes).unwrap();

        let out = run(&Read, &ctx, json!({ "path": "large.png" })).await;

        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.contains("maximum is 20000000 bytes"),
            "{}",
            out.text
        );
        assert!(out.images.is_empty());
    }

    /// Fitting is the agent's, for every tool alike; `read` attaches the file.
    #[tokio::test]
    async fn an_image_over_the_old_three_and_a_half_megabytes_is_attached() {
        let (_d, ctx) = fixture();
        let mut bytes = vec![0; 3_500_001];
        bytes[..3].copy_from_slice(b"\xff\xd8\xff");
        std::fs::write(ctx.cwd.join("photo.jpg"), &bytes).unwrap();

        let out = run(&Read, &ctx, json!({ "path": "photo.jpg" })).await;

        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            out.images[0].data,
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_fifos_and_devices_without_blocking_or_oom() {
        let (_d, ctx) = fixture();
        let fifo = ctx.cwd.join("pipe");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run(&Read, &ctx, json!({ "path": "pipe" })),
        )
        .await
        .expect("reading a FIFO must refuse immediately without blocking");
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("not a regular file"), "{}", out.text);

        if std::path::Path::new("/dev/zero").exists() {
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                run(&Read, &ctx, json!({ "path": "/dev/zero" })),
            )
            .await
            .expect("reading /dev/zero must refuse immediately");
            assert!(out.is_error, "{}", out.text);
            assert!(out.text.contains("not a regular file"), "{}", out.text);
        }
    }

    #[tokio::test]
    async fn oversized_sparse_image_is_refused_from_metadata() {
        let (_d, ctx) = fixture();
        let path = ctx.cwd.join("huge.png");
        let mut f = std::fs::File::create(&path).unwrap();
        use std::io::Write;
        f.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
        f.set_len((MAX_IMAGE_BYTES + 1) as u64).unwrap();

        let out = run(&Read, &ctx, json!({ "path": "huge.png" })).await;
        assert!(out.is_error);
        assert!(
            out.text.contains("maximum is 20000000 bytes"),
            "{}",
            out.text
        );
    }

    #[tokio::test]
    async fn multi_chunk_utf8_offset_and_limit_match_exact_metadata() {
        let (_d, ctx) = fixture();
        let line1 = format!("{}🦀\n", "a".repeat(70_000));
        let line2 = format!("{}β\r\n", "b".repeat(70_000));
        let line3 = "tail-line\n";
        let full = format!("{line1}{line2}{line3}");
        write(&ctx, "chunks.txt", &full);

        let out = run(
            &Read,
            &ctx,
            json!({ "path": "chunks.txt", "offset": 2, "limit": 2 }),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        let read = out.metadata.read.as_ref().unwrap();
        assert_eq!(read.file_bytes, full.len());
        assert_eq!(read.total_lines, 3);
        assert_eq!(read.start_line, 2);
        assert_eq!(read.start_byte, line1.len());
        assert_eq!(read.selected_end_byte, full.len());
        assert_eq!(out.text, format!("{line2}{line3}"));
        assert!(!read.truncated);
    }

    #[tokio::test]
    async fn bytes_fallback_computer_shares_window_and_image_semantics() {
        struct BytesOnlyComputer(Vec<u8>);

        #[async_trait]
        impl crate::computer::Computer for BytesOnlyComputer {
            async fn read(&self, _path: &std::path::Path) -> anyhow::Result<Vec<u8>> {
                Ok(self.0.clone())
            }
            async fn write(&self, _path: &std::path::Path, _bytes: &[u8]) -> anyhow::Result<()> {
                unreachable!()
            }
            async fn create_dir_all(&self, _path: &std::path::Path) -> anyhow::Result<()> {
                unreachable!()
            }
            async fn exec(
                &self,
                _request: crate::computer::ExecRequest,
            ) -> anyhow::Result<crate::computer::ExecOutput> {
                unreachable!()
            }
        }

        let (_d, ctx) = fixture();
        let text_computer = BytesOnlyComputer(b"one\r\ntwo\r\nthree\r\n".to_vec());
        let out = match Read
            .run_on(
                json!({ "path": "remote.txt", "offset": 2, "limit": 1 }),
                &ctx,
                &text_computer,
            )
            .await
        {
            ToolOut::Done(done) => done,
            _ => panic!("expected Done"),
        };
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text, "two\r\n");
        let meta = out.metadata.read.unwrap();
        assert_eq!(meta.total_lines, 3);
        assert_eq!((meta.start_byte, meta.end_byte), (5, 10));

        let mut big_png = vec![0u8; MAX_IMAGE_BYTES + 1];
        big_png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let img_computer = BytesOnlyComputer(big_png);
        let err = match Read
            .run_on(json!({ "path": "remote.png" }), &ctx, &img_computer)
            .await
        {
            ToolOut::Done(done) => done,
            _ => panic!("expected Done"),
        };
        assert!(err.is_error);
        assert!(
            err.text.contains("maximum is 20000000 bytes"),
            "{}",
            err.text
        );
    }
}
