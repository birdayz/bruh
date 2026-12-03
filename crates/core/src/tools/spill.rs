//! Keep oversized model-facing output out of the context window without losing
//! it: the model gets a bounded head and the path of a file holding the whole.
//!
//! Shared by the MCP wrapper, the `bash` tool and script results. Plain strings
//! only; nothing here assumes a terminal. Writing is blocking I/O, so async
//! callers use `spawn_blocking` for text that may be megabytes.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Hard ceiling on total captured stdout+stderr bytes streamed to disk by `bash`,
/// so runaway producers cannot exhaust disk.
pub const MAX_SPILL_BYTES: usize = 64 * 1024 * 1024;

/// Default text extension for spilled output files.
pub const SPILL_EXTENSION: &str = "txt";

/// Producer kinds whose spilled output files follow `bruh-<kind>-*.<ext>`.
pub const SPILL_KINDS: &[&str] = &[
    Spill::BASH.kind,
    Spill::MCP_DIAGNOSTIC.kind,
    Spill::mcp("").kind,
    Spill::SCRIPT.kind,
];

/// Who produced an oversized text, for naming its file and its marker.
#[derive(Clone, Copy, Debug)]
pub struct Spill<'a> {
    /// The producer: `mcp`, `mcp-diagnostic`, `bash`, `script`.
    pub kind: &'a str,
    /// A label such as an MCP tool name; sanitized and shortened. May be empty.
    pub name: &'a str,
    /// File extension without the dot.
    pub extension: &'a str,
    /// Where the file lives, for a reader whose commands may run elsewhere,
    /// e.g. "on the controller". Empty says nothing.
    pub place: &'a str,
}

impl Spill<'static> {
    /// Descriptor for oversized `bash` output saved on the controller.
    pub const BASH: Self = Self {
        kind: "bash",
        name: "",
        extension: SPILL_EXTENSION,
        place: "on the controller",
    };

    /// Descriptor for oversized `script` output.
    pub const SCRIPT: Self = Self {
        kind: "script",
        name: "output",
        extension: SPILL_EXTENSION,
        place: "",
    };

    /// Descriptor for oversized MCP transport diagnostics.
    pub const MCP_DIAGNOSTIC: Self = Self {
        kind: "mcp-diagnostic",
        name: "",
        extension: SPILL_EXTENSION,
        place: "",
    };
}

impl<'a> Spill<'a> {
    /// Descriptor for oversized MCP tool output.
    pub const fn mcp(tool: &'a str) -> Self {
        Self {
            kind: "mcp",
            name: tool,
            extension: SPILL_EXTENSION,
            place: "",
        }
    }
}

fn private_directory(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(std::io::Error::other(format!(
            "{} is not a safe directory",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(std::io::Error::other(format!(
                "{} is not an owner-only directory",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Select private managed overflow storage, or the existing temporary directory
/// when no session storage is available. Refuse symlinks and unsafe ownership or
/// modes rather than advertising an output file somewhere else.
pub fn output_dir(scratchpad: Option<&Path>) -> std::io::Result<PathBuf> {
    let Some(root) = scratchpad else {
        return Ok(std::env::temp_dir());
    };
    private_directory(root)?;
    let outputs = root.join("outputs");
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&outputs) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    private_directory(&outputs)?;
    Ok(outputs)
}

/// Whether `dir` is a valid spill output directory produced by [`output_dir`]:
/// either the system temporary directory or an owner-only `.../scratch/<64-hex>/outputs`
/// directory.
pub fn is_trusted_spill_dir(dir: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    let Ok(canon_dir) = std::fs::canonicalize(dir) else {
        return false;
    };
    if let Ok(canon_tmp) = std::fs::canonicalize(std::env::temp_dir())
        && canon_dir == canon_tmp
    {
        return true;
    }
    dir.file_name().and_then(|n| n.to_str()) == Some("outputs")
        && private_directory(dir).is_ok()
        && dir.parent().is_some_and(|root| {
            private_directory(root).is_ok()
                && root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|hash| {
                        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                && root
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("scratch")
        })
}

/// Whether `path`'s filename matches `bruh-<kind>-*.<ext>` for a known spill kind.
pub fn has_spill_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(rest) = SPILL_KINDS
        .iter()
        .find_map(|kind| name.strip_prefix(&format!("bruh-{kind}-")))
    else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(&format!(".{SPILL_EXTENSION}")) else {
        return false;
    };
    !stem.is_empty()
}

/// Parse the path from a trailing [`Spill::note`] or [`Spill::killed_note`] marker:
/// `[truncated: ...; (full output|captured prefix) saved [place ]to PATH]`.
pub fn parse_marker_path(text: &str) -> Option<PathBuf> {
    if !text.ends_with(']') {
        return None;
    }
    let marker_start = if let Some(idx) = text.rfind("\n\n[truncated: ") {
        idx + 2
    } else if text.starts_with("[truncated: ") {
        0
    } else {
        return None;
    };
    let marker = &text[marker_start..text.len() - 1];
    if marker.contains(']') {
        return None;
    }
    let after_saved = marker
        .find("full output saved ")
        .map(|i| &marker[i + "full output saved ".len()..])
        .or_else(|| {
            marker
                .find("captured prefix saved ")
                .map(|i| &marker[i + "captured prefix saved ".len()..])
        })?;
    let to_idx = after_saved.find("to ")?;
    let path_str = after_saved[to_idx + "to ".len()..].trim();
    (!path_str.is_empty()).then(|| PathBuf::from(path_str))
}

impl Spill<'_> {
    /// Save overflow in this invocation's scratchpad, with an explicit bounded
    /// failure notice if its managed output directory cannot be used.
    pub fn cap_in_scratchpad(&self, text: String, max: usize, scratchpad: Option<&Path>) -> String {
        if text.len() <= max {
            return text;
        }
        match output_dir(scratchpad) {
            Ok(dir) => self.cap(text, max, &dir),
            Err(error) => {
                let mut head = max;
                while head > 0 && !text.is_char_boundary(head) {
                    head -= 1;
                }
                let note = self.note(head, text.len(), &Err(error));
                format!("{}\n\n{note}", &text[..head])
            }
        }
    }

    /// The head of `text`, cut on a character boundary, then a marker naming
    /// the file that holds all of it. Text within `max` is returned unchanged.
    pub fn cap(&self, text: String, max: usize, dir: &Path) -> String {
        if text.len() <= max {
            return text;
        }
        let mut head = max;
        while head > 0 && !text.is_char_boundary(head) {
            head -= 1;
        }
        let marker = self.marker(&text, head, dir);
        format!("{}\n\n{marker}", &text[..head])
    }

    /// Save `full` and describe it: `[truncated: SHOWN of TOTAL bytes shown;
    /// full output saved to PATH]`, or why it could not be saved.
    pub fn marker(&self, full: &str, shown: usize, dir: &Path) -> String {
        self.note(shown, full.len(), &self.save(full, dir))
    }

    fn place_prefix(&self) -> String {
        if self.place.is_empty() {
            String::new()
        } else {
            format!("{} ", self.place)
        }
    }

    /// The marker for a text of `total` bytes of which `shown` remain, given
    /// the outcome of [`Spill::save`]. For callers that cut text themselves.
    pub fn note(&self, shown: usize, total: usize, saved: &std::io::Result<PathBuf>) -> String {
        let place = self.place_prefix();
        let whereabouts = match saved {
            Ok(path) => format!("full output saved {place}to {}", path.display()),
            Err(error) => format!("full output could not be saved: {error}"),
        };
        format!("[truncated: {shown} of {total} bytes shown; {whereabouts}]")
    }

    /// The marker when streaming output hit `max_bytes` and the command was
    /// killed, saving a prefix when possible.
    pub fn killed_note(
        &self,
        shown: usize,
        max_bytes: usize,
        saved: &std::io::Result<PathBuf>,
    ) -> String {
        let place = self.place_prefix();
        let whereabouts = match saved {
            Ok(path) => format!("captured prefix saved {place}to {}", path.display()),
            Err(error) => format!("captured prefix could not be saved: {error}"),
        };
        format!(
            "[truncated: {shown} of >{max_bytes} bytes shown; output exceeded {} MiB limit and command was killed; {whereabouts}]",
            max_bytes / (1024 * 1024)
        )
    }

    fn file_prefix(&self) -> String {
        let name: String = self
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        if name.is_empty() {
            format!("bruh-{}-", self.kind)
        } else {
            format!("bruh-{}-{name}-", self.kind)
        }
    }

    /// Create a new owner-only temporary spill file in `dir` using this
    /// spill descriptor's naming scheme.
    pub fn create_temp(&self, dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
        tempfile::Builder::new()
            .prefix(&self.file_prefix())
            .suffix(&format!(".{}", self.extension))
            .tempfile_in(dir)
    }

    /// Write `text` to a new file in `dir`, readable by its owner only: output
    /// may hold anything the producer could read, and the directory is shared.
    pub fn save(&self, text: &str, dir: &Path) -> std::io::Result<PathBuf> {
        let mut file = self.create_temp(dir)?;
        file.write_all(text.as_bytes())?;
        let (_, path) = file.keep().map_err(|error| error.error)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn managed_outputs_are_private_and_refuse_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = output_dir(Some(root.path())).unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let file = Spill::BASH.save("secret", &dir).unwrap();
        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let other = tempfile::tempdir().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        symlink(other.path(), &dir).unwrap();
        let shown = Spill::BASH.cap_in_scratchpad("0123456789".into(), 3, Some(root.path()));
        assert!(shown.starts_with("012\n\n[truncated:"));
        assert!(shown.contains("full output could not be saved"));
        assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
    }

    #[test]
    fn short_text_is_returned_and_nothing_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Spill::BASH.cap("small".into(), 5, dir.path()), "small");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_marker_names_the_place_and_the_file_holds_everything() {
        let dir = tempfile::tempdir().unwrap();
        let full = format!("ab{}", "é".repeat(10));
        let shown = Spill::BASH.cap(full.clone(), 3, dir.path());
        let prefix =
            "ab\n\n[truncated: 2 of 22 bytes shown; full output saved on the controller to ";
        assert!(shown.starts_with(prefix), "{shown}");
        let path = Path::new(shown[prefix.len()..].trim_end_matches(']'));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("bruh-bash-") && name.ends_with(".txt"),
            "{name}"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), full);
        assert_eq!(parse_marker_path(&shown).as_deref(), Some(path));
        assert!(has_spill_filename(path));
    }

    #[test]
    fn killed_marker_and_trusted_dir_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = Spill::BASH.create_temp(dir.path()).unwrap();
        let path = tmp.path().to_path_buf();
        assert!(has_spill_filename(&path));
        let note = Spill::BASH.killed_note(10, MAX_SPILL_BYTES, &Ok(path.clone()));
        assert!(
            note.contains("64 MiB limit and command was killed"),
            "{note}"
        );
        assert!(
            note.contains("captured prefix saved on the controller to "),
            "{note}"
        );
        assert_eq!(parse_marker_path(&note).as_deref(), Some(path.as_path()));
        assert!(is_trusted_spill_dir(&std::env::temp_dir()));
        assert!(!is_trusted_spill_dir(dir.path()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let scratch_root = dir.path().join("scratch").join("a".repeat(64));
            std::fs::create_dir_all(&scratch_root).unwrap();
            std::fs::set_permissions(&scratch_root, std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let outputs = output_dir(Some(&scratch_root)).unwrap();
            assert!(is_trusted_spill_dir(&outputs));
        }
    }

    #[test]
    fn producer_descriptors_round_trip_through_spill_filename_check() {
        let dir = tempfile::tempdir().unwrap();
        for spill in [
            Spill::BASH,
            Spill::mcp("search"),
            Spill::MCP_DIAGNOSTIC,
            Spill::SCRIPT,
        ] {
            let tmp = spill.create_temp(dir.path()).unwrap();
            assert!(
                has_spill_filename(tmp.path()),
                "expected valid spill filename for {}",
                tmp.path().display()
            );
        }
        assert!(!has_spill_filename(Path::new("/tmp/bruh-other-123.txt")));
        assert!(!has_spill_filename(Path::new("/tmp/bruh-bash-123.log")));
        assert!(!has_spill_filename(Path::new("/tmp/bruh-bash-.txt")));
    }
}
