//! Shell commands written as JavaScript literals keep their backslashes.
//!
//! A model writes `bash(\`rg 'func New\(' a.go\`)` meaning the shell to see
//! `\(`. JavaScript cooks `\(` to `(` (an identity escape) and `\b` to a
//! backspace, so the search silently means something else or fails to parse.
//! A template literal in that position is the command as written: every
//! backslash reaches the shell (`\"` inside the shell's double quotes, `\n`
//! for a heredoc's Python string, `\x41` for `printf`, `\1` for `sed`),
//! except the escapes a template needs for its own syntax: \`, \${, and `\\`,
//! which is one backslash as in JavaScript. A string literal
//! keeps the backslash of every escape JavaScript would only drop and of the
//! quote that is not its delimiter; escapes with a meaning in JavaScript
//! (`\\`, its own quote, `\n`, `\x..`, `\u..`) cook as before.

use oxc_allocator::{Allocator, Box as ArenaBox, FromIn, TakeIn};
use oxc_ast::ast::*;
use oxc_ast_visit::{VisitMut, walk_mut};
use oxc_str::Str;

/// `inserted` are the backslashes [`crate::template_text`] put before template
/// text JavaScript cannot parse, as offsets in `source`, the text `program`
/// was parsed from: a command and `String.raw` get that text as written,
/// without them.
pub(crate) fn keep_shell_backslashes<'a>(
    allocator: &'a Allocator,
    program: &mut Program<'a>,
    source: &str,
    inserted: &[u32],
) {
    ShellLiterals {
        allocator,
        source,
        inserted,
    }
    .visit_program(program);
}

struct ShellLiterals<'a, 'i> {
    allocator: &'a Allocator,
    source: &'i str,
    inserted: &'i [u32],
}

fn is_string_raw(tag: &Expression<'_>) -> bool {
    matches!(tag, Expression::StaticMemberExpression(member)
        if member.property.name == "raw"
            && matches!(&member.object, Expression::Identifier(id) if id.name == "String"))
}

/// `bash`, `bash.bg`, `bash.start`, `bash.service`, `tools.bash`, `execSync`.
pub(crate) fn is_shell_callee(callee: &Expression<'_>) -> bool {
    let mut names = Vec::new();
    let mut at = callee;
    loop {
        match at {
            Expression::Identifier(id) => {
                names.push(id.name.as_str());
                break;
            }
            Expression::StaticMemberExpression(member) => {
                names.push(member.property.name.as_str());
                at = &member.object;
            }
            _ => break,
        }
    }
    let Some(last) = names.first() else {
        return false;
    };
    if *last == "execSync" {
        return true;
    }
    *last == "bash"
        || (matches!(*last, "bg" | "start" | "service") && names.get(1) == Some(&"bash"))
}

impl<'a> VisitMut<'a> for ShellLiterals<'a, '_> {
    fn visit_expression(&mut self, it: &mut Expression<'a>) {
        // Every nested expression passes here: keep this frame small.
        if !self.inserted.is_empty() {
            self.raw_as_written(it);
        }
        walk_mut::walk_expression(self, it);
    }
    fn visit_call_expression(&mut self, it: &mut CallExpression<'a>) {
        if is_shell_callee(&it.callee)
            && let Some(first) = it.arguments.first_mut()
        {
            match first {
                Argument::TemplateLiteral(t) => self.template(t),
                Argument::StringLiteral(s) => self.string(s),
                Argument::ObjectExpression(o) => {
                    for prop in o.properties.iter_mut() {
                        if let ObjectPropertyKind::ObjectProperty(p) = prop
                            && p.key.static_name().is_some_and(|k| k == "command")
                        {
                            match &mut p.value {
                                Expression::TemplateLiteral(t) => self.template(t),
                                Expression::StringLiteral(s) => self.string(s),
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        walk_mut::walk_call_expression(self, it);
    }
    fn visit_tagged_template_expression(&mut self, it: &mut TaggedTemplateExpression<'a>) {
        if is_shell_callee(&it.tag) {
            self.template(&mut it.quasi);
        }
        walk_mut::walk_tagged_template_expression(self, it);
    }
}

impl<'a> ShellLiterals<'a, '_> {
    /// String.raw keeps every backslash, the inserted ones too: the same
    /// value is an untagged template whose text is the raw text as written.
    #[inline(never)]
    fn raw_as_written(&self, it: &mut Expression<'a>) {
        if let Expression::TaggedTemplateExpression(tagged) = it
            && is_string_raw(&tagged.tag)
            && tagged.quasi.quasis.iter().any(|q| self.has_inserted(q))
        {
            let mut quasi = tagged.quasi.take_in(&self.allocator);
            for element in quasi.quasis.iter_mut() {
                let text = self.as_written(element);
                element.value.raw = Str::from_in(template_raw(&text), self.allocator);
                element.value.cooked = Some(Str::from_in(text, self.allocator));
            }
            *it = Expression::TemplateLiteral(ArenaBox::new_in(quasi, &self.allocator));
        }
    }
    fn has_inserted(&self, element: &TemplateElement<'a>) -> bool {
        let start = self.inserted.partition_point(|o| *o < element.span.start);
        self.inserted
            .get(start)
            .is_some_and(|o| *o < element.span.end)
    }
    /// The element's raw text without the inserted backslashes. The parser's
    /// raw value has CRLF and CR as LF, so it no longer lines up with source
    /// offsets: an element with insertions is read from the source by its
    /// span, then given the same line ends.
    fn as_written(&self, element: &TemplateElement<'a>) -> String {
        if !self.has_inserted(element) {
            return element.value.raw.as_str().to_owned();
        }
        let (start, end) = (element.span.start as usize, element.span.end as usize);
        let text = &self.source[start..end];
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for offset in self.inserted {
            let Some(at) = (*offset as usize).checked_sub(start) else {
                continue;
            };
            if at >= text.len() {
                break;
            }
            out.push_str(&text[last..at]);
            last = at + 1;
        }
        out.push_str(&text[last..]);
        out.replace("\r\n", "\n").replace('\r', "\n")
    }
    fn template(&self, t: &mut TemplateLiteral<'a>) {
        for quasi in t.quasis.iter_mut() {
            let text = literal(&self.as_written(quasi));
            if quasi.value.cooked.as_ref().map(|c| c.as_str()) != Some(text.as_str()) {
                quasi.value.raw = Str::from_in(template_raw(&text), self.allocator);
                quasi.value.cooked = Some(Str::from_in(text, self.allocator));
            }
        }
    }
    fn string(&self, s: &mut StringLiteral<'a>) {
        let Some(raw) = s.raw else { return };
        let raw = raw.as_str();
        if raw.len() < 2 {
            return;
        }
        let quote = raw.chars().next().unwrap_or('"');
        if let Some(text) = cook(&raw[1..raw.len() - 1], quote) {
            s.value = Str::from_in(text, self.allocator);
            s.raw = None;
        }
    }
}

/// A shell template's text as written: what the model typed between the
/// backticks is what the command gets, except the escapes a template needs
/// for its own syntax: \` and \$ lose their backslash, and `\\` is one
/// backslash, as JavaScript means it (models double backslashes out of
/// JavaScript and JSON habit: `grep 'a\\|b'` means `grep 'a\|b'`).
/// `\"`, `\(`, `\n`, `\x41`, `\1` and the rest reach the shell unchanged.
pub(crate) fn literal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(e @ ('`' | '$' | '\\')) => out.push(e),
            Some(e) => {
                out.push('\\');
                out.push(e);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// A string literal's value with shell-meaningful backslashes kept, or `None`
/// when it is what JavaScript would produce anyway. `quote` is the literal's
/// delimiter: escaping it is JavaScript's; escaping the other quote is the
/// command's (`'grep "a\"b"'`).
pub(crate) fn cook(raw: &str, quote: char) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut kept = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(e) = chars.next() else {
            out.push('\\');
            break;
        };
        match e {
            '\\' | '`' | '$' => out.push(e),
            '\'' | '"' if e == quote => out.push(e),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\u{b}'),
            'f' => out.push('\u{c}'),
            '\n' | '\u{2028}' | '\u{2029}' => {}
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            '0' if !chars.peek().is_some_and(char::is_ascii_digit) => out.push('\0'),
            'x' => {
                let hex: String = chars.clone().take(2).collect();
                let v = (hex.len() == 2)
                    .then(|| u32::from_str_radix(&hex, 16).ok())
                    .flatten()?;
                chars.nth(1);
                out.push(char::from_u32(v).expect("byte"));
            }
            'u' => {
                let (code, used) = if chars.peek() == Some(&'{') {
                    let body: String = chars.clone().skip(1).take_while(|c| *c != '}').collect();
                    (u32::from_str_radix(&body, 16).ok(), body.len() + 2)
                } else {
                    let body: String = chars.clone().take(4).collect();
                    (
                        (body.len() == 4)
                            .then(|| u32::from_str_radix(&body, 16).ok())
                            .flatten(),
                        4,
                    )
                };
                // Surrogate pairs and other rarities: leave the literal to JavaScript.
                let ch = code.and_then(char::from_u32)?;
                for _ in 0..used {
                    chars.next();
                }
                out.push(ch);
            }
            // \b is a word boundary in every command a model writes, never a
            // backspace; every other escape would only lose its backslash.
            _ => {
                kept = true;
                out.push('\\');
                out.push(e);
            }
        }
    }
    kept.then_some(out)
}

/// Template source text whose cooked value is `text`.
fn template_raw(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            '`' => out.push_str("\\`"),
            '\r' => out.push_str("\\r"),
            '$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{cook, literal};

    #[test]
    fn identity_escapes_keep_their_backslash() {
        assert_eq!(
            cook(r"rg 'func New\('", '"').as_deref(),
            Some(r"rg 'func New\('")
        );
        assert_eq!(
            cook(r"rg '\bcode\b'", '"').as_deref(),
            Some(r"rg '\bcode\b'")
        );
        assert_eq!(cook(r"a\.b \d+ \n", '"').as_deref(), Some("a\\.b \\d+ \n"));
    }

    #[test]
    fn a_template_is_the_command_as_written() {
        // grep -E "a|\"User|b": the \" is the shell's, inside its double quotes.
        assert_eq!(
            literal(r#"grep -E "a|\"User|b""#),
            r#"grep -E "a|\"User|b""#
        );
        // python3 - <<'E' ... o.write('a,b\n') ... E: the \n is Python's.
        assert_eq!(
            literal(r"o.write('a,b\n') \t \r \x41 \u0042 \1 \."),
            r"o.write('a,b\n') \t \r \x41 \u0042 \1 \."
        );
        // Only the template's own syntax unescapes: \`, \${ and \\.
        assert_eq!(literal(r"echo \` \${HOME}"), "echo ` ${HOME}");
        // A doubled backslash is one, as JavaScript means it; four are two.
        assert_eq!(literal(r"grep 'a\\|b' f"), r"grep 'a\|b' f");
        assert_eq!(literal(r"printf '\\\\'"), r"printf '\\'");
        assert_eq!(literal(r"a\\\` b"), r"a\` b");
    }

    #[test]
    fn a_string_keeps_escapes_javascript_would_only_drop() {
        // Escaping the other quote is the command's, the delimiter is JavaScript's.
        assert_eq!(
            cook(r#"grep "a\"b" f"#, '\'').as_deref(),
            Some(r#"grep "a\"b" f"#)
        );
        assert_eq!(cook(r#"it\'s"#, '\''), None);
        // A string literal has no other way to write a newline.
        assert_eq!(cook(r"a\nb", '"'), None);
    }

    #[test]
    fn meaningful_escapes_cook_as_javascript_does() {
        assert_eq!(
            cook(r"rg 'New\\(' \` \${x} \n \t \x41 \u0042 \u{43}", '"'),
            None
        );
        assert_eq!(cook(r"a\\(\b", '"').as_deref(), Some(r"a\(\b"));
    }
}
