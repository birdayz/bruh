//! Local checks for the setup screen. Nothing is installed by discovery.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;

use super::*;
use crate::{ClaudeCodeSdk, Settings};

/// One row of the provider's setup checklist. Only the first unmet row can
/// offer a download. Diagnostics never contain subprocess output.
#[derive(Debug)]
pub struct Requirement {
    pub text: String,
    pub met: bool,
    pub action: String,
    pub installable: bool,
    pub error: String,
}

impl Requirement {
    fn check(text: &str, action: &str, result: Result<()>) -> Self {
        Self {
            text: text.into(),
            met: result.is_ok(),
            action: if result.is_ok() {
                String::new()
            } else {
                action.into()
            },
            installable: false,
            error: result
                .err()
                .map(|error| error.to_string())
                .unwrap_or_default(),
        }
    }
}

fn executable(path: &Path) -> bool {
    path.is_file()
        && CString::new(path.as_os_str().as_bytes()).is_ok_and(|name| {
            // Match the bridge's access(X_OK), including when a file is executable
            // only for a different user. The C string lives through the call.
            unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
        })
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| executable(path))
        .and_then(|path| std::path::absolute(path).ok())
}

fn claude() -> Result<PathBuf> {
    let path = crate::quota::installed_claude()
        .context("BRUH_CLAUDE_PATH must be an absolute executable path")?;
    if path.is_absolute() {
        return executable(&path)
            .then_some(path)
            .context("BRUH_CLAUDE_PATH is not executable");
    }
    on_path("claude").context("Claude Code is not on PATH")
}

/// Cheap enough for provider listing: no subprocesses, no writes, no login.
pub(crate) fn ready() -> Result<()> {
    bridge_path()?;
    claude().context("claude-code-sdk: install Claude Code or check BRUH_CLAUDE_PATH")?;
    on_path("node").context("claude-code-sdk: install Node.js 20 or newer on PATH")?;
    Ok(())
}

async fn check_claude(provider: &ClaudeCodeSdk) -> Result<()> {
    let mut command = Command::new(claude()?);
    command.current_dir(workspace_root()?);
    crate::process::native_environment(&mut command, provider.config_dir.as_deref())?;
    let bytes = version_line(command)
        .await
        .context("Could not check the Claude Code version")?;
    // Same minimum and output format as bridge/claude.mjs.
    let version = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| text.trim_end().strip_suffix(" (Claude Code)"))
        .and_then(|text| {
            text.split('.')
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .ok()
        });
    anyhow::ensure!(
        matches!(version.as_deref(), Some([major, minor, patch]) if (*major, *minor, *patch) >= (2, 1, 292)),
        "Claude Code 2.1.292 or newer is required"
    );
    Ok(())
}

/// Check the chosen provider without making a model request. Set `install`
/// only after the user has confirmed an offered bridge download.
pub async fn requirements(settings: Settings, install: bool) -> Result<Vec<Requirement>> {
    let platform = Requirement::check(
        "Linux",
        "Run bruh on Linux",
        require_linux(std::env::consts::OS),
    );
    if !platform.met {
        return Ok(vec![platform]);
    }
    let provider = ClaudeCodeSdk::from_settings(settings)?;
    let claude = Requirement::check(
        "Claude Code",
        "Install Claude Code or run `claude update`",
        check_claude(&provider).await,
    );
    let node = Requirement::check(
        "Node.js 20 or newer",
        "Install Node.js from nodejs.org",
        verify_node_version().await,
    );
    let home = home()?;
    let bridge = find_bridge(&home);
    let npm = on_path("npm");
    let package_manager = Requirement::check(
        "npm for installation",
        "Install npm with Node.js",
        if !matches!(bridge, Ok(None)) {
            Ok(())
        } else {
            npm.as_ref().map(|_| ()).context("npm is not on PATH")
        },
    );
    let mut sdk = Requirement {
        text: format!("Claude Agent SDK {}", pinned_sdk_version()?),
        met: matches!(bridge, Ok(Some(_))),
        action: String::new(),
        installable: false,
        error: String::new(),
    };
    if let Err(error) = bridge {
        sdk.error = error.to_string();
        sdk.action = "Inspect the installation under ~/.bruh/claude-code-sdk".into();
    } else if !sdk.met
        && claude.met
        && node.met
        && let Some(npm) = npm
    {
        if install {
            match setup_at(&home, &npm).await {
                Ok(_) => sdk.met = true,
                Err(error) => sdk.error = error.to_string(),
            }
        }
        if !sdk.met {
            sdk.installable = true;
            sdk.action = "Enter downloads the SDK bridge dependencies from npm".into();
        }
    }
    let status = if claude.met {
        provider.check_login().await
    } else {
        Err(anyhow::anyhow!("Check Claude Code first"))
    };
    let config = if provider.config_dir.is_some() {
        "CLAUDE_CONFIG_DIR=/path/to/config "
    } else {
        ""
    };
    let program = if std::env::var_os("BRUH_CLAUDE_PATH").is_some() {
        "\"$BRUH_CLAUDE_PATH\""
    } else {
        "claude"
    };
    let login = Requirement::check(
        "Claude Code sign-in",
        &format!("Run `{config}{program} auth login`"),
        status,
    );
    Ok(vec![platform, claude, node, package_manager, sdk, login])
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use bruh_core::provider::Provider;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn setup_checks_and_explicit_install() {
        // Isolate all environment changes (and even executable lookup) in a
        // subprocess. No installed CLI or SDK, network, or real HOME.
        if let Some(root) = std::env::var_os("BRUH_SDK_SETUP_FIXTURE") {
            assert_eq!(home().unwrap(), Path::new(&root));
            assert_eq!(std::env::var_os("PATH").unwrap(), root);
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(checks());
            return;
        }
        for use_override in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().canonicalize().unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "installation::requirements::tests::setup_checks_and_explicit_install",
                ])
                .env_clear()
                .env("HOME", &root)
                .env("PATH", &root)
                .env("ANTHROPIC_API_KEY", "must-not-be-used")
                .env("BRUH_SDK_SETUP_FIXTURE", &root);
            if use_override {
                child.env("BRUH_CLAUDE_PATH", root.join("selected"));
            }
            let result = child.output().unwrap();
            assert!(result.status.success(), "{result:?}");
            assert!(home.path().join("installed").is_file());
        }
    }

    async fn checks() {
        let home = home().unwrap();
        let settings = || Settings {
            config_dir: Some(home.join("selected-account")),
            ..Default::default()
        };
        let use_override = std::env::var_os("BRUH_CLAUDE_PATH").is_some();
        let claude = home.join(if use_override { "selected" } else { "claude" });
        let npm = home.join("npm");
        let node = home.join("node");
        let installed = home.join("installed");
        // A missing override must not fall through to the PATH executable.
        if use_override {
            script(&home.join("claude"), "echo '2.1.292 (Claude Code)'");
        }
        let valid_node = "echo node >> \"$HOME/probes\"; echo v20.0.0";
        let failing_npm = "echo called > \"$HOME/installed\"; echo private >&2; exit 1";
        script(&node, valid_node);
        script(&npm, failing_npm);
        assert!(!requirements(settings(), true).await.unwrap()[1].met);
        script(
            &claude,
            "[ \"$1\" = --version ] || echo called > \"$HOME/auth\"; echo '2.1.291 (Claude Code)'",
        );
        let rows = requirements(settings(), true).await.unwrap();
        assert!(!rows[1].met && rows[2].met && rows[3].met && !rows[4].installable);
        assert!(!installed.exists() && !home.join("auth").exists());
        script(
            &claude,
            r#"
echo called >> "$HOME/probes"
[ "$PWD" = "$HOME/.bruh/claude-code-sdk/workspace" ]
[ "$CLAUDE_CONFIG_DIR" = "$HOME/selected-account" ]
[ -z "${ANTHROPIC_API_KEY:-}" ]
case "$*" in
  --version) echo '2.1.292 (Claude Code)' ;;
  'auth status --json')
    [ -e "$HOME/login" ] || { echo '{"loggedIn":false}'; exit 1; }
    echo '{"loggedIn":true,"email":"private@example.invalid"}' ;;
  *) exit 1 ;;
esac"#,
        );
        fs::remove_file(&npm).unwrap();
        let rows = requirements(settings(), true).await.unwrap();
        assert!(rows[1].met && rows[2].met && !rows[3].met && !rows[4].installable);
        script(&npm, failing_npm);
        script(&node, "echo v19.0.0");
        let rows = requirements(settings(), true).await.unwrap();
        assert!(!rows[2].met && !rows[4].installable);
        script(&node, valid_node);
        let rows = requirements(settings(), false).await.unwrap();
        assert!(rows[4].installable && rows[4].action.contains("npm"));
        assert!(!rows[5].met && rows[5].action.contains("CLAUDE_CONFIG_DIR="));
        assert_eq!(rows[5].action.contains("BRUH_CLAUDE_PATH"), use_override);
        assert!(rows[5].action.contains("auth login"));
        assert!(!installed.exists());
        let rows = requirements(settings(), true).await.unwrap();
        assert!(installed.exists());
        assert!(rows[4].error.contains("npm ci failed") && rows[4].installable);
        assert!(!format!("{rows:?}").contains("private"));
        // Dropping a confirmed install must reap its child and remove the
        // private stage before the next attempt.
        script(&npm, "echo $$ > \"$HOME/started\"; exec /bin/sleep 60");
        let started = home.join("started");
        let installer_pid = async {
            loop {
                if let Ok(pid) = fs::read_to_string(&started)
                    && !pid.trim().is_empty()
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let pid = tokio::select! {
            result = requirements(settings(), true) => panic!("installer finished early: {result:?}"),
            pid = installer_pid => pid,
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("installer did not start"),
        };
        assert!(!Path::new("/proc").join(pid.trim()).exists());
        let root = managed_root(&home, false).unwrap().join("installations");
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
        script(
            &npm,
            &format!(
                r#"
[ "$1" = ci ]
/bin/mkdir -p node_modules/@anthropic-ai/claude-agent-sdk
echo '{{"name":"{SDK_PACKAGE}","version":"{}"}}' > node_modules/@anthropic-ai/claude-agent-sdk/package.json
echo 'export default null;' > node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs"#,
                pinned_sdk_version().unwrap()
            ),
        );
        fs::write(home.join("login"), "").unwrap();
        let rows = requirements(settings(), true).await.unwrap();
        assert!(
            rows.iter().all(|row| row.met && !row.installable),
            "{rows:?}"
        );
        assert!(!format!("{rows:?}").contains("private"));
        fs::remove_file(&npm).unwrap();
        assert!(
            requirements(settings(), false)
                .await
                .unwrap()
                .iter()
                .all(|row| row.met)
        );
        fs::remove_file(home.join("probes")).unwrap();
        let provider = ClaudeCodeSdk::from_settings(settings()).unwrap();
        provider.ready().unwrap();
        assert!(!home.join("probes").exists());
        fs::set_permissions(&node, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            provider
                .ready()
                .unwrap_err()
                .to_string()
                .contains("Node.js")
        );
        fs::set_permissions(&node, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(provider.ready().is_err());
        assert!(!home.join("probes").exists());
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(bridge_at(&home).unwrap().with_file_name(COMPLETE)).unwrap();
        for with_npm in [false, true] {
            if with_npm {
                script(&npm, failing_npm);
            }
            let rows = requirements(settings(), true).await.unwrap();
            assert!(rows[3].met && !rows[4].installable && !rows[4].met);
            assert!(rows[4].error.contains("incomplete") && rows[4].action.contains("Inspect"));
        }
    }
}
