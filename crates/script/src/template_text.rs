//! Template literal text JavaScript cannot parse but a model can only mean as
//! text (docs/specs/scripting.md, "Template text that cannot be JavaScript
//! stays text").
//!
//! A model writes shell and file content between backticks. Two things in
//! such text have no JavaScript reading at all: a shell parameter expansion
//! such as ${f##*/} or ${#a[@]}, which the parser reads as broken
//! interpolation, and an escape an untagged template cannot hold, such as a
//! sed backreference \1. Before the script is compiled, each such place the
//! parser stops at gets the backslash that makes it text (\${, \\1), one at a
//! time, and the offsets of those backslashes are kept so the compiler can
//! give a command, String.raw and the source map the text as written.
//!
//! A backtick is not handled here: what follows one can as well be code as
//! text, so it is only named in the parse error ([ended_by_backtick]).

use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;

/// The script with the backslashes that make its text parse, and where they are.
pub(crate) struct Kept {
    pub source: String,
    /// Byte offsets in source of the inserted backslashes, ascending.
    pub inserted: Vec<u32>,
}

/// Every insertion fixes one place; a script with more is not shell text.
const MAX_INSERTED: usize = 256;

/// The first parse error of an inline script: its message and label span.
pub(crate) fn first_error(source: &str) -> Option<(String, usize, usize)> {
    let allocator = Allocator::default();
    let options = ParseOptions {
        allow_return_outside_function: true,
        ..Default::default()
    };
    let parsed = Parser::new(&allocator, source, SourceType::ts())
        .with_options(options)
        .parse();
    let diagnostic = parsed.diagnostics.first()?;
    let (start, len) = diagnostic.labels.first().map_or((source.len(), 0), |l| {
        (l.offset() as usize, l.len() as usize)
    });
    Some((diagnostic.message.to_string(), start, start + len))
}

/// The script with its never-JavaScript template text escaped, or None when
/// there is nothing to escape. What still fails to parse is left to the
/// compiler to report.
pub(crate) fn keep_template_text(source: &str) -> Option<Kept> {
    let mut text = source.to_owned();
    let mut inserted: Vec<u32> = Vec::new();
    while inserted.len() < MAX_INSERTED {
        let Some((message, start, end)) = first_error(&text) else {
            break;
        };
        let at = if message == "Bad escape sequence in untagged template literal" {
            bad_escape(&text, start, end)
        } else {
            shell_expansion_at(&text, start)
        };
        let Some(at) = at else { break };
        let Ok(offset) = u32::try_from(at) else { break };
        for later in inserted.iter_mut().filter(|o| **o >= offset) {
            *later += 1;
        }
        text.insert(at, '\\');
        let index = inserted.partition_point(|o| *o < offset);
        inserted.insert(index, offset);
    }
    (!inserted.is_empty()).then_some(Kept {
        source: text,
        inserted,
    })
}

/// The backslash of the first escape between start and end that an
/// untagged template cannot hold.
fn bad_escape(text: &str, start: usize, end: usize) -> Option<usize> {
    let span = text.get(start..end.min(text.len()))?;
    let mut chars = span.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {}
            '`' => return None,
            '$' if chars.peek().is_some_and(|(_, c)| *c == '{') => return None,
            _ => continue,
        }
        let rest = &span[i + 1..];
        let mut after = rest.chars();
        let invalid = match after.next() {
            Some('1'..='9') => true,
            Some('0') => after.next().is_some_and(|c| c.is_ascii_digit()),
            Some('x') => {
                rest[1..]
                    .chars()
                    .take(2)
                    .filter(char::is_ascii_hexdigit)
                    .count()
                    != 2
            }
            Some('u') => !unicode_escape(&rest[1..]),
            _ => false,
        };
        if invalid {
            return Some(start + i);
        }
        chars.next();
    }
    None
}

/// Whether text (after \u) is a valid escape: four hex digits, or braces
/// around a hex code point.
fn unicode_escape(text: &str) -> bool {
    if let Some(body) = text.strip_prefix('{') {
        let digits: String = body.chars().take_while(char::is_ascii_hexdigit).collect();
        return !digits.is_empty()
            && body[digits.len()..].starts_with('}')
            && u32::from_str_radix(&digits, 16).is_ok_and(|v| v <= 0x10_FFFF);
    }
    text.chars().take(4).filter(char::is_ascii_hexdigit).count() == 4
}

/// The ${ of a shell parameter expansion that encloses the parse error at
/// offset, on the same line.
fn shell_expansion_at(text: &str, offset: usize) -> Option<usize> {
    let offset = floor_boundary(text, offset);
    let line_start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let mut end = offset;
    while let Some(rel) = text[line_start..end].rfind("${") {
        let at = line_start + rel;
        end = at;
        if escaped(text, at) {
            continue;
        }
        let close = text[at..].find('}').map(|i| at + i);
        if close.is_some_and(|close| offset <= close) && shell_expansion(&text[at + 2..]) {
            return Some(at);
        }
    }
    None
}

/// Whether text (after ${) begins a shell parameter expansion that is not
/// JavaScript: a name or special parameter with a shell-only operator, or a
/// length or indirection.
pub(crate) fn shell_expansion(text: &str) -> bool {
    let (prefixed, rest) = match text.strip_prefix(['#', '!']) {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let name_len = if rest.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len())
    } else if rest.starts_with(|c: char| c.is_ascii_digit()) {
        rest.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len())
    } else if rest.starts_with(['@', '*', '#', '?', '$', '!', '-']) {
        1
    } else {
        return text.starts_with("#}");
    };
    let after = &rest[name_len..];
    if prefixed {
        // ${#x} ${!x} ${#a[@]} ${!prefix*}
        return ["}", "[@]}", "[*]}", "*}", "@}"]
            .iter()
            .any(|end| after.starts_with(end));
    }
    let special = !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
    after.starts_with("[@]")
        || after.starts_with("[*]")
        || after.starts_with([':', '#', '%', '/', '^', ',', '@'])
        || (special && after.starts_with('}'))
}

fn escaped(text: &str, at: usize) -> bool {
    text[..at].bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The backtick that most likely ended a template literal early, for a parse
/// error at offset: of the nearest backticks at or before it, the first that,
/// escaped, lets the parse get further. The flag is set when it follows a
/// doubled backslash, an escaped backtick written as if for JSON.
pub(crate) fn ended_by_backtick(source: &str, offset: usize) -> Option<(usize, bool)> {
    const CANDIDATES: usize = 4;
    let offset = floor_boundary(source, offset);
    let mut end = source[offset..]
        .chars()
        .next()
        .map_or(offset, |c| offset + c.len_utf8());
    let mut tried = 0;
    while tried < CANDIDATES {
        let at = source[..end].rfind('`')?;
        end = at;
        if escaped(source, at) {
            continue;
        }
        tried += 1;
        let mut candidate = String::with_capacity(source.len() + 1);
        candidate.push_str(&source[..at]);
        candidate.push('\\');
        candidate.push_str(&source[at..]);
        let further = match first_error(&candidate) {
            None => true,
            Some((_, start, _)) => start > offset + 1,
        };
        if further {
            let doubled = source[..at]
                .bytes()
                .rev()
                .take_while(|b| *b == b'\\')
                .count()
                >= 2;
            return Some((at, doubled));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(source: &str) -> Option<String> {
        keep_template_text(source).map(|k| {
            for o in &k.inserted {
                assert_eq!(&k.source[*o as usize..*o as usize + 1], "\\");
            }
            k.source
        })
    }

    #[test]
    fn shell_expansions_become_text() {
        assert_eq!(
            kept(r#"bash(`echo "${f##*/}" ${#a[@]} ${x:-y}`)"#).as_deref(),
            Some(r#"bash(`echo "\${f##*/}" \${#a[@]} \${x:-y}`)"#)
        );
        assert_eq!(
            kept("const s = `b=\"${refname#refs/heads/}\"\n: \"${OPENBLAS:?no}\"`;").as_deref(),
            Some("const s = `b=\"\\${refname#refs/heads/}\"\n: \"\\${OPENBLAS:?no}\"`;")
        );
        for text in [
            "#x}", "!x}", "a[@]}", "#a[*]}", "x:1:2}", "x/a/b}", "x^^}", "x,}", "1##*/}", "@:2}",
            "#}", "x@Q}", "@}",
        ] {
            assert!(shell_expansion(text), "{text}");
        }
        for text in [
            "x}", "a[0]}", "x - 1}", "x+y}", "f(x)}", "1}", "a.b}", "'s'}",
        ] {
            assert!(!shell_expansion(text), "{text}");
        }
    }

    #[test]
    fn javascript_interpolation_is_left_alone() {
        assert_eq!(kept("bash(`echo ${p} ${a[0]} ${x ? 'a' : 'b'}`)"), None);
        // Broken JavaScript that is not shell syntax is the compiler's to report.
        assert_eq!(kept("bash(`echo ${a b}`)"), None);
        assert_eq!(kept("const x = ;"), None);
    }

    #[test]
    fn escapes_a_template_cannot_hold_keep_their_backslash() {
        assert_eq!(
            kept(r"bash(`sed -E 's/(a)/\1/' \user \xZZ \08`)").as_deref(),
            Some(r"bash(`sed -E 's/(a)/\\1/' \\user \\xZZ \\08`)")
        );
        assert_eq!(kept(r"bash(`a \x41 \u0042 \u{43} \0 \n \\1`)"), None);
        // After an interpolation, in the next part of the template.
        assert_eq!(
            kept(r"bash(`${p} \1 ${q} \2`)").as_deref(),
            Some(r"bash(`${p} \\1 ${q} \\2`)")
        );
    }

    #[test]
    fn a_backtick_that_ended_a_literal_is_found() {
        let source = "await edit('a', `Use the `foo` helper`, 'b');";
        let (_, start, _) = first_error(source).unwrap();
        assert_eq!(ended_by_backtick(source, start), Some((25, false)));
        let source = r"await write('a', `Use \\`x\\` here`);";
        let (_, start, _) = first_error(source).unwrap();
        assert_eq!(ended_by_backtick(source, start), Some((24, true)));
    }
}
