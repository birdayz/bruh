//! Session storage, frontend wiring, interpreter and processes, entirely offline.
#![cfg(unix)]

use std::{path::Path, process::Stdio, time::Duration};

use bruh_core::Item;
use serde_json::{Value, json};

async fn run(home: &Path, backend: &str, args: &[&str], source: Option<(&str, &str)>) {
    let fixture = home.join("provider.json");
    let steps = source.map_or_else(Vec::new, |(id, source)| {
        vec![
            json!({"calls":[{"id":id,"name":"script","args":json!({"source":source}).to_string()}]}),
            json!({"text":"scratch exercise finished"}),
        ]
    });
    std::fs::write(&fixture, json!({"steps":steps}).to_string()).unwrap();
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--storage",
            backend,
        ])
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("BRUH_SCRATCH", "/wrong/inherited/scratch")
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .env_remove("BRUH_FIREFOX_PROFILE")
        .current_dir(&project)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if source.is_some() {
        command.args(["-p", "exercise scratchpad"]);
    }
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        command.spawn().unwrap().wait_with_output(),
    )
    .await
    .expect("scratchpad frontend timed out")
    .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn result(journal: &Path, call: &str) -> Value {
    let loaded = bruh_session_store::load(journal).unwrap();
    let (text, error) = loaded
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } if id == call => Some((output, is_error)),
            _ => None,
        })
        .expect("durable scratch result");
    assert!(!error, "{text}");
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn scratch_is_outside_custom_journals_survives_resume_and_is_fresh_on_fork() {
    for backend in ["jsonl", "sqlite-jsonl"] {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("project");
        let journal = project.join("custom.jsonl");
        let source = r#"
            import {self,tools} from 'bruh';
            import {writeFileSync} from 'node:fs';
            import {execFileSync} from 'node:child_process';
            const scratch = (await self.inspect({})).scratchpad;
            if (!scratch || process.env.BRUH_SCRATCH !== scratch) throw new Error('scratch discovery differs');
            writeFileSync(`${scratch}/notes.md`, 'kept across resume');
            return JSON.stringify({
                scratch, cwd: process.cwd(),
                shell: (await tools.bash({command:'printf %s "$BRUH_SCRATCH"'})).stdout,
                child: execFileSync('/bin/sh', ['-c', 'printf %s "$BRUH_SCRATCH"'], {encoding:'utf8'}),
                empty: execFileSync('/bin/sh', ['-c', 'printf %s "${BRUH_SCRATCH-unset}"'], {env:{},encoding:'utf8'})
            });
        "#;
        run(
            home.path(),
            backend,
            &["--session", journal.to_str().unwrap()],
            Some(("initial", source)),
        )
        .await;
        let first = result(&journal, "initial");
        let scratch = Path::new(first["scratch"].as_str().unwrap());
        assert!(scratch.starts_with(home.path().join(".bruh/scratch")));
        assert!(!scratch.starts_with(&project));
        assert_eq!(first["cwd"], project.to_str().unwrap());
        assert_eq!(first["shell"], first["scratch"]);
        assert_eq!(first["child"], first["scratch"]);
        assert_eq!(first["empty"], "unset");
        assert_eq!(
            std::fs::read_to_string(scratch.join("notes.md")).unwrap(),
            "kept across resume"
        );

        let resume = r#"
            import {self} from 'bruh';
            import {readFileSync} from 'node:fs';
            const scratch = (await self.inspect({})).scratchpad;
            return JSON.stringify({scratch, note:readFileSync(`${scratch}/notes.md`, 'utf8')});
        "#;
        run(
            home.path(),
            backend,
            &["--resume", journal.to_str().unwrap()],
            Some(("resumed", resume)),
        )
        .await;
        let resumed = result(&journal, "resumed");
        assert_eq!(resumed["scratch"], first["scratch"]);
        assert_eq!(resumed["note"], "kept across resume");

        let fork = project.join("fork.jsonl");
        let fork_source = format!(
            r#"
            import {{self}} from 'bruh';
            import {{readFileSync, existsSync}} from 'node:fs';
            const scratch = (await self.inspect({{}})).scratchpad;
            return JSON.stringify({{scratch, copied:existsSync(`${{scratch}}/notes.md`), inherited:readFileSync({old}, 'utf8')}});
        "#,
            old = serde_json::to_string(&scratch.join("notes.md")).unwrap()
        );
        run(
            home.path(),
            backend,
            &[
                "--resume",
                journal.to_str().unwrap(),
                "--session",
                fork.to_str().unwrap(),
            ],
            Some(("forked", &fork_source)),
        )
        .await;
        let forked = result(&fork, "forked");
        assert_ne!(forked["scratch"], first["scratch"]);
        assert_eq!(forked["copied"], false);
        assert_eq!(forked["inherited"], "kept across resume");
    }
}

#[tokio::test]
async fn a_configured_directory_holds_the_scratchpad() {
    for backend in ["jsonl", "sqlite-jsonl"] {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".bruh")).unwrap();
        std::fs::create_dir_all(home.path().join("disk")).unwrap();
        std::fs::write(
            home.path().join(".bruh/config.yaml"),
            "scratchpad:\n  dir: ~/disk/bruh-scratch\n",
        )
        .unwrap();
        let journal = home.path().join("project/configured.jsonl");
        let source = r#"
            import {self} from 'bruh';
            const scratch = (await self.inspect({})).scratchpad;
            if (!scratch || process.env.BRUH_SCRATCH !== scratch) throw new Error('scratch discovery differs');
            return JSON.stringify({scratch});
        "#;
        run(
            home.path(),
            backend,
            &["--session", journal.to_str().unwrap()],
            Some(("configured", source)),
        )
        .await;
        let scratch = result(&journal, "configured")["scratch"]
            .as_str()
            .unwrap()
            .to_owned();
        let disk = home.path().join("disk").canonicalize().unwrap();
        assert!(
            Path::new(&scratch).starts_with(disk.join("bruh-scratch")),
            "{scratch}"
        );
        assert!(Path::new(&scratch).is_dir());
        assert!(!home.path().join(".bruh/scratch").exists());
    }
}

#[tokio::test]
async fn no_session_clears_inherited_scratch_without_allocating_storage() {
    let home = tempfile::tempdir().unwrap();
    let source = r#"
        import {self,tools} from 'bruh';
        import {writeFileSync} from 'node:fs';
        import {execFileSync} from 'node:child_process';
        writeFileSync('observed.json', JSON.stringify({
            scratch:(await self.inspect({})).scratchpad,
            env:process.env.BRUH_SCRATCH ?? null,
            shell:(await tools.bash({command:'printf %s "${BRUH_SCRATCH-unset}"'})).stdout,
            child:execFileSync('/bin/sh',['-c','printf %s "${BRUH_SCRATCH-unset}"'],{encoding:'utf8'})
        }));
    "#;
    run(
        home.path(),
        "jsonl",
        &["--no-session"],
        Some(("unavailable", source)),
    )
    .await;
    let observed: Value =
        serde_json::from_slice(&std::fs::read(home.path().join("project/observed.json")).unwrap())
            .unwrap();
    assert_eq!(
        observed,
        json!({"scratch":null,"env":null,"shell":"unset","child":"unset"})
    );
    assert!(!home.path().join(".bruh").exists());
}

#[tokio::test]
async fn empty_deferred_sessions_never_allocate_scratch_or_journal() {
    for backend in ["jsonl", "sqlite-jsonl"] {
        let home = tempfile::tempdir().unwrap();
        run(home.path(), backend, &[], None).await;
        assert!(!home.path().join(".bruh/scratch").exists());
        // Session messaging keeps `.messaging/` beside the journals; only
        // journals count as an allocated session.
        assert_eq!(
            std::fs::read_dir(home.path().join(".bruh/sessions"))
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "jsonl")
                })
                .count(),
            0
        );
    }
}
