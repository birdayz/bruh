//! What the tail of a growing document should look like *now*.
//!
//! While a paragraph is half-written its markup is half-written too: `hel**lo
//! wor` is a bold run whose closing delimiter has not arrived. Rendering it
//! literally shows the reader asterisks that are about to disappear, and the
//! text flickers between plain and bold as it lands.
//!
//! This closes those markers optimistically. It is only ever applied to the
//! part of the document that is still mutable — the live region, which is
//! redrawn every frame anyway — so guessing wrong costs one frame and can
//! never reach the transcript. Correctness is not at stake here; flicker is.
//!
//! Two moves, both on the last line only:
//!
//! - An unmatched delimiter run *at the very end* is hidden. Nothing is inside
//!   it yet, so there is nothing to style, and showing it is showing punctuation
//!   the reader did not write.
//! - An unmatched delimiter run with text after it is closed. The text becomes
//!   bold, italic or code immediately and stays that way.
//!
//! The parser's flanking rules do the hard part: a closer we append after
//! trimmed text can only be a closer, and an opener followed by a space was
//! never an opener, so it is left alone.

use std::borrow::Cow;
use std::ops::Range;

pub fn close(src: &str) -> Cow<'_, str> {
    if src.is_empty() {
        return Cow::Borrowed(src);
    }
    // Every line ending, or a CRLF document has one enormous "last line" and
    // the markup on it is counted wrong.
    let start = src.rfind(['\n', '\r']).map(|i| i + 1).unwrap_or(0);
    let line = &src[start..];
    if line.trim().is_empty() {
        return Cow::Borrowed(src);
    }
    // Inside a fence nothing is markup, and a half-typed fence marker must not
    // be nudged into being a different one.
    if crate::seal::open_code_prefix(src).is_some() || is_fence_ish(line) {
        return Cow::Borrowed(src);
    }
    let fixed = close_line(line);
    if fixed == line {
        return Cow::Borrowed(src);
    }
    Cow::Owned(format!("{}{}", &src[..start], fixed))
}

fn is_fence_ish(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("``") || t.starts_with("~~~")
}

fn close_line(line: &str) -> String {
    let mut out = line.trim_end().to_string();
    // Truncating can expose another unmatched run behind it, so settle rather
    // than assume one pass is enough. Three is more than any real line needs.
    for _ in 0..3 {
        let next = pass(&out);
        if next == out {
            break;
        }
        out = next;
    }
    out
}

fn pass(line: &str) -> String {
    if let Some((at, len)) = open_code(line) {
        return fix(line, at, len, "`");
    }
    let code = code_spans(line);
    for (ch, closer) in [('*', "**"), ('_', "__"), ('~', "~~")] {
        if let Some((at, len)) = unmatched(line, &code, ch, 2) {
            return fix(line, at, len, closer);
        }
    }
    for (ch, closer) in [('*', "*"), ('_', "_")] {
        if let Some((at, len)) = unmatched(line, &code, ch, 1) {
            return fix(line, at, len, closer);
        }
    }
    line.to_string()
}

/// Hide the run if there is nothing after it to style, otherwise close it.
fn fix(line: &str, at: usize, len: usize, closer: &str) -> String {
    if at + len >= line.len() {
        return line[..at].trim_end().to_string();
    }
    format!("{}{closer}", line.trim_end())
}

/// Runs of `ch` outside code spans, as (offset, length).
fn runs(line: &str, code: &[Range<usize>], ch: char) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] as char != ch {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] as char == ch {
            i += 1;
        }
        if !code.iter().any(|r| r.contains(&start)) {
            out.push((start, i - start));
        }
    }
    out
}

/// The unmatched delimiter run of this kind, if there is one.
///
/// `want` is 2 for a strong/strike delimiter and 1 for emphasis. An odd number
/// of runs means the last one has nothing to pair with. A run that is not
/// left-flanking — one followed by a space — was never an opener, so an odd
/// count of those means nothing at all.
fn unmatched(line: &str, code: &[Range<usize>], ch: char, want: usize) -> Option<(usize, usize)> {
    let all = runs(line, code, ch);
    let mine: Vec<(usize, usize)> = all
        .into_iter()
        .filter(|(_, len)| if want == 2 { *len >= 2 } else { *len == 1 })
        .collect();
    if mine.len().is_multiple_of(2) {
        return None;
    }
    let (at, len) = *mine.last()?;
    let after = line[at + len..].chars().next();
    if after.is_some_and(|c| c.is_whitespace()) {
        return None;
    }
    Some((at, len))
}

/// Code span ranges, and the offset of an opening run that never closed.
fn code_spans(line: &str) -> Vec<Range<usize>> {
    scan_code(line).0
}

fn open_code(line: &str) -> Option<(usize, usize)> {
    scan_code(line).1
}

fn scan_code(line: &str) -> (Vec<Range<usize>>, Option<(usize, usize)>) {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        let len = i - start;
        match open {
            // A code span is closed by a run of exactly the same length.
            Some((at, n)) if n == len => {
                spans.push(at..i);
                open = None;
            }
            Some(_) => {}
            None => open = Some((start, len)),
        }
    }
    (spans, open)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(src: &str) -> String {
        close(src).into_owned()
    }

    #[test]
    fn an_opener_with_text_after_it_is_closed() {
        assert_eq!(c("hel**lo wor"), "hel**lo wor**");
        assert_eq!(c("an *emphasis in progre"), "an *emphasis in progre*");
        assert_eq!(c("a `code sp"), "a `code sp`");
        assert_eq!(c("~~struck thro"), "~~struck thro~~");
    }

    #[test]
    fn a_bare_opener_at_the_end_is_hidden() {
        assert_eq!(c("hello **"), "hello");
        assert_eq!(c("hello `"), "hello");
        assert_eq!(c("hello *"), "hello");
    }

    #[test]
    fn matched_markup_is_left_alone() {
        assert_eq!(c("a **b** c"), "a **b** c");
        assert_eq!(c("a `b` c"), "a `b` c");
        assert_eq!(c("**bold**"), "**bold**");
        assert_eq!(c("`code`"), "`code`");
    }

    #[test]
    fn arithmetic_is_not_markup() {
        // `* ` is not left-flanking, so the parser would never open emphasis
        // there and neither do we.
        assert_eq!(c("2 * 3 = 6"), "2 * 3 = 6");
        assert_eq!(c("a * b * c * d"), "a * b * c * d");
    }

    #[test]
    fn a_crlf_document_has_the_same_last_line_as_a_unix_one() {
        assert_eq!(
            c("done **already**\r\nnow **bo"),
            "done **already**\r\nnow **bo**"
        );
        assert_eq!(c("done\rnow **bo"), "done\rnow **bo**");
    }

    #[test]
    fn only_the_last_line_is_touched() {
        assert_eq!(
            c("done **already**\nnow **bo"),
            "done **already**\nnow **bo**"
        );
        assert_eq!(
            c("a **b\n"),
            "a **b\n",
            "a finished line is the parser's problem"
        );
    }

    #[test]
    fn a_fence_is_never_nudged() {
        assert_eq!(c("```"), "```");
        assert_eq!(c("``` rust"), "``` rust");
        assert_eq!(
            c("```\nx * y"),
            "```\nx * y",
            "inside a fence nothing is markup"
        );
    }

    #[test]
    fn emphasis_inside_an_unclosed_code_span_is_content() {
        assert_eq!(c("a `x * y"), "a `x * y`");
    }

    #[test]
    fn nothing_to_do_borrows_rather_than_allocates() {
        assert!(matches!(close("plain text"), Cow::Borrowed(_)));
        assert!(matches!(close(""), Cow::Borrowed(_)));
        assert!(matches!(close("**bold**"), Cow::Borrowed(_)));
    }
}
