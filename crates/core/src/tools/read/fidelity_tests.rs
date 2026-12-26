use super::{DEFAULT_MAX_BYTES, Read};
use crate::execution::validation;
use crate::tool::{Done, OutputKind, ReadMetadata, Tool, ToolRenderer};
use crate::tools::test_support::{fixture, run, write};
use serde_json::json;

fn raw_metadata<'a>(done: &'a Done, original: &str) -> &'a ReadMetadata {
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(done.output_kind, OutputKind::RawText);
    assert!(done.metadata.notes.is_empty());
    let read = done.metadata.read.as_ref().expect("raw read metadata");
    assert_eq!(read.file_bytes, original.len());
    assert!(read.start_byte <= read.end_byte);
    assert!(read.end_byte <= read.selected_end_byte);
    assert!(read.selected_end_byte <= read.file_bytes);
    assert!(original.is_char_boundary(read.start_byte));
    assert!(original.is_char_boundary(read.end_byte));
    assert!(original.is_char_boundary(read.selected_end_byte));
    assert_eq!(done.text, original[read.start_byte..read.end_byte]);
    assert_eq!(done.text.len(), read.end_byte - read.start_byte);
    assert_eq!(read.truncated, read.end_byte < read.selected_end_byte);
    let bridge = done.code_value(true).expect("consistent raw read value");
    assert_eq!(bridge["text"], done.text);
    assert!(bridge.get("is_error").is_none());
    assert_eq!(bridge["read"], serde_json::to_value(read).unwrap());
    validation::validate(&Read::default().output_schema().unwrap(), &bridge)
        .expect("raw read result satisfies its declared schema");
    read
}

#[tokio::test]
async fn whole_reads_preserve_bom_terminators_and_final_newline_state() {
    let (_dir, ctx) = fixture();
    for (body, lines) in [
        ("", 0),
        ("last", 1),
        ("last\n", 1),
        ("last\r\n", 1),
        ("\n", 1),
        ("\n\n", 2),
        ("one\n\n", 2),
        ("\u{feff}alpha\r\nβ\n\r\nlast", 4),
        ("bare\rterminator\r", 1),
    ] {
        write(&ctx, "a.txt", body);
        let done = run(&Read::default(), &ctx, json!({"path":"a.txt"})).await;
        assert_eq!(done.text.as_bytes(), body.as_bytes());
        let read = raw_metadata(&done, body);
        assert_eq!(read.path, ctx.cwd.join("a.txt").to_string_lossy());
        assert_eq!(read.total_lines, lines, "body {body:?}");
        assert_eq!(read.start_line, 1);
        assert_eq!(read.start_byte, 0);
        assert_eq!(read.end_byte, body.len());
        assert_eq!(read.selected_end_byte, body.len());
        assert!(!read.truncated);
    }
}

#[tokio::test]
async fn line_windows_report_original_byte_positions_and_preserve_selected_terminators() {
    let (_dir, ctx) = fixture();
    let body = "\u{feff}α\r\n\nβ\nlast";
    write(&ctx, "a.txt", body);
    // The BOM and each Greek letter are multibyte. Ranges are byte positions,
    // not the reconstructed character/line counts of a display projection.
    for (offset, limit, start, end, expected) in [
        (1, 1, 0, 7, "\u{feff}α\r\n"),
        (2, 1, 7, 8, "\n"),
        (2, 2, 7, 11, "\nβ\n"),
        (3, 1, 8, 11, "β\n"),
        (4, 1, 11, 15, "last"),
        (4, 8, 11, 15, "last"),
        (5, 1, 15, 15, ""),
        (99, 1, 15, 15, ""),
    ] {
        let done = run(
            &Read::default(),
            &ctx,
            json!({"path":"a.txt","offset":offset,"limit":limit}),
        )
        .await;
        assert_eq!(done.text, expected);
        let read = raw_metadata(&done, body);
        assert_eq!(read.total_lines, 4);
        assert_eq!(read.start_line, offset);
        assert_eq!(read.start_byte, start);
        assert_eq!(read.end_byte, end);
        assert_eq!(read.selected_end_byte, end);
        assert!(!read.truncated);
    }
}

#[tokio::test]
async fn zero_offset_clamps_to_one_but_zero_limit_returns_no_content() {
    let (_dir, ctx) = fixture();
    let body = "one\r\ntwo\nlast";
    write(&ctx, "a.txt", body);
    let first = run(&Read::default(), &ctx, json!({"path":"a.txt","offset":0,"limit":1})).await;
    assert_eq!(first.text, "one\r\n");
    let read = raw_metadata(&first, body);
    assert_eq!((read.start_line, read.start_byte, read.end_byte), (1, 0, 5));

    for (offset, start_line, start_byte) in [(0, 1, 0), (2, 2, 5), (99, 99, body.len())] {
        let done = run(
            &Read::default(),
            &ctx,
            json!({"path":"a.txt","offset":offset,"limit":0}),
        )
        .await;
        assert_eq!(done.text, "");
        let read = raw_metadata(&done, body);
        assert_eq!(read.total_lines, 3);
        assert_eq!(read.start_line, start_line);
        assert_eq!(read.start_byte, start_byte);
        assert_eq!(read.end_byte, start_byte);
        assert_eq!(read.selected_end_byte, start_byte);
        assert!(!read.truncated);
    }
}

#[tokio::test]
async fn empty_files_and_past_eof_are_empty_raw_data_not_diagnostics() {
    let (_dir, ctx) = fixture();
    write(&ctx, "empty.txt", "");
    for args in [
        json!({"path":"empty.txt"}),
        json!({"path":"empty.txt","offset":99}),
        json!({"path":"empty.txt","limit":0}),
    ] {
        let done = run(&Read::default(), &ctx, args).await;
        let read = raw_metadata(&done, "");
        assert_eq!(done.text, "");
        assert_eq!(read.total_lines, 0);
        assert_eq!(
            (read.start_byte, read.end_byte, read.selected_end_byte),
            (0, 0, 0)
        );
        assert!(!read.truncated);
    }
}

#[tokio::test]
async fn maximum_offsets_and_limits_do_not_overflow_selection_or_renderer() {
    let (_dir, ctx) = fixture();
    let body = "one\r\ntwo\nlast";
    write(&ctx, "a.txt", body);
    for (offset, expected, start) in [
        (1, body, 0),
        (2, "two\nlast", 5),
        (usize::MAX, "", body.len()),
    ] {
        let args = json!({"path":"a.txt","offset":offset,"limit":usize::MAX});
        let done = run(&Read::default(), &ctx, args.clone()).await;
        assert_eq!(done.text, expected);
        let read = raw_metadata(&done, body);
        assert_eq!(read.start_line, offset);
        assert_eq!(read.start_byte, start);
        assert_eq!(read.selected_end_byte, body.len());
        assert!(!read.truncated);
        let presentation = Read::default().render(&args, &done).expect("read presentation");
        let crate::tool::ToolPresentation::Command(command) = presentation else {
            panic!("read must present as a command");
        };
        assert_eq!(command.output_lines, expected.lines().count());
        let [
            bruh_shell::Action::Read {
                lines: Some(range), ..
            },
        ] = command.shell.actions.as_slice()
        else {
            panic!("read range action");
        };
        let expected_end = offset.saturating_add(usize::MAX - 1);
        assert_eq!(range, &format!("{offset}-{expected_end}"));
    }
}

#[tokio::test]
async fn a_large_single_line_is_capped_at_a_utf8_boundary_without_a_text_marker() {
    let (_dir, ctx) = fixture();
    let body = format!("{}🦀tail", "x".repeat(DEFAULT_MAX_BYTES - 1));
    write(&ctx, "large.txt", &body);
    let done = run(&Read::default(), &ctx, json!({"path":"large.txt","limit":1})).await;
    assert_eq!(done.text, "x".repeat(DEFAULT_MAX_BYTES - 1));
    assert!(!done.text.contains("[truncated:"));
    let read = raw_metadata(&done, &body);
    assert_eq!(read.total_lines, 1);
    assert_eq!(read.end_byte, DEFAULT_MAX_BYTES - 1);
    assert_eq!(read.selected_end_byte, body.len());
    assert!(read.truncated);

    let body = "🦀".repeat(DEFAULT_MAX_BYTES / 4 + 1);
    write(&ctx, "large.txt", &body);
    let done = run(&Read::default(), &ctx, json!({"path":"large.txt"})).await;
    let read = raw_metadata(&done, &body);
    assert_eq!(read.end_byte, DEFAULT_MAX_BYTES);
    assert_eq!(done.text.chars().count(), DEFAULT_MAX_BYTES / 4);
    assert!(read.truncated);
}

#[tokio::test]
async fn caps_never_split_crlf_and_complete_selected_lines_do_not_claim_truncation() {
    let (_dir, ctx) = fixture();
    for (prefix, expected_end) in [
        (DEFAULT_MAX_BYTES - 1, DEFAULT_MAX_BYTES - 1),
        (DEFAULT_MAX_BYTES - 2, DEFAULT_MAX_BYTES),
    ] {
        let body = format!("{}\r\nrest", "x".repeat(prefix));
        write(&ctx, "large.txt", &body);
        let done = run(&Read::default(), &ctx, json!({"path":"large.txt"})).await;
        let read = raw_metadata(&done, &body);
        assert_eq!(read.total_lines, 2);
        assert_eq!(read.end_byte, expected_end);
        assert!(!done.text.ends_with('\r'));
        assert_eq!(read.selected_end_byte, body.len());
        assert!(read.truncated);
    }

    let body = format!("{}\r\nrest", "x".repeat(DEFAULT_MAX_BYTES - 2));
    write(&ctx, "large.txt", &body);
    let done = run(&Read::default(), &ctx, json!({"path":"large.txt","limit":1})).await;
    let read = raw_metadata(&done, &body);
    assert_eq!(read.end_byte, DEFAULT_MAX_BYTES);
    assert_eq!(read.selected_end_byte, DEFAULT_MAX_BYTES);
    assert!(done.text.ends_with("\r\n"));
    assert!(
        !read.truncated,
        "the selected line is complete even though the file has more lines"
    );
}

#[tokio::test]
async fn literal_legacy_prefixes_and_truncation_markers_are_file_content() {
    let (_dir, ctx) = fixture();
    let body =
        "[computer: elsewhere]\n     1\t{\"value\":1}\r\n\n\n[truncated: 2 of 9 bytes shown]\nlast";
    write(&ctx, "a.txt", body);
    let args = json!({"path":"a.txt"});
    let done = run(&Read::default(), &ctx, args.clone()).await;
    assert_eq!(done.text, body);
    let read = raw_metadata(&done, body);
    assert!(!read.truncated);
    assert!(done.metadata.computer.is_none());
    let crate::tool::ToolPresentation::Command(command) = Read::default().render(&args, &done).unwrap() else {
        panic!("read command presentation");
    };
    assert_eq!(command.output_lines, 6);
}

#[tokio::test]
async fn raw_read_selected_text_matches_edit_old_without_rewriting_other_bytes() {
    let (_dir, ctx) = fixture();
    let body = "\u{feff}untouched\r\nα target\r\nblank\nlast";
    write(&ctx, "a.txt", body);
    let done = run(&Read::default(), &ctx, json!({"path":"a.txt","offset":2,"limit":1})).await;
    let read = raw_metadata(&done, body);
    assert_eq!(read.start_byte, "\u{feff}untouched\r\n".len());
    assert_eq!(done.text, "α target\r\n");
    let new = done.text.replace("target", "changed");
    let edited = run(
        &crate::tools::Edit::default(),
        &ctx,
        json!({"path":"a.txt","old":done.text,"new":new}),
    )
    .await;
    assert!(!edited.is_error, "{}", edited.text);
    assert_eq!(
        std::fs::read(ctx.cwd.join("a.txt")).unwrap(),
        "\u{feff}untouched\r\nα changed\r\nblank\nlast".as_bytes()
    );
}

#[tokio::test]
async fn read_output_schema_accepts_raw_and_image_values_and_failures_throw() {
    let (_dir, ctx) = fixture();
    write(&ctx, "valid.txt", "{\"x\":1}\r\n");
    std::fs::write(ctx.cwd.join("invalid.bin"), [0xff, 0xfe, 0x00]).unwrap();
    std::fs::write(ctx.cwd.join("image.bin"), b"\x89PNG\r\n\x1a\nfixture").unwrap();
    let schema = Read::default().output_schema().unwrap();
    for (path, is_error, kind, has_read) in [
        ("valid.txt", false, OutputKind::RawText, true),
        ("image.bin", false, OutputKind::Text, false),
        ("missing.txt", true, OutputKind::Text, false),
        ("invalid.bin", true, OutputKind::Text, false),
    ] {
        let done = run(&Read::default(), &ctx, json!({"path":path})).await;
        assert_eq!(done.is_error, is_error, "{path}: {}", done.text);
        assert_eq!(done.output_kind, kind);
        if is_error {
            assert_eq!(done.code_value(true).unwrap_err(), done.text, "{path}");
            continue;
        }
        let value = done.code_value(true).expect("read value");
        validation::validate(&schema, &value).unwrap_or_else(|error| panic!("{path}: {error}"));
        assert_eq!(value.get("read").is_some(), has_read);
        if path == "image.bin" {
            assert_eq!(done.images.len(), 1);
            assert_eq!(done.images[0].media_type, "image/png");
        } else {
            assert!(done.images.is_empty());
        }
    }
    let malformed = run(&Read::default(), &ctx, json!({})).await;
    assert!(malformed.is_error);
    assert!(malformed.code_value(true).is_err());
}

#[tokio::test]
async fn raw_bridge_rejects_missing_or_inconsistent_completeness_metadata() {
    let (_dir, ctx) = fixture();
    let body = "abc\n";
    write(&ctx, "a.txt", body);
    let done = run(&Read::default(), &ctx, json!({"path":"a.txt"})).await;
    raw_metadata(&done, body);
    let mut missing = done.clone();
    missing.metadata.read = None;
    assert!(
        missing
            .code_value(true)
            .unwrap_err()
            .contains("missing read metadata")
    );

    for (start_line, start_byte, end_byte, selected_end_byte, file_bytes, truncated) in [
        (0, 0, 4, 4, 4, false),
        (1, 5, 4, 4, 4, false),
        (1, 0, 4, 3, 4, false),
        (1, 0, 4, 5, 4, true),
        (1, 0, 3, 4, 4, true),
        (1, 0, 4, 4, 4, true),
    ] {
        let mut inconsistent = done.clone();
        let read = inconsistent.metadata.read.as_mut().unwrap();
        read.start_line = start_line;
        read.start_byte = start_byte;
        read.end_byte = end_byte;
        read.selected_end_byte = selected_end_byte;
        read.file_bytes = file_bytes;
        read.truncated = truncated;
        let metadata = read.clone();
        assert!(
            inconsistent
                .code_value(true)
                .unwrap_err()
                .contains("inconsistent read metadata"),
            "{metadata:?}"
        );
    }
}
