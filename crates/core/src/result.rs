//! Model-facing projection of typed result metadata. Durable bodies stay exact.

use crate::item::Item;
use crate::tool::OutputKind;

/// Project metadata onto an owned request copy, never onto canonical history.
/// The body is appended verbatim rather than serialized inside a JSON string.
/// Clearing projected metadata makes repeated projection harmless.
pub fn project(items: &mut [Item]) {
    for item in items {
        let Item::ToolResult {
            output,
            output_kind,
            metadata,
            ..
        } = item
        else {
            continue;
        };
        if !metadata.is_empty() {
            let header = serde_json::json!({"result_metadata": metadata}).to_string();
            *output = format!("{header}\n\n{output}").into();
            *metadata = Default::default();
        }
        *output_kind = OutputKind::Text;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{ReadMetadata, ResultMetadata};

    fn result(body: &str, kind: OutputKind, metadata: ResultMetadata) -> Item {
        Item::ToolResult {
            id: "c".into(),
            output: body.into(),
            output_kind: kind,
            metadata,
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: Vec::new(),
        }
    }

    #[test]
    fn raw_body_is_unescaped_and_canonical_history_is_unchanged() {
        let body = "\u{feff}first\r\n\"last\"";
        let canonical = vec![result(
            body,
            OutputKind::RawText,
            ResultMetadata {
                computer: Some("devbox".into()),
                read: Some(Box::new(ReadMetadata {
                    path: "/work/a.txt".into(),
                    file_bytes: body.len(),
                    total_lines: 2,
                    start_line: 1,
                    start_byte: 0,
                    end_byte: body.len(),
                    selected_end_byte: body.len(),
                    truncated: false,
                })),
                ..Default::default()
            },
        )];
        let before = canonical.clone();
        let mut request = canonical.clone();
        project(&mut request);
        assert_eq!(canonical, before);
        let Item::ToolResult {
            output,
            output_kind,
            metadata,
            ..
        } = &request[0]
        else {
            unreachable!();
        };
        let (header, projected_body) = output.split_once("\n\n").unwrap();
        assert_eq!(projected_body, body);
        assert_eq!(*output_kind, OutputKind::Text);
        assert!(metadata.is_empty());
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["result_metadata"]["computer"], "devbox");
        assert_eq!(header["result_metadata"]["read"]["file_bytes"], body.len());
        let once = request.clone();
        project(&mut request);
        assert_eq!(request, once);
    }

    #[test]
    fn ordinary_text_without_metadata_is_unchanged() {
        let mut request = vec![result("{}", OutputKind::Text, ResultMetadata::default())];
        let before = request.clone();
        project(&mut request);
        assert_eq!(request, before);
    }

    #[test]
    fn empty_raw_body_still_exposes_metadata() {
        let mut request = vec![result(
            "",
            OutputKind::RawText,
            ResultMetadata {
                computer: Some("devbox".into()),
                ..Default::default()
            },
        )];
        project(&mut request);
        let Item::ToolResult { output, .. } = &request[0] else {
            unreachable!()
        };
        assert!(output.contains("result_metadata"));
        assert!(output.ends_with("\n\n"));
    }
}
