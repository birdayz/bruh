//! The shipped `bruh sandbox` entrypoint stays offline and bypasses agent setup.
use std::{path::Path, process::Stdio, time::Duration};

fn command(home: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("BRUH_SANDBOX_HOST")
        .env_remove("BRUH_SANDBOX_REMOTE_COMMAND")
        .current_dir(home)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[tokio::test]
async fn sandbox_help_and_mount_flags_do_not_load_agent_configuration() {
    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join(".bruh");
    std::fs::create_dir(&config_dir).unwrap();
    let config = config_dir.join("config.yaml");
    std::fs::write(&config, "invalid: [configuration").unwrap();
    let output = command(home.path()).arg("--help").output().await.unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("bruh sandbox <command>"));
    for (args, details) in [
        (
            vec!["sandbox", "--help"],
            vec!["bruh sandbox", "mount", "umount", "dial-stdio"],
        ),
        (
            vec!["sandbox", "create", "--help"],
            vec![
                "create [OPTIONS] --name <NAME>",
                "--reserve-only",
                "--id <UUID>",
            ],
        ),
        (
            vec!["sandbox", "exec", "--help"],
            vec!["--shell", "ssh://user@host"],
        ),
        (
            vec!["sandbox", "mount", "--help"],
            vec!["--read-write", "--background", "MOUNTPOINT"],
        ),
        (vec!["sandbox", "umount", "--help"], vec!["MOUNTPOINT"]),
    ] {
        let output = command(home.path()).args(args).output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        let help = String::from_utf8_lossy(&output.stdout);
        for detail in details {
            assert!(help.contains(detail), "{detail}: {help}");
        }
        assert!(output.stderr.is_empty(), "{output:?}");
    }
    let output = command(home.path())
        .args(["sandbox", "--not-a-sandbox-option"])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("bruh sandbox"));
    assert_eq!(
        std::fs::read_to_string(config).unwrap(),
        "invalid: [configuration"
    );
    assert_eq!(std::fs::read_dir(config_dir).unwrap().count(), 1);
}

#[tokio::test]
async fn sandbox_create_and_reserve_require_nonempty_names_before_agent_or_host_setup() {
    let home = tempfile::tempdir().unwrap();
    for reserve_only in [false, true] {
        for explicit_id in [false, true] {
            for empty_name in [false, true] {
                let mut args = vec!["sandbox", "create"];
                if reserve_only {
                    args.push("--reserve-only");
                }
                if explicit_id {
                    args.extend(["--id", "7d9d6c1e-1111-4222-8333-444455556666"]);
                }
                if empty_name {
                    args.extend(["--name", ""]);
                }
                let output = command(home.path()).args(args).output().await.unwrap();
                assert_eq!(output.status.code(), Some(2), "{output:?}");
                assert!(output.stdout.is_empty(), "{output:?}");
                let error = String::from_utf8_lossy(&output.stderr);
                assert!(error.contains("--name"), "{error}");
                assert!(!home.path().join(".bruh").exists());
            }
        }
    }
}

#[tokio::test]
async fn sandbox_exec_forwards_argv_shell_payload_and_remote_exit_codes() {
    let home = tempfile::tempdir().unwrap();
    let socket = home.path().join("guest.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let gate = bruh_sandbox_guestd::guest::Gate::new();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        bruh_sandbox_guestd::guest::serve(&listener, gate, async {
            let _ = stopped.await;
        })
        .await;
    });
    let cwd = home.path().to_str().unwrap();
    for (args, expected) in [
        (
            vec![
                "exec",
                "--cwd",
                cwd,
                "--",
                "/bin/sh",
                "-c",
                "printf '%s' \"$1\"; exit 7",
                "sh",
                "--model literal $HOME | data",
            ],
            "--model literal $HOME | data",
        ),
        (
            vec![
                "exec",
                "--cwd",
                cwd,
                "--shell",
                "printf '%s' 'literal $HOME | data'; exit 7",
            ],
            "literal $HOME | data",
        ),
    ] {
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            command(home.path())
                .args(["sandbox", "--guest"])
                .arg(&socket)
                .args(args)
                .output(),
        )
        .await
        .expect("sandbox exec stalled")
        .unwrap();
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        assert!(output.stderr.is_empty(), "{output:?}");
    }
    stop.send(()).unwrap();
    server.await.unwrap();
    assert!(!home.path().join(".bruh").exists());
}
