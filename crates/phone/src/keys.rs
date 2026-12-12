//! Keys and text, in the forms `input` on the device accepts.

use anyhow::{Result, bail};

/// A key name as a model would write it, to an Android keycode name.
///
/// The browser's names first (`Enter`, `Backspace`, `ArrowUp`), because those are
/// the ones a model has seen most, then the phone's own (`back`, `home`,
/// `recents`). `KEYCODE_*` passes through, for anything not listed.
pub fn keycode(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if let Some(rest) = trimmed.strip_prefix("KEYCODE_")
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Ok(trimmed.to_string());
    }
    let lower = trimmed.to_lowercase().replace([' ', '-'], "_");
    let code = match lower.as_str() {
        "back" | "escape" | "esc" => "BACK",
        "home" => "HOME",
        "recents" | "app_switch" | "overview" | "recent_apps" => "APP_SWITCH",
        "enter" | "return" => "ENTER",
        "backspace" | "delete" | "del" => "DEL",
        "forward_delete" | "forwarddelete" => "FORWARD_DEL",
        "tab" => "TAB",
        "space" => "SPACE",
        "arrowup" | "up" | "dpad_up" => "DPAD_UP",
        "arrowdown" | "down" | "dpad_down" => "DPAD_DOWN",
        "arrowleft" | "left" | "dpad_left" => "DPAD_LEFT",
        "arrowright" | "right" | "dpad_right" => "DPAD_RIGHT",
        "center" | "dpad_center" | "select" => "DPAD_CENTER",
        "pageup" | "page_up" => "PAGE_UP",
        "pagedown" | "page_down" => "PAGE_DOWN",
        "menu" => "MENU",
        "search" => "SEARCH",
        "power" => "POWER",
        "wake" | "wakeup" => "WAKEUP",
        "sleep" => "SLEEP",
        "volume_up" | "volumeup" => "VOLUME_UP",
        "volume_down" | "volumedown" => "VOLUME_DOWN",
        "mute" | "volume_mute" => "VOLUME_MUTE",
        "camera" => "CAMERA",
        "notifications" | "notification" => "NOTIFICATION",
        "play_pause" | "mediaplaypause" | "media_play_pause" => "MEDIA_PLAY_PAUSE",
        "next" | "media_next" | "mediatracknext" => "MEDIA_NEXT",
        "previous" | "media_previous" | "mediatrackprevious" => "MEDIA_PREVIOUS",
        "copy" => "COPY",
        "paste" => "PASTE",
        "cut" => "CUT",
        "move_home" | "line_start" => "MOVE_HOME",
        "move_end" | "end" | "line_end" => "MOVE_END",
        other => {
            if other.len() == 1 {
                let c = other.chars().next().unwrap_or_default();
                if c.is_ascii_alphanumeric() {
                    return Ok(format!("KEYCODE_{}", c.to_ascii_uppercase()));
                }
            }
            bail!(
                "unknown key {name:?}. Use back, home, recents, enter, backspace, tab, \
                 arrowup/down/left/right, volume_up/down, power, search, a letter or digit, \
                 or an Android KEYCODE_* name"
            )
        }
    };
    Ok(format!("KEYCODE_{code}"))
}

/// Text as `input text` arguments, one per call it needs.
///
/// `input text` reads `%s` as a space and nothing else specially — spaces in the
/// argument would be split by the device's shell before it saw them, which is
/// why they are spelled that way. So the only text it cannot say as-is is a
/// literal `%` followed by `s`; that pair is split across two calls.
///
/// Only ASCII: `input text` maps characters through the virtual keyboard's key
/// map, and anything without a key there is silently dropped. Refused here
/// rather than typed incompletely, which would look like success.
pub fn chunks(text: &str) -> Result<Vec<Chunk>> {
    if let Some(c) = text
        .chars()
        .find(|c| !(c.is_ascii_graphic() || *c == ' ' || *c == '\n'))
    {
        bail!(
            "this phone can only be typed ASCII into through adb, and the text contains {c:?}. \
             Type the rest, or set the field another way (a paste from an app, the phone's own \
             keyboard)"
        );
    }
    let mut out = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push(Chunk::Enter);
        }
        let mut current = String::new();
        let mut prev = '\0';
        for c in line.chars() {
            if prev == '%' && c == 's' {
                out.push(Chunk::Text(std::mem::take(&mut current)));
            }
            current.push(if c == ' ' { '\u{1}' } else { c });
            prev = c;
        }
        if !current.is_empty() {
            out.push(Chunk::Text(current));
        }
    }
    Ok(out
        .into_iter()
        .map(|c| match c {
            Chunk::Text(t) => Chunk::Text(t.replace('\u{1}', "%s")),
            enter => enter,
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chunk {
    /// One `input text` argument, already escaped.
    Text(String),
    /// A line break, pressed as Enter.
    Enter,
}
