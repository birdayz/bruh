//! The Firefox profiles a browser's credentials come from: listing them,
//! choosing one and unlinking it. The host's own directories: the terminal
//! reaches them over `ListBrowserProfiles` and `SetBrowserProfile` (RFC 0037),
//! the plain line reader calls them here. The one implementation of both.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// One profile a browser could take its credentials from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    /// Absolute and canonical: choosing pins this profile, not its name.
    pub path: String,
    /// A Firefox holds it open now.
    pub in_use: bool,
}

impl Profile {
    /// As the protocol lists it (`ListBrowserProfiles`).
    pub fn to_proto(self) -> crate::proto::bruh::web::v1::BrowserProfile {
        crate::proto::bruh::web::v1::BrowserProfile {
            name: self.name,
            path: self.path,
            in_use: self.in_use,
            ..Default::default()
        }
    }
}

/// This user's home, where the Firefox roots are.
pub fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .context("no HOME, so no profile to find")
}

/// Every profile under `home`'s Firefox roots, each once. Discovery only:
/// nothing is imported or chosen.
pub fn list(home: &Path) -> Result<Vec<Profile>> {
    list_in(&bruh_browser::profiles::roots(home))
}

/// Every profile under `roots`, each once, by canonical path.
pub fn list_in(roots: &[PathBuf]) -> Result<Vec<Profile>> {
    let mut entries: Vec<Profile> = Vec::new();
    for profile in roots
        .iter()
        .flat_map(|root| bruh_browser::profiles::list(root))
    {
        let path = profile
            .path
            .canonicalize()
            .with_context(|| format!("resolve profile {}", profile.path.display()))?;
        let path = path
            .to_str()
            .context("profile path is not UTF-8")?
            .to_owned();
        if entries.iter().any(|entry| entry.path == path) {
            continue;
        }
        entries.push(Profile {
            name: profile.name,
            path,
            in_use: profile.held,
        });
    }
    Ok(entries)
}

/// Authorize fresh snapshots of `source` (a name or an absolute path, found
/// under `home`) on every future launch of the browser whose profile is
/// `base`.
pub fn select(home: &Path, base: &Path, source: &str) -> Result<String> {
    anyhow::ensure!(!source.trim().is_empty(), "choose a profile name or path");
    Ok(bruh_browser::profiles::adopt_into(home, Some(source), base)?.to_string())
}

/// Revoke the browser at `base` future access to its linked source.
pub fn unlink(base: &Path) -> Result<String> {
    let removed = bruh_browser::profiles::unlink(base)?;
    Ok(format!(
        "{}; future launches use the original static import. Already-open browsers are unchanged.",
        if removed {
            "Browser profile source unlinked; future source access revoked"
        } else {
            "No browser profile source is linked"
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_lists_canonical_paths_and_current_use_without_importing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("firefox");
        let source = root.join("profile with spaces");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            root.join("profiles.ini"),
            "[Profile0]\nName=example\nPath=profile with spaces\nIsRelative=1\n",
        )
        .unwrap();
        std::fs::write(source.join("prefs.js"), "// fixture").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            format!("127.0.0.1:+{}", std::process::id()),
            source.join("lock"),
        )
        .unwrap();
        let entries = list_in(&[root.clone(), root]).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "example");
        assert_eq!(
            entries[0].path,
            source.canonicalize().unwrap().to_str().unwrap()
        );
        #[cfg(target_os = "linux")]
        assert!(entries[0].in_use);
        assert!(!dir.path().join("base").exists());
    }

    #[test]
    fn choosing_nothing_and_unlinking_nothing_say_so_and_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        assert!(select(dir.path(), &base, " ").is_err());
        assert!(
            unlink(&base)
                .unwrap()
                .starts_with("No browser profile source is linked")
        );
        assert!(!base.exists());
    }
}
