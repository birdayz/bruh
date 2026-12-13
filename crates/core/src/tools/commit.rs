//! Commits a shell command made, for a frontend to show as more than text.
//!
//! Git prints one summary line per commit it makes (`git commit`, `cherry-pick`,
//! `revert`, a merge commit made by `commit`): `[branch abc1234] subject`, with
//! `(root-commit)` before the hash for a repository's first. That line names
//! the commit; one read-only `git show` in the same directory then says the rest
//! (author, date, the whole message, each file's status and counts). The
//! command that asks is the same for every computer, so a remote shell tool runs
//! it through its own transport.

use crate::tool::{Commit, CommitFile, CommitFileStatus, MAX_COMMITS};

/// Files one commit lists at most; the rest are counted.
pub const MAX_COMMIT_FILES: usize = 300;
/// Message text kept per commit, in bytes.
const MAX_MESSAGE_BYTES: usize = 8 * 1024;

/// One commit as git's summary line names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Made {
    pub branch: String,
    pub short: String,
    pub subject: String,
}

/// The commits a command's output says it made, in order, when the command
/// runs git at all. Output that merely contains such a line (a `git log` with
/// a custom format, a file being printed) is not proof, so the command must
/// also be one that commits.
pub fn made(command: &str, output: &str) -> Vec<Made> {
    let commits = ["commit", "cherry-pick", "revert", "merge", "am", "pull", "rebase"];
    let runs_git = command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'))
        .collect::<Vec<_>>()
        .windows(2)
        .any(|w| w[0] == "git" && commits.contains(&w[1]))
        || command.split_whitespace().any(|w| w == "git") && command.contains(" commit");
    if !runs_git {
        return Vec::new();
    }
    let mut found: Vec<Made> = Vec::new();
    for line in output.lines() {
        if let Some(made) = summary(line.trim_end())
            && !found.iter().any(|m| m.short == made.short)
        {
            found.push(made);
            if found.len() == MAX_COMMITS {
                break;
            }
        }
    }
    found
}

/// `[main abc1234] subject`, `[main (root-commit) abc1234] subject`,
/// `[detached HEAD abc1234] subject`.
fn summary(line: &str) -> Option<Made> {
    let rest = line.strip_prefix('[')?;
    let (inside, subject) = rest.split_once("] ")?;
    let (head, short) = inside.rsplit_once(' ')?;
    if !(7..=40).contains(&short.len()) || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let branch = head.strip_suffix(" (root-commit)").unwrap_or(head).trim();
    if branch.is_empty() || subject.trim().is_empty() {
        return None;
    }
    Some(Made {
        branch: branch.into(),
        short: short.into(),
        subject: subject.trim().into(),
    })
}

/// Where the command made its commits: the directory it changed into first,
/// relative to `cwd`, or `cwd` itself.
pub fn directory(command: &str, cwd: &std::path::Path) -> std::path::PathBuf {
    match bruh_shell::describe(command).cd {
        Some(dir) if dir == "~" || dir.starts_with("~/") => match std::env::var_os("HOME") {
            Some(home) => std::path::Path::new(&home).join(dir.trim_start_matches('~').trim_start_matches('/')),
            None => cwd.to_path_buf(),
        },
        Some(dir) => cwd.join(dir),
        None => cwd.to_path_buf(),
    }
}

/// How long the describing `git show` may take before the summary line alone
/// is shown.
pub const SHOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Separates the three parts of what [`show_command`] prints.
const PART: char = '\u{1e}';

/// The shell command that describes `hash` for [`parse`]: the header, then
/// each file's status, then each file's counts, NUL-separated so any path
/// survives. Read-only, with no pager, colour or external diff.
pub fn show_command(hash: &str) -> String {
    debug_assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
    let git = "git -c core.quotepath=off -c color.ui=false --no-pager";
    format!(
        "{git} show -s --format='%H%x00%an%x00%ae%x00%aI%x00%B' {hash} && printf '\\036' && \
         {git} show --format= -z --no-ext-diff -M --name-status {hash} && printf '\\036' && \
         {git} show --format= -z --no-ext-diff -M --numstat {hash}"
    )
}

/// The commit [`show_command`]'s output describes, or `None` when it is not
/// that output (git failed, the hash was not found there).
pub fn parse(made: &Made, output: &str) -> Option<Commit> {
    let mut parts = output.splitn(3, PART);
    let header = parts.next()?;
    let statuses = parts.next().unwrap_or_default();
    let counts = parts.next().unwrap_or_default();
    let mut fields = header.splitn(5, '\0');
    let hash = fields.next()?.trim().to_owned();
    if !hash.starts_with(&made.short) {
        return None;
    }
    let author = fields.next()?.to_owned();
    let email = fields.next()?.to_owned();
    let date = fields.next()?.to_owned();
    let message = fields.next().unwrap_or_default().trim();
    let (subject, body) = match message.split_once('\n') {
        Some((subject, body)) => (subject.trim(), body.trim()),
        None => (message, ""),
    };
    let mut files = statuses_of(statuses);
    for (path, added, removed) in counts_of(counts) {
        if let Some(file) = files.iter_mut().find(|f| f.path == path) {
            file.added = added;
            file.removed = removed;
        }
    }
    let files_omitted = files.len().saturating_sub(MAX_COMMIT_FILES);
    files.truncate(MAX_COMMIT_FILES);
    Some(Commit {
        hash,
        branch: Some(made.branch.clone()),
        subject: if subject.is_empty() { made.subject.clone() } else { clip(subject) },
        body: clip(body),
        author,
        email,
        date,
        files,
        files_omitted,
    })
}

/// What the summary line alone says, when `git show` could not be asked.
pub fn summary_only(made: &Made) -> Commit {
    Commit {
        hash: made.short.clone(),
        branch: Some(made.branch.clone()),
        subject: made.subject.clone(),
        body: String::new(),
        author: String::new(),
        email: String::new(),
        date: String::new(),
        files: Vec::new(),
        files_omitted: 0,
    }
}

fn clip(text: &str) -> String {
    let mut end = text.len().min(MAX_MESSAGE_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// `--name-status -z`: `M\0path\0`, `R100\0old\0new\0`.
fn statuses_of(text: &str) -> Vec<CommitFile> {
    let mut fields = text.trim_start_matches('\n').split('\0').filter(|f| !f.is_empty());
    let mut files = Vec::new();
    while let Some(code) = fields.next() {
        let (status, paired) = match code.as_bytes().first() {
            Some(b'A') => (CommitFileStatus::Added, false),
            Some(b'D') => (CommitFileStatus::Deleted, false),
            Some(b'R') => (CommitFileStatus::Renamed, true),
            Some(b'C') => (CommitFileStatus::Copied, true),
            Some(_) => (CommitFileStatus::Modified, false),
            None => continue,
        };
        let Some(first) = fields.next() else { break };
        let (from, path) = if paired {
            let Some(second) = fields.next() else { break };
            (Some(first.to_owned()), second.to_owned())
        } else {
            (None, first.to_owned())
        };
        files.push(CommitFile { path, status, from, added: None, removed: None });
    }
    files
}

/// `--numstat -z`: `3\t1\tpath\0`, `3\t1\t\0old\0new\0`, `-\t-\tbinary\0`.
fn counts_of(text: &str) -> Vec<(String, Option<usize>, Option<usize>)> {
    let mut fields = text.trim_start_matches('\n').split('\0');
    let mut counts = Vec::new();
    while let Some(field) = fields.next() {
        let mut columns = field.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (columns.next(), columns.next(), columns.next())
        else {
            continue;
        };
        let path = if path.is_empty() {
            // A rename: the old path, then the new one, as their own fields.
            let _from = fields.next();
            match fields.next() {
                Some(new) => new.to_owned(),
                None => break,
            }
        } else {
            path.to_owned()
        };
        counts.push((path, added.parse().ok(), removed.parse().ok()));
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_git_commit_cherry_pick_and_a_first_commit_print() {
        let out = "[main 1a2b3c4] Add the parser\n 2 files changed, 10 insertions(+)\n\
                   [feat/x (root-commit) deadbeef01] First\n[detached HEAD 0123abc] Pick";
        let made = made("git add -A && git commit -m 'Add the parser'", out);
        assert_eq!(
            made.iter().map(|m| (m.branch.as_str(), m.short.as_str(), m.subject.as_str())).collect::<Vec<_>>(),
            [("main", "1a2b3c4", "Add the parser"), ("feat/x", "deadbeef01", "First"), ("detached HEAD", "0123abc", "Pick")]
        );
        assert_eq!(super::made("cd repo && git cherry-pick abc", "[main 1234567] x").len(), 1);
    }

    #[test]
    fn needs_a_committing_git_command_not_just_the_line() {
        assert!(made("cat notes.txt", "[main 1a2b3c4] looks like a commit").is_empty());
        assert!(made("git log --format='[%D %h] %s'", "[main 1a2b3c4] subject").is_empty());
        assert!(made("git commit -m x", "[main zzzzzzz] not hex").is_empty());
        assert!(made("git commit -m x", "[main 1a2b3] too short").is_empty());
    }

    #[test]
    fn parses_header_statuses_counts_renames_and_binaries() {
        let made = Made { branch: "main".into(), short: "1a2b3c4".into(), subject: "s".into() };
        let output = "1a2b3c4d5e6f\0Ada Lovelace\0ada@example.com\x002026-12-13T02:30:00+01:00\0Add the parser\n\nIt reads tokens.\n\x1e\
             \nM\0src/lib.rs\0A\0src/new file.rs\0R087\0old.rs\0moved.rs\0D\0gone.rs\0A\0logo.png\0\x1e\
             \n7\t2\tsrc/lib.rs\x0010\t0\tsrc/new file.rs\x001\t1\t\0old.rs\0moved.rs\x000\t4\tgone.rs\0-\t-\tlogo.png\0";
        let commit = parse(&made, output).unwrap();
        assert_eq!(commit.hash, "1a2b3c4d5e6f");
        assert_eq!((commit.author.as_str(), commit.email.as_str()), ("Ada Lovelace", "ada@example.com"));
        assert_eq!(commit.date, "2026-12-13T02:30:00+01:00");
        assert_eq!((commit.subject.as_str(), commit.body.as_str()), ("Add the parser", "It reads tokens."));
        let files: Vec<_> = commit
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status, f.from.as_deref(), f.added, f.removed))
            .collect();
        use CommitFileStatus::*;
        assert_eq!(files, [
            ("src/lib.rs", Modified, None, Some(7), Some(2)),
            ("src/new file.rs", Added, None, Some(10), Some(0)),
            ("moved.rs", Renamed, Some("old.rs"), Some(1), Some(1)),
            ("gone.rs", Deleted, None, Some(0), Some(4)),
            ("logo.png", Added, None, None, None),
        ]);
    }

    #[test]
    fn output_for_another_commit_or_a_failed_git_is_not_this_commit() {
        let made = Made { branch: "main".into(), short: "1a2b3c4".into(), subject: "s".into() };
        assert!(parse(&made, "fffffff\0a\0b\0c\0m").is_none());
        assert!(parse(&made, "fatal: bad object 1a2b3c4").is_none());
        let only = summary_only(&made);
        assert_eq!((only.hash.as_str(), only.subject.as_str()), ("1a2b3c4", "s"));
    }

    #[cfg(unix)]
    #[test]
    fn show_command_describes_a_real_commit() {
        let dir = tempfile::TempDir::new().unwrap();
        let sh = |script: &str| {
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let printed = sh("git init -q -b main && printf 'a\\nb\\n' > a.txt && git add a.txt && \
                          git -c user.name=Ada -c user.email=ada@example.com commit -q -m 'First' -m 'Body.' && \
                          git mv a.txt b.txt && git -c user.name=Ada -c user.email=ada@example.com commit -m Move");
        let made = made("git commit -m Move", &printed);
        assert_eq!(made.len(), 1, "{printed}");
        let commit = parse(&made[0], &sh(&show_command(&made[0].short))).unwrap();
        assert_eq!(commit.subject, "Move");
        assert_eq!(commit.author, "Ada");
        assert_eq!(commit.files.len(), 1);
        assert_eq!(commit.files[0].status, CommitFileStatus::Renamed);
        assert_eq!((commit.files[0].from.as_deref(), commit.files[0].path.as_str()), (Some("a.txt"), "b.txt"));
    }
}
