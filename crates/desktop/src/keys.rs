//! Key names, in the spelling `wtype` wants.
//!
//! Three vocabularies meet here and none of them agree. A model writes what a
//! browser taught it — `Enter`, `ArrowUp`, `PageDown`. X11 keysyms, which
//! `wtype` takes, call those `Return`, `Up`, `Next`. And modifiers are their own
//! set again. Translating in one place beats a model discovering the difference
//! one failed call at a time, and the browser tool's names are the ones it
//! already knows.

use anyhow::{Result, bail};

/// A friendly name to an X11 keysym.
fn keysym(name: &str) -> Option<&'static str> {
    Some(match name {
        // The ones a browser taught the model, spelled as X11 has them.
        "enter" | "return" => "Return",
        "tab" => "Tab",
        "escape" | "esc" => "Escape",
        "backspace" => "BackSpace",
        "delete" | "del" => "Delete",
        "space" => "space",
        "up" | "arrowup" => "Up",
        "down" | "arrowdown" => "Down",
        "left" | "arrowleft" => "Left",
        "right" | "arrowright" => "Right",
        "home" => "Home",
        "end" => "End",
        "pageup" | "page_up" => "Prior",
        "pagedown" | "page_down" => "Next",
        "insert" => "Insert",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        _ => return None,
    })
}

/// A modifier, as `wtype -M` names it.
fn modifier(name: &str) -> Option<&'static str> {
    Some(match name {
        "shift" => "shift",
        "ctrl" | "control" => "ctrl",
        "alt" | "option" => "alt",
        "meta" | "super" | "cmd" | "command" | "win" | "logo" => "logo",
        _ => return None,
    })
}

/// One key, with whatever is held while it is pressed.
#[derive(Debug, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Vec<&'static str>,
    /// A keysym name, or a single character to be typed as text.
    pub key: Key,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Key {
    Sym(&'static str),
    Char(char),
}

/// `ctrl+shift+r`, `Enter`, `F5`, `a`.
///
/// The key is the last piece and everything before it is held — written this way
/// round because `+` is itself a key, and splitting on every separator cannot
/// tell `ctrl++` from two keys.
pub fn parse(spec: &str) -> Result<Chord> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("no key given");
    }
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

    let lower = key.to_lowercase();
    if modifier(&lower).is_some() {
        // Holding a modifier with nothing to press is not something this
        // offers: it would leave it held for every later call.
        bail!("`{spec}` is only modifiers, with no key to press");
    }
    let key = match keysym(&lower) {
        Some(sym) => Key::Sym(sym),
        None => {
            let mut chars = key.chars();
            match (chars.next(), chars.next()) {
                // A single character is typed as itself, case as written — which
                // is also how `shift+a` and `A` both give a capital.
                (Some(c), None) => Key::Char(c),
                _ => bail!("unknown key `{key}`"),
            }
        }
    };

    let mut modifiers = Vec::new();
    for part in held.split('+').filter(|p| !p.trim().is_empty()) {
        match modifier(&part.trim().to_lowercase()) {
            Some(m) if !modifiers.contains(&m) => modifiers.push(m),
            Some(_) => {}
            None => bail!("`{spec}` presses more than one key; send them one at a time"),
        }
    }
    Ok(Chord { modifiers, key })
}

impl Chord {
    /// The same chord in `xdotool key` spelling.
    ///
    /// Nearly free, because `keysym()` above already resolves to X11 keysyms —
    /// which is not a coincidence: `wtype` takes keysym names too. Only the
    /// modifiers differ, where X calls the logo key `super`.
    pub fn x11(&self) -> String {
        let mut out = String::new();
        for m in &self.modifiers {
            out.push_str(match *m {
                "logo" => "super",
                other => other,
            });
            out.push('+');
        }
        match self.key {
            Key::Sym(sym) => out.push_str(sym),
            // xdotool resolves a bare character to its keysym, which is what
            // makes `A` a capital without our naming `shift` for it.
            Key::Char(c) => out.push(c),
        }
        out
    }
}

/// What to run `wtype` with: arguments, and text for its stdin.
///
/// Text goes through **stdin**, not argv. `wtype` has no `--` to end its flags,
/// so typing a string that begins with a dash through argv would have it read as
/// one — and `-` as an argument means "read stdin here", which is documented and
/// unambiguous. A single character in a chord takes the same route for the same
/// reason.
#[derive(Debug, PartialEq, Eq)]
pub struct Call {
    pub args: Vec<String>,
    pub stdin: Option<String>,
}

/// The call for a chord, optionally repeated, optionally held.
///
/// `-M` presses a modifier and `-m` releases it, so a chord is a matched pair
/// around the key. Unbalanced arguments would leave a modifier held for every
/// application until something else released it, which is why the release half
/// is built here rather than left to the caller.
///
/// Holding uses `-s`, which inserts a delay into the key event stream — the
/// documented way to hold a key down. It only applies to a named key: a
/// character typed through stdin has no press this could sit inside.
/// A character as a key *name* `wtype` can press, rather than text to type.
///
/// The Unicode form, because the obvious thing does not work: libxkbcommon
/// resolves `a`, `A` and `1` as themselves but answers NoSymbol for `+`, `-` and
/// `/`, which have keysym names (`plus`, `minus`, `slash`) rather than glyphs.
/// `U002B` resolves, so does `U00E9`, and one rule covering every character
/// beats a punctuation table that is wrong for the character nobody tested.
/// Note `U+0041` does *not* resolve — the plus is not part of the format.
fn as_key_name(c: char) -> String {
    format!("U{:04X}", c as u32)
}

/// The character a chord actually presses.
///
/// `wtype` builds a keymap with one level per keycode, so a held shift does not
/// shift anything: pressing keysym `k` with shift down delivers `k` to the
/// application, with the shift flag set. That makes `shift+a` produce a
/// lowercase `a`, which is not what anyone writing `shift+a` means, and leaves
/// an application matching on the character — `event.key === "K"` — unable to
/// see the chord at all.
///
/// So the shift is applied here, where the layout cannot disagree: only for
/// alphabetic characters, because what shift does to a letter is the same
/// everywhere, while shift+1 is `!` on one layout and `+` on another and
/// guessing would be worse than leaving it.
fn shifted(c: char, modifiers: &[&str]) -> char {
    if !modifiers.contains(&"shift") || !c.is_alphabetic() {
        return c;
    }
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(one), None) => one,
        // A character whose uppercase is more than one character — German ß
        // becomes SS — has no single keysym to press, so it is left as it is.
        _ => c,
    }
}

pub fn call(chord: &Chord, repeat: u32, hold_ms: Option<u32>) -> Call {
    let times = repeat.max(1);
    let mut args = Vec::new();
    let mut stdin = None;

    // A character with no modifiers goes through stdin: that path is proven for
    // arbitrary text — accents, CJK, emoji — and needs no keysym resolution at
    // all. Held modifiers force the other path, because `wtype` sets the
    // modifier state per character while typing text and clobbers what `-M`
    // pressed. Measured: `-M ctrl - -m ctrl` with "a" on stdin delivered a plain
    // `a`, with ctrl reported as *not* held by the application that received it.
    // A chord that silently loses its modifier is worse than one that fails.
    let named = match &chord.key {
        Key::Sym(sym) => Some((*sym).to_string()),
        Key::Char(c) if !chord.modifiers.is_empty() => {
            Some(as_key_name(shifted(*c, &chord.modifiers)))
        }
        Key::Char(_) => None,
    };

    for m in &chord.modifiers {
        args.push("-M".into());
        args.push((*m).to_string());
    }
    match named {
        Some(name) => {
            for _ in 0..times {
                args.push("-P".into());
                args.push(name.clone());
                if let Some(ms) = hold_ms {
                    args.push("-s".into());
                    args.push(ms.to_string());
                }
                args.push("-p".into());
                args.push(name.clone());
            }
        }
        None => {
            // Repetition is in the text rather than the arguments: one read of
            // stdin, and no way for a character that looks like a flag to become
            // one.
            let Key::Char(c) = &chord.key else {
                unreachable!("a named key took the other branch")
            };
            args.push("-".into());
            stdin = Some(c.to_string().repeat(times as usize));
        }
    }
    for m in chord.modifiers.iter().rev() {
        args.push("-m".into());
        args.push((*m).to_string());
    }
    Call { args, stdin }
}

/// The call for a string of text.
pub fn typing(text: &str) -> Call {
    Call {
        args: vec!["-".into()],
        stdin: Some(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_spellings_become_x11_keysyms() {
        // The whole reason this module exists: the model writes the left-hand
        // name and wtype wants the right-hand one.
        for (given, want) in [
            ("Enter", "Return"),
            ("ArrowUp", "Up"),
            ("PageDown", "Next"),
            ("PageUp", "Prior"),
            ("Backspace", "BackSpace"),
            ("esc", "Escape"),
            ("F5", "F5"),
        ] {
            assert_eq!(parse(given).unwrap().key, Key::Sym(want), "{given}");
        }
    }

    #[test]
    fn a_chord_holds_and_releases_in_matched_pairs() {
        let chord = parse("ctrl+shift+r").unwrap();
        assert_eq!(chord.modifiers, ["ctrl", "shift"]);
        let made = call(&chord, 1, None);
        // A held modifier forces the key to be *pressed by name* rather than
        // typed as text, and the held shift is applied to the letter — U0052 is
        // `R`, not `r`. Typing text makes wtype set the modifier state per
        // character, which clobbers what `-M` pressed — measured, with the
        // application reporting ctrl as not held.
        assert_eq!(
            made.args,
            [
                "-M", "ctrl", "-M", "shift", "-P", "U0052", "-p", "U0052", "-m", "shift", "-m",
                "ctrl"
            ]
        );
        assert_eq!(made.stdin, None, "nothing goes through stdin in a chord");
    }

    /// A held shift has to be applied to the character, because wtype's keymap
    /// has one level per keycode and will not apply it for us.
    #[test]
    fn shift_and_a_letter_press_the_capital() {
        let made = call(&parse("shift+a").unwrap(), 1, None);
        assert!(
            made.args.windows(2).any(|w| w == ["-P", "U0041"]),
            "shift+a should press A, got {:?}",
            made.args
        );
        let made = call(&parse("ctrl+shift+k").unwrap(), 1, None);
        assert!(
            made.args.windows(2).any(|w| w == ["-P", "U004B"]),
            "ctrl+shift+k should press K, got {:?}",
            made.args
        );
        // Not for digits or punctuation: what shift does to those is a property
        // of the layout, and this one is not reading the layout.
        let made = call(&parse("shift+1").unwrap(), 1, None);
        assert!(
            made.args.windows(2).any(|w| w == ["-P", "U0031"]),
            "shift+1 should press 1 with shift held, got {:?}",
            made.args
        );
        // A capital written directly stays itself.
        let made = call(&parse("ctrl+A").unwrap(), 1, None);
        assert!(made.args.windows(2).any(|w| w == ["-P", "U0041"]));
    }

    /// The character-to-keysym rule, which is the part that is easy to get
    /// wrong: only letters and digits are their own keysym names.
    #[test]
    fn a_character_in_a_chord_is_named_by_its_codepoint() {
        for (spec, name) in [
            ("ctrl+a", "U0061"),
            ("ctrl+A", "U0041"),
            ("ctrl+1", "U0031"),
            // The cases a punctuation table would have missed. libxkbcommon
            // answers NoSymbol for a literal `+`, `-` or `/`.
            ("ctrl++", "U002B"),
            ("ctrl+-", "U002D"),
            ("ctrl+/", "U002F"),
            ("ctrl+é", "U00E9"),
        ] {
            let made = call(&parse(spec).unwrap(), 1, None);
            assert!(
                made.args.windows(2).any(|w| w == ["-P", name]),
                "`{spec}` should press `{name}`, got {:?}",
                made.args
            );
        }
    }

    /// Without a modifier there is nothing to clobber, so the proven path wins.
    #[test]
    fn a_bare_character_still_goes_through_stdin() {
        for spec in ["a", "+", "-", "é", "🙂"] {
            let made = call(&parse(spec).unwrap(), 1, None);
            assert_eq!(made.args, ["-"], "`{spec}` should be text");
            assert_eq!(made.stdin.as_deref(), Some(spec));
        }
    }

    #[test]
    fn a_named_key_is_pressed_and_released_by_name() {
        let made = call(&parse("Enter").unwrap(), 1, None);
        assert_eq!(made.args, ["-P", "Return", "-p", "Return"]);
        assert_eq!(made.stdin, None);
    }

    /// Repetition is arguments for a named key and text for a character —
    /// twenty backspaces in one call rather than twenty calls.
    #[test]
    fn a_repeat_happens_in_one_call() {
        let named = call(&parse("Backspace").unwrap(), 3, None);
        assert_eq!(named.args.iter().filter(|a| *a == "-P").count(), 3);
        assert_eq!(named.args.iter().filter(|a| *a == "-p").count(), 3);

        let letter = call(&parse("x").unwrap(), 4, None);
        assert_eq!(letter.stdin.as_deref(), Some("xxxx"));
        // Still one read of stdin, not four.
        assert_eq!(letter.args.iter().filter(|a| *a == "-").count(), 1);
    }

    /// Holding is a delay inserted between the press and the release, which is
    /// what `-s` is for.
    #[test]
    fn holding_a_key_puts_the_wait_between_press_and_release() {
        let made = call(&parse("shift+Tab").unwrap(), 1, Some(750));
        let at = |what: &str| made.args.iter().position(|a| a == what).unwrap();
        assert!(at("-P") < at("-s"), "{:?}", made.args);
        assert!(at("-s") < at("-p"), "{:?}", made.args);
        assert_eq!(made.args[at("-s") + 1], "750");
    }

    /// Text goes through stdin, so a string beginning with a dash is text and
    /// not a flag. There is no `--` in wtype to lean on.
    #[test]
    fn text_is_never_argv() {
        let made = typing("--version; rm -rf /");
        assert_eq!(made.args, ["-"]);
        assert_eq!(made.stdin.as_deref(), Some("--version; rm -rf /"));
    }

    /// A modifier left held is held for every application until something else
    /// releases it. Every press must have its release, in reverse.
    #[test]
    fn nothing_is_left_held_down() {
        for spec in ["Enter", "ctrl+l", "ctrl+shift+alt+meta+k", "A", "+"] {
            let args = call(&parse(spec).unwrap(), 1, None).args;
            let pressed: Vec<&String> = args
                .iter()
                .enumerate()
                .filter(|(i, a)| *a == "-M" && i + 1 < args.len())
                .map(|(i, _)| &args[i + 1])
                .collect();
            let released: Vec<&String> = args
                .iter()
                .enumerate()
                .filter(|(i, a)| *a == "-m" && i + 1 < args.len())
                .map(|(i, _)| &args[i + 1])
                .collect();
            let mut backwards = released.clone();
            backwards.reverse();
            assert_eq!(pressed, backwards, "{spec} does not unwind its modifiers");
        }
    }

    #[test]
    fn meta_is_spelled_the_way_wtype_spells_it() {
        // A model may write any of these for the same physical key.
        for given in ["meta+k", "super+k", "cmd+k", "win+k"] {
            assert_eq!(parse(given).unwrap().modifiers, ["logo"], "{given}");
        }
    }

    #[test]
    fn a_character_is_typed_rather_than_named() {
        assert_eq!(parse("A").unwrap().key, Key::Char('A'));
        assert_eq!(parse("+").unwrap().key, Key::Char('+'));
        let plus = parse("ctrl++").unwrap();
        assert_eq!(plus.modifiers, ["ctrl"]);
        assert_eq!(plus.key, Key::Char('+'));
        // A dash as the key is text on stdin, not a flag.
        let dash = call(&parse("-").unwrap(), 1, None);
        assert_eq!(dash.stdin.as_deref(), Some("-"));
    }

    #[test]
    fn nonsense_is_refused_with_the_offending_name() {
        assert!(parse("").unwrap_err().to_string().contains("no key"));
        assert!(parse("ctrl+wat").unwrap_err().to_string().contains("wat"));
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

#[cfg(test)]
mod x11_spelling {
    use super::*;

    #[test]
    fn a_chord_spells_itself_for_xdotool() {
        assert_eq!(parse("ctrl+shift+r").unwrap().x11(), "ctrl+shift+r");
        assert_eq!(parse("Enter").unwrap().x11(), "Return");
        assert_eq!(parse("pagedown").unwrap().x11(), "Next");
        assert_eq!(parse("alt+Tab").unwrap().x11(), "alt+Tab");
        assert_eq!(parse("a").unwrap().x11(), "a");
        assert_eq!(parse("A").unwrap().x11(), "A");
    }

    #[test]
    fn the_logo_key_is_super_to_x_and_logo_to_wayland() {
        let chord = parse("super+l").unwrap();
        assert_eq!(chord.modifiers, vec!["logo"], "wtype's name is kept inside");
        assert_eq!(chord.x11(), "super+l");
    }
}
