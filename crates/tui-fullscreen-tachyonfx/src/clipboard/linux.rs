use tokio::process::Command;

pub(super) fn helper(has: impl Fn(&str) -> bool) -> Option<Command> {
    if has("WAYLAND_DISPLAY") {
        let mut command = Command::new("wl-copy");
        command.args(["--type", "text/plain;charset=utf-8"]);
        Some(command)
    } else if has("DISPLAY") {
        let mut command = Command::new("xclip");
        command.args(["-selection", "clipboard", "-in"]);
        Some(command)
    } else {
        None
    }
}

#[test]
fn helper_uses_the_desktop_clipboard_preferring_wayland() {
    assert!(super::helper(|_| false).is_none());
    for (wayland, name, args) in [
        (true, "wl-copy", &["--type", "text/plain;charset=utf-8"][..]),
        (false, "xclip", &["-selection", "clipboard", "-in"][..]),
    ] {
        let cmd =
            super::helper(|key| key == "DISPLAY" || (wayland && key == "WAYLAND_DISPLAY")).unwrap();
        assert_eq!(cmd.as_std().get_program(), name);
        assert!(cmd.as_std().get_args().eq(args.iter().copied()));
    }
}
