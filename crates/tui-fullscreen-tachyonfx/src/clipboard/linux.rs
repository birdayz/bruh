use tokio::process::Command;

pub(super) fn helper() -> Option<Command> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let mut command = Command::new("wl-copy");
        command.args(["--type", "text/plain;charset=utf-8"]);
        Some(command)
    } else if std::env::var_os("DISPLAY").is_some() {
        let mut command = Command::new("xclip");
        command.args(["-selection", "clipboard", "-in"]);
        Some(command)
    } else {
        None
    }
}
