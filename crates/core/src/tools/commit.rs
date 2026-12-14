//! Commits a shell command made, for a frontend to show as more than text.
//!
//! Git prints one summary line per commit it makes (`git commit`, `cherry-pick`,
//! `revert`, a merge commit made by `commit`): `[branch abc1234] subject`, with
//! `(root-commit)` before the hash for a repository's first. That line names
//! the commit; one read-only describing script in the same directory (three
//! `git show` calls) then says the rest (author, date, the whole message, each
//! file's status and counts). The script is the same for every computer, `cd`
//! and all, so a remote shell tool runs it through its own transport and its own
//! shell expands `~` ([`describe`]).

use crate::tool::{Commit, CommitFile, CommitFileStatus, MAX_COMMITS};

/// Files one commit lists at most; the rest are counted.
pub(crate) const MAX_COMMIT_FILES: usize = 300;
/// Message text kept per commit, in bytes.
const MAX_MESSAGE_BYTES: usize = 8 * 1024;

/// One commit as git's summary line names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Made {
    pub(crate) branch: String,
    pub(crate) short: String,
    pub(crate) subject: String,
}

/// The commits a command's output says it made, in order. Output that merely
/// contains such a line (a `git log` with a custom format, a file being
/// printed) is not proof, so the command must also run a git subcommand that
/// commits ([`committing_git`]).
pub(crate) fn made(command: &str, output: &str) -> Vec<Made> {
    if committing_git(command).is_none() {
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

/// Git's subcommands that can make a commit and print its summary line.
/// `commit`, `cherry-pick` and `revert` print one per commit. The others print
/// one only on a path that runs `git commit` (`merge --continue`, `rebase
/// --continue` after a conflict); a plain merge, rebase, `am` or `pull` prints
/// none, and its commits are not seen.
const COMMITTING: [&str; 7] = [
    "commit",
    "cherry-pick",
    "revert",
    "merge",
    "am",
    "pull",
    "rebase",
];

/// When `command` runs `git <subcommand>` for one of [`COMMITTING`], after any
/// of git's own options (`git -c user.name=x -C repo cherry-pick …`), anywhere
/// in it and through a launcher (`sudo`, `env`, `timeout`, …): the directory
/// its `-C` options name together, if any. The shell parse decides what is a
/// command, so `echo git commit` is not one.
fn committing_git(command: &str) -> Option<Option<String>> {
    bruh_shell::invocations(command)
        .iter()
        .find_map(|invocation| git_directory(invocation.name.as_deref()?, &invocation.args))
}

/// Programs that run the command after their own options, and those options
/// that take the next word as a value.
const LAUNCHERS: [(&str, &[&str]); 8] = [
    (
        "sudo",
        &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U"],
    ),
    ("env", &["-u", "-C", "-S"]),
    ("timeout", &["-s", "-k"]),
    ("nice", &["-n"]),
    ("xargs", &["-n", "-I", "-L", "-P", "-s", "-d", "-E"]),
    ("command", &[]),
    ("exec", &["-a"]),
    ("nohup", &[]),
];

fn git_directory(name: &str, args: &[Option<String>]) -> Option<Option<String>> {
    if let Some((launcher, valued)) = LAUNCHERS.iter().find(|(launcher, _)| *launcher == name) {
        let mut i = 0;
        while let Some(arg) = args.get(i).and_then(Option::as_deref) {
            if arg.starts_with('-') {
                i += if valued.contains(&arg) { 2 } else { 1 };
            } else if *launcher == "env" && is_assignment(arg) {
                i += 1;
            } else {
                break;
            }
        }
        if *launcher == "timeout" {
            i += 1; // its duration
        }
        let next = bruh_shell::program_name(args.get(i)?.as_deref()?)?;
        return git_directory(&next, args.get(i + 1..)?);
    }
    if name != "git" {
        return None;
    }
    // Options of git itself that take the next word as their value.
    const VALUED: [&str; 6] = [
        "-c",
        "-C",
        "--git-dir",
        "--work-tree",
        "--namespace",
        "--exec-path",
    ];
    let mut dir: Option<String> = None;
    let mut i = 0;
    while let Some(arg) = args.get(i).and_then(Option::as_deref) {
        if !arg.starts_with('-') {
            return COMMITTING.contains(&arg).then_some(dir);
        }
        if arg == "-C"
            && let Some(next) = args.get(i + 1).and_then(Option::as_deref)
        {
            // `git -C a -C b` is `a/b`, as git reads it.
            dir = Some(match dir {
                Some(dir) if !next.starts_with('/') => format!("{dir}/{next}"),
                _ => next.to_owned(),
            });
        }
        i += if VALUED.contains(&arg) { 2 } else { 1 };
    }
    None
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !name.as_bytes()[0].is_ascii_digit()
    })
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
    // A first commit's marker, in whatever language git speaks here.
    let branch = match head.strip_suffix(')').and_then(|h| h.rsplit_once(" (")) {
        Some((branch, _)) => branch,
        None => head,
    }
    .trim();
    if branch.is_empty() || subject.trim().is_empty() {
        return None;
    }
    Some(Made {
        branch: branch.into(),
        short: short.into(),
        subject: subject.trim().into(),
    })
}

/// The commits `command` made, each described by `run`: it runs a shell script
/// in the command's working directory on the same computer within the time
/// it is given, and gives back what it printed when it exited 0 with all of
/// its output, else `None`. All of them share one [`SHOW_TIMEOUT`]; a commit
/// not described by then keeps what its summary line says.
pub async fn describe<F, Fut>(command: &str, output: &str, run: F) -> Vec<Commit>
where
    F: Fn(String, std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    let made = made(command, output);
    if made.is_empty() {
        return Vec::new();
    }
    let cd = bruh_shell::describe(command).cd;
    let git_dir = committing_git(command).flatten();
    let deadline = tokio::time::Instant::now() + SHOW_TIMEOUT;
    let mut commits = Vec::with_capacity(made.len());
    for made in &made {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let described = if left.is_zero() {
            None
        } else {
            tokio::time::timeout(
                left,
                run(
                    show_in(cd.as_deref(), git_dir.as_deref(), &made.short),
                    left,
                ),
            )
            .await
            .ok()
            .flatten()
            // More than a description: whatever the transport allowed.
            .filter(|out| out.len() <= MAX_SHOW_BYTES)
        };
        commits.push(
            described
                .and_then(|out| parse(made, &out))
                .unwrap_or_else(|| summary_only(made)),
        );
    }
    commits
}

/// [`show_command`] in the directory a leading `cd` of the command changed
/// into (a relative one from where it ran, `~` as that computer's shell
/// expands it), then the one its committing `git -C` named.
pub(crate) fn show_in(cd: Option<&str>, git_dir: Option<&str>, hash: &str) -> String {
    let mut script = String::new();
    for dir in [cd, git_dir].into_iter().flatten() {
        script.push_str(&format!("cd -- {} && ", shell_dir(dir)));
    }
    script + &show_command(hash)
}

/// `dir` as one shell word, with a leading `~` left for the shell to expand.
fn shell_dir(dir: &str) -> String {
    use crate::process_run::quote;
    if dir == "~" {
        "~".into()
    } else if let Some(rest) = dir.strip_prefix("~/") {
        format!("~/{}", quote(rest))
    } else {
        quote(dir)
    }
}

/// How long describing all of one call's commits may take before the rest
/// keep their summary lines alone.
pub const SHOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What one describing script may print before the summary line alone is
/// shown instead: enough for [`MAX_COMMIT_FILES`] files' worth many times over.
pub const MAX_SHOW_BYTES: usize = 4 * 1024 * 1024;

/// Separates the three parts of what [`show_command`] prints.
const PART: char = '\u{1e}';

/// The shell command that describes `hash` for [`parse`]: the header, then
/// each file's status, then each file's counts, NUL-separated so any path
/// survives. Read-only, with no pager, colour or external diff; git's own
/// complaints are discarded, since a transport may mix them into the output.
/// The hash is a commit even where a file or ref has its name, and a merge's
/// files and counts are both against its first parent, so they agree.
pub(crate) fn show_command(hash: &str) -> String {
    debug_assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
    // A user's log.showSignature would print a signature check into the lists.
    let git = "git -c core.quotepath=off -c color.ui=false -c log.showSignature=false --no-pager";
    // Quoted: `^` means something to some shells (zsh's extendedglob).
    let rev = format!("'{hash}^{{commit}}'");
    // `-m --first-parent` rather than `--diff-merges`, which git before 2.31
    // does not know.
    let first = "-m --first-parent";
    format!(
        "{git} show -s --format='%H%x00%an%x00%ae%x00%aI%x00%B' {rev} -- 2>/dev/null && printf '\\036' && \
         {git} show --format= -z --no-ext-diff -M {first} --name-status {rev} -- 2>/dev/null && printf '\\036' && \
         {git} show --format= -z --no-ext-diff -M {first} --numstat {rev} -- 2>/dev/null"
    )
}

/// The commit [`show_command`]'s output describes, or `None` when it is not
/// that output (git failed, the hash was not found there). Text a login shell
/// printed first is skipped. Output that stops short of its file counts gives
/// the commit without files rather than files that would read as binary.
pub(crate) fn parse(made: &Made, output: &str) -> Option<Commit> {
    let start = output
        .match_indices(&made.short)
        .map(|(at, _)| at)
        .find(|&at| at == 0 || output.as_bytes()[at - 1] == b'\n')?;
    let mut parts = output[start..].splitn(3, PART);
    let header = parts.next()?;
    let (statuses, counts) = match (parts.next(), parts.next()) {
        (Some(statuses), Some(counts)) => (statuses, counts),
        _ => ("", ""),
    };
    let mut fields = header.splitn(5, '\0');
    let hash = fields.next()?.trim().to_owned();
    if !hash.starts_with(&made.short) {
        return None;
    }
    let author = fields.next()?.to_owned();
    let email = fields.next()?.to_owned();
    let date = fields.next()?.to_owned();
    let message = fields.next().unwrap_or_default().trim();
    // Git's subject is the first paragraph, its lines joined, as its own
    // summary line shows it.
    let (paragraph, body) = match message.split_once("\n\n") {
        Some((subject, body)) => (subject, body.trim()),
        None => (message, ""),
    };
    let subject = paragraph
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    let subject = subject.as_str();
    let mut files = statuses_of(statuses);
    let files_omitted = files.len().saturating_sub(MAX_COMMIT_FILES);
    files.truncate(MAX_COMMIT_FILES);
    let index: std::collections::HashMap<String, usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.clone(), i))
        .collect();
    let (mut total_added, mut total_removed) = (0, 0);
    let mut counted = vec![false; files.len()];
    for (path, added, removed) in counts_of(counts) {
        total_added += added.unwrap_or(0);
        total_removed += removed.unwrap_or(0);
        if let Some(&i) = index.get(&path) {
            files[i].added = added;
            files[i].removed = removed;
            counted[i] = true;
        }
    }
    // Counts cut off part way would leave later files reading as binary.
    if counted.contains(&false) {
        files.clear();
    }
    Some(Commit {
        hash,
        branch: Some(made.branch.clone()),
        subject: if subject.is_empty() {
            made.subject.clone()
        } else {
            clip(subject)
        },
        body: clip(body),
        author,
        email,
        date,
        files,
        files_omitted,
        added: total_added,
        removed: total_removed,
    })
}

/// What the summary line alone says, when `git show` could not be asked; its
/// hash is the line's abbreviation.
pub(crate) fn summary_only(made: &Made) -> Commit {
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
        added: 0,
        removed: 0,
    }
}

fn clip(text: &str) -> String {
    let mut text = text.to_owned();
    crate::tool::clip_to(&mut text, MAX_MESSAGE_BYTES);
    text
}

/// `--name-status -z`: `M\0path\0`, `R100\0old\0new\0`.
fn statuses_of(text: &str) -> Vec<CommitFile> {
    let mut fields = text
        .trim_start_matches('\n')
        .split('\0')
        .filter(|f| !f.is_empty());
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
        files.push(CommitFile {
            path,
            status,
            from,
            added: None,
            removed: None,
        });
    }
    files
}

/// `--numstat -z`: `3\t1\tpath\0`, `3\t1\t\0old\0new\0`, `-\t-\tbinary\0`.
fn counts_of(text: &str) -> Vec<(String, Option<usize>, Option<usize>)> {
    let mut fields = text.trim_start_matches('\n').split('\0');
    let mut counts = Vec::new();
    while let Some(field) = fields.next() {
        let mut columns = field.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) =
            (columns.next(), columns.next(), columns.next())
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
                   [feat/x (root-commit) deadbeef01] First\n[dev (Basis-Commit) 1234abc] Erste\n[detached HEAD 0123abc] Pick";
        let made = made("git add -A && git commit -m 'Add the parser'", out);
        assert_eq!(
            made.iter()
                .map(|m| (m.branch.as_str(), m.short.as_str(), m.subject.as_str()))
                .collect::<Vec<_>>(),
            [
                ("main", "1a2b3c4", "Add the parser"),
                ("feat/x", "deadbeef01", "First"),
                ("dev", "1234abc", "Erste"),
                ("detached HEAD", "0123abc", "Pick")
            ]
        );
        assert_eq!(
            super::made("cd repo && git cherry-pick abc", "[main 1234567] x").len(),
            1
        );
    }

    #[test]
    fn needs_a_committing_git_command_not_just_the_line() {
        assert!(made("cat notes.txt", "[main 1a2b3c4] looks like a commit").is_empty());
        assert!(made("git log --format='[%D %h] %s'", "[main 1a2b3c4] subject").is_empty());
        // " commit" in an argument is not the subcommand.
        assert!(
            made(
                "git log --format='[%D %h] %s' --grep=' commit'",
                "[main 1a2b3c4] subject"
            )
            .is_empty()
        );
        assert!(made("echo 'git commit'", "[main 1a2b3c4] subject").is_empty());
        // Words of another command are not git running.
        assert!(made("echo git commit", "[main 1a2b3c4] subject").is_empty());
        assert!(made("true git commit", "[main 1a2b3c4] subject").is_empty());
        // Somebody's script called git is not git, through a launcher either.
        assert!(made("./git commit", "[main 1a2b3c4] subject").is_empty());
        assert!(made("sudo ./git commit", "[main 1a2b3c4] subject").is_empty());
        assert!(made("git commit -m x", "[main zzzzzzz] not hex").is_empty());
        assert!(made("git commit -m x", "[main 1a2b3] too short").is_empty());
    }

    #[test]
    fn git_options_before_the_subcommand_are_skipped() {
        for command in [
            "git -c user.name=x cherry-pick abc",
            "git -C repo revert HEAD",
            "git -c 'user.name=Ada Lovelace' --no-pager -C \"my repo\" merge --no-ff b",
            "GIT_CONFIG_GLOBAL=/dev/null git --git-dir .git commit -m x",
            "cd a && (git am < p.mbox)",
            "X=1 Y=2 git commit -m x",
            "printf x > a\ngit commit -am x",
            "if true; then git commit -m x; fi",
            "for f in a b; do git commit -m \"$f\"; done",
            "{ git commit -m x; }",
            "sudo -u me git commit -m x",
            "env -i GIT_AUTHOR_NAME=x git commit -m x",
            "timeout -s KILL 60 git commit -m x",
            "/usr/bin/git revert HEAD",
            "nice -n 5 git cherry-pick abc",
            "xargs -n1 git commit -m",
            "command git commit -m x",
            "exec -a g git commit -m x",
            "nohup git commit -m x",
            "env -u HOME git commit -m x",
            "make && git commit -m x",
        ] {
            assert!(committing_git(command).is_some(), "{command}");
        }
        assert!(committing_git("git -C repo log").is_none());
        assert!(committing_git("git -c commit.gpgsign=false status").is_none());
        // Where the commit is: `-C`s as git composes them.
        assert_eq!(
            committing_git("git -C a -C b commit -m x"),
            Some(Some("a/b".into()))
        );
        assert_eq!(committing_git("git commit -m x"), Some(None));
    }

    #[test]
    fn at_most_sixteen_commits_three_hundred_files_and_eight_kib_of_message() {
        let out: String = (0..17)
            .map(|i| format!("[main {:07x}] c{i}\n", 0x1000000 + i))
            .collect();
        assert_eq!(
            made("git rebase main", &out).len(),
            crate::tool::MAX_COMMITS
        );

        let made = Made {
            branch: "main".into(),
            short: "1a2b3c4".into(),
            subject: "s".into(),
        };
        let statuses: String = (0..301).map(|i| format!("M\0f{i}\0")).collect();
        let counts: String = (0..301).map(|i| format!("1\t0\tf{i}\0")).collect();
        // The body ends in multibyte text across the cut.
        let body = format!("{}{}", "x".repeat(MAX_MESSAGE_BYTES - 1), "é".repeat(10));
        let output = format!("1a2b3c4d\0A\0a@b\0d\0subject\n\n{body}\x1e{statuses}\x1e{counts}");
        let commit = parse(&made, &output).unwrap();
        assert_eq!(
            (commit.files.len(), commit.files_omitted),
            (MAX_COMMIT_FILES, 1)
        );
        assert_eq!(commit.files[299].added, Some(1));
        assert!(commit.body.len() <= MAX_MESSAGE_BYTES);
        assert!(commit.body.starts_with("xxx"));
    }

    #[test]
    fn login_noise_is_skipped_and_cut_off_output_lists_no_files() {
        let made = Made {
            branch: "main".into(),
            short: "1a2b3c4".into(),
            subject: "s".into(),
        };
        let noisy = "Welcome to the box\n1a2b3c4d\0A\0a@b\0d\0Subject\x1eM\0f\0\x1e1\t0\tf\0";
        let commit = parse(&made, noisy).unwrap();
        assert_eq!(
            (commit.subject.as_str(), commit.files.len()),
            ("Subject", 1)
        );
        // Stopped inside the counts: no files either, rather than some read
        // as binary.
        let short = "1a2b3c4d\0A\0a@b\0d\0Subject\x1eM\0f\0M\0g\0\x1e1\t0\tf\0";
        assert_eq!(parse(&made, short).unwrap().files.len(), 0);
        // Stopped inside the statuses: the header, but no files to misread.
        let cut = "1a2b3c4d\0A\0a@b\0d\0Subject\x1eM\0f\0M\0g";
        let commit = parse(&made, cut).unwrap();
        assert_eq!(
            (commit.subject.as_str(), commit.files.len()),
            ("Subject", 0)
        );
    }

    #[test]
    fn the_describing_script_changes_into_the_commands_directory() {
        assert!(show_in(None, None, "abc1234").starts_with("git "));
        assert!(show_in(Some("repo"), None, "abc1234").starts_with("cd -- repo && git "));
        assert!(
            show_in(Some("~/my repo"), None, "abc1234").starts_with("cd -- ~/'my repo' && git ")
        );
        assert!(show_in(Some("it's"), None, "abc1234").starts_with(r"cd -- 'it'\''s' && git "));
        assert!(
            show_in(Some("a"), Some("sub/repo"), "abc1234")
                .starts_with("cd -- a && cd -- sub/repo && git ")
        );
    }

    #[test]
    fn parses_header_statuses_counts_renames_and_binaries() {
        let made = Made {
            branch: "main".into(),
            short: "1a2b3c4".into(),
            subject: "s".into(),
        };
        let output = "1a2b3c4d5e6f\0Ada Lovelace\0ada@example.com\x002026-12-13T02:30:00+01:00\0Add the parser\n\nIt reads tokens.\n\x1e\
             \nM\0src/lib.rs\0A\0src/new file.rs\0R087\0old.rs\0moved.rs\0D\0gone.rs\0A\0logo.png\0\x1e\
             \n7\t2\tsrc/lib.rs\x0010\t0\tsrc/new file.rs\x001\t1\t\0old.rs\0moved.rs\x000\t4\tgone.rs\0-\t-\tlogo.png\0";
        let commit = parse(&made, output).unwrap();
        assert_eq!(commit.hash, "1a2b3c4d5e6f");
        assert_eq!(
            (commit.author.as_str(), commit.email.as_str()),
            ("Ada Lovelace", "ada@example.com")
        );
        assert_eq!(commit.date, "2026-12-13T02:30:00+01:00");
        assert_eq!(
            (commit.subject.as_str(), commit.body.as_str()),
            ("Add the parser", "It reads tokens.")
        );
        let files: Vec<_> = commit
            .files
            .iter()
            .map(|f| {
                (
                    f.path.as_str(),
                    f.status,
                    f.from.as_deref(),
                    f.added,
                    f.removed,
                )
            })
            .collect();
        use CommitFileStatus::*;
        assert_eq!(
            files,
            [
                ("src/lib.rs", Modified, None, Some(7), Some(2)),
                ("src/new file.rs", Added, None, Some(10), Some(0)),
                ("moved.rs", Renamed, Some("old.rs"), Some(1), Some(1)),
                ("gone.rs", Deleted, None, Some(0), Some(4)),
                ("logo.png", Added, None, None, None),
            ]
        );
    }

    #[test]
    fn output_for_another_commit_or_a_failed_git_is_not_this_commit() {
        let made = Made {
            branch: "main".into(),
            short: "1a2b3c4".into(),
            subject: "s".into(),
        };
        assert!(parse(&made, "fffffff\0a\0b\0c\0m").is_none());
        assert!(parse(&made, "fatal: bad object 1a2b3c4").is_none());
        let only = summary_only(&made);
        assert_eq!(
            (only.hash.as_str(), only.subject.as_str()),
            ("1a2b3c4", "s")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn all_of_a_calls_commits_share_one_deadline() {
        let output = "[main 1a2b3c4] First\n[main 5e6f7a8] Second\n";
        let asked = std::sync::Mutex::new(Vec::new());
        let commits = describe("git cherry-pick a b", output, |script, left| {
            asked.lock().unwrap().push((script, left));
            // Never answers: the deadline is the only way out.
            std::future::pending::<Option<String>>()
        })
        .await;
        let asked = asked.into_inner().unwrap();
        // The first took the whole budget; the second was never asked.
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].1, SHOW_TIMEOUT);
        let subjects: Vec<_> = commits
            .iter()
            .map(|c| (c.hash.as_str(), c.author.as_str()))
            .collect();
        assert_eq!(subjects, [("1a2b3c4", ""), ("5e6f7a8", "")]);
    }

    #[tokio::test]
    async fn more_than_a_description_is_no_description() {
        let header = "1a2b3c4d\0A\0a@b\0d\0Subject\x1e\x1e";
        let big = format!("{header}{}", "x".repeat(MAX_SHOW_BYTES));
        let commits = describe("git commit", "[main 1a2b3c4] s", |_, _| {
            let big = big.clone();
            async move { Some(big) }
        })
        .await;
        assert_eq!(commits[0].author, "");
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
        let printed = sh(
            "git init -q -b main && printf 'a\\nb\\n' > a.txt && git add a.txt && \
                          git -c user.name=Ada -c user.email=ada@example.com commit -q -m 'First' -m 'Body.' && \
                          git mv a.txt b.txt && git -c user.name=Ada -c user.email=ada@example.com commit -m Move",
        );
        let made = made("git commit -m Move", &printed);
        assert_eq!(made.len(), 1, "{printed}");
        let commit = parse(&made[0], &sh(&show_command(&made[0].short))).unwrap();
        assert_eq!(commit.subject, "Move");
        assert_eq!(commit.author, "Ada");
        assert_eq!(commit.files.len(), 1);
        assert_eq!(commit.files[0].status, CommitFileStatus::Renamed);
        assert_eq!(
            (
                commit.files[0].from.as_deref(),
                commit.files[0].path.as_str()
            ),
            (Some("a.txt"), "b.txt")
        );
        // A conflicted merge, committed, that takes the side's version: its
        // summary line is printed, and its files and counts are both against
        // its first parent (a combined diff would list nothing).
        let ada = "git -c user.name=Ada -c user.email=ada@example.com";
        let merged = sh(&format!(
            "git checkout -q -b side && printf 'side\\n' > b.txt && printf 's\\n' > s.txt && git add -A && {ada} commit -qm Side && \
             git checkout -q main && printf 'main\\n' > b.txt && git add -A && {ada} commit -qm Main && \
             ({ada} merge -q side >/dev/null 2>&1 || true) && printf 'side\\n' > b.txt && git add b.txt && \
             {ada} commit -m 'Merge side' -m 'Resolved.'"
        ));
        let made = super::made("git commit -m 'Merge side'", &merged);
        assert_eq!(made.len(), 1, "{merged}");
        // A file named like the hash does not stop it.
        sh(&format!("printf x > {}", made[0].short));
        let commit = parse(&made[0], &sh(&show_command(&made[0].short))).unwrap();
        assert_eq!(
            (commit.subject.as_str(), commit.body.as_str()),
            ("Merge side", "Resolved.")
        );
        let files: Vec<_> = commit
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.added, f.removed))
            .collect();
        assert_eq!(
            files,
            [("b.txt", Some(1), Some(1)), ("s.txt", Some(1), Some(0))]
        );
        assert_eq!((commit.added, commit.removed), (2, 1));
        // A subject over two lines is one, as git's summary line has it.
        let two = sh(&format!(
            "printf z > z.txt && git add z.txt && {ada} commit -m \"Fix the parser
when input is empty\" -m 'Body.'"
        ));
        let made = super::made("git commit", &two);
        assert_eq!(made[0].subject, "Fix the parser when input is empty");
        let commit = parse(&made[0], &sh(&show_command(&made[0].short))).unwrap();
        assert_eq!(
            (commit.subject.as_str(), commit.body.as_str()),
            ("Fix the parser when input is empty", "Body.")
        );
    }
}
