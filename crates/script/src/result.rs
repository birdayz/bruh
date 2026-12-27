//! The model-facing size of a script's result. Effects have already happened,
//! so an oversized result is cut — never failed — and kept whole in a file.
use bruh_core::tools::spill::Spill;
use serde_json::{Map, Value, json};

const OUTPUT: Spill<'static> = Spill::SCRIPT;
const PRESENTATION_BYTES: usize = 32 * 1024;

/// Fit the model-facing text (console output, then the result or error) into
/// `max` bytes, keeping its head; over it the whole is saved to a file whose
/// path the marker names.
pub(crate) async fn cap_text(
    text: String,
    max: usize,
    scratchpad: Option<std::path::PathBuf>,
) -> String {
    if text.len() <= max {
        return text;
    }
    blocking(move || {
        let saved = bruh_core::tools::spill::output_dir(scratchpad.as_deref())
            .and_then(|dir| OUTPUT.save(&text, &dir));
        // Scratch roots can be much longer than the old temporary path. Fit
        // the actual marker, without writing the output more than once.
        let mut head = max.min(text.len());
        loop {
            while !text.is_char_boundary(head) {
                head -= 1;
            }
            let marker = OUTPUT.note(head, text.len(), &saved);
            if head + 2 + marker.len() <= max {
                return format!("{}\n\n{marker}", &text[..head]);
            }
            if head == 0 {
                let notice = match saved {
                    Ok(_) => "[truncated: output saved; path exceeds result byte limit]",
                    Err(_) => "[truncated: full output could not be saved]",
                };
                return notice[..notice.len().min(max)].to_owned();
            }
            head = max.saturating_sub(marker.len() + 2).min(head - 1);
        }
    })
    .await
}

/// Fit a value for presentation into 32 KiB of compact JSON. Try clipping
/// the field values of a root object before clipping the root itself.
/// Never pass on an oversized candidate.
pub(crate) fn fit(value: &Value) -> Value {
    if value.to_string().len() <= PRESENTATION_BYTES {
        return value.clone();
    }
    let upper = extent(value).max(2);
    let with_root_fields = match value {
        Value::Object(fields) => shrink(upper, |t| {
            Value::Object(
                fields
                    .iter()
                    .map(|(key, value)| (key.clone(), clip(value, t)))
                    .collect(),
            )
        }),
        _ => None,
    };
    with_root_fields
        .or_else(|| shrink(upper, |t| clip(value, t)))
        .unwrap_or_else(|| json!("…[value omitted: exceeds presentation limit]"))
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work)
        .await
        .expect("spill task does not panic")
}

/// Try to keep the largest uniform cut that fits. Target `t` bytes per
/// string and `t / 8` entries per container (at least one), skipping a
/// cut when its marker would cost as much as the part it replaces.
fn shrink(mut high: usize, clip: impl Fn(usize) -> Value) -> Option<Value> {
    let fits = |t: usize| {
        let candidate = clip(t);
        (candidate.to_string().len() <= PRESENTATION_BYTES).then_some(candidate)
    };
    let mut low = 1;
    let mut best = fits(low)?;
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        match fits(middle) {
            Some(candidate) => {
                best = candidate;
                low = middle;
            }
            None => high = middle,
        }
    }
    Some(best)
}

/// One past the largest cut that could matter.
fn extent(value: &Value) -> usize {
    match value {
        Value::String(text) => text.len() + 1,
        Value::Array(items) => {
            (items.len() * 8 + 1).max(items.iter().map(extent).max().unwrap_or(0))
        }
        Value::Object(fields) => {
            (fields.len() * 8 + 1).max(fields.values().map(extent).max().unwrap_or(0))
        }
        _ => 0,
    }
}

fn clip(value: &Value, t: usize) -> Value {
    let entries = (t / 8).max(1);
    match value {
        Value::String(text) if text.len() > t => {
            let mut end = t;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let dropped = &text[end..];
            let marker = format!("…[{} bytes dropped]", dropped.len());
            // A marker can cost more than a short suffix. Don't let the
            // smallest trial inflate a value that would have fit as-is.
            if dropped.len() <= marker.len()
                && serde_json::to_string(dropped)
                    .expect("string serializes")
                    .len()
                    - 2
                    <= marker.len()
            {
                return value.clone();
            }
            Value::String(format!("{}{marker}", &text[..end]))
        }
        Value::Array(items) => {
            let mut kept: Vec<Value> = items.iter().map(|item| clip(item, t)).collect();
            if items.len() > entries {
                let marker = json!(format!("…[{} items dropped]", items.len() - entries));
                if drop_tail(
                    marker.to_string().len(),
                    kept[entries..].iter().map(json_bytes),
                ) {
                    kept.truncate(entries);
                    kept.push(marker);
                }
            }
            Value::Array(kept)
        }
        Value::Object(fields) => {
            let mut kept: Map<String, Value> = fields
                .iter()
                .map(|(key, value)| (key.clone(), clip(value, t)))
                .collect();
            if fields.len() > entries {
                // A truncation marker must not replace a real field.
                let mut marker_key = String::from("…");
                while fields.contains_key(&marker_key) {
                    marker_key.push('.');
                }
                let marker = json!(format!("[{} keys dropped]", fields.len() - entries));
                let marker_bytes = field_bytes(&marker_key, &marker);
                let tail_sizes = kept
                    .iter()
                    .skip(entries)
                    .map(|(key, value)| field_bytes(key, value));
                if drop_tail(marker_bytes, tail_sizes) {
                    kept = kept.into_iter().take(entries).collect();
                    kept.insert(marker_key, marker);
                }
            }
            Value::Object(kept)
        }
        other => other.clone(),
    }
}

fn json_bytes(value: &Value) -> usize {
    value.to_string().len()
}

fn field_bytes(key: &str, value: &Value) -> usize {
    serde_json::to_string(key).expect("key serializes").len() + 1 + json_bytes(value)
}

/// Count against the already-clipped tail, not the original. A container
/// marker must save space even if clipping the children would suffice. Each
/// encoded item (including the marker) has one preceding comma.
fn drop_tail(marker_bytes: usize, tail_sizes: impl Iterator<Item = usize>) -> bool {
    let mut remaining = marker_bytes + 1;
    for size in tail_sizes {
        if size >= remaining {
            return true;
        }
        remaining -= size + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::tool::{Done, ToolPresentation, ToolRenderer};

    fn render_value(value: Value) -> Value {
        let tool = crate::tool::TypeScriptTool::default();
        let done = Done::json(json!({"result": {"value": value}}));
        let Some(ToolPresentation::CodeExecution(presentation)) =
            tool.render(&json!({"source": "return value"}), &done)
        else {
            panic!("expected a script presentation");
        };
        presentation.value.expect("expected a presented value")
    }

    fn saved(marker: &str) -> std::path::PathBuf {
        let at = marker.find("saved to ").expect("a saved path") + "saved to ".len();
        marker[at..].trim_end_matches(']').into()
    }

    #[tokio::test]
    async fn small_texts_are_untouched() {
        assert_eq!(cap_text("hi\n42".into(), 1024, None).await, "hi\n42");
    }

    #[tokio::test]
    async fn long_texts_keep_their_head_and_are_saved_whole() {
        let text = format!("Error: boom\n{}", "at frame\n".repeat(10_000));
        let capped = cap_text(text.clone(), 2048, None).await;
        assert!(capped.len() <= 2048, "{}", capped.len());
        assert!(capped.starts_with("Error: boom\n"));
        let path = saved(&capped);
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("bruh-script-output-")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn overflow_uses_owned_scratch_outputs_and_reports_save_failure() {
        let scratchpad = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(scratchpad.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let text = "scratch output\n".repeat(1000);
        let capped = cap_text(text.clone(), 2048, Some(scratchpad.path().to_owned())).await;
        let path = saved(&capped);
        assert_eq!(path.parent().unwrap(), scratchpad.path().join("outputs"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(capped.len() <= 2048);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let blocked = scratchpad.path().join("not-a-directory");
        std::fs::write(&blocked, "block").unwrap();
        let failure = cap_text(text, 2048, Some(blocked)).await;
        assert!(failure.contains("could not be saved"), "{failure}");
        assert!(failure.len() <= 2048);
    }

    #[tokio::test]
    async fn long_scratch_paths_still_fit_the_result_budget() {
        let root = tempfile::tempdir().unwrap();
        let scratchpad = root.path().join("a".repeat(200)).join("b".repeat(200));
        std::fs::create_dir_all(&scratchpad).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&scratchpad, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let text = "x".repeat(10_000);
        let capped = cap_text(text.clone(), 2048, Some(scratchpad.clone())).await;
        assert!(capped.len() <= 2048, "{}", capped.len());
        let path = saved(&capped);
        assert_eq!(path.parent().unwrap(), scratchpad.join("outputs"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }

    #[test]
    fn presentation_drops_top_level_keys_when_they_do_not_fit() {
        let fields = (0..3300)
            .map(|index| (format!("k{index:04}"), json!(1)))
            .collect::<Map<_, _>>();
        let fitted = render_value(Value::Object(fields));
        assert!(fitted.to_string().len() <= PRESENTATION_BYTES);
        let fitted = fitted.as_object().unwrap();
        let dropped = 3300 - (fitted.len() - 1);
        assert!(dropped > 0);
        assert_eq!(fitted["…"], json!(format!("[{dropped} keys dropped]")));
        assert_eq!(fitted["k0000"], 1);
        assert!(fitted.iter().all(|(key, value)| key == "…" || value == 1));
    }

    #[test]
    fn presentation_marks_when_even_one_top_level_key_does_not_fit() {
        let key = "\"".repeat(17_000);
        let fitted = render_value(json!({key: 1}));
        assert!(fitted.to_string().len() <= PRESENTATION_BYTES);
        assert!(fitted.as_str().unwrap().contains("omitted"));
    }

    #[test]
    fn clipping_a_long_string_keeps_small_sibling_fields() {
        for sibling in [json!("ok"), json!(["ok", "ok"]), json!({"a": 1, "b": 2})] {
            let mut fields: Map<_, _> = (0..1200)
                .map(|index| (format!("k{index:04}"), sibling.clone()))
                .collect();
            fields.insert("large".into(), json!("x".repeat(40_000)));
            let fitted = render_value(Value::Object(fields));
            assert!(fitted.to_string().len() <= PRESENTATION_BYTES);
            let fitted = fitted.as_object().unwrap();
            assert_eq!(fitted.len(), 1201);
            for index in 0..1200 {
                assert_eq!(fitted[&format!("k{index:04}")], sibling);
            }
            assert!(
                fitted["large"]
                    .as_str()
                    .unwrap()
                    .ends_with(" bytes dropped]")
            );
        }
    }

    #[test]
    fn small_array_tails_survive_even_when_their_siblings_are_clipped() {
        let fields = (0..610)
            .map(|index| (format!("k{index:04}"), json!(["x".repeat(1000), 0])))
            .collect::<Map<_, _>>();
        let fitted = render_value(Value::Object(fields));
        assert!(fitted.to_string().len() <= PRESENTATION_BYTES);
        let fitted = fitted.as_object().unwrap();
        assert_eq!(fitted.len(), 610);
        assert!(fitted.values().all(|value| {
            value[0].as_str().unwrap().ends_with(" bytes dropped]") && value[1] == 0
        }));
    }

    #[test]
    fn clipping_uses_the_encoded_size_of_a_short_suffix() {
        let mut fields = (0..800)
            .map(|index| (format!("k{index:04}"), json!("\0".repeat(6))))
            .collect::<Map<_, _>>();
        fields.insert("plain".into(), json!("ok"));
        let fitted = render_value(Value::Object(fields));
        assert!(fitted.to_string().len() <= PRESENTATION_BYTES);
        let fitted = fitted.as_object().unwrap();
        assert_eq!(fitted.len(), 801);
        assert_eq!(fitted["plain"], "ok");
        assert!(fitted.iter().all(|(key, value)| {
            key == "plain" || value.as_str().unwrap().ends_with(" bytes dropped]")
        }));
    }

    #[test]
    fn object_cut_marker_does_not_replace_a_real_field() {
        let mut fields = Map::new();
        fields.insert("…".into(), json!("keep"));
        fields.extend((0..3300).map(|index| (format!("🚀{index:04}"), json!(1))));
        let fitted = render_value(Value::Object(fields));
        assert!(fitted.to_string().len() <= PRESENTATION_BYTES);
        assert_eq!(fitted["…"], "keep");
        let dropped = 3301 - (fitted.as_object().unwrap().len() - 1);
        assert!(dropped > 0);
        assert_eq!(fitted["…."], json!(format!("[{dropped} keys dropped]")));
    }

    #[test]
    fn presentation_values_cut_their_largest_parts_first() {
        let value = json!({
            "huge": "x".repeat(100_000),
            "small": "kept whole",
            "many": (0..5000).collect::<Vec<_>>(),
            "n": 7,
        });
        let fitted = fit(&value);
        assert!(fitted.to_string().len() <= PRESENTATION_BYTES);
        assert_eq!(fitted["small"], "kept whole");
        assert_eq!(fitted["n"], 7);
        assert!(
            fitted["huge"]
                .as_str()
                .unwrap()
                .ends_with(" bytes dropped]")
        );
        let many = fitted["many"].as_array().unwrap();
        assert!(
            many.last()
                .unwrap()
                .as_str()
                .unwrap()
                .ends_with(" items dropped]")
        );
        assert_eq!(fit(&json!([1, 2])), json!([1, 2]));
    }
}
