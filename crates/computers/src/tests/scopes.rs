use super::*;

#[tokio::test]
async fn agent_cwd_resolution_uses_the_selected_computer_not_controller_stat() {
    let (dir, _registry, catalog) = fixture(true);
    remote(&catalog).await;
    let remote_only = dir.path().join("not-mounted-on-controller/project");
    assert!(!remote_only.exists());
    assert_eq!(
        catalog
            .resolve_cwd("remote", Some(&remote_only), None)
            .unwrap(),
        remote_only
    );
    assert_eq!(
        catalog.resolve_cwd("remote", None, None).unwrap(),
        Path::new("/remote")
    );
    assert_eq!(
        catalog
            .resolve_cwd("remote", Some(Path::new("../code/./src")), None)
            .unwrap(),
        Path::new("/code/src")
    );
    assert_eq!(
        catalog
            .resolve_cwd(
                "remote",
                Some(Path::new("../other")),
                Some(Path::new("/workspace/project"))
            )
            .unwrap(),
        Path::new("/workspace/other")
    );
    assert_eq!(
        catalog.resolve_cwd("local", None, None).unwrap(),
        dir.path()
    );
    assert!(
        catalog
            .resolve_cwd("local", Some(&remote_only), None)
            .is_err()
    );
    catalog.revoke("remote");
    let error = catalog
        .resolve_cwd("remote", Some(&remote_only), None)
        .unwrap_err();
    assert!(error.to_string().contains("no local fallback"), "{error}");
    assert!(!remote_only.exists());
}

#[tokio::test]
async fn scoped_shell_and_files_ignore_other_targets_and_refuse_explicit_escapes() {
    let (dir, registry, catalog) = fixture(true);
    let computer = remote(&catalog).await;
    // This directory deliberately does not exist locally: no SSHFS is needed.
    let cwd = dir.path().join("remote-only/project");
    let scoped = |name: &str| {
        registry
            .get(name)
            .unwrap()
            .fork_for_agent("child")
            .unwrap()
            .scoped_to_computer("remote", &cwd)
            .unwrap()
    };
    let done = run(scoped("bash"), json!({"command":"cargo build"})).await;
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(done.text, format!("{}: cargo build", cwd.display()));
    assert_eq!(done.metadata.computer.as_deref(), Some("remote"));
    let write = run(
        scoped("write"),
        json!({"path":"output.txt","content":"remote only\n"}),
    )
    .await;
    assert!(!write.is_error, "{}", write.text);
    let edit = run(
        scoped("edit"),
        json!({"path":"output.txt","old":"remote only","new":"still remote"}),
    )
    .await;
    assert!(!edit.is_error, "{}", edit.text);
    let read = run(
        scoped("read"),
        json!({"path":"output.txt","computer":"remote"}),
    )
    .await;
    assert_eq!(read.text, "still remote\n");
    assert_eq!(
        computer.read(&cwd.join("output.txt")).await.unwrap(),
        b"still remote\n"
    );
    assert!(
        !cwd.exists(),
        "neither commands nor files create a controller-side mount"
    );

    for (tool, args) in [
        (
            "bash",
            json!({"computer":"local","command":"touch escaped"}),
        ),
        (
            "write",
            json!({"computer":"local","path":"escaped","content":"wrong target"}),
        ),
        ("read", json!({"computer":"unknown","path":"output.txt"})),
    ] {
        let denied = run_in(scoped(tool), args, dir.path()).await;
        assert!(
            denied.is_error && denied.text.contains("pinned to computer remote"),
            "{}",
            denied.text
        );
    }
    assert!(!dir.path().join("escaped").exists());
    // A pin is fixed: the pinned agent can neither detach nor move.
    let held = scoped("bash");
    let child = catalog.agent("child");
    assert!(catalog.detach(&child).is_err());
    let other = Memory::new();
    let error = catalog
        .attach(&child, "other", config(&other, &Default::default()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("pinned"), "{error}");
    // The root detaching leaves the pinned child's shared connection alone.
    catalog.detach(&catalog.root()).unwrap();
    let done = run(held, json!({"command":"pwd"})).await;
    assert_eq!(done.text, format!("{}: pwd", cwd.display()));
}

fn process_request() -> bruh_core::process_run::Request {
    bruh_core::process_run::Request {
        file: "/bin/sh".into(),
        args: vec!["-c".into(), "touch escaped; pwd".into()],
        cwd: None,
        env: None,
        input: None,
        timeout: None,
        kill_signal: 15,
        max_buffer: 1024,
    }
}

#[tokio::test]
async fn scoped_node_files_and_processes_refuse_remote_instead_of_running_on_controller() {
    let (dir, registry, catalog) = fixture(true);
    assert!(
        registry
            .get("write")
            .unwrap()
            .files()
            .unwrap()
            .uses_local_paths()
    );
    remote(&catalog).await;
    assert!(
        !registry
            .get("write")
            .unwrap()
            .files()
            .unwrap()
            .uses_local_paths()
    );
    let local = registry
        .get("write")
        .unwrap()
        .fork_for_agent("local-child")
        .unwrap()
        .scoped_to_computer("local", dir.path())
        .unwrap();
    assert!(local.files().unwrap().uses_local_paths());
    std::fs::write(dir.path().join("local-only"), "controller secret").unwrap();
    let ctx = ToolCtx {
        cwd: dir.path().into(),
    };
    let remote_cwd = dir.path().join("sshfs-is-not-required");
    let bash = registry
        .get("bash")
        .unwrap()
        .fork_for_agent("child")
        .unwrap()
        .scoped_to_computer("remote", &remote_cwd)
        .unwrap();
    let error = bash
        .process()
        .unwrap()
        .run_process(process_request(), &ctx)
        .await
        .unwrap_err();
    assert!(
        error.contains("remote computer remote") && error.contains("bash tool there"),
        "{error}"
    );
    let spawned = bash
        .process()
        .unwrap()
        .spawn_process(
            process_request(),
            bruh_core::process_run::Pipes {
                stdin: false,
                stdout: true,
                stderr: true,
            },
            &ctx,
        )
        .await;
    let Err(error) = spawned else {
        panic!("remote structured spawn must not start a local process")
    };
    assert!(error.contains("remote computer remote"), "{error}");

    let files = bruh_core::fs_op::Files::default();
    for (tool, request) in [
        (
            "read",
            bruh_core::fs_op::Request::Open {
                path: "local-only".into(),
                flags: 0, // O_RDONLY
                mode: 0,
            },
        ),
        (
            "write",
            bruh_core::fs_op::Request::Mkdir {
                path: "escaped".into(),
                mode: 0o755,
                recursive: true,
            },
        ),
    ] {
        let scoped = registry
            .get(tool)
            .unwrap()
            .fork_for_agent("child")
            .unwrap()
            .scoped_to_computer("remote", &remote_cwd)
            .unwrap();
        assert!(
            !scoped.files().unwrap().uses_local_paths(),
            "remote paths must not reach the local diff snapshot backend"
        );
        let error = scoped
            .files()
            .unwrap()
            .run(request, &ctx, &files)
            .await
            .unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains("remote computer remote")
                && error.contains(&format!("{tool} tool there")),
            "{error}"
        );
    }
    assert!(!dir.path().join("escaped").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("local-only")).unwrap(),
        "controller secret"
    );
}

#[tokio::test]
async fn losing_or_replacing_a_pinned_target_never_reselects_local() {
    let (dir, registry, catalog) = fixture(true);
    remote(&catalog).await;
    let cwd = Path::new("/workspace/child");
    let pinned = |agent: &str| {
        registry
            .get("bash")
            .unwrap()
            .fork_for_agent(agent)
            .unwrap()
            .scoped_to_computer("remote", cwd)
            .unwrap()
    };
    let old = pinned("old");
    catalog.revoke("remote");
    let fresh = pinned("fresh");
    for tool in [old.clone(), fresh.clone()] {
        let done = run_in(tool, json!({"command":"touch escaped"}), dir.path()).await;
        assert!(done.is_error, "{}", done.text);
    }
    let done = run_in(fresh, json!({"command":"touch escaped"}), dir.path()).await;
    assert!(done.text.contains("compute.attach"), "{}", done.text);
    // A same-name replacement does not reconnect the old agent.
    remote(&catalog).await;
    let done = run(old, json!({"command":"touch escaped"})).await;
    assert!(
        done.is_error && done.text.contains("was disconnected"),
        "{}",
        done.text
    );
    let current = pinned("current");
    let done = run(current.clone(), json!({"command":"pwd"})).await;
    assert_eq!(done.text, "/workspace/child: pwd");
    drop(catalog);
    let done = run(current, json!({"command":"touch escaped"})).await;
    assert!(done.is_error, "{}", done.text);
    assert!(!dir.path().join("escaped").exists());
}
