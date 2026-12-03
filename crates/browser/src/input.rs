//! The `input.performActions` payloads, built and tested without a browser.
//!
//! This is where a computer-use tool is right or wrong: a pointer that never
//! moved before it clicked, a key held and not released, a wheel event with no
//! origin. All of it is pure JSON construction, so all of it is testable.

use serde_json::{Value, json};
use std::time::Duration;

use crate::keys::Chord;

// Fixed scheduling, not randomized human impersonation. Give the page an event
// loop turn between transitions instead of dispatching a whole gesture at once.
const POINTER_MOVE_MS: u64 = 100;
const POINTER_HOLD_MS: u64 = 40;
const CLICK_GAP_MS: u64 = 80;
const KEY_HOLD_MS: u64 = 20;
const KEY_GAP_MS: u64 = 30;

/// Which physical button, in the numbering the spec uses.
pub fn button(name: &str) -> Option<u8> {
    Some(match name {
        "left" => 0,
        "middle" => 1,
        "right" => 2,
        _ => return None,
    })
}

/// Move there, then press and release, `count` times.
///
/// The move is not optional: actions address the pointer's current position,
/// and a fresh pointer starts at (0, 0) — clicking without moving clicks the
/// top-left corner of the page.
pub fn click(x: i64, y: i64, button: u8, count: u32) -> Value {
    let mut actions =
        vec![json!({ "type": "pointerMove", "x": x, "y": y, "duration": POINTER_MOVE_MS })];
    for index in 0..count.max(1) {
        if index > 0 {
            actions.push(pause(CLICK_GAP_MS));
        }
        actions.push(json!({ "type": "pointerDown", "button": button }));
        actions.push(pause(POINTER_HOLD_MS));
        actions.push(json!({ "type": "pointerUp", "button": button }));
    }
    pointer(actions)
}

/// Hover.
pub fn move_to(x: i64, y: i64) -> Value {
    pointer(vec![
        json!({ "type": "pointerMove", "x": x, "y": y, "duration": POINTER_MOVE_MS }),
    ])
}

/// Two instant moves, a pixel beside the point and then onto it: the question
/// of whether input sent to one document reaches a frame under the point
/// (see `route` in the crate root).
///
/// Two, because a move to where the pointer already is dispatches nothing at
/// all, and the tool may well have clicked this exact point last time. One of
/// the two always changes the position, and the second ends where the click
/// that follows will press, so that click needs no further move to be there.
pub fn probe(x: i64, y: i64) -> Value {
    let beside = if x > 0 { x - 1 } else { x + 1 };
    pointer(vec![
        json!({ "type": "pointerMove", "x": beside, "y": y, "duration": 0 }),
        json!({ "type": "pointerMove", "x": x, "y": y, "duration": 0 }),
    ])
}

/// Press at one point, travel, release at another.
///
/// The travel has a duration because a drag with no intermediate movement is
/// not a drag to anything watching `mousemove` — sortable lists, canvases and
/// range inputs all ignore it.
pub fn drag(x: i64, y: i64, to_x: i64, to_y: i64) -> Value {
    pointer(vec![
        json!({ "type": "pointerMove", "x": x, "y": y, "duration": POINTER_MOVE_MS }),
        json!({ "type": "pointerDown", "button": 0 }),
        pause(POINTER_HOLD_MS),
        json!({ "type": "pointerMove", "x": to_x, "y": to_y, "duration": 300 }),
        json!({ "type": "pointerUp", "button": 0 }),
    ])
}

fn pointer(actions: Vec<Value>) -> Value {
    json!([{
        "type": "pointer",
        "id": "mouse",
        "parameters": { "pointerType": "mouse" },
        "actions": actions,
    }])
}

/// Type text as keystrokes.
///
/// A newline becomes Enter rather than a literal control character: a model
/// filling in a form writes `line one\nline two`, and the raw byte types
/// nothing at all.
pub fn type_text(text: &str) -> Value {
    keys(text_actions(text, Newline::Enter, true))
}

/// Live-view text already comes from a human; do not add agent pacing to it.
pub fn live_text(text: &str) -> Value {
    keys(text_actions(text, Newline::Enter, false))
}

/// A conservative upper bound on the scheduled duration of an action payload.
/// Sources can run in parallel, so summing their pauses may overestimate the
/// schedule. Callers still need a response budget for event handling overhead.
pub fn duration(actions: &Value) -> Duration {
    let millis = actions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|source| source["actions"].as_array())
        .flatten()
        .filter_map(|step| step["duration"].as_u64())
        .fold(0_u64, u64::saturating_add);
    Duration::from_millis(millis)
}

fn pause(duration: u64) -> Value {
    json!({ "type": "pause", "duration": duration })
}

/// Replace text after the target was focused and selected in the page.
///
/// Selection is deliberately not a click or Ctrl+A: custom editors can rebuild
/// themselves in a click handler, and Ctrl+A can be an application shortcut.
///
/// A newline is Shift+Enter here, not Enter: setting a field's value is not
/// submitting it, and in a chat composer Enter sends and clears. `one\n\ntwo`
/// typed with plain Enter arrives as two submissions and leaves `two` behind.
/// Shift+Enter is a line break in a textarea, in a contenteditable, and in
/// every composer that tells the two apart.
pub fn replace_focused_text(text: &str) -> Value {
    if text.is_empty() {
        keys(vec![
            json!({ "type": "keyDown", "value": "\u{E017}" }),
            pause(KEY_HOLD_MS),
            json!({ "type": "keyUp", "value": "\u{E017}" }),
        ])
    } else {
        keys(text_actions(text, Newline::ShiftEnter, true))
    }
}

/// How `\n` is pressed: as a submit, or as a line break.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Newline {
    Enter,
    ShiftEnter,
}

fn text_actions(text: &str, newline: Newline, paced: bool) -> Vec<Value> {
    const ENTER: &str = "\u{E007}";
    const SHIFT: &str = "\u{E008}";
    let mut actions = Vec::with_capacity(text.chars().count() * if paced { 4 } else { 2 });
    for c in text.chars() {
        if c == '\n' || c == '\r' {
            if newline == Newline::ShiftEnter {
                actions.push(json!({ "type": "keyDown", "value": SHIFT }));
            }
            actions.push(json!({ "type": "keyDown", "value": ENTER }));
            if paced {
                actions.push(pause(KEY_HOLD_MS));
            }
            actions.push(json!({ "type": "keyUp", "value": ENTER }));
            if newline == Newline::ShiftEnter {
                actions.push(json!({ "type": "keyUp", "value": SHIFT }));
            }
            if paced {
                actions.push(pause(KEY_GAP_MS));
            }
            continue;
        }
        let value = c.to_string();
        actions.push(json!({ "type": "keyDown", "value": value }));
        if paced {
            actions.push(pause(KEY_HOLD_MS));
        }
        actions.push(json!({ "type": "keyUp", "value": value }));
        if paced {
            actions.push(pause(KEY_GAP_MS));
        }
    }
    actions
}

/// Press one chord: hold the modifiers, tap the key, let go in reverse.
///
/// Reverse order matters for the same reason it does on a real keyboard — and
/// more here, because a modifier left down is left down for every later call
/// in the session.
pub fn press(chord: &Chord) -> Value {
    let mut actions = Vec::new();
    for m in &chord.modifiers {
        actions.push(json!({ "type": "keyDown", "value": m }));
    }
    actions.push(json!({ "type": "keyDown", "value": chord.key }));
    actions.push(pause(KEY_HOLD_MS));
    actions.push(json!({ "type": "keyUp", "value": chord.key }));
    for m in chord.modifiers.iter().rev() {
        actions.push(json!({ "type": "keyUp", "value": m }));
    }
    keys(actions)
}

fn keys(actions: Vec<Value>) -> Value {
    json!([{ "type": "key", "id": "keyboard", "actions": actions }])
}

/// A wheel turn at a point. Positive `delta_y` scrolls down.
pub fn scroll(x: i64, y: i64, delta_x: i64, delta_y: i64) -> Value {
    json!([{
        "type": "wheel",
        "id": "wheel",
        "actions": [{
            "type": "scroll",
            "x": x, "y": y,
            "deltaX": delta_x, "deltaY": delta_y,
        }],
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions_of(source: &Value) -> &Vec<Value> {
        source[0]["actions"].as_array().unwrap()
    }

    fn events_of(source: &Value) -> Vec<&Value> {
        actions_of(source)
            .iter()
            .filter(|step| step["type"] != "pause")
            .collect()
    }

    #[test]
    fn a_click_moves_first_then_presses_and_releases() {
        let a = click(410, 320, 0, 1);
        assert_eq!(a[0]["type"], "pointer");
        assert_eq!(a[0]["parameters"]["pointerType"], "mouse");
        let steps = actions_of(&a);
        assert_eq!(steps.len(), 4);
        assert_eq!(
            steps[0],
            json!({ "type": "pointerMove", "x": 410, "y": 320, "duration": POINTER_MOVE_MS })
        );
        assert_eq!(steps[1]["type"], "pointerDown");
        assert_eq!(steps[2], pause(POINTER_HOLD_MS));
        assert_eq!(steps[3]["type"], "pointerUp");
    }

    #[test]
    fn a_double_click_is_two_presses_after_one_move() {
        let source = click(1, 2, 0, 2);
        let steps = events_of(&source);
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[0]["type"], "pointerMove");
        let kinds: Vec<&str> = steps[1..]
            .iter()
            .map(|s| s["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            ["pointerDown", "pointerUp", "pointerDown", "pointerUp"]
        );
    }

    /// A count of zero would move the mouse and click nothing, which is a
    /// silent no-op the model would read as a failed click.
    #[test]
    fn a_count_of_zero_still_clicks_once() {
        assert_eq!(actions_of(&click(1, 2, 0, 0)).len(), 4);
    }

    #[test]
    fn the_right_button_is_button_two() {
        assert_eq!(button("left"), Some(0));
        assert_eq!(button("middle"), Some(1));
        assert_eq!(button("right"), Some(2));
        assert_eq!(button("wheel"), None);
        assert_eq!(actions_of(&click(0, 0, 2, 1))[1]["button"], 2);
    }

    #[test]
    fn a_drag_presses_travels_with_a_duration_and_releases() {
        let source = drag(10, 20, 30, 40);
        let steps = events_of(&source);
        let kinds: Vec<&str> = steps.iter().map(|s| s["type"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            ["pointerMove", "pointerDown", "pointerMove", "pointerUp"]
        );
        assert_eq!(steps[2]["x"], 30);
        assert!(steps[2]["duration"].as_i64().unwrap() > 0);
    }

    #[test]
    fn typing_pairs_every_press_with_a_release() {
        let source = type_text("hi");
        let steps = events_of(&source);
        let pairs: Vec<(&str, &str)> = steps
            .iter()
            .map(|s| (s["type"].as_str().unwrap(), s["value"].as_str().unwrap()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("keyDown", "h"),
                ("keyUp", "h"),
                ("keyDown", "i"),
                ("keyUp", "i")
            ]
        );
    }

    #[test]
    fn replacing_uses_only_keys_after_the_page_selected_the_target() {
        let source = replace_focused_text("new");
        assert_eq!(source.as_array().unwrap().len(), 1);
        assert_eq!(source[0]["type"], "key");
        assert_eq!(source[0]["actions"], type_text("new")[0]["actions"]);
        // Shift is released with the newline, never left down for later calls.
        let held = actions_of(&replace_focused_text("a\nb"))
            .iter()
            .filter(|s| s["value"] == "\u{E008}")
            .count();
        assert_eq!(held, 2);
    }

    #[test]
    fn replacing_with_empty_text_deletes_the_selection() {
        let source = replace_focused_text("");
        let steps = events_of(&source);
        assert_eq!(steps[0]["value"], "\u{E017}");
        assert_eq!(steps[1]["value"], "\u{E017}");
    }

    #[test]
    fn a_newline_in_typed_text_is_enter() {
        let source = type_text("a\nb");
        let steps = events_of(&source);
        assert_eq!(steps[2]["value"], "\u{E007}");
        // Keep the existing mapping: CR and LF each send an Enter.
        let source = type_text("\r\n");
        assert_eq!(events_of(&source).len(), 4);
    }

    /// Setting a value is not submitting it: a composer sends on Enter and
    /// would swallow every paragraph but the last.
    #[test]
    fn a_newline_in_a_replacement_is_shift_enter() {
        let source = replace_focused_text("a\nb");
        let steps = events_of(&source);
        let pairs: Vec<(&str, &str)> = steps
            .iter()
            .map(|s| (s["type"].as_str().unwrap(), s["value"].as_str().unwrap()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("keyDown", "a"),
                ("keyUp", "a"),
                ("keyDown", "\u{E008}"),
                ("keyDown", "\u{E007}"),
                ("keyUp", "\u{E007}"),
                ("keyUp", "\u{E008}"),
                ("keyDown", "b"),
                ("keyUp", "b"),
            ]
        );
    }

    #[test]
    fn typing_handles_characters_outside_the_basic_plane() {
        // Two chars, not four bytes: an emoji typed byte-wise is garbage.
        assert_eq!(events_of(&type_text("a🦀")).len(), 4);
    }

    #[test]
    fn a_chord_releases_its_modifiers_in_reverse() {
        let chord = crate::keys::parse("ctrl+shift+r").unwrap();
        let source = press(&chord);
        let steps = events_of(&source);
        let values: Vec<(&str, &str)> = steps
            .iter()
            .map(|s| (s["type"].as_str().unwrap(), s["value"].as_str().unwrap()))
            .collect();
        assert_eq!(
            values,
            [
                ("keyDown", "\u{E009}"),
                ("keyDown", "\u{E008}"),
                ("keyDown", "r"),
                ("keyUp", "r"),
                ("keyUp", "\u{E008}"),
                ("keyUp", "\u{E009}"),
            ]
        );
    }

    /// Nothing may be left held: a stuck modifier turns every later keystroke
    /// in the session into a shortcut.
    #[test]
    fn every_key_a_chord_presses_is_released() {
        for spec in ["Enter", "ctrl+l", "ctrl+shift+alt+meta+k", "A"] {
            let chord = crate::keys::parse(spec).unwrap();
            let source = press(&chord);
            let steps = events_of(&source);
            let mut held: Vec<&str> = Vec::new();
            for s in &steps {
                let v = s["value"].as_str().unwrap();
                match s["type"].as_str().unwrap() {
                    "keyDown" => held.push(v),
                    "keyUp" => {
                        let at = held
                            .iter()
                            .position(|h| *h == v)
                            .expect("released a key that was never pressed");
                        held.remove(at);
                    }
                    other => panic!("unexpected {other}"),
                }
            }
            assert!(held.is_empty(), "{spec} left {held:?} held down");
        }
    }

    #[test]
    fn every_typed_character_has_a_hold_and_gap() {
        for source in [type_text("a🦀\n"), replace_focused_text("a🦀\n")] {
            let steps = actions_of(&source);
            for (index, step) in steps.iter().enumerate() {
                if step["type"] == "keyDown" && step["value"] != "\u{E008}" {
                    assert_eq!(steps[index + 1], pause(KEY_HOLD_MS));
                    assert_eq!(steps[index + 2]["type"], "keyUp");
                    assert_eq!(steps[index + 2]["value"], step["value"]);
                }
            }
            assert_eq!(duration(&source), Duration::from_millis(150));
        }
        assert_eq!(duration(&type_text("")), Duration::ZERO);
        assert_eq!(
            duration(&replace_focused_text("")),
            Duration::from_millis(KEY_HOLD_MS)
        );
    }

    #[test]
    fn a_probe_always_moves_and_ends_on_the_point() {
        for (x, beside) in [(412, 411), (0, 1)] {
            let probe = probe(x, 318);
            assert_eq!(probe[0]["id"], "mouse");
            assert_eq!(
                probe[0]["actions"],
                json!([
                    { "type": "pointerMove", "x": beside, "y": 318, "duration": 0 },
                    { "type": "pointerMove", "x": x, "y": 318, "duration": 0 },
                ])
            );
        }
    }

    #[test]
    fn clicks_move_hold_and_leave_a_double_click_gap() {
        let source = click(20, 30, 0, 2);
        let steps = actions_of(&source);
        assert_eq!(steps[4], pause(CLICK_GAP_MS));
        assert_eq!(steps[6], pause(POINTER_HOLD_MS));
        assert_eq!(duration(&source), Duration::from_millis(260));
        assert_eq!(duration(&move_to(20, 30)), Duration::from_millis(100));
        assert_eq!(duration(&drag(1, 2, 3, 4)), Duration::from_millis(440));
    }

    #[test]
    fn a_long_edits_schedule_is_not_the_standard_protocol_timeout() {
        let source = type_text(&"x".repeat(crate::TYPE_MAX));
        assert_eq!(duration(&source), Duration::from_secs(500));
        assert!(duration(&source) > crate::bidi::DEFAULT_TIMEOUT);
    }

    #[test]
    fn live_text_keeps_the_key_mapping_without_added_pacing() {
        for text in ["", "x🦀\r\ny"] {
            let agent = type_text(text);
            let human = live_text(text);
            assert_eq!(events_of(&agent), events_of(&human));
            assert_eq!(duration(&human), Duration::ZERO);
        }
    }

    #[test]
    fn a_scroll_carries_its_origin_and_deltas() {
        let a = scroll(100, 200, 0, 400);
        assert_eq!(a[0]["type"], "wheel");
        let step = &actions_of(&a)[0];
        assert_eq!(step["x"], 100);
        assert_eq!(step["y"], 200);
        assert_eq!(step["deltaY"], 400);
        assert_eq!(step["deltaX"], 0);
    }
}
