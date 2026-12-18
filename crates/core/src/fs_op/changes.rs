//! What one execution did to files, shown as one diff per file the way `edit`
//! shows its change (RFC 0024). Before an admitted operation that can change a
//! file runs, the file's content is kept — once per file per execution, so the
//! diff spans the whole execution however many writes it made. When the
//! execution ends, each kept file is compared with what is there now.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::tool::{Diff, PresentationKind, PresentationLine};

/// Files kept at most; later ones are not shown.
const FILES: usize = 64;
/// A file larger than this is shown as changed, without its lines.
const BYTES: u64 = 512 * 1024;
/// Lines shown per file; the counts still cover all of them.
const LINES: usize = 200;

/// A file before the execution first changed it.
#[derive(Clone, Debug)]
enum Before {
    Missing,
    Text(String),
    /// Binary, too large, a directory or unreadable: compared by size and
    /// modification time only.
    Opaque(Option<(u64, std::time::SystemTime)>),
}

/// The files an execution may have changed, by absolute path.
#[derive(Default)]
pub(crate) struct Changes {
    before: BTreeMap<PathBuf, Before>,
}

fn read(path: &Path) -> Before {
    let meta = match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Before::Missing,
        Err(_) => return Before::Opaque(None),
        Ok(meta) => meta,
    };
    let stamp = Before::Opaque(meta.modified().ok().map(|time| (meta.len(), time)));
    if !meta.is_file() || meta.len() > BYTES {
        return stamp;
    }
    match std::fs::read(path).map(String::from_utf8) {
        Ok(Ok(text)) => Before::Text(text),
        _ => stamp,
    }
}

impl Changes {
    /// Keep `path`'s current content unless this execution already has it.
    pub(crate) fn keep(&mut self, path: PathBuf) {
        if self.before.len() < FILES && !self.before.contains_key(&path) {
            let before = read(&path);
            self.before.insert(path, before);
        }
    }

    /// One diff per kept file that differs now, its path relative to `cwd`
    /// when it is inside it.
    pub(crate) fn diffs(&self, cwd: &Path) -> Vec<Diff> {
        let mut diffs = Vec::new();
        for (path, before) in &self.before {
            let after = read(path);
            let shown = path
                .strip_prefix(cwd)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned();
            let diff = match (before, &after) {
                (Before::Missing, Before::Missing) => continue,
                (Before::Text(old), Before::Text(new)) if old == new => continue,
                (Before::Text(old), Before::Text(new)) => text_diff(old, new),
                (Before::Missing, Before::Text(new)) => text_diff("", new),
                (Before::Text(old), Before::Missing) => text_diff(old, ""),
                (Before::Opaque(Some(old)), Before::Opaque(Some(new))) if old == new => continue,
                (Before::Opaque(_), Before::Opaque(_)) => summary("changed (binary or large)"),
                (Before::Missing, Before::Opaque(_)) => summary("created (binary or large)"),
                (Before::Opaque(_), Before::Missing) => summary("removed"),
                (Before::Opaque(_), Before::Text(_)) | (Before::Text(_), Before::Opaque(_)) => {
                    summary("changed (binary or large)")
                }
            };
            diffs.push(Diff {
                path: Some(shown),
                ..diff
            });
        }
        diffs
    }
}

/// A file that did not exist has no lines, not one empty line.
fn lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

fn summary(text: &str) -> Diff {
    Diff {
        added: 0,
        removed: 0,
        lines: vec![PresentationLine {
            kind: PresentationKind::Summary,
            text: text.into(),
            line: None,
        }],
        path: None,
    }
}

fn text_diff(old: &str, new: &str) -> Diff {
    let mut diff = Diff {
        added: 0,
        removed: 0,
        lines: Vec::new(),
        path: None,
    };
    crate::tools::append_line_diff(&mut diff, &lines(old), &lines(new), Some((1, 1)));
    if diff.lines.len() > LINES {
        let omitted = diff.lines.len() - LINES;
        diff.lines.truncate(LINES);
        diff.lines.push(PresentationLine {
            kind: PresentationKind::Summary,
            text: format!("… {omitted} more lines"),
            line: None,
        });
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_span_the_execution_and_skip_unchanged_files() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            dir.path().join("a.txt"),
            dir.path().join("b.txt"),
            dir.path().join("c.txt"),
        );
        std::fs::write(&a, "one\ntwo\nthree").unwrap();
        std::fs::write(&c, "same").unwrap();
        let mut changes = Changes::default();
        changes.keep(a.clone());
        std::fs::write(&a, "one\n2\nthree").unwrap();
        // Kept once: the second write diffs against the original.
        changes.keep(a.clone());
        std::fs::write(&a, "one\n2\nthree\nfour").unwrap();
        changes.keep(b.clone());
        std::fs::write(&b, "new").unwrap();
        changes.keep(c.clone());
        let diffs = changes.diffs(dir.path());
        let paths: Vec<_> = diffs.iter().map(|d| d.path.as_deref().unwrap()).collect();
        assert_eq!(paths, ["a.txt", "b.txt"]);
        assert_eq!((diffs[0].added, diffs[0].removed), (2, 1));
        assert_eq!((diffs[1].added, diffs[1].removed), (1, 0));
        let removed: Vec<_> = diffs[0]
            .lines
            .iter()
            .filter(|l| l.kind == PresentationKind::Removed)
            .map(|l| (l.text.as_str(), l.line))
            .collect();
        assert_eq!(removed, [("two", Some(2))]);
    }

    #[test]
    fn removals_and_binary_files_are_summarized() {
        let dir = tempfile::tempdir().unwrap();
        let (text, binary) = (dir.path().join("t"), dir.path().join("bin"));
        std::fs::write(&text, "x\ny").unwrap();
        std::fs::write(&binary, [0xff, 0x00]).unwrap();
        let mut changes = Changes::default();
        changes.keep(text.clone());
        changes.keep(binary.clone());
        std::fs::remove_file(&text).unwrap();
        std::fs::remove_file(&binary).unwrap();
        let diffs = changes.diffs(dir.path());
        assert_eq!(diffs.len(), 2);
        let by = |name: &str| {
            diffs
                .iter()
                .find(|d| d.path.as_deref() == Some(name))
                .unwrap()
        };
        assert_eq!((by("t").added, by("t").removed), (0, 2));
        assert_eq!(by("bin").lines[0].text, "removed");
    }
}
