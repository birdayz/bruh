use crate::args::{Cli, Command, bytes, duration};
use crate::cp::{Location, location};
use crate::exec::exit_code;
use bruh_sandbox_api::pb;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

fn parse(args: &[&str]) -> Cli {
    Cli::parse_args(std::iter::once("bruh sandbox").chain(args.iter().copied())).unwrap()
}

/// An executable shell script at `path`. A child process writes it: a file
/// this process had open for writing could be inherited by a command another
/// test forks meanwhile, and running the script would then fail with ETXTBSY.
fn stub(path: &Path, body: &str) {
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '#!/bin/sh\\n%s\\n' \"$2\" > \"$1\" && chmod 755 \"$1\"",
            "sh",
        ])
        .arg(path)
        .arg(body)
        .status()
        .unwrap();
    assert!(status.success());
}

/// What was written so far, readable while it is being written.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Shared {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl tokio::io::AsyncWrite for Shared {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[test]
fn sizes_and_durations() {
    assert_eq!(bytes("512M"), Ok(512 << 20));
    assert_eq!(bytes("4G"), Ok(4 << 30));
    assert_eq!(bytes("4GiB"), Ok(4 << 30));
    assert_eq!(bytes("1k"), Ok(1024));
    assert_eq!(bytes("100"), Ok(100));
    assert!(bytes("4X").is_err());
    assert!(bytes("G").is_err());
    assert!(bytes("99999999999T").is_err());
    assert_eq!(duration("500ms"), Ok(Duration::from_millis(500)));
    assert_eq!(duration("30"), Ok(Duration::from_secs(30)));
    assert_eq!(duration("5m"), Ok(Duration::from_secs(300)));
    assert_eq!(duration("1h"), Ok(Duration::from_secs(3600)));
    assert!(duration("1d").is_err());
}

#[test]
fn global_options_and_defaults() {
    // Not set in the test environment unless someone exports it.
    if std::env::var_os("BRUH_SANDBOX_HOST").is_none() {
        assert_eq!(parse(&["list"]).host, bruh_sandbox_api::HOST_SOCKET);
    }
    let cli = parse(&["list", "--host", "unix:///tmp/h.sock", "--json"]);
    assert_eq!(cli.host, "unix:///tmp/h.sock");
    assert!(cli.json);
    let cli = parse(&["--guest", "/run/bruh/guest.sock", "guest"]);
    assert_eq!(cli.guest.as_deref(), Some("/run/bruh/guest.sock"));
    assert!(
        Cli::parse_args([
            "bruh sandbox",
            "create",
            "--name",
            "dev",
            "--label",
            "novalue"
        ])
        .is_err()
    );
    assert!(
        Cli::parse_args([
            "bruh sandbox",
            "create",
            "--name",
            "dev",
            "--memory",
            "lots"
        ])
        .is_err()
    );
    assert!(
        Cli::parse_args([
            "bruh sandbox",
            "create",
            "--name",
            "dev",
            "--network",
            "bridge"
        ])
        .is_err()
    );
    let Command::Create(create) = parse(&["create", "--name", "dev", "--network", "none"]).command
    else {
        panic!()
    };
    assert_eq!(create.network, Some(crate::args::Network::None));
}

#[test]
fn create_and_reserve_require_an_explicit_nonempty_name_even_with_an_id() {
    let id = "7d9d6c1e-1111-4222-8333-444455556666";
    for reserve_only in [false, true] {
        for explicit_id in [false, true] {
            let mut args = vec!["bruh sandbox", "create"];
            if reserve_only {
                args.push("--reserve-only");
            }
            if explicit_id {
                args.extend(["--id", id]);
            }
            let error = Cli::parse_args(args.clone()).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::MissingRequiredArgument
            );
            assert!(error.to_string().contains("--name <NAME>"), "{error}");

            args.extend(["--name", ""]);
            let error = Cli::parse_args(args.clone()).unwrap_err();
            assert!(error.to_string().contains("--name"), "{error}");

            *args.last_mut().unwrap() = "caller-name";
            let Command::Create(create) = Cli::parse_args(args).unwrap().command else {
                panic!()
            };
            assert_eq!(create.name, "caller-name");
            assert_eq!(create.id.as_deref(), explicit_id.then_some(id));
            assert_eq!(create.reserve_only, reserve_only);
        }
    }
}

#[test]
fn create_help_requires_a_name_and_preserves_host_generated_uuids() {
    let help = Cli::parse_args(["bruh sandbox", "create", "--help"])
        .unwrap_err()
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for detail in [
        "create [OPTIONS] --name <NAME>",
        "Required, immutable name",
        "unique among live sandboxes",
        "--reserve-only",
        "--id <UUID>",
        "reservation/retry",
        "host generates it",
    ] {
        assert!(help.contains(detail), "{detail}: {help}");
    }
}

#[test]
fn disk_capacity_is_independent_validated_and_optional() {
    let Command::Create(create) = parse(&[
        "create",
        "--name",
        "dev",
        "--runtime",
        "firecracker",
        "--disk",
        "128G",
        "--memory",
        "8G",
    ])
    .command
    else {
        panic!()
    };
    assert_eq!(create.disk, Some(128 << 30));
    assert_eq!(create.memory, Some(8 << 30));
    let Command::Create(defaults) = parse(&["create", "--name", "dev"]).command else {
        panic!()
    };
    assert!(defaults.disk.is_none());
    for value in ["0", "512M", "1073741825", "9223372036854775808", "lots"] {
        assert!(
            Cli::parse_args(["bruh sandbox", "create", "--name", "dev", "--disk", value]).is_err(),
            "{value}"
        );
    }
    assert!(
        Cli::parse_args([
            "bruh sandbox",
            "create",
            "--name",
            "dev",
            "--runtime",
            "gvisor",
            "--disk",
            "128G"
        ])
        .is_err()
    );
    let value = pb::Sandbox {
        effective_resources: pb::Resources {
            disk_bytes: 128 << 30,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    assert!(crate::text::sandbox(&value).contains("disk 128 GiB"));
    assert!(!crate::text::sandbox(&pb::Sandbox::default()).contains("disk "));
    let help = Cli::parse_args(["bruh sandbox", "create", "--help"])
        .unwrap_err()
        .to_string();
    assert!(help.contains("--disk"));
    assert!(help.contains("disk_size"));
}

#[test]
fn resource_requests_parse_without_changing_burst_limits() {
    let Command::Create(create) = parse(&[
        "create",
        "--name",
        "dev",
        "--cpu",
        "4000",
        "--cpu-request",
        "500",
        "--memory",
        "4GiB",
        "--memory-request",
        "512M",
        "--pids",
        "64",
    ])
    .command
    else {
        panic!()
    };
    assert_eq!(create.cpu, Some(4000));
    assert_eq!(create.cpu_request, Some(500));
    assert_eq!(create.memory, Some(4 << 30));
    assert_eq!(create.memory_request, Some(512 << 20));
    assert_eq!(create.pids, Some(64));

    let Command::Create(create) =
        parse(&["create", "--name", "dev", "--cpu", "2000", "--memory", "2G"]).command
    else {
        panic!()
    };
    assert!(create.cpu_request.is_none());
    assert!(create.memory_request.is_none());

    // Equality is valid; omitted or zero limits must be resolved by the host.
    for args in [
        vec!["--cpu", "500", "--cpu-request", "500"],
        vec!["--memory", "512M", "--memory-request", "512MiB"],
        vec!["--cpu-request", "500", "--memory-request", "1G"],
        vec![
            "--cpu",
            "0",
            "--memory",
            "0",
            "--cpu-request",
            "500",
            "--memory-request",
            "1G",
        ],
    ] {
        assert!(
            Cli::parse_args(
                ["bruh sandbox", "create", "--name", "dev"]
                    .into_iter()
                    .chain(args)
            )
            .is_ok()
        );
    }
}

#[test]
fn resource_requests_must_be_positive_and_within_known_limits() {
    for args in [
        vec!["--cpu-request", "0"],
        vec!["--cpu-request", "-1"],
        vec!["--cpu-request", "0.5"],
        vec!["--cpu-request", "4294967296"],
        vec!["--cpu", "500", "--cpu-request", "501"],
        vec!["--memory-request", "0"],
        vec!["--memory-request", "0G"],
        vec!["--memory-request", "-1"],
        vec!["--memory-request", "lots"],
        vec!["--memory-request", "99999999999T"],
        vec!["--memory", "512M", "--memory-request", "1G"],
    ] {
        assert!(
            Cli::parse_args(
                ["bruh sandbox", "create", "--name", "dev"]
                    .into_iter()
                    .chain(args.iter().copied())
            )
            .is_err(),
            "{args:?}"
        );
    }
    for (args, detail) in [
        (
            vec!["--cpu", "500", "--cpu-request", "501"],
            "--cpu-request 501 exceeds --cpu 500",
        ),
        (
            vec!["--memory", "1K", "--memory-request", "2K"],
            "--memory-request 2048 exceeds --memory 1024",
        ),
    ] {
        let error = Cli::parse_args(
            ["bruh sandbox", "create", "--name", "dev"]
                .into_iter()
                .chain(args),
        )
        .unwrap_err();
        assert!(error.to_string().contains(detail), "{error}");
    }
}

#[test]
fn resource_request_help_distinguishes_baselines_from_limits() {
    let help = Cli::parse_args(["bruh sandbox", "create", "--help"])
        .unwrap_err()
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for detail in [
        "CPU burst limit",
        "Memory hard limit",
        "--cpu-request",
        "--memory-request",
        "admission baseline",
        "positive",
        "defaults to the effective CPU limit",
        "defaults to the effective memory limit",
        "resource_requests",
        "active pool",
    ] {
        assert!(help.contains(detail), "{detail}: {help}");
    }
}

#[test]
fn exec_arguments() {
    let Command::Exec(exec) =
        parse(&["exec", "dev", "-i", "-t", "--env", "A=1", "--", "ls", "-la"]).command
    else {
        panic!()
    };
    assert_eq!(exec.sandbox.as_deref(), Some("dev"));
    assert!(exec.interactive && exec.tty);
    assert_eq!(exec.env, [("A".to_string(), "1".to_string())]);
    assert_eq!(exec.command, ["ls", "-la"]);

    // Without `--`, everything after the command is its own.
    let Command::Exec(exec) = parse(&["exec", "-it", "dev", "ls", "-i"]).command else {
        panic!()
    };
    assert_eq!(exec.command, ["ls", "-i"]);

    // In guest mode the first positional is the command.
    let Command::Exec(exec) = parse(&["--guest", "/g", "exec", "--", "ls"]).command else {
        panic!()
    };
    assert_eq!(
        (exec.sandbox.as_deref(), exec.command.len()),
        (Some("ls"), 0)
    );

    let Command::Mkdir { args, parents } = parse(&["mkdir", "dev", "/a", "-p"]).command else {
        panic!()
    };
    assert_eq!(
        (args, parents),
        (vec!["dev".to_string(), "/a".to_string()], true)
    );
    assert!(Cli::parse_args(["bruh sandbox", "mkdir"]).is_err());
}

#[test]
fn cp_locations() {
    assert_eq!(location("-"), Location::Stdio);
    assert_eq!(
        location("dev:/workspace/a"),
        Location::Remote {
            sandbox: "dev".into(),
            path: "/workspace/a".into()
        }
    );
    assert_eq!(
        location(":/a"),
        Location::Remote {
            sandbox: "".into(),
            path: "/a".into()
        }
    );
    assert_eq!(location("./a:/b"), Location::Local("./a:/b".into()));
    assert_eq!(location("/tmp/a:b"), Location::Local("/tmp/a:b".into()));
    assert_eq!(location("a:b"), Location::Local("a:b".into()));
}

#[test]
fn exit_codes() {
    let exited = |exit_code, signal| pb::ProcessExited {
        exit_code,
        signal,
        ..Default::default()
    };
    assert_eq!(exit_code(&exited(0, 0)), 0);
    assert_eq!(exit_code(&exited(3, 0)), 3);
    assert_eq!(exit_code(&exited(137, 9)), 137);
    assert_eq!(exit_code(&exited(0, 15)), 143);
    assert_eq!(exit_code(&exited(-1, 0)), 0);
    assert_eq!(exit_code(&exited(300, 0)), 255);
}

#[test]
fn sizes_in_text() {
    assert_eq!(crate::text::bytes(100), "100 B");
    assert_eq!(crate::text::bytes(512 << 20), "512 MiB");
    assert_eq!(crate::text::bytes(1536), "1.5 KiB");
}

#[test]
fn sandbox_text_prefers_resolved_resources_and_falls_back_for_older_hosts() {
    let mut sandbox = pb::Sandbox {
        spec: pb::SandboxSpec {
            resources: pb::Resources {
                cpu_millis: 1000,
                memory_bytes: 512 << 20,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
        .into(),
        effective_resources: pb::Resources {
            cpu_millis: 2000,
            memory_bytes: 4 << 30,
            cpu_request_millis: 500,
            memory_request_bytes: 1 << 30,
            pids_limit: 256,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    let text = crate::text::sandbox(&sandbox);
    assert!(
        text.contains(
            "cpu 2000m, memory 4 GiB, cpu request 500m, memory request 1 GiB, pids 256\n"
        ),
        "{text}"
    );
    assert!(!text.contains("512 MiB"), "{text}");
    sandbox.effective_resources = Default::default();
    let text = crate::text::sandbox(&sandbox);
    assert!(text.contains("cpu 1000m, memory 512 MiB\n"), "{text}");
    assert!(!text.contains("request"), "{text}");
}

#[test]
fn forward_specs() {
    use crate::args::{Forward, forward_spec};
    let spec = |a: &str, l, r| Forward {
        address: a.into(),
        local: l,
        remote: r,
    };
    assert_eq!(forward_spec("8080:80"), Ok(spec("127.0.0.1", 8080, 80)));
    assert_eq!(forward_spec("0:80"), Ok(spec("127.0.0.1", 0, 80)));
    assert_eq!(
        forward_spec("0.0.0.0:8080:80"),
        Ok(spec("0.0.0.0", 8080, 80))
    );
    assert_eq!(forward_spec("[::1]:8080:80"), Ok(spec("::1", 8080, 80)));
    for bad in ["80", "a:80", "8080:0", ":8080:80", "1:2:3:x", "70000:80"] {
        assert!(forward_spec(bad).is_err(), "{bad}");
    }
    assert!(Cli::parse_args(["bruh sandbox", "port-forward"]).is_err());
}

#[test]
fn docker_and_ssh_options() {
    assert!(
        Cli::parse_args([
            "bruh sandbox",
            "create",
            "--name",
            "dev",
            "--docker-storage",
            "1G"
        ])
        .is_err()
    );
    let cli = parse(&[
        "--host",
        "ssh://user@vm-host",
        "--remote-command",
        "~/bin/bruh-sandbox",
        "list",
    ]);
    assert_eq!(cli.host, "ssh://user@vm-host");
    assert_eq!(cli.remote_command, "~/bin/bruh-sandbox");
    if std::env::var_os("BRUH_SANDBOX_REMOTE_COMMAND").is_none() {
        assert_eq!(parse(&["list"]).remote_command, "bruh sandbox");
    }
}

#[test]
fn runtime_flag_is_explicit_and_omission_preserves_the_host_default() {
    for (name, expected) in [
        ("gvisor", crate::args::Runtime::Gvisor),
        ("firecracker", crate::args::Runtime::Firecracker),
    ] {
        let Command::Create(create) =
            parse(&["create", "--name", "dev", "--runtime", name]).command
        else {
            panic!()
        };
        assert_eq!(create.runtime, Some(expected));
    }
    let Command::Create(create) = parse(&["create", "--name", "dev"]).command else {
        panic!()
    };
    assert!(create.runtime.is_none());
    assert!(
        Cli::parse_args([
            "bruh sandbox",
            "create",
            "--name",
            "dev",
            "--runtime",
            "unknown"
        ])
        .is_err()
    );
}

#[test]
fn docker_storage_arguments_and_help_explain_the_persistent_default() {
    for (extra, expected) in [
        (vec![], None),
        (vec!["--docker-storage", "0"], Some(0)),
        (vec!["--docker-storage", "1G"], Some(1 << 30)),
    ] {
        let cli = Cli::parse_args(
            ["bruh sandbox", "create", "--name", "dev", "--docker"]
                .into_iter()
                .chain(extra),
        )
        .unwrap();
        let Command::Create(create) = cli.command else {
            panic!()
        };
        assert!(create.docker);
        assert_eq!(create.docker_storage, expected);
    }
    let help = Cli::parse_args(["bruh sandbox", "create", "--help"])
        .unwrap_err()
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for detail in [
        "0 or omitted",
        "cold starts",
        "crash-consistent",
        "64 MiB",
        "excluded from snapshots",
    ] {
        assert!(help.contains(detail), "{detail}: {help}");
    }
}

#[test]
fn ssh_shell_quoting_keeps_the_payload_literal_locally() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    stub(&bin.join("bruh"), "printf '%s\\0' \"$@\"");
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(paths).unwrap();
    let expanded = dir.path().join("expanded-locally");
    let redirected = dir.path().join("redirected-locally");
    let payload = format!(
        r#"printf "%s\n" "$HOME" "$(touch "{}")"; printf remote > "{}""#,
        expanded.display(),
        redirected.display()
    );
    let source = format!("bruh sandbox --host 'ssh://user@host' exec dev --shell '{payload}'");
    for shell in ["sh", "fish"] {
        let mut command = std::process::Command::new(shell);
        if shell == "fish" {
            command.arg("--no-config");
        }
        let output = match command
            .args(["-c", &source])
            .env("PATH", &path)
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .output()
        {
            // Fish is optional on test machines; POSIX shell coverage is not.
            Err(error) if shell == "fish" && error.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            output => output.unwrap(),
        };
        assert!(
            output.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = String::from_utf8(output.stdout).unwrap();
        let mut arguments = output.split_terminator('\0');
        assert_eq!(arguments.next(), Some("sandbox"), "{shell}");
        let cli = Cli::parse_args(std::iter::once("bruh sandbox").chain(arguments)).unwrap();
        assert_eq!(cli.host, "ssh://user@host");
        let Command::Exec(exec) = cli.command else {
            panic!()
        };
        assert_eq!(exec.sandbox.as_deref(), Some("dev"));
        assert_eq!(exec.shell.as_deref(), Some(payload.as_str()), "{shell}");
        assert!(exec.command.is_empty());
        assert!(
            !expanded.exists(),
            "{shell} ran a sandbox substitution locally"
        );
        assert!(
            !redirected.exists(),
            "{shell} redirected sandbox output locally"
        );
    }
    let help = Cli::parse_args(["bruh sandbox", "exec", "--help"])
        .unwrap_err()
        .to_string();
    assert!(help.contains("--host 'ssh://user@host'"), "{help}");
    assert!(
        help.contains("Single-quote the whole shell command"),
        "{help}"
    );
}

#[test]
fn mount_flags_and_background_reexec_preserve_the_resource_prefix() {
    let cli = parse(&[
        "--host",
        "ssh://vm-host",
        "--remote-command",
        "bruh sandbox",
        "mount",
        "dev:/srv",
        "/mnt/dev",
        "--read-write",
        "--background",
    ]);
    let Command::Mount {
        source,
        mountpoint,
        read_write,
        background,
    } = cli.command
    else {
        panic!()
    };
    assert_eq!(source, "dev:/srv");
    assert_eq!(mountpoint, Path::new("/mnt/dev"));
    assert!(read_write && background);
    let source = crate::mount::Source::parse(&source, false).unwrap();
    let args = crate::mount::background_args(
        true,
        &cli.host,
        None,
        &cli.remote_command,
        &source,
        &mountpoint,
        read_write,
    );
    assert_eq!(
        args,
        [
            "sandbox",
            "--host",
            "ssh://vm-host",
            "--remote-command",
            "bruh sandbox",
            "mount",
            "dev:/srv",
            "/mnt/dev",
            "--read-write"
        ]
        .map(std::ffi::OsString::from)
    );
    assert!(!args.iter().any(|arg| arg == "--background"));
    let guest = crate::mount::Source::parse(":/workspace", true).unwrap();
    assert_eq!(
        crate::mount::background_args(
            false,
            "unused",
            Some("/guest.sock"),
            "unchanged legacy",
            &guest,
            Path::new("/mnt/guest"),
            false
        ),
        [
            "--guest",
            "/guest.sock",
            "mount",
            ":/workspace",
            "/mnt/guest"
        ]
        .map(std::ffi::OsString::from)
    );
    let Command::Mount {
        read_write,
        background,
        ..
    } = parse(&["mount", "dev", "/mnt/dev"]).command
    else {
        panic!()
    };
    assert!(!read_write && !background);
    assert!(matches!(
        parse(&["umount", "/mnt/dev"]).command,
        Command::Umount { .. }
    ));
}

#[test]
fn mount_sources_and_mountinfo() {
    use crate::mount::Source;
    use bruh_sandbox_api::mount::{Mounted, parse_mountinfo};
    let source = |s: Option<&str>, p: &str| Source {
        sandbox: s.map(str::to_string),
        path: p.into(),
    };
    assert_eq!(
        Source::parse("dev", false).unwrap(),
        source(Some("dev"), "/workspace")
    );
    assert_eq!(
        Source::parse("dev:/srv", false).unwrap(),
        source(Some("dev"), "/srv")
    );
    assert_eq!(Source::parse(":/srv", true).unwrap(), source(None, "/srv"));
    assert_eq!(Source::parse("", true).unwrap(), source(None, "/workspace"));
    assert!(Source::parse("dev:rel", false).is_err());
    assert!(Source::parse(":/srv", false).is_err());
    assert!(Source::parse("dev:/srv", true).is_err());

    let info = "36 35 98:0 / /mnt/a\\040b rw,nosuid - fuse.sshfs bruh-sandbox:dev:/workspace rw\n\
                37 35 98:0 / /mnt/c rw - ext4 /dev/sda1 rw\n";
    assert_eq!(
        parse_mountinfo(info, std::path::Path::new("/mnt/a b")),
        Some(Mounted {
            id: 36,
            kind: "fuse.sshfs".into(),
            source: "bruh-sandbox:dev:/workspace".into()
        })
    );
    assert_eq!(
        parse_mountinfo(info, std::path::Path::new("/mnt/c"))
            .unwrap()
            .kind,
        "ext4"
    );
    assert!(parse_mountinfo(info, std::path::Path::new("/mnt/a")).is_none());

    // Ours is FUSE, with the fsname sshfs was given for this source; another
    // file system there is not.
    let ours = |source: &Source, kind_and_fsname: &str| {
        let line = format!("36 35 98:0 / /m rw - {kind_and_fsname} rw");
        crate::mount::ours(&parse_mountinfo(&line, Path::new("/m")).unwrap(), source)
    };
    let dev = Source::parse("dev", false).unwrap();
    assert!(ours(&dev, "fuse.sshfs bruh-sandbox:dev:/workspace"));
    assert!(!ours(&dev, "ext4 bruh-sandbox:dev:/workspace"));
    assert!(!ours(&dev, "fuse.sshfs bruh-sandbox:prod:/workspace"));
    assert!(!ours(&dev, "fuse.sshfs bruh-sandbox:dev:/srv"));
    assert!(ours(
        &Source::parse("a,b:/srv", false).unwrap(),
        "fuse.sshfs bruh-sandbox:a_b:/srv"
    ));
    let guest = Source::parse("", true).unwrap();
    assert!(ours(&guest, "fuse.sshfs bruh-sandbox:guest:/workspace"));

    // A foreground mount says it is there, unless `--background` started it
    // (which says so itself, with the PID).
    assert_eq!(
        crate::mount::announcement(&dev, Path::new("/m"), false, false).as_deref(),
        Some(
            "bruh sandbox: mounted dev:/workspace at /m read-only; \
             Ctrl-C or `bruh sandbox umount /m` ends it\n"
        )
    );
    assert_eq!(
        crate::mount::announcement(&dev, Path::new("/m"), true, true),
        None
    );
}

#[test]
fn sshfs_arguments() {
    let args = bruh_sandbox_api::mount::sshfs_args(
        "bruh-sandbox:dev,x:/workspace",
        "/workspace",
        std::path::Path::new("/mnt/w"),
        true,
    );
    let args: Vec<_> = args
        .iter()
        .map(|a| a.to_str().unwrap().to_string())
        .collect();
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    assert_eq!(
        args,
        [
            "-f".to_string(),
            "-o".into(),
            format!(
                "passive,contain_symlinks,nodev,nosuid,noexec,default_permissions,dir_cache=no,\
                 entry_timeout=0,attr_timeout=0,negative_timeout=0,uid={uid},gid={gid},\
                 fsname=bruh-sandbox:dev_x:/workspace,ro"
            ),
            "sandbox:/workspace".into(),
            "/mnt/w".into(),
        ]
    );
    let spec = bruh_sandbox_api::mount::sftp_server("/it's", false);
    assert!(
        spec.shell
            .contains("exec /usr/lib/openssh/sftp-server -d '/it'\\''s';"),
        "{}",
        spec.shell
    );
    assert!(!spec.shell.contains(" -R"));
}

/// The SFTP server script, run here with this machine's servers (if any)
/// swapped for stand-ins: the first fixed path there, else `sftp-server` on
/// `PATH`, else exit 127 saying what it looked for.
#[test]
fn the_sftp_server_script_finds_a_server() {
    use bruh_sandbox_api::mount::{SFTP_SERVERS, sftp_server};
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    stub(&bin.join("sftp-server"), "echo \"on PATH: $*\"");
    stub(&dir.join("fixed"), "echo \"fixed: $*\"");
    let spec = sftp_server("/it's", true);
    // Fixed path `present` is the stand-in; the others are missing.
    let script = |present: Option<usize>| {
        SFTP_SERVERS
            .iter()
            .enumerate()
            .fold(spec.shell.clone(), |shell, (i, server)| {
                let path = if present == Some(i) {
                    dir.join("fixed")
                } else {
                    dir.join(format!("missing{i}"))
                };
                shell.replace(server, path.to_str().unwrap())
            })
    };
    let run = |shell: &str, path: &Path| {
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", shell])
            .env("PATH", path)
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    for (i, server) in SFTP_SERVERS.iter().enumerate() {
        assert_eq!(
            run(&script(Some(i)), &bin),
            (Some(0), "fixed: -d /it's -R\n".into(), String::new()),
            "{server}"
        );
    }
    assert_eq!(
        run(&script(None), &bin),
        (Some(0), "on PATH: -d /it's -R\n".into(), String::new())
    );
    let (code, stdout, stderr) = run(&script(None), Path::new("/nonexistent"));
    assert_eq!((code, stdout.as_str()), (Some(127), ""));
    assert!(
        stderr.starts_with("no SFTP server in the image") && stderr.contains("sftp-server on PATH"),
        "{stderr}"
    );
}

#[test]
fn mountpoints_are_prepared_safely() {
    use bruh_sandbox_api::mount::prepare_directory;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    // Missing: created, private.
    let fresh = base.join("fresh");
    assert_eq!(prepare_directory(&fresh).unwrap(), fresh);
    assert_eq!(
        std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // Not empty, relative, symlinked, world-writable: refused.
    std::fs::write(fresh.join("f"), "x").unwrap();
    assert!(
        prepare_directory(&fresh)
            .unwrap_err()
            .to_string()
            .contains("empty")
    );
    let refusal = |path: &Path| prepare_directory(path).unwrap_err().to_string();
    let relative = Path::new("bruh-sandbox-test-relative-mountpoint");
    assert!(refusal(relative).contains("absolute"));
    assert!(!relative.exists());
    std::os::unix::fs::symlink(&base, base.join("link")).unwrap();
    assert!(refusal(&base.join("link")).contains("not a symlink"));
    // Refused before anything is made through the link.
    assert!(refusal(&base.join("link").join("x")).contains("canonical"));
    assert!(!base.join("x").exists());
    let open = base.join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(refusal(&open).contains("group/world writable"));
}

/// `mount dev ./mnt`: a relative mount point is in the working directory,
/// whose path is made canonical first.
#[test]
fn relative_mountpoints_are_prepared_in_the_working_directory() {
    use crate::mount::prepare_in;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    assert_eq!(
        prepare_in(Path::new("./mnt"), || Ok(base.clone())).unwrap(),
        base.join("mnt")
    );
    assert!(base.join("mnt").is_dir());
    std::os::unix::fs::symlink(&base, base.join("link")).unwrap();
    assert_eq!(
        prepare_in(Path::new("other"), || Ok(base.join("link"))).unwrap(),
        base.join("other")
    );
    let no_cwd = || panic!("needs no working directory");
    assert_eq!(
        prepare_in(&base.join("absolute"), no_cwd).unwrap(),
        base.join("absolute")
    );
    assert!(
        prepare_in(Path::new(".."), || Ok(base.clone()))
            .unwrap_err()
            .to_string()
            .contains("names no directory")
    );
}

/// `--background` shows what the mount says while it comes up, and stops a
/// mount that is late.
#[tokio::test]
async fn background_mounts_show_their_messages_and_are_stopped_when_late() {
    use crate::mount::{Startup, watch};
    use std::os::unix::process::ExitStatusExt;
    // `tail -f /dev/null` stands in for a mount that never comes up.
    let command = |script: &str| {
        tokio::process::Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let limit = Duration::from_secs(30);
    // Shown while it still runs: here the deadline is its message showing.
    let mut child = command("echo 'read: Connection reset by peer' >&2; exec tail -f /dev/null");
    let out = Shared::default();
    let shown = {
        let out = out.clone();
        async move {
            while !out.text().contains("Connection reset") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    let mut writer = out.clone();
    let startup = watch(&mut child, std::future::pending(), shown, &mut writer);
    let startup = tokio::time::timeout(limit, startup).await.unwrap().unwrap();
    assert_eq!(startup, Startup::TimedOut { said: true });
    // At the deadline it was killed and reaped.
    let status = child.try_wait().unwrap().expect("reaped");
    assert_eq!(status.signal(), Some(libc::SIGKILL));

    // Ending first is an error; what it said last is shown.
    let mut child = command("echo 'no SFTP server in the image' >&2; exit 3");
    let out = Shared::default();
    let mut writer = out.clone();
    let ended = watch(
        &mut child,
        std::future::pending(),
        std::future::pending(),
        &mut writer,
    );
    let error = tokio::time::timeout(limit, ended)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("ended before it was ready (exit status: 3)"),
        "{error}"
    );
    assert_eq!(out.text(), "no SFTP server in the image\n");

    // Ready: it keeps running, detached.
    let mut child = command("exec tail -f /dev/null");
    let mut writer = Shared::default();
    let ready = watch(
        &mut child,
        std::future::ready(()),
        std::future::pending(),
        &mut writer,
    );
    let startup = tokio::time::timeout(limit, ready).await.unwrap().unwrap();
    assert_eq!(startup, Startup::Ready);
    assert!(child.try_wait().unwrap().is_none());
}

/// Ctrl-C on a mount that will not unmount says so and stops sshfs, whose
/// exit detaches the mount lazily; it is never swallowed.
#[tokio::test]
async fn ctrl_c_on_a_mount_that_will_not_unmount_stops_sshfs() {
    use crate::mount::stop;
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let sshfs = || {
        tokio::process::Command::new("tail")
            .args(["-f", "/dev/null"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let limit = Duration::from_secs(30);
    // Nothing is mounted at `dir`, so the unmount fails as a busy one does.
    let mut child = sshfs();
    let mut out = Vec::new();
    assert!(stop(dir.path(), true, child.id(), &mut out).await);
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.starts_with(&format!(
            "bruh sandbox: cannot unmount {} (",
            dir.path().display()
        )) && text.ends_with("; stopping sshfs, which detaches it lazily\n"),
        "{text}"
    );
    let status = tokio::time::timeout(limit, child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGTERM));
    // Before the mount is there, sshfs is just stopped.
    let mut child = sshfs();
    let mut out = Vec::new();
    assert!(stop(dir.path(), false, child.id(), &mut out).await);
    assert!(out.is_empty());
    let status = tokio::time::timeout(limit, child.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGTERM));
}

/// sshfs leads a process group of its own, so a terminal's Ctrl-C reaches
/// only `bruh sandbox`, which unmounts.
#[tokio::test]
async fn sshfs_leads_a_process_group_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    stub(&dir.path().join("sshfs"), "exec tail -f /dev/null");
    let mut command = bruh_sandbox_api::mount::sshfs_command(
        "bruh-sandbox:dev:/workspace",
        "/workspace",
        Path::new("/m"),
        true,
    );
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let mut child = command.env("PATH", path).spawn().unwrap();
    let pid = libc::pid_t::try_from(child.id().unwrap()).unwrap();
    assert_eq!(unsafe { libc::getpgid(pid) }, pid);
    assert_ne!(pid, unsafe { libc::getpgid(0) });
    child.kill().await.unwrap();
}

#[test]
fn guest_exec_takes_the_command_line_verbatim() {
    let command = |args: &[&str]| match parse(args).command {
        Command::Exec(exec) => (
            exec.sandbox
                .into_iter()
                .chain(exec.command)
                .collect::<Vec<_>>(),
            exec.interactive,
            exec.tty,
            exec.env,
        ),
        _ => panic!(),
    };
    // Without `--`, nothing after the command's first word is exec's.
    let (argv, interactive, tty, env) = command(&[
        "--guest", "/g", "exec", "grep", "-i", "foo", "-e", "x", "--json",
    ]);
    assert_eq!(argv, ["grep", "-i", "foo", "-e", "x", "--json"]);
    assert!(!interactive && !tty && env.is_empty());
    assert_eq!(
        command(&["--guest", "/g", "exec", "ls", "-t"]).0,
        ["ls", "-t"]
    );
    // exec's own options before it still count, with their values.
    let (argv, interactive, tty, env) = command(&[
        "exec", "--guest", "/g", "-it", "-e", "A=1", "--cwd", "/tmp", "-eB=2", "grep", "-i",
    ]);
    assert_eq!(argv, ["grep", "-i"]);
    assert!(interactive && tty);
    assert_eq!(env.len(), 2);
    // An attached value ending in `e` takes no next word.
    for attached in ["-eDEBUG=true", "-e=K=true", "-ieMODE=none"] {
        let (argv, interactive, _, env) =
            command(&["--guest", "/g", "exec", attached, "grep", "-i", "foo"]);
        assert_eq!(argv, ["grep", "-i", "foo"], "{attached}");
        assert_eq!(interactive, attached == "-ieMODE=none", "{attached}");
        assert_eq!(env.len(), 1, "{attached}");
    }
    // An explicit `--` and host mode are unchanged.
    assert_eq!(
        command(&["--guest", "/g", "exec", "-i", "--", "cat", "-n"]).0,
        ["cat", "-n"]
    );
    let (argv, interactive, ..) = command(&["exec", "dev", "-i", "--", "cat"]);
    assert_eq!(argv, ["dev", "cat"]);
    assert!(interactive);
    assert!(
        Cli::parse_args([
            "bruh sandbox",
            "--guest",
            "/g",
            "exec",
            "ls",
            "--shell",
            "x"
        ])
        .is_ok()
    );
}

#[test]
fn key_value_errors_quote_the_argument() {
    assert_eq!(
        crate::args::key_value("=foo"),
        Err("empty key in \"=foo\"".into())
    );
    assert_eq!(
        crate::args::key_value("foo"),
        Err("expected K=V, got \"foo\"".into())
    );
}

#[tokio::test]
async fn dial_relays_both_ways_and_ends_with_the_host() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (ours, mut host) = tokio::net::UnixStream::pair().unwrap();
    // The "host" echoes until our half-close, then says bye and closes.
    let server = tokio::spawn(async move {
        let mut got = vec![];
        host.read_to_end(&mut got).await.unwrap();
        host.write_all(&got).await.unwrap();
        host.write_all(b" bye").await.unwrap();
    });
    let mut stdin = std::io::Cursor::new(b"hello".to_vec());
    let mut stdout = vec![];
    crate::dial::relay(ours, &mut stdin, &mut stdout)
        .await
        .unwrap();
    server.await.unwrap();
    assert_eq!(stdout, b"hello bye");

    // A host that closes first ends the relay though stdin stays open.
    let (ours, host) = tokio::net::UnixStream::pair().unwrap();
    drop(host);
    let (_keep, mut open_stdin) = tokio::io::duplex(16);
    let mut stdout = vec![];
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        crate::dial::relay(ours, &mut open_stdin, &mut stdout),
    )
    .await
    .unwrap()
    .unwrap();
}
