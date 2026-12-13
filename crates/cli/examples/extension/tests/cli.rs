use std::fs;
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run(config: &str, args: &[&str]) -> Output {
    run_with_input(config, args, None)
}

fn run_with_input(config: &str, args: &[&str], input: Option<&str>) -> Output {
    let home = tempfile::tempdir().unwrap();
    let dot = home.path().join(".bruh");
    fs::create_dir(&dot).unwrap();
    fs::write(dot.join("config.yaml"), config).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_bruh-example-extension"))
        .env_clear()
        .env("HOME", home.path())
        // Never start a real browser in the offline auth fixture.
        .env("PATH", home.path())
        .current_dir(home.path())
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(input) = input {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

const CONFIG: &str = "version: 1
providers:
  example-echo:
    north: {label: north-account}
    south: {label: south-account, needs_login: true}
";

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn failure(output: Output) -> String {
    assert!(!output.status.success(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

fn ask(config: &str, provider: &str) -> Output {
    ask_for(config, provider, "Hello", &[])
}

fn ask_for(config: &str, provider: &str, prompt: &str, flags: &[&str]) -> Output {
    let mut args = vec![
        "--provider",
        provider,
        "--plain",
        "--no-session",
        "--no-context-files",
        "--no-skills",
        "--no-browser",
        "--no-desktop",
        "--no-secrets",
    ];
    args.extend_from_slice(flags);
    args.extend(["-p", prompt]);
    run(config, &args)
}

#[test]
fn selects_the_named_extension_instance_and_model() {
    assert!(
        success(ask(CONFIG, "example-echo/north"))
            .contains("example-echo/north: north-account using echo")
    );
    assert!(failure(ask(CONFIG, "example-echo/south")).contains("example-echo/south is not ready"));
    assert!(
        failure(ask(CONFIG, "example-echo/default"))
            .contains("unknown provider `example-echo/default`")
    );
    assert!(
        failure(ask(
            "version: 1
",
            "example-echo/default"
        ))
        .contains("unknown provider `example-echo/default`")
    );
}

#[test]
fn authentication_dispatch_does_not_require_readiness_or_fall_back_to_another_instance() {
    for action in ["login", "logout"] {
        let input = (action == "login").then_some(
            "fixture-code
",
        );
        let output = run_with_input(CONFIG, &["providers", "example-echo/south", action], input);
        if action == "login" {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("https://example.invalid/authorize"),
                "{stderr}"
            );
            assert!(
                stderr.contains("Signed in to example-echo/south"),
                "{stderr}"
            );
        }
        assert_eq!(
            success(output).trim(),
            format!("{action} for example-echo/south: south-account")
        );
        assert!(
            failure(run(CONFIG, &["providers", "example-echo/missing", action]))
                .contains("unknown provider `example-echo/missing`")
        );
    }
}

#[test]
fn named_actions_are_discoverable_and_get_the_exact_instance() {
    let help = success(run(CONFIG, &["providers", "example-echo/south", "help"]));
    assert!(
        help.contains("setup  Set up the example provider"),
        "{help}"
    );
    assert_eq!(
        success(run(CONFIG, &["providers", "example-echo/south", "setup"])).trim(),
        "setup for example-echo/south: south-account"
    );
    assert!(
        failure(run(CONFIG, &["providers", "example-echo/south", "other"]))
            .contains("does not support other")
    );
}

#[test]
fn native_tool_and_command_bind_to_the_exact_instance_and_tools_obey_only() {
    let outside = success(ask_for(
        CONFIG,
        "example-echo/north",
        "Use the example tool",
        &["--only", "bash"],
    ));
    assert!(!outside.contains("Bound example tool:"), "{outside}");
    let bound = success(ask_for(
        CONFIG,
        "example-echo/north",
        "Use the example tool",
        &["--only", "example_account"],
    ));
    assert!(
        bound.contains("Bound example tool: example-echo/north: north-account"),
        "{bound}"
    );
    let command = success(ask_for(
        CONFIG,
        "example-echo/north",
        ":example-account",
        &[],
    ));
    assert!(
        command.contains("Example account: example-echo/north: north-account"),
        "{command}"
    );
}

#[test]
fn an_explicit_remote_machine_tool_call_never_runs_the_local_example_tool() {
    let output = success(ask_for(
        CONFIG,
        "example-echo/north",
        "Use the example tool on remote",
        &["--only", "example_account"],
    ));
    assert!(
        output.contains("this agent runs on local; to run on remote"),
        "{output}"
    );
    assert!(!output.contains("Bound example tool:"), "{output}");
}

#[test]
fn unknown_kinds_and_invalid_settings_fail_and_built_in_auth_is_retained() {
    let bad = "version: 1
providers: {unknown-kind: {north: {}}}
";
    assert!(
        failure(ask(bad, "example-echo/north")).contains("unknown provider type `unknown-kind`")
    );
    let bad = "version: 1
providers: {example-echo: {north: {label: 5}}}
";
    assert!(
        failure(ask(bad, "example-echo/north"))
            .contains("invalid providers.example-echo.north settings")
    );
    assert!(
        failure(run(CONFIG, &["providers", "gemini/default", "login"]))
            .contains("the gemini provider uses an API key")
    );
    assert!(
        failure(run(CONFIG, &["providers", "anthropic/default", "logout"]))
            .contains("provider `anthropic/default` does not support logout")
    );
}
