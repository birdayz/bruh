use tokio::process::Command;

pub(super) fn helper(_: impl Fn(&str) -> bool) -> Option<Command> {
    Some(Command::new("/usr/bin/pbcopy"))
}

#[test]
fn helper_uses_the_system_pasteboard() {
    let cmd = super::helper(|_| false).unwrap();
    assert_eq!(cmd.as_std().get_program(), "/usr/bin/pbcopy");
    assert_eq!(cmd.as_std().get_args().len(), 0);
}
