//! Key names, in the values WebDriver defines for them.
//!
//! Models write `Enter`, `ctrl+l`, `ArrowDown`, `esc`, `cmd+a`. WebDriver wants
//! the private-use code points from its own table. This is that translation,
//! made generous on the input side because a rejected key name costs the model
//! a whole round trip to discover.

use anyhow::{Result, bail};

/// WebDriver's key table, the part a keyboard has.
pub(crate) fn named(name: &str) -> Option<&'static str> {
    Some(match name {
        "backspace" => "\u{E003}",
        "tab" => "\u{E004}",
        "return" => "\u{E006}",
        "enter" => "\u{E007}",
        "shift" => "\u{E008}",
        "control" | "ctrl" => "\u{E009}",
        "alt" | "option" => "\u{E00A}",
        "pause" => "\u{E00B}",
        "escape" | "esc" => "\u{E00C}",
        "space" => "\u{E00D}",
        "pageup" | "page_up" => "\u{E00E}",
        "pagedown" | "page_down" => "\u{E00F}",
        "end" => "\u{E010}",
        "home" => "\u{E011}",
        "left" | "arrowleft" => "\u{E012}",
        "up" | "arrowup" => "\u{E013}",
        "right" | "arrowright" => "\u{E014}",
        "down" | "arrowdown" => "\u{E015}",
        "insert" => "\u{E016}",
        "delete" | "del" => "\u{E017}",
        "meta" | "cmd" | "command" | "super" | "win" => "\u{E03D}",
        "f1" => "\u{E031}",
        "f2" => "\u{E032}",
        "f3" => "\u{E033}",
        "f4" => "\u{E034}",
        "f5" => "\u{E035}",
        "f6" => "\u{E036}",
        "f7" => "\u{E037}",
        "f8" => "\u{E038}",
        "f9" => "\u{E039}",
        "f10" => "\u{E03A}",
        "f11" => "\u{E03B}",
        "f12" => "\u{E03C}",
        _ => return None,
    })
}

fn is_modifier(value: &str) -> bool {
    matches!(value, "\u{E008}" | "\u{E009}" | "\u{E00A}" | "\u{E03D}")
}

/// One key, with whatever is held down while it is pressed.
///
/// `ctrl+shift+r` is three names, two of which are modifiers. The last
/// non-modifier is the key; order does not matter, because holding Ctrl then
/// Shift is the same chord as holding Shift then Ctrl.
#[derive(Debug)]
pub struct Chord {
    pub modifiers: Vec<String>,
    pub key: String,
}

pub fn parse(spec: &str) -> Result<Chord> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("no key given");
    }

    // The key is the last piece; everything before it is held. Written this way
    // round because `+` is itself a key: `ctrl++` is Ctrl held over a plus, and
    // splitting on every separator cannot tell that from two keys.
    let (held, key) = if spec == "+" {
        ("", "+")
    } else if let Some(rest) = spec.strip_suffix('+') {
        (rest.strip_suffix('+').unwrap_or(rest), "+")
    } else {
        match spec.rsplit_once('+') {
            Some((held, key)) => (held, key),
            None => ("", spec),
        }
    };

    let key = value(key)?;
    if is_modifier(&key) {
        // `ctrl` alone has nothing to press. Holding a modifier across calls is
        // not offered: it would leave a stuck Ctrl behind for every later call.
        bail!("`{spec}` is only modifiers, with no key to press");
    }

    let mut modifiers = Vec::new();
    for part in held.split('+').filter(|p| !p.trim().is_empty()) {
        let m = value(part)?;
        if !is_modifier(&m) {
            bail!("`{spec}` presses more than one key; send them one at a time");
        }
        if !modifiers.contains(&m) {
            modifiers.push(m);
        }
    }

    Ok(Chord { modifiers, key })
}

/// One name to one WebDriver key value.
fn value(name: &str) -> Result<String> {
    let name = name.trim();
    if let Some(v) = named(&name.to_lowercase()) {
        return Ok(v.to_string());
    }
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        // A single character is itself, case as written: `shift+a` and `A` are
        // both reasonable ways to ask for a capital.
        (Some(c), None) => Ok(c.to_string()),
        _ => bail!("unknown key `{name}`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_name_is_the_key() {
        let c = parse("Enter").unwrap();
        assert!(c.modifiers.is_empty());
        assert_eq!(c.key, "\u{E007}");
        // Spelling variants a model actually writes.
        assert_eq!(parse("esc").unwrap().key, "\u{E00C}");
        assert_eq!(parse("ArrowDown").unwrap().key, "\u{E015}");
        assert_eq!(parse("PageUp").unwrap().key, "\u{E00E}");
        assert_eq!(parse("F5").unwrap().key, "\u{E035}");
    }

    #[test]
    fn modifiers_are_held_around_the_key() {
        let c = parse("ctrl+shift+r").unwrap();
        assert_eq!(c.modifiers, ["\u{E009}", "\u{E008}"]);
        assert_eq!(c.key, "r");
        // Order is not meaning.
        let other = parse("shift+ctrl+r").unwrap();
        assert_eq!(other.modifiers, ["\u{E008}", "\u{E009}"]);
        assert_eq!(other.key, "r");
    }

    #[test]
    fn case_survives_for_a_literal_character() {
        assert_eq!(parse("A").unwrap().key, "A");
        assert_eq!(parse("a").unwrap().key, "a");
    }

    #[test]
    fn plus_is_a_key_not_only_a_separator() {
        assert_eq!(parse("+").unwrap().key, "+");
        let c = parse("ctrl++").unwrap();
        assert_eq!(c.modifiers, ["\u{E009}"]);
        assert_eq!(c.key, "+");
    }

    #[test]
    fn nonsense_is_refused_with_the_offending_name() {
        assert!(parse("").unwrap_err().to_string().contains("no key"));
        let err = parse("ctrl+wat").unwrap_err().to_string();
        assert!(err.contains("wat"), "{err}");
        assert!(
            parse("ctrl")
                .unwrap_err()
                .to_string()
                .contains("only modifiers")
        );
        assert!(
            parse("a+b")
                .unwrap_err()
                .to_string()
                .contains("one at a time")
        );
    }
}
