use tokio::process::Command;

pub(super) fn helper() -> Option<Command> {
    Some(Command::new("/usr/bin/pbcopy"))
}
