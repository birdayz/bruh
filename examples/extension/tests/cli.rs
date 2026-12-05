use std::fs;
use std::process::{Command, Output};

fn run(config: &str, args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    let dot = home.path().join(".bruh");
    fs::create_dir(&dot).unwrap();
    fs::write(dot.join("config.yaml"), config).unwrap();
    Command::new(env!("CARGO_BIN_EXE_bruh-example-extension"))
        .env_clear()
        .env("HOME", home.path())
        .current_dir(home.path())
        .args(args)
        .output()
        .unwrap()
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
    run(
        config,
        &[
            "--provider",
            provider,
            "--plain",
            "--no-session",
            "--no-context-files",
            "--no-skills",
            "--no-browser",
            "--no-desktop",
            "--no-secrets",
            "Hello",
        ],
    )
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
        let output = run(CONFIG, &["providers", "example-echo/south", action]);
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
