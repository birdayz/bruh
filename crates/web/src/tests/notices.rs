//! The distribution notice names the lockfiles it was collected from by digest,
//! and the UI build refuses to run once one changes. Catch that here, without
//! Node, so a dependency change cannot leave the notice and the UI build stale.
//! Refresh with `npm ci` in `crates/web/ui`, then
//! `node crates/web/ui/licenses/collect-notices.mjs` from the repository root.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> Vec<u8> {
    std::fs::read(root().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn sha256(path: &str) -> String {
    format!("{:x}", Sha256::digest(read(path)))
}

const REFRESH: &str =
    "run `npm ci` in crates/web/ui, then `node crates/web/ui/licenses/collect-notices.mjs`";

#[test]
fn the_third_party_notices_match_the_lockfiles_and_sources_they_name() {
    let notices = String::from_utf8(read("THIRD_PARTY_NOTICES.md")).unwrap();
    let recorded = |label: &str| {
        let prefix = format!("<!-- {label}-sha256: ");
        let line = notices
            .lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()));
        line.and_then(|rest| rest.strip_suffix(" -->"))
            .unwrap_or_else(|| panic!("no {label}-sha256 line"))
            .to_string()
    };
    for (label, lockfile) in [
        ("cargo-lock", "Cargo.lock"),
        ("ui-lock", "crates/web/ui/package-lock.json"),
    ] {
        assert_eq!(
            recorded(label),
            sha256(lockfile),
            "THIRD_PARTY_NOTICES.md is stale for {lockfile}: {REFRESH}"
        );
    }
    let mut sources = 0;
    for rest in notices
        .lines()
        .filter_map(|line| line.strip_prefix("<!-- notice-source-sha256: "))
    {
        let (path, digest) = rest
            .strip_suffix(" -->")
            .and_then(|rest| rest.rsplit_once(' '))
            .unwrap();
        // Installed packages exist only after `npm ci`; the UI build checks those.
        if path.starts_with("crates/web/ui/node_modules/") {
            continue;
        }
        assert_eq!(
            digest,
            sha256(path),
            "notice source changed: {path}: {REFRESH}"
        );
        sources += 1;
    }
    assert!(sources > 0, "no checked-in notice sources recorded");
}

#[test]
fn the_embedded_and_served_license_copies_mirror_their_originals() {
    for directory in [
        "crates/web/ui/public/licenses",
        "crates/web/ui/dist/licenses",
    ] {
        for (copy, original) in [
            ("third-party-notices.txt", "THIRD_PARTY_NOTICES.md"),
            ("bruh-MIT.txt", "LICENSE"),
        ] {
            let copy = format!("{directory}/{copy}");
            assert!(
                read(&copy) == read(original),
                "{copy} differs from {original}: {REFRESH}"
            );
        }
    }
}
