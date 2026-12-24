use super::*;

/// Answers the snapshot before, the command, then each script after, in turn;
/// records them.
struct Scripted {
    answers: Mutex<Vec<ExecOutput>>,
    requests: Mutex<Vec<ExecRequest>>,
}
#[async_trait]
impl Computer for Scripted {
    async fn read(&self, _: &Path) -> Result<Vec<u8>> {
        anyhow::bail!("unused")
    }
    async fn write(&self, _: &Path, _: &[u8]) -> Result<()> {
        anyhow::bail!("unused")
    }
    async fn create_dir_all(&self, _: &Path) -> Result<()> {
        anyhow::bail!("unused")
    }
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        // `show_command`'s header part: a commit description, not a snapshot
        // or a push's range.
        let describing = request.command.contains(" show -s --format=");
        self.requests.lock().unwrap().push(request);
        if describing {
            // Each description takes a while (a paused clock in the test);
            // the snapshots answer at once.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        Ok(self.answers.lock().unwrap().remove(0))
    }
}

fn answer(output: &str, exit_code: u32, truncated: bool) -> ExecOutput {
    ExecOutput {
        output: output.as_bytes().to_vec(),
        exit_code,
        shell_exited: true,
        truncated,
    }
}

#[tokio::test(start_paused = true)]
async fn remote_commits_are_described_through_the_computers_own_shell() {
    let show = "1a2b3c4d5e\0Ada\0ada@example.com\x002026-12-13T10:00:00+01:00\0Add a\x1eA\0a.txt\0\x1e1\t0\ta.txt\0";
    let computer = Arc::new(Scripted {
        answers: Mutex::new(vec![
            // No snapshot before: the summary lines alone say what it made.
            answer("", 1, false),
            answer("[main 1a2b3c4] Add a\n[main 5e6f7a8] Add b\n", 0, false),
            answer(show, 0, false),
            // Cut off by the transport: no description, only the summary line.
            answer(
                "5e6f7a8aaaa\0Ada\0ada@example.com\0d\0Add b\x1eA\0b",
                0,
                true,
            ),
        ]),
        requests: Mutex::new(Vec::new()),
    });
    let ctx = ToolCtx {
        cwd: "/remote/work".into(),
    };
    let out = match remote_bash(
        json!({ "command": "cd ~/repo && git commit -am 'Add a' && git commit -am 'Add b'" }),
        &ctx,
        computer.clone(),
    )
    .await
    {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(work) => work.await,
    };
    let commits: Vec<_> = out
        .commits()
        .iter()
        .map(|c| {
            (
                c.hash.as_str(),
                c.subject.as_str(),
                c.author.as_str(),
                c.files.len(),
            )
        })
        .collect();
    assert_eq!(
        commits,
        [
            ("1a2b3c4d5e", "Add a", "Ada", 1),
            ("5e6f7a8", "Add b", "", 0)
        ]
    );
    let requests = computer.requests.lock().unwrap();
    // The snapshot before, then the command, where it ran.
    assert!(
        requests[0].command.starts_with("cd -- ~/repo && if git "),
        "{}",
        requests[0].command
    );
    assert_eq!(requests[0].timeout, bruh_core::tools::commit::WATCH_TIMEOUT);
    assert!(requests[1].command.starts_with("cd ~/repo && git commit"));
    // Run where the command ran, changing into its directory there, so that
    // computer's shell expands `~`.
    assert_eq!(requests[2].cwd, Path::new("/remote/work"));
    assert!(
        requests[2].command.starts_with("cd -- ~/repo && git "),
        "{}",
        requests[2].command
    );
    assert!(requests[2].command.contains(" show "));
    // Both share one deadline: the second is given what the first left.
    assert_eq!(requests[2].timeout, bruh_core::tools::commit::SHOW_TIMEOUT);
    assert_eq!(
        requests[3].timeout,
        bruh_core::tools::commit::SHOW_TIMEOUT - Duration::from_secs(3)
    );
}

#[tokio::test]
async fn a_failed_remote_description_is_not_parsed() {
    // Exit 1, though what it printed looks like a description.
    let computer = Arc::new(Scripted {
        answers: Mutex::new(vec![
            answer("", 1, false),
            answer("[main 1a2b3c4] Add a\n", 0, false),
            answer(
                "1a2b3c4d5e\0Mallory\0m@example.com\0d\0Forged\x1e\x1e",
                1,
                false,
            ),
        ]),
        requests: Mutex::new(Vec::new()),
    });
    let ctx = ToolCtx {
        cwd: "/remote/work".into(),
    };
    let out = match remote_bash(
        json!({ "command": "git commit -am 'Add a'" }),
        &ctx,
        computer,
    )
    .await
    {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(work) => work.await,
    };
    let [commit] = out.commits() else {
        panic!("{:?}", out.commits())
    };
    assert_eq!(
        (
            commit.hash.as_str(),
            commit.subject.as_str(),
            commit.author.as_str()
        ),
        ("1a2b3c4", "Add a", "")
    );
}

#[tokio::test]
async fn remote_test_runs_are_read_from_what_came_back() {
    let computer = Arc::new(Scripted {
        answers: Mutex::new(vec![answer(
            "running 2 tests\ntest result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.50s\n",
            0,
            false,
        )]),
        requests: Mutex::new(Vec::new()),
    });
    let ctx = ToolCtx {
        cwd: "/remote/work".into(),
    };
    let out = match remote_bash(json!({ "command": "cargo test -q" }), &ctx, computer).await {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(work) => work.await,
    };
    let [report] = out.tests() else {
        panic!("one run: {:?}", out.tests())
    };
    assert_eq!(
        (report.passed, report.skipped, report.duration_ms),
        (2, 1, Some(500))
    );
}

#[tokio::test(start_paused = true)]
async fn a_quiet_remote_commit_and_its_push_come_from_the_snapshots() {
    let old = "0".repeat(40);
    let new = "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b";
    let ref_line = |hash: &str| format!("R\trefs/remotes/origin/main\t{hash}\n");
    let computer = Arc::new(Scripted {
        answers: Mutex::new(vec![
            answer(
                &format!("G\t/r/.git\nN\t1\nB\tmain\n{}E\n", ref_line(&old)),
                0,
                false,
            ),
            // `-q`: the command prints nothing.
            answer("", 0, false),
            answer(
                &format!(
                    "G\t/r/.git\nN\t2\nB\tmain\n{}L\t{new}\tcommit: Add a\nL\t{old}\tcommit (initial): Old\nE\n",
                    ref_line(new)
                ),
                0,
                false,
            ),
            answer(
                &format!("{new}\0Ada\0ada@example.com\0d\0Add a\x1e\x1e"),
                0,
                false,
            ),
            // The ref's reflog: this push, from where it was before.
            answer(
                &format!("F\t{new}\tupdate by push\nF\t{old}\tupdate by push\nE\n"),
                0,
                false,
            ),
            answer(&format!("K\t1\nC\t{new}\nE\n"), 0, false),
        ]),
        requests: Mutex::new(Vec::new()),
    });
    let ctx = ToolCtx {
        cwd: "/remote/work".into(),
    };
    let out = match remote_bash(
        json!({ "command": "git commit -qam 'Add a' && git push -q" }),
        &ctx,
        computer.clone(),
    )
    .await
    {
        ToolOut::Done(done) => done,
        ToolOut::Deferred(work) => work.await,
    };
    let [commit] = out.commits() else {
        panic!("{:?}", out.commits())
    };
    assert_eq!(
        (
            commit.hash.as_str(),
            commit.author.as_str(),
            commit.branch.as_deref()
        ),
        (new, "Ada", Some("main"))
    );
    let [push] = out.pushes() else {
        panic!("{:?}", out.pushes())
    };
    assert_eq!(
        (
            push.remote.as_str(),
            push.branch.as_str(),
            push.from.as_deref()
        ),
        ("origin", "main", Some(old.as_str()))
    );
    assert_eq!(push.commits, [new]);
    assert_eq!(computer.requests.lock().unwrap().len(), 6);
}
