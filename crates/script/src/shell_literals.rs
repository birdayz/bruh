//! Shell commands written as JavaScript literals keep their backslashes.
//!
//! A model writes `bash.text(\`rg 'func New\(' a.go\`)` meaning the shell to see
//! `\(`. JavaScript cooks `\(` to `(` (an identity escape) and `\b` to a
//! backspace, so the search silently means something else or fails to parse.
//! In the command argument of `bash`, its helpers and `execSync`, such escapes
//! keep their backslash. Escapes that mean something in JavaScript and in the
//! commands models write (`\\`, `\``, `\$`, quotes, `\x..`, `\u..`) cook as
//! before, so correctly escaped code is unchanged. In a template, `\n`, `\t`
//! and `\r` keep their backslash too: a template takes its newlines from its
//! own line breaks, so one typed as `\n` is meant for the command (a heredoc,
//! `printf`, `sed`, an inline Python string). A string literal cooks them, as
//! it has no other way to write one.

use oxc_allocator::{Allocator, FromIn};
use oxc_ast::ast::*;
use oxc_ast_visit::{VisitMut, walk_mut};
use oxc_str::Str;

pub(crate) fn keep_shell_backslashes<'a>(allocator: &'a Allocator, program: &mut Program<'a>) {
    ShellLiterals { allocator }.visit_program(program);
}

struct ShellLiterals<'a> {
    allocator: &'a Allocator,
}

/// `bash`, `bash.text`, `tools.bash`, `sdk.bash.nothrow`, `execSync`, `cp.execSync`.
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
    names.contains(&"bash") && matches!(*last, "bash" | "text" | "json" | "nothrow" | "bg")
}

impl<'a> VisitMut<'a> for ShellLiterals<'a> {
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

impl<'a> ShellLiterals<'a> {
    fn template(&self, t: &mut TemplateLiteral<'a>) {
        for quasi in t.quasis.iter_mut() {
            if let Some(text) = cook_as(quasi.value.raw.as_str(), true) {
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
        if let Some(text) = cook(&raw[1..raw.len() - 1]) {
            s.value = Str::from_in(text, self.allocator);
            s.raw = None;
        }
    }
}

/// The literal's value with shell-meaningful backslashes kept, or `None` when
/// it is what JavaScript would produce anyway.
pub(crate) fn cook(raw: &str) -> Option<String> {
    cook_as(raw, false)
}

/// As [`cook`]; a `template` also keeps the backslash of `\n`, `\t` and `\r`.
fn cook_as(raw: &str, template: bool) -> Option<String> {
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
            '\\' | '`' | '$' | '\'' | '"' => out.push(e),
            'n' | 't' | 'r' if template => {
                kept = true;
                out.push('\\');
                out.push(e);
            }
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
    use super::cook;

    #[test]
    fn identity_escapes_keep_their_backslash() {
        assert_eq!(
            cook(r"rg 'func New\('").as_deref(),
            Some(r"rg 'func New\('")
        );
        assert_eq!(cook(r"rg '\bcode\b'").as_deref(), Some(r"rg '\bcode\b'"));
        assert_eq!(cook(r"a\.b \d+ \n").as_deref(), Some("a\\.b \\d+ \n"));
    }

    #[test]
    fn templates_keep_newline_escapes_for_the_command() {
        use super::cook_as;
        // python3 - <<'E' ... o.write('a,b\n') ... E: the \n is Python's.
        assert_eq!(
            cook_as(r"o.write('period,count\n') \t \r", true).as_deref(),
            Some(r"o.write('period,count\n') \t \r")
        );
        // Everything else still cooks as JavaScript does.
        assert_eq!(cook_as(r"a\\b \` \x41", true), None);
        // A string literal has no other way to write a newline.
        assert_eq!(cook(r"a\nb"), None);
    }

    #[test]
    fn meaningful_escapes_cook_as_javascript_does() {
        assert_eq!(cook(r"rg 'New\\(' \` \${x} \n \t \x41 \u0042 \u{43}"), None);
        assert_eq!(cook(r"a\\(\b").as_deref(), Some(r"a\(\b"));
    }
}
