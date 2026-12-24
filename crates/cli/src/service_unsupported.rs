//! `bruh service` where there is no systemd: it manages systemd units, so it
//! is Linux-only for now.

use std::ffi::OsString;

use anyhow::Result;

/// `bruh service …`: says why there is none, and what to do instead.
pub(crate) async fn run(_args: impl Iterator<Item = OsString>) -> Result<()> {
    anyhow::bail!(
        "bruh service manages systemd units, so it is Linux-only for now; run `bruh daemon` \
         yourself instead (launchd support: https://github.com/birdayz/bruh/issues/29)"
    )
}
