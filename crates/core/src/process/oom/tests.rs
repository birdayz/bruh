use super::*;

#[test]
fn no_count_means_no_kills() {
    assert_eq!(kills_since(None), 0);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::super::super::isolate;
    use std::process::Stdio;

    fn own_score() -> i32 {
        std::fs::read_to_string("/proc/self/oom_score_adj")
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// This test process's score, lowered below the children's once for all
    /// the tests in it (they run concurrently), so that a child reading 1000
    /// was raised rather than inherited it. `None`: it cannot be, and the test
    /// is skipped.
    fn lowered_for_test() -> Option<i32> {
        static LOWERED: std::sync::LazyLock<Option<i32>> = std::sync::LazyLock::new(|| {
            // First the one-time lowering any spawn does, so that it
            // cannot overwrite this one afterwards.
            super::super::below_children();
            super::super::lower_own_score(900)
        });
        if LOWERED.is_none() {
            eprintln!("skipped: this process cannot lower its oom_score_adj below 1000");
        }
        *LOWERED
    }

    /// The child sets its score before it executes, and what it starts
    /// inherits it; bruh's own is left alone.
    #[tokio::test]
    async fn an_isolated_child_and_its_descendants_are_the_oom_killers_first_choice() {
        let Some(before) = lowered_for_test() else {
            return;
        };
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("cat /proc/self/oom_score_adj; sh -c 'cat /proc/self/oom_score_adj'")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        isolate(&mut cmd);
        let out = cmd.output().await.unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "1000\n1000\n");
        assert_eq!(own_score(), before);
    }

    #[test]
    fn the_count_is_read_from_this_machines_cgroup() {
        // A count where cgroups with a memory controller are mounted, as on
        // any systemd machine; nothing to check where they are not.
        if std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
            && std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|c| c.starts_with("0::/"))
            && std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers")
                .is_ok_and(|c| c.split_whitespace().any(|c| c == "memory"))
        {
            let kills = super::super::kills();
            assert!(kills.is_some() || own_cgroup_is_root(), "{kills:?}");
        }
    }

    /// The three places the count is found: the own cgroup (v2), the memory
    /// controller's own cgroup (v1), and the mount's root when the own path is
    /// not mounted (a container without a cgroup namespace).
    #[test]
    fn the_count_is_found_in_v2_v1_and_at_the_mounts_root() {
        use super::super::linux::kills_in;
        let root = tempfile::tempdir().unwrap();
        let file = |path: &str, text: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        file(
            "a.slice/x.scope/memory.events",
            "low 0\noom 4\noom_kill 3\n",
        );
        assert_eq!(kills_in(root.path(), "0::/a.slice/x.scope\n"), Some(3));

        file(
            "memory/user/y/memory.oom_control",
            "oom_kill_disable 0\nunder_oom 0\noom_kill 7\n",
        );
        assert_eq!(
            kills_in(
                root.path(),
                "12:pids:/user/y\n4:memory:/user/y\n0::/user/y\n"
            ),
            Some(7)
        );

        file("memory.events", "oom 1\noom_kill 5\n");
        assert_eq!(kills_in(root.path(), "0::/not/mounted\n"), Some(5));
        assert_eq!(kills_in(root.path(), "3:cpu:/z\n"), None);
    }

    /// A bruh started by a bruh command inherits 1000, its children's score;
    /// before its first child it goes to 500: below them, above the outer
    /// bruh (which keeps its own, at most 500 on an ordinary machine).
    #[tokio::test]
    async fn a_bruh_started_at_the_childrens_score_lowers_its_own() {
        if !super::super::at_childrens_score(
            "process::oom::tests::linux::a_bruh_started_at_the_childrens_score_lowers_its_own",
        ) {
            return;
        }
        assert_eq!(own_score(), 1000);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("cat /proc/self/oom_score_adj")
            .stdout(Stdio::piped());
        isolate(&mut cmd);
        let out = cmd.output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "1000\n");
        assert_eq!(own_score(), super::super::linux::NESTED_SCORE);
    }

    /// A bruh not at its children's score, as every top-level one, keeps the
    /// score it was given when it starts children.
    #[tokio::test]
    async fn a_bruh_below_the_childrens_score_keeps_its_own() {
        if !super::super::linux::starting_at(
            "600",
            "process::oom::tests::linux::a_bruh_below_the_childrens_score_keeps_its_own",
        ) {
            return;
        }
        assert_eq!(own_score(), 600);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("cat /proc/self/oom_score_adj")
            .stdout(Stdio::piped());
        isolate(&mut cmd);
        let out = cmd.output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "1000\n");
        assert_eq!(own_score(), 600);
    }

    fn own_cgroup_is_root() -> bool {
        std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|c| c.trim() == "0::/")
    }

    async fn bash(command: &str) -> crate::tool::Done {
        bash_with(serde_json::json!({ "command": command })).await
    }

    async fn bash_with(args: serde_json::Value) -> crate::tool::Done {
        let (_dir, ctx) = crate::tools::test_support::fixture();
        match crate::tool::Tool::run(&crate::tools::Bash::default(), args, &ctx).await {
            crate::tool::ToolOut::Done(done) => done,
            crate::tool::ToolOut::Deferred(work) => work.await,
        }
    }

    /// A `bash` command, under its supervisor, and what it starts.
    #[tokio::test]
    async fn a_bash_command_is_the_oom_killers_first_choice() {
        if lowered_for_test().is_none() {
            return;
        }
        let out = bash("cat /proc/self/oom_score_adj; (cat /proc/self/oom_score_adj)").await;
        assert_eq!(out.text, "1000\n1000\n");
    }

    /// A detached launch has no supervisor: the score is set before exec.
    #[tokio::test]
    async fn a_detached_bash_command_is_the_oom_killers_first_choice() {
        if lowered_for_test().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("score");
        let out = bash_with(serde_json::json!({
            "command": format!("cat /proc/self/oom_score_adj > '{}.tmp' && mv '{0}.tmp' '{0}'", file.display()),
            "detach": true,
        }))
        .await;
        assert!(!out.is_error, "{}", out.text);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !file.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the command never wrote its score"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "1000\n");
    }

    const HELPER: &str = "BRUH_TEST_OOM_HELPER";
    const LIMIT: &str = "MemoryMax=192M";
    /// The highest score the helper may have; see the outer test.
    const HELPER_SCORE: i32 = 500;

    /// In a cgroup with a memory limit — a systemd user scope, which needs no
    /// root — a command that allocates past the limit is killed, this process
    /// (standing in for bruh) survives, and the result says it likely ran out
    /// of memory. Skipped where no user systemd can make such a scope (CI
    /// containers).
    #[tokio::test]
    async fn out_of_memory_in_a_limited_cgroup_kills_the_command_not_bruh() {
        if std::env::var_os(HELPER).is_some() {
            // Inherited from the outer test, which lowered its own: a helper
            // at 1000 like its command would be picked for its size.
            let own = own_score();
            assert!(own <= HELPER_SCORE, "{own}");
            // bruh is the larger process here: without the children's
            // score the killer would pick this one.
            let ballast = std::hint::black_box(vec![1u8; 100 << 20]);
            // A shell holding ever more in one variable, past the limit.
            let out = bash("x=$(head -c 1000000000 /dev/zero | tr '\\0' x); echo survived").await;
            assert!(out.is_error, "{}", out.text);
            // bash's `Killed` line quotes the command, `echo survived` included.
            assert!(
                !out.text.lines().any(|line| line == "survived"),
                "{:?}",
                out.text
            );
            assert!(
                out.text.contains("killed by SIGKILL; likely out of memory"),
                "{}",
                out.text
            );
            assert_eq!(std::hint::black_box(ballast)[100 << 19], 1);
            return;
        }
        let scope = |args: &[&str]| {
            std::process::Command::new("systemd-run")
                .args([
                    "--user",
                    "--scope",
                    "--quiet",
                    "-p",
                    LIMIT,
                    "-p",
                    "MemorySwapMax=0",
                ])
                // systemd's default stops the whole unit after an OOM kill
                // in it, which is not the kernel's choice being tested.
                .args(["-p", "OOMPolicy=continue"])
                .args(args)
                .env(HELPER, "1")
                .stdin(Stdio::null())
                .output()
        };
        // The helper inherits this score. Lowered further than the other
        // tests need: with 100 MB of ballast in a 192 MB limit, a helper above
        // about 800 outscores its command.
        if super::super::lower_own_score(HELPER_SCORE).is_none() {
            eprintln!("skipped: this process cannot lower its oom_score_adj to {HELPER_SCORE}");
            return;
        }
        // A scope that starts but does not enforce the limit (no memory
        // controller delegated to the user's manager) would let the command
        // take a gigabyte and fail rather than skip.
        let enforced = scope(&[
            "sh",
            "-c",
            "cat \"/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)/memory.max\"",
        ])
        .is_ok_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "201326592"
        });
        if !enforced {
            eprintln!("skipped: no user systemd scope with an enforced memory limit here");
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let output = scope(&[
            exe.to_str().unwrap(),
            "--exact",
            "process::oom::tests::linux::out_of_memory_in_a_limited_cgroup_kills_the_command_not_bruh",
            "--test-threads=1",
            "--nocapture",
        ])
        .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{:?}\n{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
