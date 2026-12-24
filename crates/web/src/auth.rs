use crate::HttpResult;
use axum::http::{HeaderMap, StatusCode, Uri};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;
use uuid::Uuid;

/// A trusted-account frontend, not a sandbox. Never derive Debug for credentials.
pub struct Options {
    pub listen: SocketAddr,
    pub cwd: PathBuf,
    pub directory: PathBuf,
    pub token: String,
    pub allowed_hosts: Vec<String>,
    /// Adopt journals whose turn a previous host left running, with no client
    /// attached (RFC 0035). `--no-resume` turns it off; a client opening a
    /// conversation still continues its turn.
    pub adopt: bool,
    /// Conversations a terminal creates here are not saved: no journal, as
    /// `--no-session` in process. Only an embedded host (RFC 0037) sets it.
    pub ephemeral: bool,
    /// A terminal's new conversation is named as an in-process terminal
    /// names its journal (`<seconds>-<pid>.jsonl`), not `web-<uuid>.jsonl`:
    /// an embedded host's (RFC 0037), whose sessions are the terminal's own.
    pub terminal_journals: bool,
}
impl Options {
    pub fn new(
        listen: SocketAddr,
        cwd: PathBuf,
        directory: PathBuf,
        token: String,
    ) -> anyhow::Result<Self> {
        let private = match listen.ip() {
            IpAddr::V4(ip) => {
                ip.is_loopback()
                    || ip.is_private()
                    || (ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 0x40)
            }
            IpAddr::V6(ip) => ip.is_loopback() || ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        };
        anyhow::ensure!(
            private,
            "web UI must bind a specific loopback, LAN or Tailscale address"
        );
        anyhow::ensure!(
            cwd.is_absolute() && cwd.is_dir(),
            "web cwd must be an existing absolute directory"
        );
        anyhow::ensure!(
            (8..=256).contains(&token.len())
                && token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
            "web token must contain 8–256 URL-safe letters, digits, underscores or hyphens"
        );
        let directory = if directory.is_absolute() {
            directory
        } else {
            std::env::current_dir()?.join(directory)
        };
        anyhow::ensure!(
            directory.to_str().is_some()
                && directory
                    .ancestors()
                    .find_map(|path| path.canonicalize().ok())
                    .is_some_and(|path| path.to_str().is_some()),
            "web session directory must resolve to a UTF-8 path"
        );
        let mut allowed_hosts = vec![listen.to_string()];
        if listen.ip().is_loopback() {
            allowed_hosts.push(format!("localhost:{}", listen.port()));
        }
        Ok(Self {
            listen,
            cwd,
            directory,
            token,
            allowed_hosts,
            adopt: true,
            ephemeral: false,
            terminal_journals: false,
        })
    }
    pub(crate) fn check_host(&self, headers: &HeaderMap, uri: &Uri) -> HttpResult<()> {
        let host = headers
            .get("host")
            .and_then(|h| h.to_str().ok())
            .or_else(|| uri.authority().map(|a| a.as_str()));
        if !host.is_some_and(|h| self.host_matches(h)) {
            return Err((
                StatusCode::FORBIDDEN,
                "Unexpected Host; configure --allow-host host:port".into(),
            ));
        }
        Ok(())
    }
    pub(crate) fn host_matches(&self, host: &str) -> bool {
        let port = self.listen.port().to_string();
        self.allowed_hosts.iter().any(|allowed| {
            if allowed.eq_ignore_ascii_case(host) {
                return true;
            }
            if !allowed.contains(':')
                && host
                    .split_once(':')
                    .is_some_and(|(name, p)| name.eq_ignore_ascii_case(allowed) && p == port)
            {
                return true;
            }
            if !host.contains(':')
                && allowed
                    .split_once(':')
                    .is_some_and(|(name, p)| name.eq_ignore_ascii_case(host) && p == port)
            {
                return true;
            }
            false
        })
    }
    pub(crate) fn origin(&self, headers: &HeaderMap) -> HttpResult<()> {
        let host = headers
            .get("host")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        let origin = headers.get("origin").and_then(|h| h.to_str().ok());
        if !origin.is_some_and(|o| o == format!("http://{host}") || o == format!("https://{host}"))
        {
            return Err((
                StatusCode::FORBIDDEN,
                "A same-origin request is required".into(),
            ));
        }
        Ok(())
    }
    pub(crate) fn valid(&self, token: &str) -> bool {
        bool::from(token.as_bytes().ct_eq(self.token.as_bytes()))
    }
    pub(crate) fn authenticated(&self, headers: &HeaderMap) -> bool {
        headers
            .get("cookie")
            .and_then(|c| c.to_str().ok())
            .is_some_and(|cookies| {
                cookies.split(';').any(|c| {
                    c.trim()
                        .strip_prefix("bruh-session=")
                        .is_some_and(|t| self.valid(t))
                })
            })
    }
}

fn read_existing_token(path: &Path) -> anyhow::Result<String> {
    let meta = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "web token must be a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "web token file must be owner-only (chmod 600)"
        );
    }
    anyhow::ensure!(meta.len() <= 1024, "web token file is too large");
    let token = std::fs::read_to_string(path)?.trim().to_string();
    anyhow::ensure!(!token.is_empty(), "web token file is empty");
    Ok(token)
}

/// Atomically create an owner-only token file. Existing symlinks are refused.
pub fn token_from_file(path: &Path) -> anyhow::Result<String> {
    use std::io::Write;
    match std::fs::symlink_metadata(path) {
        Ok(_) => return read_existing_token(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("token path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("token path has no filename"))?
        .to_string_lossy();
    let temp = parent.join(format!(".{name}.{}.tmp", Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let write_result = (|| -> anyhow::Result<()> {
        let mut file = options.open(&temp)?;
        writeln!(file, "{token}")?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    let link_result = std::fs::hard_link(&temp, path);
    let _ = std::fs::remove_file(&temp);
    match link_result {
        Ok(()) => {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(token)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read_existing_token(path),
        Err(e) => Err(e.into()),
    }
}
