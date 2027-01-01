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
    let remote = ["SSH_TTY", "SSH_CLIENT", "SSH_CONNECTION"]
        .iter()
        .any(|key| std::env::var_os(key).is_some());
    let helper = if remote { None } else { sys::helper() };
    send(helper, &text, io::stdout()).await
}

async fn send(helper: Option<Command>, text: &str, mut out: impl Write) -> Outcome {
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
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .await?;
    if child.wait().await?.success() {
        Ok(())
    } else {
        Err(io::Error::other("clipboard helper failed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        for helper in [None, Some(Command::new("false"))] {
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
