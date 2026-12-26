//! End-to-end tests of `bruh` binary secret wiring: startup `BW_SESSION`
//! stripping as defense in depth, configured Bitwarden vault status,
//! non-interactive fail-closed denial, no vault unless configured, and `--no-secrets`.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use bruh_core::Item;
use serde_json::json;

fn script_result(session: &Path, call_id: &str) -> String {
    let loaded = bruh_session_store::load(session).unwrap();
    let result = loaded
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } if id == call_id => Some((output.to_string(), *is_error)),
            _ => None,
        })
        .expect("script tool result");
    assert!(!result.1, "script failed: {}", result.0);
    result.0
}

#[tokio::test]
async fn startup_strips_bw_session_lists_locked_vault_and_denies_unlock_non_interactively() {
    let home = tempfile::tempdir().unwrap();

    std::fs::create_dir_all(home.path().join(".bruh")).unwrap();
    std::fs::write(
        home.path().join(".bruh/config.yaml"),
        "secrets:\n  vaults:\n    bw:\n      type: bitwarden\n      server: https://vault.example.org\n      email: alice@example.org\n",
    )
    .unwrap();

    let script_source = r#"
import { execSync } from 'node:child_process';

const bashEnv = (await tools.bash({ command: 'printf "%s" "${BW_SESSION:-stripped}"' })).stdout;
if (bashEnv.trim() !== 'stripped') {
    throw new Error('BW_SESSION leaked to bash: ' + bashEnv);
}
if (process.env.BW_SESSION) {
    throw new Error('BW_SESSION leaked to script process.env');
}
const childEnv = execSync('printf "%s" "${BW_SESSION:-stripped}"', { encoding: 'utf8' });
if (childEnv !== 'stripped') {
    throw new Error('BW_SESSION leaked to script child_process: ' + childEnv);
}

const listed = await secrets.list({ vault: 'bw' });
if (!listed.locked || listed.items.length !== 0) {
    throw new Error('expected locked vault with no items: ' + JSON.stringify(listed));
}
if (listed.vaults.length !== 1 || listed.vaults[0].id !== 'bw' || listed.vaults[0].kind !== 'bitwarden') {
    throw new Error('unexpected vault metadata: ' + JSON.stringify(listed));
}

let unlockDenied = '';
try {
    await secrets.unlock({ vault: 'bw', reason: 'test' });
} catch (err) {
    unlockDenied = err.message;
}
if (!unlockDenied.includes('non-interactive mode')) {
    throw new Error('expected non-interactive denial for unlock, got: ' + unlockDenied);
}

return JSON.stringify({
    vault: listed.vaults[0].id,
    locked: listed.locked,
    unlockDenied,
});
"#;

    let fixture = home.path().join("provider.json");
    std::fs::write(
        &fixture,
        json!({
            "steps": [
                {
                    "calls": [{
                        "id": "c1",
                        "name": "script",
                        "args": json!({ "source": script_source }).to_string(),
                    }]
                },
                { "text": "secrets verified" }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let session = home.path().join("session.jsonl");
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--storage",
            "jsonl",
            "--session",
        ])
        .arg(&session)
        .args(["-p", "verify secrets wiring"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("BW_SESSION", "inherited_bw_token_12345")
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .env_remove("BRUH_FIREFOX_PROFILE")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("secrets e2e timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("secrets verified"), "{stdout}");
    assert!(!stdout.contains("inherited_bw_token_12345"));

    let result = script_result(&session, "c1");
    assert!(result.contains("\"bw\""), "{result}");
}

#[tokio::test]
async fn unconfigured_vaults_do_not_expose_secrets_tools_and_no_secrets_disables_configured() {
    for (with_config, extra_flag) in [(false, None), (true, Some("--no-secrets"))] {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".bruh")).unwrap();
        if with_config {
            std::fs::write(
                home.path().join(".bruh/config.yaml"),
                "secrets:\n  vaults:\n    bw:\n      type: bitwarden\n      server: https://vault.example.org\n      email: alice@example.org\n",
            )
            .unwrap();
        } else {
            std::fs::write(home.path().join(".bruh/config.yaml"), "version: 1\n").unwrap();
        }

        let script_source = r#"
const bashEnv = (await tools.bash({ command: 'printf "%s" "${BW_SESSION:-stripped}"' })).stdout;
if (bashEnv.trim() !== 'stripped') {
    throw new Error('BW_SESSION leaked to bash: ' + bashEnv);
}
if (tools.describe('secrets.list') !== null) {
    throw new Error('secrets.list was unexpectedly registered');
}
return 'disabled';
"#;

        let fixture = home.path().join("provider.json");
        std::fs::write(
            &fixture,
            json!({
                "steps": [
                    {
                        "calls": [{
                            "id": "c1",
                            "name": "script",
                            "args": json!({ "source": script_source }).to_string(),
                        }]
                    },
                    { "text": "no-secrets verified" }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let session = home.path().join("session.jsonl");
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
        cmd.args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--storage",
            "jsonl",
            "--session",
        ])
        .arg(&session);
        if let Some(flag) = extra_flag {
            cmd.arg(flag);
        }
        let child = cmd
            .args(["-p", "verify disabled secrets"])
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("BW_SESSION", "inherited_bw_token_12345")
            .env(bruh_core::mock::SCRIPT_ENV, &fixture)
            .env_remove("BRUH_FIREFOX_PROFILE")
            .current_dir(home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
            .await
            .expect("e2e timed out")
            .unwrap();
        assert!(
            output.status.success(),
            "stderr: {}\nstdout: {}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout),
        );
        assert_eq!(script_result(&session, "c1"), "disabled");
    }
}

#[tokio::test]
async fn startup_strips_web_token_and_classifier_api_key_from_children() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".bruh")).unwrap();
    std::fs::write(home.path().join(".bruh/config.yaml"), "version: 1\n").unwrap();

    let script_source = r#"
import { execSync } from 'node:child_process';

for (const name of ['BRUH_WEB_TOKEN', 'BRUH_CLASSIFIER_MODEL_API_KEY']) {
    const bashEnv = (await tools.bash({ command: `printf "%s" "\${${name}:-stripped}"` })).stdout;
    if (bashEnv.trim() !== 'stripped') {
        throw new Error(`${name} leaked to bash: ${bashEnv}`);
    }
    if (process.env[name]) {
        throw new Error(`${name} leaked to script process.env`);
    }
    const childEnv = execSync(`printf "%s" "\${${name}:-stripped}"`, { encoding: 'utf8' });
    if (childEnv !== 'stripped') {
        throw new Error(`${name} leaked to script child_process: ${childEnv}`);
    }
}
return 'ok';
"#;

    let fixture = home.path().join("provider.json");
    std::fs::write(
        &fixture,
        json!({
            "steps": [
                {
                    "calls": [{
                        "id": "c1",
                        "name": "script",
                        "args": json!({ "source": script_source }).to_string(),
                    }]
                },
                { "text": "env verified" }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let session = home.path().join("session.jsonl");
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--storage",
            "jsonl",
            "--session",
        ])
        .arg(&session)
        .args(["-p", "verify stripped env"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("BRUH_WEB_TOKEN", "secret_web_token_12345")
        .env(
            "BRUH_CLASSIFIER_MODEL_API_KEY",
            "secret_classifier_key_67890",
        )
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .env_remove("BRUH_FIREFOX_PROFILE")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("e2e timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("env verified"), "{stdout}");
    assert!(!stdout.contains("secret_web_token_12345"));
    assert!(!stdout.contains("secret_classifier_key_67890"));
    assert_eq!(script_result(&session, "c1"), "ok");
}
