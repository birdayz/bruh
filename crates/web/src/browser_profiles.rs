//! The Firefox profiles a browser's credentials come from: listing them,
//! choosing one and unlinking it. The host's own directories, so the
//! terminal reaches them over `ListBrowserProfiles` and `SetBrowserProfile`
//! (RFC 0037), and the plain line reader calls them here.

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

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .context("no HOME, so no profile to find")
}

/// Every profile under this user's Firefox roots, each once. Discovery only:
/// nothing is imported or chosen.
pub fn list() -> Result<Vec<Profile>> {
    let mut entries: Vec<Profile> = Vec::new();
    for profile in bruh_browser::profiles::roots(&home()?)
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

/// Authorize fresh snapshots of `source` (a name or an absolute path) on
/// every future launch of the browser whose profile is `base`.
pub fn select(base: &Path, source: &str) -> Result<String> {
    anyhow::ensure!(!source.trim().is_empty(), "choose a profile name or path");
    Ok(bruh_browser::profiles::adopt_into(&home()?, Some(source), base)?.to_string())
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
