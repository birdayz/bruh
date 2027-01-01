//! Explicit installation of the embedded, pinned bridge. Readiness only reads
//! local files; it never invokes npm, queries authentication or uses a source
//! checkout. Existing content-addressed installations are verified, never
//! repaired, followed through symlinks, or deleted by setup.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

mod requirements;
pub(crate) use requirements::ready;
pub use requirements::{Requirement, requirements};

const SOURCES: [(&str, &str); 6] = [
    ("bridge.mjs", include_str!("../bridge/bridge.mjs")),
    ("claude.mjs", include_str!("../bridge/claude.mjs")),
    ("history.mjs", include_str!("../bridge/history.mjs")),
    ("package.json", include_str!("../bridge/package.json")),
    (
        "package-lock.json",
        include_str!("../bridge/package-lock.json"),
    ),
    ("NOTICE", include_str!("../NOTICE")),
];
const SDK_PACKAGE: &str = "@anthropic-ai/claude-agent-sdk";
const COMPLETE: &str = ".bruh-sdk-install-complete";
const MANIFEST_MAX_BYTES: usize = 64 * 1024;

fn require_linux(platform: &str) -> Result<()> {
    if platform != "linux" {
        bail!(
            "claude-code-sdk: this provider is currently Linux-only; private native SDK cache isolation has not been verified on other platforms"
        );
    }
    Ok(())
}

fn content_hash(sources: &[(&str, &str)]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"bruh-claude-code-sdk-install-v1\0");
    for (name, contents) in sources {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update((contents.len() as u64).to_le_bytes());
        hash.update(contents.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn home() -> Result<PathBuf> {
    let path = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("claude-code-sdk: an absolute HOME directory is required")?;
    std::fs::canonicalize(path).context("claude-code-sdk: home directory is unavailable")
}

/// Resolve this binary's installation, not the development bridge directory.
/// Invalid or partial existing installs are errors, never an implicit install.
pub(crate) fn bridge_path() -> Result<PathBuf> {
    require_linux(std::env::consts::OS)?;
    bridge_at(&home()?)
}

fn bridge_at(home: &Path) -> Result<PathBuf> {
    find_bridge(home)?
        .context("claude-code-sdk: run `bruh providers claude-code-sdk/<name> setup` first")
}

/// Absence is installable. Once the destination exists, a missing file inside
/// it is a verification failure, never an invitation to install over it.
fn find_bridge(home: &Path) -> Result<Option<PathBuf>> {
    let destination = || -> Result<PathBuf> {
        let installations = managed_root(home, false)?.join("installations");
        directory(&installations, false, true)?;
        let installed = installations.join(content_hash(&SOURCES));
        std::fs::symlink_metadata(&installed)
            .context("claude-code-sdk: inspect SDK installation")?;
        Ok(installed)
    };
    let installed = match destination() {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        result => result?,
    };
    verify_installation(&installed)
        .context("claude-code-sdk: existing installation is incomplete or changed")?;
    Ok(Some(installed.join("bridge.mjs")))
}

/// Private parent for Actor-owned temporary session directories. This performs
/// only filesystem operations; native SDK authentication stays with the CLI.
pub(crate) fn runtime_root() -> Result<PathBuf> {
    require_linux(std::env::consts::OS)?;
    runtime_at(&home()?)
}

fn runtime_at(home: &Path) -> Result<PathBuf> {
    let root = managed_root(home, true)?.join("runtime");
    directory(&root, true, true)?;
    Ok(root)
}

/// Private checkpoint records, which name native transcripts by digest only.
pub(crate) fn native_root() -> Result<PathBuf> {
    require_linux(std::env::consts::OS)?;
    let root = managed_root(&home()?, true)?.join("native");
    directory(&root, true, true)?;
    Ok(root)
}

/// The one working directory every inference actor shares. The CLI renders its
/// path into the first user message, so a per-actor directory would change the
/// prompt prefix on every rebuild. It stays empty: actor state is elsewhere.
pub(crate) fn workspace_root() -> Result<PathBuf> {
    require_linux(std::env::consts::OS)?;
    let root = managed_root(&home()?, true)?.join("workspace");
    directory(&root, true, true)?;
    Ok(root)
}

/// Explicit CLI installation. Like a confirmed setup-screen install, this
/// uses `setup_at` after checking the platform and Node version. Ordinary
/// provider construction, readiness and inference do not run package managers.
pub(crate) async fn setup() -> Result<PathBuf> {
    require_linux(std::env::consts::OS)?;
    let home = home()?;
    verify_node_version().await?;
    setup_at(&home, Path::new("npm")).await
}

async fn verify_node_version() -> Result<()> {
    let version = version_line(Command::new("node"))
        .await
        .context("claude-code-sdk: setup requires Node.js 20 or newer on PATH")?;
    parse_node_version(&version)
}

/// Capture at most a tiny version line, never echo child output, and retain
/// cancellation-safe process ownership for the two setup probes.
async fn version_line(mut command: Command) -> Result<Vec<u8>> {
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command.process_group(0);
    let child = command
        .spawn()
        .context("claude-code-sdk: starting version check failed")?;
    let mut probe = Installer {
        group: child.id(),
        child,
        stage: None,
    };
    let stdout = probe
        .child
        .stdout
        .take()
        .context("claude-code-sdk: version output is unavailable")?;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut bytes = Vec::new();
        stdout
            .take(129)
            .read_to_end(&mut bytes)
            .await
            .context("claude-code-sdk: reading version failed")?;
        if bytes.len() > 128 {
            bail!("claude-code-sdk: version output exceeded its limit");
        }
        if !probe.wait().await?.success() {
            bail!("claude-code-sdk: version check failed");
        }
        Ok(bytes)
    })
    .await
    .context("claude-code-sdk: version check timed out")?
}

fn parse_node_version(bytes: &[u8]) -> Result<()> {
    let error = || anyhow::anyhow!("claude-code-sdk: setup requires Node.js 20 or newer");
    let text = std::str::from_utf8(bytes).map_err(|_| error())?;
    let version = text.trim().strip_prefix('v').ok_or_else(error)?;
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(error());
    }
    if parts[0].parse::<u64>().map_err(|_| error())? < 20 {
        return Err(error());
    }
    Ok(())
}

async fn setup_at(home: &Path, npm: &Path) -> Result<PathBuf> {
    let root = managed_root(home, true)?;
    let installations = root.join("installations");
    directory(&installations, true, true)?;
    let destination = installations.join(content_hash(&SOURCES));
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => {
            verify_installation(&destination)
                .context("claude-code-sdk: refusing to replace an existing SDK installation")?;
            return Ok(destination.join("bridge.mjs"));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("claude-code-sdk: inspect SDK installation"),
    }

    let stage = staging_directory(&installations)?;
    materialize(stage.path())?;
    let mut command = Command::new(npm);
    command
        .args([
            "ci",
            "--ignore-scripts",
            "--omit=optional",
            "--no-audit",
            "--no-fund",
        ])
        .current_dir(stage.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Registry authentication errors can carry credential-bearing URLs.
        // Do not capture or echo npm diagnostics or persist its debug logs.
        .env("npm_config_loglevel", "silent")
        .env("npm_config_logs_max", "0")
        .kill_on_drop(true);
    command.process_group(0);
    let child = command.spawn().context(
        "claude-code-sdk: could not start npm; install Node and npm before running setup",
    )?;
    let mut installer = Installer {
        group: child.id(),
        child,
        stage: Some(stage),
    };
    let status = installer.wait().await?;
    if !status.success() {
        bail!(
            "claude-code-sdk: npm ci failed ({status}); package-manager diagnostics were suppressed"
        );
    }
    let stage = installer.stage.take().expect("installation owns its stage");
    drop(installer);
    verify_sources(stage.path())?;
    verify_sdk(stage.path())?;
    write_private(
        &stage.path().join(COMPLETE),
        content_hash(&SOURCES).as_bytes(),
    )?;
    publish(stage, &destination)?;
    Ok(destination.join("bridge.mjs"))
}

fn managed_root(home: &Path, create: bool) -> Result<PathBuf> {
    // HOME may have been resolved from a legitimate symlink, but none of the
    // managed components below it may redirect installation or deletion.
    directory(home, false, false)?;
    let bruh = home.join(".bruh");
    directory(&bruh, create, false)?;
    let root = bruh.join("claude-code-sdk");
    directory(&root, create, true)?;
    Ok(root)
}

fn directory(path: &Path, create: bool, private: bool) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(path) {
                Ok(()) => {}
                // Concurrent setup may have created it. Validate, don't infer
                // that AlreadyExists means it is a safe directory.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error).context("claude-code-sdk: create managed directory");
                }
            }
        }
        Err(error) => {
            return Err(error).context("claude-code-sdk: managed directory is unavailable");
        }
        Ok(_) => {}
    }
    let metadata =
        std::fs::symlink_metadata(path).context("claude-code-sdk: inspect managed directory")?;
    if !metadata.file_type().is_dir() {
        bail!(
            "claude-code-sdk: managed path is not a real directory; refusing symlinks and replacements"
        );
    }
    if private {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o700 {
            bail!(
                "claude-code-sdk: managed directory must have mode 0700; refusing to change an existing directory"
            );
        }
    }
    Ok(())
}

fn staging_directory(parent: &Path) -> Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".install-");
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
        .tempdir_in(parent)
        .context("claude-code-sdk: create private installation stage")
}

fn materialize(stage: &Path) -> Result<()> {
    for (name, source) in SOURCES {
        write_private(&stage.join(name), source.as_bytes())?;
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .context("claude-code-sdk: create installation file")?;
    file.write_all(bytes)
        .context("claude-code-sdk: write installation file")?;
    file.sync_all()
        .context("claude-code-sdk: persist installation file")
}

fn open_regular(path: &Path) -> Result<File> {
    let metadata =
        std::fs::symlink_metadata(path).context("claude-code-sdk: installation file is missing")?;
    if !metadata.file_type().is_file() {
        bail!("claude-code-sdk: installation file is not a regular file; refusing symlinks");
    }
    let mut options = OpenOptions::new();
    options.read(true);
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .context("claude-code-sdk: open installation file")?;
    if !file.metadata()?.is_file() {
        bail!("claude-code-sdk: installation file was replaced");
    }
    Ok(file)
}

fn read_bounded(path: &Path, maximum: usize) -> Result<Vec<u8>> {
    let file = open_regular(path)?;
    if file.metadata()?.len() > maximum as u64 {
        bail!("claude-code-sdk: installation file exceeds its expected size");
    }
    let mut bytes = Vec::new();
    file.take(maximum as u64 + 1)
        .read_to_end(&mut bytes)
        .context("claude-code-sdk: read installation file")?;
    if bytes.len() > maximum {
        bail!("claude-code-sdk: installation file grew beyond its expected size");
    }
    Ok(bytes)
}

fn verify_sources(path: &Path) -> Result<()> {
    directory(path, false, true)?;
    for (name, expected) in SOURCES {
        if read_bounded(&path.join(name), expected.len())? != expected.as_bytes() {
            bail!("claude-code-sdk: installed bridge sources differ from this binary");
        }
    }
    Ok(())
}

fn embedded_source(name: &str) -> Result<&'static str> {
    SOURCES
        .iter()
        .find_map(|(source, contents)| (*source == name).then_some(*contents))
        .context("claude-code-sdk: embedded source is missing")
}

fn pinned_sdk_version() -> Result<String> {
    let manifest: Value = serde_json::from_str(embedded_source("package.json")?)
        .context("claude-code-sdk: invalid embedded package manifest")?;
    let lock: Value = serde_json::from_str(embedded_source("package-lock.json")?)
        .context("claude-code-sdk: invalid embedded dependency lock")?;
    let version = manifest["dependencies"][SDK_PACKAGE]
        .as_str()
        .context("claude-code-sdk: embedded SDK dependency is missing")?;
    if lock["packages"][format!("node_modules/{SDK_PACKAGE}")]["version"] != version {
        bail!("claude-code-sdk: embedded SDK manifest and lock disagree");
    }
    Ok(version.to_string())
}

fn verify_sdk(path: &Path) -> Result<()> {
    let modules = path.join("node_modules");
    directory(&modules, false, false)?;
    let scope = modules.join("@anthropic-ai");
    directory(&scope, false, false)?;
    let sdk = scope.join("claude-agent-sdk");
    directory(&sdk, false, false)?;
    let manifest: Value = serde_json::from_slice(&read_bounded(
        &sdk.join("package.json"),
        MANIFEST_MAX_BYTES,
    )?)
    .map_err(|_| anyhow::anyhow!("claude-code-sdk: installed SDK manifest is invalid"))?;
    if manifest["name"] != SDK_PACKAGE || manifest["version"] != pinned_sdk_version()? {
        bail!("claude-code-sdk: installed SDK does not match its pinned dependency");
    }
    if open_regular(&sdk.join("sdk.mjs"))?.metadata()?.len() == 0 {
        bail!("claude-code-sdk: installed SDK entry point is empty");
    }
    Ok(())
}

fn verify_installation(path: &Path) -> Result<()> {
    verify_sources(path)?;
    verify_sdk(path)?;
    let hash = content_hash(&SOURCES);
    if read_bounded(&path.join(COMPLETE), hash.len())? != hash.as_bytes() {
        bail!("claude-code-sdk: installation completion marker is invalid");
    }
    Ok(())
}

/// Publication must not replace even an empty directory supplied by someone
/// else. Plain fs::rename can do that on Unix. Concurrent successful setup is
/// harmless: the winner is verified, and only our private stage is discarded.
fn publish(stage: TempDir, destination: &Path) -> Result<()> {
    verify_installation(stage.path())?;
    match rename_noreplace(stage.path(), destination) {
        Ok(()) => {
            // The directory now belongs to the immutable installation path.
            // Disarm cleanup so a recreated staging name is never removed.
            let _ = stage.keep();
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            verify_installation(destination)
                .context("claude-code-sdk: refusing to replace an existing SDK installation")
        }
        Err(error) => Err(error).context("claude-code-sdk: publish SDK installation"),
    }
}

fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid installation path"))?;
    let to = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid installation path"))?;
    if crate::sys::rename_noreplace(&from, &to) == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Cancellation kills npm and its descendants before stage cleanup. Normal
/// completion reaps asynchronously; Drop's brief synchronous fallback also
/// works when the caller's entire Tokio runtime is being destroyed.
struct Installer {
    child: Child,
    group: Option<u32>,
    stage: Option<TempDir>,
}

impl Installer {
    async fn wait(&mut self) -> Result<ExitStatus> {
        let pid = self
            .group
            .context("claude-code-sdk: setup subprocess has no identifier")?;
        // The zombie pins the PID until the group is killed. Never reap first,
        // including for a short-lived `node --version` child.
        while !crate::process::leader_exited(pid)
            .context("claude-code-sdk: observing setup subprocess failed")?
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.kill_group();
        self.child
            .wait()
            .await
            .context("claude-code-sdk: waiting for setup subprocess failed")
    }

    fn kill_group(&mut self) {
        if let Some(pid) = self.group.take()
            && let Ok(pid) = i32::try_from(pid)
            && pid > 1
        {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

impl Drop for Installer {
    fn drop(&mut self) {
        self.kill_group();
        let _ = self.child.start_kill();
        while matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn sources_and_sdk(stage: &Path) {
        materialize(stage).unwrap();
        let sdk = stage.join("node_modules/@anthropic-ai/claude-agent-sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        let manifest =
            serde_json::json!({"name": SDK_PACKAGE, "version": pinned_sdk_version().unwrap()});
        std::fs::write(
            sdk.join("package.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(sdk.join("sdk.mjs"), "// synthetic offline SDK fixture\n").unwrap();
    }

    fn complete_stage(parent: &Path) -> TempDir {
        let stage = staging_directory(parent).unwrap();
        sources_and_sdk(stage.path());
        write_private(
            &stage.path().join(COMPLETE),
            content_hash(&SOURCES).as_bytes(),
        )
        .unwrap();
        stage
    }

    #[test]
    fn packaged_provider_rejects_unverified_platforms() {
        require_linux("linux").unwrap();
        for platform in ["macos", "windows", "freebsd", "android", "unknown"] {
            let error = require_linux(platform).unwrap_err();
            assert!(error.to_string().contains("Linux-only"), "{error}");
        }
    }

    #[test]
    fn node_version_requires_a_supported_release_without_echoing_output() {
        for version in ["v20.0.0\n", "v22.18.0\n", "v24.1.2\n"] {
            parse_node_version(version.as_bytes()).unwrap();
        }
        for version in [
            b"v18.20.0\n".as_slice(),
            b"not-a-version-secret\n",
            b"v20.bad.0\n",
            b"v20.0\n",
            b"\xff",
        ] {
            let error = parse_node_version(version).unwrap_err();
            assert!(error.to_string().contains("Node.js 20"), "{error}");
            assert!(!error.to_string().contains("secret"));
        }
    }

    #[test]
    fn content_hash_covers_every_embedded_file_and_its_name() {
        let expected = content_hash(&SOURCES);
        assert_eq!(expected.len(), 64);
        assert_eq!(expected, content_hash(&SOURCES));
        for index in 0..SOURCES.len() {
            let replacement = format!("{}\nchanged", SOURCES[index].1);
            let mut changed = SOURCES;
            changed[index].1 = &replacement;
            assert_ne!(
                content_hash(&changed),
                expected,
                "{} not hashed",
                SOURCES[index].0
            );
        }
        let mut renamed = SOURCES;
        renamed[0].0 = "different.mjs";
        assert_ne!(content_hash(&renamed), expected);
        pinned_sdk_version().unwrap();
    }

    #[test]
    fn materialization_is_exact_and_private() {
        let parent = tempfile::tempdir().unwrap();
        let stage = staging_directory(parent.path()).unwrap();
        materialize(stage.path()).unwrap();
        verify_sources(stage.path()).unwrap();
        let notice = std::fs::read_to_string(stage.path().join("NOTICE")).unwrap();
        assert!(notice.contains("Copyright (c) 2025 opencode"));
        assert!(notice.contains("MIT License"));
        assert_eq!(
            std::fs::metadata(stage.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for (name, contents) in SOURCES {
            let path = stage.path().join(name);
            assert_eq!(std::fs::read(&path).unwrap(), contents.as_bytes());
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(
            materialize(stage.path()).is_err(),
            "never overwrite an existing file"
        );
    }

    #[test]
    fn private_runtime_root_is_idempotent_without_creating_an_install() {
        let home = tempfile::tempdir().unwrap();
        let runtime = runtime_at(home.path()).unwrap();
        assert_eq!(runtime_at(home.path()).unwrap(), runtime);
        assert_eq!(
            std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(bridge_at(home.path()).is_err());
        assert!(!runtime.parent().unwrap().join("installations").exists());
    }

    #[test]
    fn incomplete_wrong_version_and_changed_installs_are_rejected() {
        let parent = tempfile::tempdir().unwrap();
        let stage = staging_directory(parent.path()).unwrap();
        materialize(stage.path()).unwrap();
        assert!(verify_installation(stage.path()).is_err());
        // A package tree without successful-publication provenance is still a
        // partial install, even if npm happened to write its SDK files first.
        let full = complete_stage(parent.path());
        verify_installation(full.path()).unwrap();
        std::fs::remove_file(full.path().join(COMPLETE)).unwrap();
        assert!(verify_installation(full.path()).is_err());
        write_private(
            &full.path().join(COMPLETE),
            content_hash(&SOURCES).as_bytes(),
        )
        .unwrap();
        std::fs::write(
            full.path()
                .join("node_modules/@anthropic-ai/claude-agent-sdk/package.json"),
            r#"{"name":"@anthropic-ai/claude-agent-sdk","version":"wrong"}"#,
        )
        .unwrap();
        assert!(verify_installation(full.path()).is_err());
        let changed = complete_stage(parent.path());
        std::fs::write(changed.path().join("history.mjs"), "changed source").unwrap();
        assert!(verify_installation(changed.path()).is_err());
    }

    #[test]
    fn sdk_installation_is_valid_without_native_optional_packages() {
        let parent = tempfile::tempdir().unwrap();
        let stage = complete_stage(parent.path());
        let mut packages =
            std::fs::read_dir(stage.path().join("node_modules/@anthropic-ai")).unwrap();
        assert_eq!(
            packages.next().unwrap().unwrap().file_name(),
            "claude-agent-sdk"
        );
        assert!(packages.next().is_none());
        verify_installation(stage.path()).unwrap();
    }

    #[test]
    fn source_sdk_and_managed_directory_symlinks_are_refused() {
        let parent = tempfile::tempdir().unwrap();
        let external = parent.path().join("external");
        std::fs::write(&external, "untouched").unwrap();
        let stage = complete_stage(parent.path());
        std::fs::remove_file(stage.path().join("bridge.mjs")).unwrap();
        std::os::unix::fs::symlink(&external, stage.path().join("bridge.mjs")).unwrap();
        assert!(verify_installation(stage.path()).is_err());
        assert_eq!(std::fs::read_to_string(&external).unwrap(), "untouched");
        let other = complete_stage(parent.path());
        let modules = other.path().join("node_modules");
        std::fs::rename(&modules, parent.path().join("real-modules")).unwrap();
        std::os::unix::fs::symlink(parent.path().join("real-modules"), modules).unwrap();
        assert!(verify_installation(other.path()).is_err());
        let home = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(parent.path(), home.path().join(".bruh")).unwrap();
        assert!(runtime_at(home.path()).is_err());
    }

    #[test]
    fn publication_is_atomic_and_accepts_a_concurrent_identical_winner() {
        let home = tempfile::tempdir().unwrap();
        let root = managed_root(home.path(), true).unwrap();
        let installations = root.join("installations");
        directory(&installations, true, true).unwrap();
        let destination = installations.join(content_hash(&SOURCES));
        let first = complete_stage(&installations);
        let second = complete_stage(&installations);
        assert!(!destination.exists());
        publish(first, &destination).unwrap();
        publish(second, &destination).unwrap();
        assert_eq!(
            bridge_at(home.path()).unwrap(),
            destination.join("bridge.mjs")
        );
        assert_eq!(std::fs::read_dir(installations).unwrap().count(), 1);
    }

    #[test]
    fn publication_never_replaces_an_empty_directory_or_symlink() {
        use std::os::unix::fs::MetadataExt;
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("existing");
        directory(&destination, true, true).unwrap();
        let inode = std::fs::metadata(&destination).unwrap().ino();
        assert!(publish(complete_stage(parent.path()), &destination).is_err());
        assert_eq!(std::fs::metadata(&destination).unwrap().ino(), inode);
        assert!(std::fs::read_dir(&destination).unwrap().next().is_none());
        let symlink = parent.path().join("linked");
        std::os::unix::fs::symlink(&destination, &symlink).unwrap();
        assert!(publish(complete_stage(parent.path()), &symlink).is_err());
        assert!(
            std::fs::symlink_metadata(symlink)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::metadata(destination).unwrap().ino(), inode);
    }

    #[test]
    fn existing_nonprivate_directory_is_not_chmodded() {
        let home = tempfile::tempdir().unwrap();
        let runtime = runtime_at(home.path()).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runtime_at(home.path()).is_err());
        assert_eq!(
            std::fs::metadata(runtime).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[tokio::test]
    async fn fresh_setup_omits_native_packages_and_publishes_a_verified_install() {
        let home = tempfile::tempdir().unwrap();
        let npm = home.path().join("npm");
        let manifest =
            serde_json::json!({"name": SDK_PACKAGE, "version": pinned_sdk_version().unwrap()});
        std::fs::write(
            &npm,
            format!(
                r#"#!/bin/sh
set -eu
[ "$#" -eq 5 ]
[ "$1" = ci ]
[ "$2" = --ignore-scripts ]
[ "$3" = --omit=optional ]
[ "$4" = --no-audit ]
[ "$5" = --no-fund ]
case "$PWD" in
    */installations/.install-*) ;;
    *) exit 1 ;;
esac
[ -f bridge.mjs ]
[ -f claude.mjs ]
[ ! -e {COMPLETE} ]
[ ! -e node_modules ]
mkdir -p node_modules/@anthropic-ai/claude-agent-sdk
printf '%s\n' '{manifest}' > node_modules/@anthropic-ai/claude-agent-sdk/package.json
printf '%s\n' 'export default null;' > node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o700)).unwrap();

        let bridge = setup_at(home.path(), &npm).await.unwrap();
        let hash = content_hash(&SOURCES);
        let installations = managed_root(home.path(), false)
            .unwrap()
            .join("installations");
        let destination = installations.join(&hash);
        assert_eq!(bridge, destination.join("bridge.mjs"));
        assert_eq!(bridge_at(home.path()).unwrap(), bridge);
        assert_eq!(
            std::fs::read_to_string(destination.join(COMPLETE)).unwrap(),
            hash
        );
        verify_installation(&destination).unwrap();
        for (path, expected) in [
            (installations, vec![hash.as_str()]),
            (destination.join("node_modules"), vec!["@anthropic-ai"]),
            (
                destination.join("node_modules/@anthropic-ai"),
                vec!["claude-agent-sdk"],
            ),
            (
                destination.join("node_modules/@anthropic-ai/claude-agent-sdk"),
                vec!["package.json", "sdk.mjs"],
            ),
        ] {
            let mut entries: Vec<_> = std::fs::read_dir(&path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            entries.sort();
            assert_eq!(
                entries,
                expected,
                "unexpected entries in {}",
                path.display()
            );
        }
    }

    #[tokio::test]
    async fn repeated_setup_uses_the_verified_install_without_starting_npm() {
        let home = tempfile::tempdir().unwrap();
        let root = managed_root(home.path(), true)
            .unwrap()
            .join("installations");
        directory(&root, true, true).unwrap();
        let destination = root.join(content_hash(&SOURCES));
        publish(complete_stage(&root), &destination).unwrap();
        assert_eq!(
            setup_at(home.path(), Path::new("/must-not-start-npm"))
                .await
                .unwrap(),
            destination.join("bridge.mjs")
        );
    }

    #[tokio::test]
    async fn npm_spawn_failure_removes_only_its_own_stage() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            setup_at(home.path(), Path::new("/no/such/npm"))
                .await
                .is_err()
        );
        let installations = managed_root(home.path(), false)
            .unwrap()
            .join("installations");
        assert!(std::fs::read_dir(installations).unwrap().next().is_none());
    }
}
