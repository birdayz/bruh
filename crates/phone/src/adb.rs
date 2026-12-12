//! The Android Debug Bridge, as the one way this crate reaches a phone.
//!
//! Every operation is an `adb` subprocess. That is slower than speaking adb's
//! wire protocol (each `input` on the device starts a JVM, about 0.4 s), and it
//! is what someone with a phone on a cable already has installed: no daemon of
//! ours on the device, no permission beyond the USB debugging prompt they
//! already accepted. [`Bridge`] is the seam a faster transport replaces.

use anyhow::{Context, Result, anyhow, bail};
use bruh_core::process::{Group, isolate};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// How a phone is reached. Injected, so tests can stand in for a device.
#[async_trait::async_trait]
pub trait Bridge: Send + Sync {
    /// `adb devices -l`, as printed.
    async fn devices(&self) -> Result<String>;
    /// A shell command on the device, its stdout. `stdin` is fed to it, which
    /// is how text reaches `input` without passing through any argv.
    async fn shell(&self, serial: &str, command: &str, stdin: Option<&[u8]>) -> Result<Vec<u8>>;
    /// The same, byte-exact: no line-ending translation, for images.
    async fn exec_out(&self, serial: &str, command: &str) -> Result<Vec<u8>>;
    /// `adb install -r`.
    async fn install(&self, serial: &str, apk: &Path) -> Result<String>;
}

/// The `adb` program on this machine.
pub struct Adb {
    program: PathBuf,
}

/// Long enough for a slow `uiautomator dump` on an old phone, short enough that
/// an unplugged cable does not hold a turn.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Installing streams the whole package over USB first.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);

impl Adb {
    /// `adb` from PATH, if there is one. Looked up rather than run: starting
    /// it would start its server, which is not something detection should do.
    pub fn detect() -> Option<Adb> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join("adb"))
            .find(|p| p.is_file())
            .map(|program| Adb { program })
    }

    pub fn at(program: PathBuf) -> Adb {
        Adb { program }
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    async fn run(&self, args: &[&str], stdin: Option<&[u8]>, timeout: Duration) -> Result<Vec<u8>> {
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        isolate(&mut cmd);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("running {}", self.program.display()))?;
        let group = Group::adopt(child.id());
        if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(bytes).await.context("writing to adb")?;
            drop(pipe);
        }
        let what = args
            .iter()
            .skip_while(|a| **a == "-s")
            .nth(1)
            .or(args.first())
            .copied()
            .unwrap_or_default()
            .to_string();
        let out = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                anyhow!(
                    "adb {what} did not answer within {} s — is the phone still connected and awake?",
                    timeout.as_secs()
                )
            })?
            .context("waiting for adb")?;
        group.release();
        if !out.status.success() {
            let mut why = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if why.is_empty() {
                why = String::from_utf8_lossy(&out.stdout).trim().to_string();
            }
            bail!("{}", explain(&why, out.status.code()));
        }
        Ok(out.stdout)
    }
}

/// adb's own errors, with what to do about the common ones.
pub(crate) fn explain(why: &str, code: Option<i32>) -> String {
    let lower = why.to_lowercase();
    let hint = if lower.contains("unauthorized") {
        " — unlock the phone and accept the \"Allow USB debugging?\" prompt"
    } else if lower.contains("offline") {
        " — reconnect the cable, or toggle USB debugging off and on"
    } else if lower.contains("not found") && lower.contains("device") {
        " — the phone is not connected; `devices` lists what is"
    } else {
        ""
    };
    let why = if why.is_empty() {
        format!(
            "adb exited with status {}",
            code.map_or("?".into(), |c| c.to_string())
        )
    } else {
        why.chars().take(2000).collect()
    };
    format!("{why}{hint}")
}

#[async_trait::async_trait]
impl Bridge for Adb {
    async fn devices(&self) -> Result<String> {
        let out = self.run(&["devices", "-l"], None, TIMEOUT).await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    async fn shell(&self, serial: &str, command: &str, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
        self.run(&["-s", serial, "shell", command], stdin, TIMEOUT)
            .await
    }

    async fn exec_out(&self, serial: &str, command: &str) -> Result<Vec<u8>> {
        self.run(&["-s", serial, "exec-out", command], None, TIMEOUT)
            .await
    }

    async fn install(&self, serial: &str, apk: &Path) -> Result<String> {
        let apk = apk
            .to_str()
            .ok_or_else(|| anyhow!("the package path is not valid UTF-8"))?;
        let out = self
            .run(&["-s", serial, "install", "-r", apk], None, INSTALL_TIMEOUT)
            .await?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }
}

/// One line of `adb devices -l`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    /// `device` when usable; `unauthorized`, `offline`, `recovery` … otherwise.
    pub state: String,
    pub model: Option<String>,
    pub product: Option<String>,
    /// How it is attached: `usb:3-3`, or absent over the network.
    pub usb: Option<String>,
}

impl Device {
    pub fn ready(&self) -> bool {
        self.state == "device"
    }

    pub fn name(&self) -> String {
        match &self.model {
            Some(m) => format!("{} ({})", m.replace('_', " "), self.serial),
            None => self.serial.clone(),
        }
    }
}

pub fn parse_devices(out: &str) -> Vec<Device> {
    out.lines()
        .filter(|l| !l.starts_with("List of devices") && !l.starts_with('*'))
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?.to_string();
            let state = parts.next()?.to_string();
            let mut device = Device {
                serial,
                state,
                model: None,
                product: None,
                usb: None,
            };
            for part in parts {
                if let Some((k, v)) = part.split_once(':') {
                    match k {
                        "model" => device.model = Some(v.to_string()),
                        "product" => device.product = Some(v.to_string()),
                        "usb" => device.usb = Some(v.to_string()),
                        _ => {}
                    }
                }
            }
            Some(device)
        })
        .collect()
}

/// A string as one word for the device's `sh`.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}
