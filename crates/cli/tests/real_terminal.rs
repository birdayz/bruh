//! The PTY emulator is intentionally small; it cannot prove what a real
//! terminal does to hard lines and cursor positions during resize.

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway"]
fn foot_opens_complete_markdown_destinations_after_streaming_and_replay() {
    resize_in("foot", "hyperlinks");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Kitty, headless-capable Sway and software EGL"]
fn kitty_preserves_transcript_and_one_live_prompt_across_resizes() {
    resize_in("kitty", "normal");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway"]
fn foot_preserves_transcript_and_one_live_prompt_across_resizes() {
    resize_in("foot", "normal");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway; 960 seeded resizes"]
fn foot_resize_bursts_crossing_recovery_keep_all_history_and_one_empty_prompt() {
    resize_in("foot", "stress");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway; 960 seeded resizes"]
fn generic_term_resize_bursts_keep_all_history_and_one_empty_prompt() {
    resize_in("foot", "stress-generic");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway; 960 seeded resizes"]
fn foot_undebounced_resize_bursts_crossing_recovery_keep_all_history_and_one_empty_prompt() {
    resize_in("foot", "stress-immediate");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Kitty, headless-capable Sway and software EGL; 960 seeded resizes"]
fn kitty_resize_bursts_crossing_recovery_keep_all_history_and_one_empty_prompt() {
    resize_in("kitty", "stress");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Kitty, headless-capable Sway and software EGL"]
fn kitty_does_not_strand_the_prompt_after_extreme_width_changes() {
    resize_in("kitty", "narrow");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway"]
fn foot_does_not_strand_the_prompt_after_extreme_width_changes() {
    resize_in("foot", "narrow");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Kitty, headless-capable Sway and software EGL"]
fn kitty_restores_one_status_and_draft_after_resizing_each_panel() {
    resize_in("kitty", "panels");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway"]
fn foot_restores_one_status_and_draft_after_resizing_each_panel() {
    resize_in("foot", "panels");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Kitty, headless-capable Sway and software EGL"]
fn kitty_streaming_table_and_resizes_never_commit_the_status() {
    resize_in("kitty", "stream");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway"]
fn foot_streaming_table_and_resizes_never_commit_the_status() {
    resize_in("foot", "stream");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wl-copy, wtype and headless-capable Sway"]
fn foot_height_shrink_past_a_held_frame_never_commits_the_status_bar() {
    resize_in("foot", "height");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Kitty, wl-copy and headless-capable Sway"]
fn kitty_height_shrink_past_a_held_frame_never_commits_the_status_bar() {
    resize_in("kitty", "height");
}

#[cfg(target_os = "linux")]
fn resize_in(terminal: &str, profile: &str) {
    let output = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/real_terminal.py"
        ))
        .arg(env!("CARGO_BIN_EXE_bruh"))
        .arg(terminal)
        .arg(profile)
        .output()
        .expect("start the isolated real-terminal test");
    assert!(
        output.status.success(),
        "real terminal failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Kitty, wl-copy, wtype and headless-capable Sway"]
fn kitty_clipboard_lines_survive_editing_queueing_and_later_turns() {
    resize_in("kitty", "clipboard");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wl-copy, wtype and headless-capable Sway"]
fn foot_clipboard_lines_survive_editing_queueing_and_later_turns() {
    resize_in("foot", "clipboard");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype and headless-capable Sway"]
fn foot_tool_completion_never_commits_a_spinner_prompt_or_status_without_resizing() {
    resize_in("foot", "tools");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype, Sway, cc and libwayland-client development headers"]
fn foot_super_right_drag_during_tools_preserves_transcript_and_one_live_frame() {
    resize_in("foot", "tools-drag");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Python 3, Foot, wtype, Sway, cc and libwayland-client development headers"]
fn foot_undebounced_super_right_drag_during_tools_preserves_transcript_and_one_live_frame() {
    resize_in("foot", "tools-drag-immediate");
}
