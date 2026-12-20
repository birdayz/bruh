//! The model-facing size of a script's result. Effects have already happened,
//! so an oversized result is cut — never failed — and kept whole in a file.
use bruh_core::tools::spill::Spill;
use serde_json::{Map, Value, json};

const OUTPUT: Spill<'static> = Spill::SCRIPT;

/// Fit the model-facing text (console output, then the result or error) into
/// `max` bytes. Over it the whole is saved to a file and the model sees the
/// head and the tail, cut at line boundaries, with a line where the middle was
/// cut and a closing marker naming the cut lines and the file.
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
        // the actual markers, without writing the output more than once.
        let mut budget = max;
        loop {
            let (head, tail) = cut_points(&text, budget);
            let shown = head + (text.len() - tail);
            let first = line_of(&text, head);
            let last = line_of(&text, tail.saturating_sub(1)).max(first);
            let cut = format!("[… lines {first}-{last} ({} bytes) cut …]", tail - head);
            let marker = marker(shown, text.len(), first, last, &saved);
            let joint = if text[..head].ends_with('\n') {
                ""
            } else {
                "\n"
            };
            let close = if text.ends_with('\n') { "\n" } else { "\n\n" };
            let capped = format!(
                "{}{joint}{cut}\n{}{close}{marker}",
                &text[..head],
                &text[tail..]
            );
            if capped.len() <= max {
                return capped;
            }
            if budget == 0 {
                let notice = match saved {
                    Ok(_) => "[truncated: output saved; path exceeds result byte limit]",
                    Err(_) => "[truncated: full output could not be saved]",
                };
                return notice[..notice.len().min(max)].to_owned();
            }
            budget = budget.saturating_sub(capped.len() - max).min(budget - 1);
        }
    })
    .await
}

/// The share of the shown bytes that goes to the head; the tail gets the rest.
/// The head usually says what ran, the tail how it ended (a summary, an
/// error, an exit status).
const HEAD_EIGHTHS: usize = 5;

/// Where the shown head ends and the shown tail starts, together at most
/// `budget` bytes of `text` (which is longer). Each cut moves to a line
/// boundary unless that would lose more than half of its share, as for one
/// long line of JSON; then it falls on a character boundary.
fn cut_points(text: &str, budget: usize) -> (usize, usize) {
    let head_share = budget * HEAD_EIGHTHS / 8;
    let tail_share = budget - head_share;
    let mut head = head_share;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    if let Some(newline) = text[..head].rfind('\n')
        && newline + 1 >= head_share / 2
    {
        head = newline + 1;
    }
    let mut tail = text.len() - tail_share;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    if !text[..tail].ends_with('\n')
        && let Some(newline) = text[tail..].find('\n')
        && text.len() - (tail + newline + 1) >= tail_share / 2
    {
        tail += newline + 1;
    }
    (head, tail.max(head))
}

/// The 1-based line holding byte `at`.
fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()[..at.min(text.len())]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
        + 1
}

/// The closing marker: what was cut, how to read it, and where the whole is.
/// It keeps the shape of the shared spill marker (`[truncated: SHOWN of TOTAL
/// bytes shown; …; full output saved to PATH]` at the very end), which the
/// secret guard parses to scan the saved file.
fn marker(
    shown: usize,
    total: usize,
    first: usize,
    last: usize,
    saved: &std::io::Result<std::path::PathBuf>,
) -> String {
    let lines = last - first + 1;
    match saved {
        Ok(path) => format!(
            "[truncated: {shown} of {total} bytes shown; lines {first}-{last} cut where marked, \
             read them with read(path, {{offset: {first}, limit: {lines}}}) or grep the file; \
             full output saved to {}]",
            path.display()
        ),
        Err(error) => format!(
            "[truncated: {shown} of {total} bytes shown; lines {first}-{last} cut where marked; \
             full output could not be saved: {error}]"
        ),
    }
}

/// Fit a value for presentation into `max` JSON bytes: the largest strings,
/// arrays and objects are cut first, each cut saying what it dropped, so it
/// stays valid JSON.
pub(crate) fn fit(value: &Value, max: usize) -> Value {
    if value.to_string().len() <= max {
        return value.clone();
    }
    shrink(value, max)
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work)
        .await
        .expect("spill task does not panic")
}

/// The largest uniform cut that fits: strings keep at most `t` bytes, arrays and
/// objects at most `t / 8` entries (at least one), found by binary search. Only
/// the result's own fields are kept whatever the cut.
fn shrink(result: &Value, budget: usize) -> Value {
    let fits = |t: usize| {
        let candidate = clip_fields(result, t);
        (candidate.to_string().len() <= budget).then_some(candidate)
    };
    let (mut low, mut high) = (1usize, extent(result).max(2));
    let Some(mut best) = fits(low) else {
        // Not even the smallest cut fits: keep only the field names.
        return match result {
            Value::Object(fields) => Value::Object(
                fields
                    .keys()
                    .map(|key| (key.clone(), Value::Null))
                    .collect(),
            ),
            _ => Value::Null,
        };
    };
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
    best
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

fn clip_fields(result: &Value, t: usize) -> Value {
    match result {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), clip(value, t)))
                .collect(),
        ),
        other => clip(other, t),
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
            Value::String(format!(
                "{}…[{} bytes dropped]",
                &text[..end],
                text.len() - end
            ))
        }
        Value::Array(items) => {
            let mut kept: Vec<Value> = items
                .iter()
                .take(entries)
                .map(|item| clip(item, t))
                .collect();
            if items.len() > entries {
                kept.push(json!(format!("…[{} items dropped]", items.len() - entries)));
            }
            Value::Array(kept)
        }
        Value::Object(fields) => {
            let mut kept: Map<String, Value> = fields
                .iter()
                .take(entries)
                .map(|(key, value)| (key.clone(), clip(value, t)))
                .collect();
            if fields.len() > entries {
                kept.insert(
                    "…".into(),
                    json!(format!("[{} keys dropped]", fields.len() - entries)),
                );
            }
            Value::Object(kept)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn long_texts_keep_head_and_tail_at_line_boundaries_and_name_the_cut_lines() {
        let text: String = (1..=5000).map(|n| format!("line {n}\n")).collect();
        let capped = cap_text(text.clone(), crate::RESULT_BYTES, None).await;
        assert!(capped.len() <= crate::RESULT_BYTES, "{}", capped.len());
        assert!(capped.starts_with("line 1\nline 2\n"), "{capped}");
        let (head, rest) = capped.split_once("[… lines ").expect("a cut line");
        assert!(head.ends_with('\n'), "head ends on a line: {head:?}");
        let (range, rest) = rest.split_once(" (").unwrap();
        let (first, last) = range.split_once('-').unwrap();
        let (first, last): (usize, usize) = (first.parse().unwrap(), last.parse().unwrap());
        // Whole lines only: the head ends just before the first cut line and
        // the tail starts just after the last.
        assert!(head.ends_with(&format!("line {}\n", first - 1)), "{head:?}");
        let tail = rest.split_once("cut …]\n").unwrap().1;
        assert!(
            tail.starts_with(&format!("line {}\n", last + 1)),
            "{tail:?}"
        );
        assert!(tail.contains("line 5000\n\n[truncated: "), "{tail}");
        // The tail is the smaller share, but a real one.
        let tail_lines = 5000 - last;
        let head_lines = first - 1;
        assert!(
            tail_lines > 200 && head_lines > tail_lines,
            "{head_lines} {tail_lines}"
        );
        let marker = &capped[capped.rfind("\n\n[truncated: ").unwrap() + 2..];
        let shown = text.len()
            - text
                .lines()
                .skip(first - 1)
                .take(last - first + 1)
                .map(|l| l.len() + 1)
                .sum::<usize>();
        assert!(
            marker.starts_with(&format!(
                "[truncated: {shown} of {} bytes shown; lines {first}-{last} cut where marked, \
                 read them with read(path, {{offset: {first}, limit: {}}}) or grep the file; \
                 full output saved to ",
                text.len(),
                last - first + 1
            )),
            "{marker}"
        );
        let path = saved(&capped);
        assert_eq!(
            bruh_core::tools::spill::parse_marker_path(&capped).as_deref(),
            Some(path.as_path())
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn one_long_line_is_cut_on_character_boundaries() {
        let text = format!("{{\"a\":\"{}\"}}", "é".repeat(20_000));
        let capped = cap_text(text.clone(), 4096, None).await;
        assert!(capped.len() <= 4096, "{}", capped.len());
        assert!(capped.starts_with("{\"a\":\"éé"), "{capped}");
        assert!(capped.contains("[… lines 1-1 ("), "{capped}");
        assert!(capped.contains("é\"}\n\n[truncated: "), "{capped}");
        // Head plus tail fill most of the budget.
        let shown: usize = capped
            .split_once("[truncated: ")
            .unwrap()
            .1
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(shown > 3000, "{shown}");
        std::fs::remove_file(saved(&capped)).unwrap();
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
    fn presentation_values_cut_their_largest_parts_first() {
        let value = json!({
            "huge": "x".repeat(100_000),
            "small": "kept whole",
            "many": (0..5000).collect::<Vec<_>>(),
            "n": 7,
        });
        let fitted = fit(&value, 4096);
        assert!(fitted.to_string().len() <= 4096);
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
        assert_eq!(fit(&json!([1, 2]), 4096), json!([1, 2]));
    }
}
