//! Copy on the terminal's machine. Helpers get the selection on stdin,
//! never in argv. A terminal clipboard request has no acknowledgement.

use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[cfg_attr(target_os = "linux", path = "clipboard/linux.rs")]
#[cfg_attr(target_os = "macos", path = "clipboard/macos.rs")]
mod sys;

pub enum Outcome {
    Copied(String),
    Requested,
    Failed(io::Error),
}

pub async fn copy(text: String) -> Outcome {
    let command = helper(|key| std::env::var_os(key).is_some());
    send(command, &text, io::stdout()).await
}

fn helper(has: impl Fn(&str) -> bool) -> Option<Command> {
    if ["SSH_TTY", "SSH_CLIENT", "SSH_CONNECTION"]
        .into_iter()
        .any(&has)
    {
        return None;
    }
    sys::helper(has)
}

async fn send(helper: Option<Command>, text: &str, mut out: impl Write) -> Outcome {
    let helper = helper.map(|mut command| {
        command.stdout(Stdio::null()).stderr(Stdio::null());
        command
    });
    if let Some(command) = helper
        && let Ok(Ok(())) = tokio::time::timeout(Duration::from_secs(1), local(command, text)).await
    {
        let lines = text.lines().count();
        return Outcome::Copied(if lines > 1 {
            format!("copied {lines} lines")
        } else {
            format!("copied {} chars", text.chars().count())
        });
    }
    let request = crossterm::clipboard::CopyToClipboard::to_clipboard_from(text.as_bytes());
    match crossterm::execute!(out, request) {
        Ok(()) => Outcome::Requested,
        Err(error) => Outcome::Failed(error),
    }
}

async fn local(mut command: Command, text: &str) -> io::Result<()> {
    let mut child = bruh_core::process::isolate(&mut command)
        .stdin(Stdio::piped())
        .spawn()?;
    let group = bruh_core::process::Group::adopt(child.id());
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .await?;
    let status = child.wait().await?;
    // Clipboard owners such as wl-copy deliberately outlive their launcher.
    group.release();
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("clipboard helper failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_skips_local_helpers_even_with_forwarded_displays() {
        for ssh in ["SSH_TTY", "SSH_CLIENT", "SSH_CONNECTION"] {
            assert!(helper(|name| [ssh, "WAYLAND_DISPLAY", "DISPLAY"].contains(&name)).is_none());
        }
    }

    #[tokio::test]
    async fn cancellation_kills_workers_but_a_successful_owner_can_outlive_its_launcher() {
        use std::os::fd::OwnedFd;
        use tokio::io::AsyncReadExt;
        use tokio::net::UnixStream;

        for wait in [true, false] {
            tokio::time::timeout(Duration::from_secs(5), async {
                // A background clipboard owner announces readiness and waits for
                // a question on its private, full-duplex stdout socket.
                let (mut owner, socket) = UnixStream::pair().unwrap();
                let socket = socket.into_std().unwrap();
                socket.set_nonblocking(false).unwrap();
                let mut helper = Command::new("sh");
                helper.stdout(Stdio::from(OwnedFd::from(socket))).args([
                    "-c",
                    r#"cat >/dev/null; (printf r; read -r answer <&1 && printf '%s' "$answer") &
                       if [ "$1" = wait ]; then wait; fi"#,
                    "helper",
                    if wait { "wait" } else { "exit" },
                ]);
                let mut copy = Box::pin(local(helper, "abc"));
                if wait {
                    tokio::select! {
                        ready = owner.read_u8() => assert_eq!(ready.unwrap(), b'r'),
                        result = &mut copy => panic!("early leader exit: {result:?}"),
                    }
                    drop(copy);
                    assert_eq!(owner.read(&mut [0]).await.unwrap(), 0);
                } else {
                    copy.await.unwrap();
                    assert_eq!(owner.read_u8().await.unwrap(), b'r');
                    owner.write_all(b"y\n").await.unwrap();
                    assert_eq!(owner.read_u8().await.unwrap(), b'y');
                }
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn only_a_successful_local_copy_is_confirmed() {
        let mut out = vec![];
        let mut helper = Command::new("sh");
        helper.args(["-c", "test \"$(cat)\" = 'a b'"]);
        assert!(matches!(
            send(Some(helper), "a b", &mut out).await,
            Outcome::Copied(_)
        ));
        assert!(out.is_empty());
        let mut failed = Command::new("sh");
        failed.args(["-c", "cat >/dev/null; exit 1"]);
        for helper in [
            None,
            Some(failed),
            Some(Command::new("/nonexistent/clipboard")),
        ] {
            assert!(matches!(
                send(helper, "abc", &mut out).await,
                Outcome::Requested
            ));
            assert!(out.starts_with(b"\x1b]52;c;YWJj"));
            out.clear();
        }
        assert!(matches!(
            send(None, "abc", &mut [][..]).await,
            Outcome::Failed(_)
        ));
    }
}
