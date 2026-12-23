use super::*;

#[test]
fn sigkill_is_named_as_a_signal_and_as_a_shell_status() {
    assert_eq!(ending(None, Some(libc::SIGKILL), 0), "killed by SIGKILL");
    assert_eq!(ending(Some(137), None, 0), "exit 137, killed by SIGKILL");
    assert_eq!(ending(None, Some(libc::SIGSEGV), 0), "killed by SIGSEGV");
    assert_eq!(ending(Some(3), None, 0), "exit 3");
}

#[test]
fn oom_kills_while_it_ran_say_it_likely_ran_out_of_memory() {
    assert_eq!(
        ending(None, Some(libc::SIGKILL), 1),
        "killed by SIGKILL; likely out of memory: the kernel's OOM killer killed 1 process \
         while it ran"
    );
    assert_eq!(
        ending(Some(2), None, 3),
        "exit 2; likely out of memory: the kernel's OOM killer killed 3 processes while it ran"
    );
}

#[test]
fn no_count_means_no_kills() {
    assert_eq!(kills_since(None), 0);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::super::super::isolate;
    use std::process::Stdio;

    fn own_score() -> String {
        std::fs::read_to_string("/proc/self/oom_score_adj")
            .unwrap()
            .trim()
            .to_owned()
    }

    /// The child sets its score before it executes, and what it starts
    /// inherits it; bruh's own is left alone.
    #[tokio::test]
    async fn an_isolated_child_and_its_descendants_are_the_oom_killers_first_choice() {
        let before = own_score();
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

    fn own_cgroup_is_root() -> bool {
        std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|c| c.trim() == "0::/")
    }

    async fn bash(command: &str) -> crate::tool::Done {
        let (_dir, ctx) = crate::tools::test_support::fixture();
        match crate::tool::Tool::run(
            &crate::tools::Bash::default(),
            serde_json::json!({ "command": command }),
            &ctx,
        )
        .await
        {
            crate::tool::ToolOut::Done(done) => done,
            crate::tool::ToolOut::Deferred(work) => work.await,
        }
    }

    /// A `bash` command, under its supervisor, and what it starts.
    #[tokio::test]
    async fn a_bash_command_is_the_oom_killers_first_choice() {
        let out = bash("cat /proc/self/oom_score_adj; (cat /proc/self/oom_score_adj)").await;
        assert_eq!(out.text, "1000\n1000\n");
    }

    const HELPER: &str = "BRUH_TEST_OOM_HELPER";
    const LIMIT: &str = "MemoryMax=192M";

    /// In a cgroup with a memory limit — a systemd user scope, which needs no
    /// root — a command that allocates past the limit is killed, this process
    /// (standing in for bruh) survives, and the result says it likely ran out
    /// of memory. Skipped where no user systemd can make such a scope (CI
    /// containers).
    #[tokio::test]
    async fn out_of_memory_in_a_limited_cgroup_kills_the_command_not_bruh() {
        if std::env::var_os(HELPER).is_some() {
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
        if !scope(&["true"]).is_ok_and(|out| out.status.success()) {
            eprintln!("skipped: no user systemd scope with a memory limit here");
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
