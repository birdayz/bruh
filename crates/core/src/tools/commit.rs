//! Commits a shell command made and pushes it sent, for a frontend to show as
//! more than text.
//!
//! The command says whether to look: its shell parse runs git with a
//! subcommand that can commit or push. Git then says what happened. A read-only
//! snapshot before the command and another after it ([`watch`], [`describe`])
//! give the `HEAD` reflog entries the command added, which name the commits it
//! made (also under `-q`, and a merge's or a rebase's), and the remote-tracking
//! refs a push moved. Git's summary line, `[branch abc1234] subject`, still
//! names a commit no snapshot saw (one in another repository, or when a
//! snapshot failed). One read-only describing script in the same directory
//! (three `git show` calls) then says the rest of each commit (author, date,
//! the whole message, each file's status and counts). The scripts are the same
//! for every computer, `cd` and all, so a remote shell tool runs them through
//! its own transport and its own shell expands `~`.

use std::collections::BTreeMap;

use crate::tool::{
    Commit, CommitFile, CommitFileStatus, MAX_COMMITS, MAX_PUSH_COMMITS, MAX_PUSHES, Push,
};

/// Files one commit lists at most; the rest are counted.
pub(crate) const MAX_COMMIT_FILES: usize = 300;
/// Message text kept per commit, in bytes.
const MAX_MESSAGE_BYTES: usize = 8 * 1024;

/// One commit as a summary line or a reflog entry names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Made {
    /// The branch a summary line named, else the one `HEAD` is on after the
    /// command, else `detached HEAD`.
    pub(crate) branch: String,
    /// The summary line's abbreviation, or a reflog entry's full object name.
    pub(crate) hash: String,
    pub(crate) subject: String,
}

/// The commits a command's output says it made, in order. Output that merely
/// contains such a line (a `git log` with a custom format, a file being
/// printed) is not proof, so the command must also run a git subcommand that
/// commits ([`git_run`]).
pub(crate) fn made(command: &str, output: &str) -> Vec<Made> {
    if !git_run(command).is_some_and(|run| run.commits) {
        return Vec::new();
    }
    let mut found: Vec<Made> = Vec::new();
    for line in output.lines() {
        if let Some(made) = summary(line.trim_end())
            && !found.iter().any(|m| m.hash == made.hash)
        {
            found.push(made);
            if found.len() == MAX_COMMITS {
                break;
            }
        }
    }
    found
}

/// Git's subcommands that can make a commit: a command running one is
/// watched, and the `HEAD` reflog entries it adds name the commits it made,
/// a plain merge's, rebase's, `am`'s or `pull`'s too. Their summary lines
/// (`commit`, `cherry-pick` and `revert` print one per commit, the others only
/// on a path that runs `git commit`) add only what the snapshots missed.
const COMMITTING: [&str; 7] = [
    "commit",
    "cherry-pick",
    "revert",
    "merge",
    "am",
    "pull",
    "rebase",
];

/// What a command's git can change, as its shell parse shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GitRun {
    /// The directory the `-C` options of the first committing git name
    /// together, else those of the first pushing one. A push in another
    /// repository than the commits' is not seen.
    pub(crate) dir: Option<String>,
    /// Where the command line's own `cd`s had moved it when that git runs
    /// ([`bruh_shell::Invocation::dir`]): `dir` is relative to it. `None`
    /// where the command started.
    pub(crate) cd: Option<String>,
    /// It runs one of [`COMMITTING`].
    pub(crate) commits: bool,
    /// It runs `git push`.
    pub(crate) pushes: bool,
}

/// When `command` runs `git <subcommand>` for one of [`COMMITTING`] or
/// `push`, after any of git's own options (`git -c user.name=x -C repo
/// cherry-pick …`), anywhere in it and through a launcher (`sudo`, `env`,
/// `timeout`, …): what it can change, and where. The shell parse decides what
/// is a command, so `echo git commit` is not one.
pub(crate) fn git_run(command: &str) -> Option<GitRun> {
    // Where the first committing git runs, else the first pushing one: the
    // snapshots are of one repository, and commits are what a card shows.
    let (mut commit_at, mut push_at) = (None, None);
    for invocation in bruh_shell::invocations(command) {
        let Some(name) = invocation.name.as_deref() else {
            continue;
        };
        let Some((dir, subcommand)) = git_directory(name, &invocation.args) else {
            continue;
        };
        let first = if subcommand == "push" {
            &mut push_at
        } else {
            &mut commit_at
        };
        first.get_or_insert((invocation.dir, dir));
    }
    if commit_at.is_none() && push_at.is_none() {
        return None;
    }
    let commits = commit_at.is_some();
    let pushes = push_at.is_some();
    let (cd, dir) = commit_at.or(push_at).unwrap_or_default();
    Some(GitRun {
        commits,
        pushes,
        dir,
        cd,
    })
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

fn git_directory(name: &str, args: &[Option<String>]) -> Option<(Option<String>, String)> {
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
            return (COMMITTING.contains(&arg) || arg == "push").then(|| (dir, arg.to_owned()));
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
        hash: short.into(),
        subject: subject.trim().into(),
    })
}

/// Where to look, and what the repository looked like before the command
/// ran, from [`watch`].
#[derive(Debug, Clone)]
pub struct Watch {
    run: GitRun,
    cd: Option<String>,
    before: Option<Snapshot>,
}

/// A repository as a snapshot script printed it: how many entries `HEAD`'s
/// reflog had, the branch `HEAD` is on, each remote-tracking ref and, after
/// the command, `HEAD`'s newest reflog entries (hash, message). No repository
/// there is an empty one, so a command that creates it shows all it made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    /// The repository's git directory: another one after the command (it
    /// created one inside this) shares no history with this one.
    pub(crate) git_dir: Option<String>,
    pub(crate) reflog: usize,
    pub(crate) branch: Option<String>,
    pub(crate) remotes: BTreeMap<String, String>,
    pub(crate) log: Vec<(String, String)>,
}

/// How long the snapshot before a command may take; without it, the summary
/// lines alone say what the command made.
pub const WATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The newest reflog entries the snapshot after a command reads.
const REFLOG_ENTRIES: usize = 64;

/// Before `command` runs: when its git can commit or push, a snapshot of the
/// repository it runs in, taken by `run` as [`describe`]'s scripts are.
/// `None` when it runs no such git; a snapshot that failed is `before: None`.
pub async fn watch<F, Fut>(command: &str, run: F) -> Option<Watch>
where
    F: Fn(String, std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    let git = git_run(command)?;
    let cd = git.cd.clone();
    let script = in_dirs(cd.as_deref(), git.dir.as_deref(), &snapshot_command(false));
    let before = tokio::time::timeout(WATCH_TIMEOUT, run(script, WATCH_TIMEOUT))
        .await
        .ok()
        .flatten()
        .and_then(|out| parse_snapshot(&out));
    Some(Watch {
        run: git,
        cd,
        before,
    })
}

/// What a command did to git: the commits it made and the pushes it sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitEffects {
    pub commits: Vec<Commit>,
    pub pushes: Vec<Push>,
}

/// The commits `command` made and the pushes it sent, each described by
/// `run`: it runs a shell script in the command's working directory on the
/// same computer within the time it is given, and gives back what it printed
/// when it exited 0 with all of its output, else `None`. With a snapshot from
/// [`watch`] and one after, the `HEAD` reflog entries the command added name
/// its commits; summary lines in its output add any they did not see. All of
/// it shares one [`SHOW_TIMEOUT`]; a commit not described by then keeps what
/// its summary line or reflog entry says.
pub async fn describe<F, Fut>(
    watch: Option<Watch>,
    command: &str,
    output: &str,
    run: F,
) -> GitEffects
where
    F: Fn(String, std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    let mut effects = GitEffects::default();
    let lines = made(command, output);
    let Some(watch) = watch.or_else(|| {
        // No snapshot was asked for (a call reattached after a restart):
        // summary lines alone, where the command ran.
        (!lines.is_empty()).then(|| {
            let run = git_run(command).unwrap_or_default();
            Watch {
                cd: run.cd.clone(),
                run,
                before: None,
            }
        })
    }) else {
        return effects;
    };
    let deadline = tokio::time::Instant::now() + SHOW_TIMEOUT;
    let in_repo = |script: &str| in_dirs(watch.cd.as_deref(), watch.run.dir.as_deref(), script);
    let ask = |script: String| {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let call = (!left.is_zero()).then(|| run(script, left));
        async move {
            tokio::time::timeout(left, call?)
                .await
                .ok()
                .flatten()
                // More than a description: whatever the transport allowed.
                .filter(|out| out.len() <= MAX_SHOW_BYTES)
        }
    };
    let after = match &watch.before {
        Some(_) => ask(in_repo(&snapshot_command(true)))
            .await
            .and_then(|out| parse_snapshot(&out)),
        None => None,
    };
    // The command made the repository it ran in: everything in it is new.
    let empty = Snapshot::default();
    let before = match (&watch.before, &after) {
        (Some(before), Some(after)) if before.git_dir != after.git_dir => Some(&empty),
        (before, _) => before.as_ref(),
    };
    let mut made = match (before, &after) {
        (Some(before), Some(after)) if watch.run.commits => made_between(before, after, &lines),
        _ => Vec::new(),
    };
    for line in lines {
        if !made.iter().any(|m| m.hash.starts_with(&line.hash)) {
            made.push(line);
        }
    }
    made.truncate(MAX_COMMITS);
    for made in &made {
        let described = ask(in_repo(&show_command(&made.hash))).await;
        effects.commits.push(
            described
                .and_then(|out| parse(made, &out))
                .unwrap_or_else(|| summary_only(made)),
        );
    }
    if let (Some(before), Some(after), true) = (before, &after, watch.run.pushes) {
        for (refname, to) in &after.remotes {
            let from = before.remotes.get(refname);
            if from == Some(to) || refname.ends_with("/HEAD") {
                continue;
            }
            let Some((remote, branch)) = refname
                .strip_prefix("refs/remotes/")
                .and_then(|r| r.split_once('/'))
            else {
                continue;
            };
            // Where this command's pushes started, from the ref's own reflog: a
            // fetch in the same command moved it first, and its commits are
            // not the push's.
            let Some(from) = ask(in_repo(&ref_log_command(refname)))
                .await
                .and_then(|out| pushed_from(&out, from))
            else {
                continue;
            };
            let script = in_repo(&pushed_command(refname, remote, from.as_deref(), to));
            let Some(push) = ask(script)
                .await
                .and_then(|out| parse_pushed(&out, remote, branch, from, to))
            else {
                continue;
            };
            effects.pushes.push(push);
            if effects.pushes.len() == MAX_PUSHES {
                break;
            }
        }
    }
    effects
}

/// The commits the reflog entries `after` added since `before` made, oldest
/// first: a commit, a merge or pull that made a merge commit, a cherry-pick,
/// revert, `am` or rebase step. A fast-forward, checkout or reset moved `HEAD`
/// to a commit that already was and is not one. The branch is the one its
/// summary line named, else the one `HEAD` is on after the command.
pub(crate) fn made_between(before: &Snapshot, after: &Snapshot, lines: &[Made]) -> Vec<Made> {
    let added = after.reflog.saturating_sub(before.reflog);
    let mut made: Vec<Made> = Vec::new();
    for (hash, message) in after.log.iter().take(added).rev() {
        let Some(subject) = commit_subject(message) else {
            continue;
        };
        if made.iter().any(|m| &m.hash == hash) {
            continue;
        }
        let branch = lines
            .iter()
            .find(|line| hash.starts_with(&line.hash))
            .map(|line| line.branch.clone())
            .or_else(|| after.branch.clone())
            .unwrap_or_else(|| "detached HEAD".into());
        made.push(Made {
            branch,
            hash: hash.clone(),
            subject: subject.into(),
        });
    }
    made
}

/// The subject a reflog message gives a commit the command made, or `None`
/// when the entry made none. Git writes these messages untranslated.
pub(crate) fn commit_subject(message: &str) -> Option<&str> {
    let (action, rest) = message.split_once(": ").unwrap_or((message, ""));
    let rest = rest.trim();
    let makes = if action.starts_with("commit") || ["cherry-pick", "revert", "am"].contains(&action)
    {
        true
    } else if action.starts_with("merge ")
        || action == "merge"
        || action.starts_with("pull") && !action.contains('(')
    {
        rest.starts_with("Merge made by")
    } else if action.starts_with("rebase") || action.starts_with("pull") {
        [
            "(pick)",
            "(reword)",
            "(edit)",
            "(squash)",
            "(fixup)",
            "(continue)",
        ]
        .iter()
        .any(|step| action.ends_with(step))
    } else {
        false
    };
    makes.then_some(rest)
}

/// The script that prints a [`Snapshot`]: nothing but its end marker when
/// there is no repository; with `log`, `HEAD`'s newest reflog entries too.
/// Read-only, like [`show_command`].
pub(crate) fn snapshot_command(log: bool) -> String {
    // A user's log.showSignature would print a signature check per entry,
    // and the count would take those lines for entries.
    let git = "git -c core.quotepath=off -c color.ui=false -c log.showSignature=false --no-pager";
    let log = if log {
        format!(
            "; {git} reflog show -n {REFLOG_ENTRIES} --format='L%x09%H%x09%gs' HEAD 2>/dev/null"
        )
    } else {
        String::new()
    };
    format!(
        "if {git} rev-parse --git-dir >/dev/null 2>&1; then \
         printf 'G\\t%s\\n' \"$({git} rev-parse --absolute-git-dir 2>/dev/null)\"; \
         printf 'N\\t%s\\n' \"$({git} reflog show --format='x%h' HEAD 2>/dev/null | grep -c '^x[0-9a-f]')\"; \
         printf 'B\\t%s\\n' \"$({git} symbolic-ref -q --short HEAD 2>/dev/null)\"; \
         {git} for-each-ref --format='R%09%(refname)%09%(objectname)' refs/remotes 2>/dev/null{log}; \
         fi; printf 'E\\n'"
    )
}

/// What [`snapshot_command`] printed, or `None` when it stopped short of its
/// end. Lines a login shell printed are skipped.
pub(crate) fn parse_snapshot(output: &str) -> Option<Snapshot> {
    let mut snapshot = Snapshot::default();
    let mut ended = false;
    for line in output.lines() {
        let mut fields = line.splitn(3, '\t');
        match (fields.next(), fields.next(), fields.next()) {
            (Some("G"), Some(dir), None) => {
                snapshot.git_dir = Some(dir.trim().to_owned()).filter(|d| !d.is_empty())
            }
            (Some("N"), Some(count), None) => snapshot.reflog = count.trim().parse().ok()?,
            (Some("B"), Some(branch), None) => {
                snapshot.branch = Some(branch.trim().to_owned()).filter(|b| !b.is_empty())
            }
            (Some("R"), Some(refname), Some(hash)) => {
                snapshot.remotes.insert(refname.into(), hash.trim().into());
            }
            (Some("L"), Some(hash), Some(message)) => {
                snapshot.log.push((hash.into(), message.into()))
            }
            (Some("E"), None, None) => ended = true,
            _ => {}
        }
    }
    ended.then_some(snapshot)
}

/// The script that prints `refname`'s newest reflog entries, newest first,
/// then its end marker.
pub(crate) fn ref_log_command(refname: &str) -> String {
    use crate::process_run::quote;
    format!(
        "git -c log.showSignature=false --no-pager reflog show -n {REFLOG_ENTRIES} --format='F%x09%H%x09%gs' {} 2>/dev/null; printf 'E\\n'",
        quote(refname)
    )
}

/// Where this command's pushes to a ref started, from [`ref_log_command`]'s
/// output and the ref's value `before` the command: the value before the
/// oldest of the newest run of `update by push` entries the command added.
/// A reflog that ends inside that run (the push created the ref, or older
/// entries expired) starts it at `before`: `None` inside only for a new
/// branch. `None` when the ref's newest entry is no push (a fetch moved it,
/// or it has no reflog) or the output stopped short.
pub(crate) fn pushed_from(output: &str, before: Option<&String>) -> Option<Option<String>> {
    let mut entries = Vec::new();
    let mut ended = false;
    for line in output.lines() {
        match line.splitn(3, '\t').collect::<Vec<_>>()[..] {
            ["F", hash, message] => entries.push((hash.trim(), message.trim())),
            ["E"] => ended = true,
            _ => {}
        }
    }
    if !ended
        || entries
            .first()
            .is_none_or(|(_, message)| *message != "update by push")
    {
        return None;
    }
    let mut pushed = 0;
    while let Some((hash, message)) = entries.get(pushed)
        && *message == "update by push"
        && before.is_none_or(|before| before != hash)
    {
        pushed += 1;
    }
    Some(match entries.get(pushed) {
        Some((hash, _)) => Some((*hash).to_owned()),
        None => before.cloned(),
    })
}

/// The script that says what a push sent: how many commits moved the ref
/// past `from` (past every other ref of `remote` for a new branch) and the
/// newest [`MAX_PUSH_COMMITS`] of them, oldest first.
pub(crate) fn pushed_command(refname: &str, remote: &str, from: Option<&str>, to: &str) -> String {
    use crate::process_run::quote;
    let git = "git --no-pager";
    let range = match from {
        Some(from) => format!("{} {}", quote(to), quote(&format!("^{from}"))),
        None => format!(
            "{} --not {} {}",
            quote(to),
            // `--remotes` matches its patterns below `refs/remotes/`.
            quote(&format!(
                "--exclude={}",
                refname.strip_prefix("refs/remotes/").unwrap_or(refname)
            )),
            quote(&format!("--remotes={remote}"))
        ),
    };
    format!(
        "printf 'K\\t%s\\n' \"$({git} rev-list --count {range} 2>/dev/null)\"; \
         {git} rev-list --reverse -n {MAX_PUSH_COMMITS} {range} 2>/dev/null | while read -r h; do printf 'C\\t%s\\n' \"$h\"; done; printf 'E\\n'"
    )
}

/// The push [`pushed_command`]'s output describes, or `None` when the
/// output stopped short.
pub(crate) fn parse_pushed(
    output: &str,
    remote: &str,
    branch: &str,
    from: Option<String>,
    to: &str,
) -> Option<Push> {
    let (mut count, mut commits, mut ended) = (0usize, Vec::new(), false);
    for line in output.lines() {
        match line.split_once('\t') {
            Some(("K", n)) => count = n.trim().parse().unwrap_or(0),
            Some(("C", hash)) if commits.len() < MAX_PUSH_COMMITS => {
                commits.push(hash.trim().to_owned())
            }
            None if line == "E" => ended = true,
            _ => {}
        }
    }
    ended.then(|| Push {
        remote: remote.into(),
        branch: branch.into(),
        from,
        to: to.into(),
        commits_omitted: count.saturating_sub(commits.len()),
        commits,
    })
}

/// `script` in the directory a leading `cd` of the command changed into, then
/// the one its git's `-C` named.
fn in_dirs(cd: Option<&str>, git_dir: Option<&str>, script: &str) -> String {
    let mut out = String::new();
    for dir in [cd, git_dir].into_iter().flatten() {
        out.push_str(&format!("cd -- {} && ", shell_dir(dir)));
    }
    out + script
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

/// How long everything run after a command may take together: the snapshot
/// after it, each commit's description, and each push's reflog read and
/// range. Past it, the
/// rest is not asked: without the snapshot, the summary lines alone name the
/// commits and no push is seen; a commit not described keeps its summary line
/// or reflog entry; a push not measured is left out.
pub const SHOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What any one script this module runs (a snapshot before or after the
/// command, a description, a push's reflog read or range) may print before it
/// counts as not answered: enough for [`MAX_COMMIT_FILES`] files' worth many
/// times over.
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
        .match_indices(&made.hash)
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
    if !hash.starts_with(&made.hash) {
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

/// What the summary line or reflog entry alone says, when `git show` could
/// not be asked: the line's abbreviated hash or the entry's full one.
pub(crate) fn summary_only(made: &Made) -> Commit {
    Commit {
        hash: made.hash.clone(),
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
                .map(|m| (m.branch.as_str(), m.hash.as_str(), m.subject.as_str()))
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
            assert!(git_run(command).is_some_and(|run| run.commits), "{command}");
        }
        assert!(git_run("git -C repo log").is_none());
        assert!(git_run("git -c commit.gpgsign=false status").is_none());
        // Where the commit is: `-C`s as git composes them.
        assert_eq!(
            git_run("git -C a -C b commit -m x").and_then(|run| run.dir),
            Some("a/b".into())
        );
        assert_eq!(
            git_run("git commit -m x"),
            Some(GitRun {
                dir: None,
                commits: true,
                pushes: false,
                cd: None,
            })
        );
        // A push is watched too, alone or after a commit.
        assert_eq!(
            git_run("git push -q origin main"),
            Some(GitRun {
                dir: None,
                commits: false,
                pushes: true,
                cd: None,
            })
        );
        // The snapshots go where the commits are, whichever git came first.
        for command in [
            "git -C a push && git -C b commit -m x",
            "git -C b commit -m x && git -C a push",
        ] {
            assert_eq!(
                git_run(command),
                Some(GitRun {
                    dir: Some("b".into()),
                    commits: true,
                    pushes: true,
                    cd: None,
                }),
                "{command}"
            );
        }
        assert_eq!(
            git_run("git -C a push").and_then(|run| run.dir),
            Some("a".into())
        );
        assert_eq!(
            git_run("git commit -qm x && git push"),
            Some(GitRun {
                dir: None,
                commits: true,
                pushes: true,
                cd: None,
            })
        );
        // Where the command line's own `cd`s took it by then, not only a
        // leading one: `-C` is relative to that.
        assert_eq!(
            git_run(
                "set -e; cd /r/wt; cargo fmt\ngit -C sub commit -qm x && cd /elsewhere && git push"
            ),
            Some(GitRun {
                dir: Some("sub".into()),
                commits: true,
                pushes: true,
                cd: Some("/r/wt".into())
            })
        );
        assert_eq!(
            git_run("cd a; git push; cd b; git commit -m x").and_then(|run| run.cd),
            Some("a/b".into())
        );
        assert_eq!(
            git_run("git commit -qm x && git push"),
            Some(GitRun {
                dir: None,
                commits: true,
                pushes: true,
                cd: None
            })
        );
        // A push alone makes no commit, whatever it prints.
        assert!(made("git push", "[main 1a2b3c4] subject").is_empty());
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
            hash: "1a2b3c4".into(),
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
            hash: "1a2b3c4".into(),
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
        assert!(in_dirs(None, None, &show_command("abc1234")).starts_with("git "));
        assert!(
            in_dirs(Some("repo"), None, &show_command("abc1234")).starts_with("cd -- repo && git ")
        );
        assert!(
            in_dirs(Some("~/my repo"), None, &show_command("abc1234"))
                .starts_with("cd -- ~/'my repo' && git ")
        );
        assert!(
            in_dirs(Some("it's"), None, &show_command("abc1234"))
                .starts_with(r"cd -- 'it'\''s' && git ")
        );
        assert!(
            in_dirs(Some("a"), Some("sub/repo"), &show_command("abc1234"))
                .starts_with("cd -- a && cd -- sub/repo && git ")
        );
    }

    #[test]
    fn parses_header_statuses_counts_renames_and_binaries() {
        let made = Made {
            branch: "main".into(),
            hash: "1a2b3c4".into(),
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
            hash: "1a2b3c4".into(),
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
        let commits = describe(None, "git cherry-pick a b", output, |script, left| {
            asked.lock().unwrap().push((script, left));
            // Never answers: the deadline is the only way out.
            std::future::pending::<Option<String>>()
        })
        .await
        .commits;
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
        let commits = describe(None, "git commit", "[main 1a2b3c4] s", |_, _| {
            let big = big.clone();
            async move { Some(big) }
        })
        .await
        .commits;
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
        let commit = parse(&made[0], &sh(&show_command(&made[0].hash))).unwrap();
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
        sh(&format!("printf x > {}", made[0].hash));
        let commit = parse(&made[0], &sh(&show_command(&made[0].hash))).unwrap();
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
        let commit = parse(&made[0], &sh(&show_command(&made[0].hash))).unwrap();
        assert_eq!(
            (commit.subject.as_str(), commit.body.as_str()),
            ("Fix the parser when input is empty", "Body.")
        );
    }

    #[test]
    fn reflog_entries_that_made_a_commit() {
        for (message, subject) in [
            ("commit: Add a", Some("Add a")),
            ("commit (initial): First", Some("First")),
            ("commit (amend): Fixed", Some("Fixed")),
            ("commit (merge): Merge side", Some("Merge side")),
            (
                "merge side: Merge made by the 'ort' strategy.",
                Some("Merge made by the 'ort' strategy."),
            ),
            (
                "pull: Merge made by the 'ort' strategy.",
                Some("Merge made by the 'ort' strategy."),
            ),
            ("cherry-pick: Picked", Some("Picked")),
            ("revert: Revert \"x\"", Some("Revert \"x\"")),
            ("am: Patch", Some("Patch")),
            ("rebase (pick): Replayed", Some("Replayed")),
            ("rebase -i (squash): Squashed", Some("Squashed")),
            ("pull --rebase (pick): Replayed", Some("Replayed")),
            ("merge side: Fast-forward", None),
            ("pull: Fast-forward", None),
            ("rebase (start): checkout main", None),
            ("rebase (finish): returning to refs/heads/x", None),
            ("checkout: moving from a to b", None),
            ("reset: moving to HEAD~1", None),
        ] {
            assert_eq!(commit_subject(message), subject, "{message}");
        }
    }

    #[test]
    fn the_entries_a_command_added_name_its_commits_oldest_first() {
        let before = Snapshot {
            reflog: 2,
            ..Snapshot::default()
        };
        let after = Snapshot {
            reflog: 5,
            branch: Some("main".into()),
            log: vec![
                ("c3".repeat(20), "merge side: Fast-forward".into()),
                ("b2".repeat(20), "commit: Second".into()),
                ("a1".repeat(20), "commit: First".into()),
                ("90".repeat(20), "commit: Before the command".into()),
            ],
            ..Snapshot::default()
        };
        let line = Made {
            branch: "topic".into(),
            hash: "b2b2b2b".into(),
            subject: "Second".into(),
        };
        let made = made_between(&before, &after, &[line]);
        let got: Vec<_> = made
            .iter()
            .map(|m| (m.hash.as_str(), m.branch.as_str(), m.subject.as_str()))
            .collect();
        let (a, b) = ("a1".repeat(20), "b2".repeat(20));
        assert_eq!(
            got,
            [
                (a.as_str(), "main", "First"),
                (b.as_str(), "topic", "Second")
            ]
        );
    }

    #[test]
    fn a_snapshot_needs_its_end_and_skips_login_noise() {
        let printed = "Welcome!\nG\t/r/.git\nN\t3\nB\tmain\nR\trefs/remotes/origin/main\tabc\nL\tabc\tcommit: x\tand a tab\nE\n";
        let snapshot = parse_snapshot(printed).unwrap();
        assert_eq!(snapshot.git_dir.as_deref(), Some("/r/.git"));
        assert_eq!(
            (snapshot.reflog, snapshot.branch.as_deref()),
            (3, Some("main"))
        );
        assert_eq!(snapshot.remotes["refs/remotes/origin/main"], "abc");
        assert_eq!(
            snapshot.log,
            [("abc".to_owned(), "commit: x\tand a tab".to_owned())]
        );
        assert!(parse_snapshot(&printed.replace("E\n", "")).is_none());
        // No repository: empty, and complete.
        assert_eq!(parse_snapshot("E\n"), Some(Snapshot::default()));
    }

    #[test]
    fn a_push_starts_where_the_commands_own_pushes_did() {
        let (x, u, l, m) = (
            "x".repeat(40),
            "u".repeat(40),
            "l".repeat(40),
            "m".repeat(40),
        );
        let log = |entries: &[(&str, &str)]| {
            entries
                .iter()
                .map(|(hash, message)| format!("F\t{hash}\t{message}\n"))
                .collect::<String>()
                + "E\n"
        };
        // A plain push: from where the ref was.
        let plain = log(&[(&l, "update by push"), (&x, "update by push")]);
        assert_eq!(pushed_from(&plain, Some(&x)), Some(Some(x.clone())));
        // A fetch first (`git pull --rebase && git push`): from where the fetch
        // left it, so the fetched commits are not the push's.
        let fetched = log(&[
            (&l, "update by push"),
            (&u, "fetch origin: fast-forward"),
            (&x, "update by push"),
        ]);
        assert_eq!(pushed_from(&fetched, Some(&x)), Some(Some(u.clone())));
        // Two pushes in one command: from before the first.
        let twice = log(&[
            (&m, "update by push"),
            (&l, "update by push"),
            (&x, "update by push"),
        ]);
        assert_eq!(pushed_from(&twice, Some(&x)), Some(Some(x.clone())));
        // A new branch: the push created the ref.
        assert_eq!(
            pushed_from(&log(&[(&l, "update by push")]), None),
            Some(None)
        );
        // An existing branch whose older entries expired: from where it was.
        assert_eq!(
            pushed_from(&log(&[(&l, "update by push")]), Some(&x)),
            Some(Some(x.clone()))
        );
        // Moved by a fetch alone, or with no reflog: no push.
        assert_eq!(
            pushed_from(&log(&[(&u, "fetch origin: fast-forward")]), Some(&x)),
            None
        );
        assert_eq!(pushed_from("E\n", Some(&x)), None);
        assert_eq!(pushed_from(&plain.replace("E\n", ""), Some(&x)), None);
    }

    #[test]
    fn a_push_lists_the_newest_commits_and_counts_the_rest() {
        let from = "a".repeat(40);
        let to = "b".repeat(40);
        let push = parse_pushed(
            "K\t300\nC\tc1\nC\tc2\nE\n",
            "origin",
            "main",
            Some(from.clone()),
            &to,
        )
        .unwrap();
        assert_eq!(push.commits, ["c1", "c2"]);
        assert_eq!(push.commits_omitted, 298);
        assert_eq!(push.from.as_deref(), Some(from.as_str()));
        assert!(parse_pushed("K\t1\nC\tc1\n", "origin", "main", Some(from), &to).is_none());
    }

    /// Runs a script in `dir` as a shell tool would, without the user's git
    /// configuration.
    #[cfg(unix)]
    fn runner(
        dir: std::path::PathBuf,
    ) -> impl Fn(String, std::time::Duration) -> std::future::Ready<Option<String>> {
        move |script, _| {
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            std::future::ready(
                out.status
                    .success()
                    .then(|| String::from_utf8_lossy(&out.stdout).into_owned()),
            )
        }
    }

    /// The session started in one worktree and the command commits in
    /// another, after a `cd` that is not its first command. Each worktree has
    /// its own `HEAD` reflog and `-q` prints no summary line, so only a
    /// snapshot taken where the commit is can see it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_quiet_commit_after_a_later_cd_into_another_worktree_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let sh = |command: &str, cwd: &std::path::Path| {
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(command)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{command}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr)
        };
        let ada = "git -c user.name=Ada -c user.email=ada@example.com";
        sh("git init -q -b main main", dir.path());
        sh(
            &format!(
                "printf 'a\\n' > a.txt && git add a.txt && {ada} commit -qm Base && git worktree add -q ../wt -b side"
            ),
            &main,
        );
        let command = format!(
            "set -e; cd ../wt; printf 'b\\n' > b.txt\ngit add b.txt && {ada} commit -qm Side"
        );
        let watch = watch(&command, runner(main.clone())).await;
        let printed = sh(&command, &main);
        let effects = describe(watch, &command, &printed, runner(main)).await;
        let [commit] = &effects.commits[..] else {
            panic!("{effects:?}")
        };
        assert_eq!(
            (commit.subject.as_str(), commit.branch.as_deref()),
            ("Side", Some("side"))
        );
        assert_eq!(commit.files.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn quiet_commits_merges_and_pushes_are_seen_from_git_itself() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let sh = |command: &str| {
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(command)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{command}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr)
        };
        let ada = "git -c user.name=Ada -c user.email=ada@example.com";
        sh("git init -q --bare remote.git && git init -q -b main work");
        let work = root.join("work");
        // Runs `command` in work/ as the shell tool does: watched before,
        // described after.
        let step = |command: String| {
            let work = work.clone();
            async move {
                let watch = watch(&command, runner(work.clone())).await;
                let out = std::process::Command::new("bash")
                    .arg("-c")
                    .arg(&command)
                    .current_dir(&work)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_SYSTEM", "/dev/null")
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{command}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let printed = String::from_utf8_lossy(&out.stdout).into_owned()
                    + &String::from_utf8_lossy(&out.stderr);
                describe(watch, &command, &printed, runner(work)).await
            }
        };
        // A first commit under -q prints no summary line; the reflog names it.
        let first = step(format!(
            "git remote add origin ../remote.git && printf 'a\\n' > a.txt && git add a.txt && {ada} commit -qm First"
        ))
        .await;
        let [commit] = &first.commits[..] else {
            panic!("{first:?}")
        };
        assert_eq!(
            (commit.subject.as_str(), commit.author.as_str()),
            ("First", "Ada")
        );
        assert_eq!(commit.branch.as_deref(), Some("main"));
        assert_eq!(commit.hash.len(), 40);
        assert!(first.pushes.is_empty());
        // A quiet commit and its push in one command.
        let both = step(format!(
            "printf 'b\\n' > b.txt && git add b.txt && {ada} commit -qm Second && git push -q -u origin main"
        ))
        .await;
        let [second] = &both.commits[..] else {
            panic!("{both:?}")
        };
        let [push] = &both.pushes[..] else {
            panic!("{both:?}")
        };
        assert_eq!(
            (
                push.remote.as_str(),
                push.branch.as_str(),
                push.from.as_deref()
            ),
            ("origin", "main", None)
        );
        assert_eq!(push.commits, [commit.hash.clone(), second.hash.clone()]);
        assert_eq!(&push.to, &second.hash);
        // A merge commit is one; a fast-forward made none.
        sh(&format!(
            "cd work && git checkout -q -b side && printf 's\\n' > s.txt && git add s.txt && {ada} commit -qm Side && git checkout -q main && \
             printf 'm\\n' > m.txt && git add m.txt && {ada} commit -qm Main && git checkout -q -b ff side && \
             printf 'f\\n' > f.txt && git add f.txt && {ada} commit -qm Ahead && git checkout -q side"
        ));
        let ff = step("git merge -q ff".into()).await;
        assert!(ff.commits.is_empty(), "{ff:?}");
        let merged = step(format!(
            "git checkout -q main && {ada} merge -q --no-edit side"
        ))
        .await;
        let [merge] = &merged.commits[..] else {
            panic!("{merged:?}")
        };
        assert_eq!(merge.subject, "Merge branch 'side'");
        // A plain push of earlier commits: the push alone, with all it sent.
        let pushed = step("git push -q".into()).await;
        assert!(pushed.commits.is_empty());
        let [push] = &pushed.pushes[..] else {
            panic!("{pushed:?}")
        };
        assert_eq!(push.from.as_deref(), Some(second.hash.as_str()));
        assert_eq!(push.to, merge.hash);
        assert_eq!(
            push.commits.len(),
            4,
            "Side, Main, Ahead and the merge: {push:?}"
        );
        // Pushing nothing new is no push.
        assert!(step("git push -q".into()).await.pushes.is_empty());

        // A new branch lists only what no other branch of the remote has.
        let topic = step(format!(
            "git checkout -q -b topic && printf t > t.txt && git add t.txt && {ada} commit -qm Topic && git push -q -u origin topic"
        ))
        .await;
        let ([made], [push]) = (&topic.commits[..], &topic.pushes[..]) else {
            panic!("{topic:?}")
        };
        assert_eq!(
            (push.branch.as_str(), push.from.as_deref()),
            ("topic", None)
        );
        assert_eq!(push.commits, std::slice::from_ref(&made.hash));

        // Someone else pushed; this command fetches it, replays its commit on
        // top and pushes. Only its own commit was sent.
        sh(&format!(
            "git clone -q -b main remote.git other && cd other && printf u > u.txt && git add u.txt && {ada} commit -qm Upstream && git push -q"
        ));
        sh(&format!(
            "cd work && git checkout -q main && printf l > l.txt && git add l.txt && {ada} commit -qm Local"
        ));
        let upstream = sh("git -C other rev-parse HEAD").trim().to_owned();
        let synced = step(format!("{ada} pull -q --rebase && git push -q")).await;
        let ([replayed], [push]) = (&synced.commits[..], &synced.pushes[..]) else {
            panic!("{synced:?}")
        };
        assert_eq!(replayed.subject, "Local");
        assert_eq!(push.from.as_deref(), Some(upstream.as_str()));
        assert_eq!(push.commits, std::slice::from_ref(&replayed.hash));

        // A rebase: one card per commit it wrote, none for its start or
        // finish; a cherry-pick: one for the pick.
        sh(&format!(
            "cd work && git checkout -q -b feat HEAD~1 && printf 1 > f1.txt && git add f1.txt && {ada} commit -qm F1 && \
             printf 2 > f2.txt && git add f2.txt && {ada} commit -qm F2"
        ));
        let rebased = step(format!("{ada} rebase -q main")).await;
        let subjects: Vec<_> = rebased.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, ["F1", "F2"]);
        let f1 = rebased.commits[0].hash.clone();
        let picked = step(format!(
            "git checkout -q topic && {ada} cherry-pick {f1} >/dev/null"
        ))
        .await;
        let [pick] = &picked.commits[..] else {
            panic!("{picked:?}")
        };
        assert_eq!(pick.subject, "F1");
        assert_ne!(pick.hash, f1);

        // A revert, a patch applied with `am`, and a pull that merged: one card
        // each, from git's own reflog messages.
        sh("cd work && git checkout -q main");
        let reverted = step(format!("{ada} revert --no-edit HEAD >/dev/null")).await;
        let [revert] = &reverted.commits[..] else {
            panic!("{reverted:?}")
        };
        assert!(revert.subject.starts_with("Revert "), "{revert:?}");
        sh("cd work && git format-patch -q -1 -o ../patches HEAD && git reset -q --hard HEAD~1");
        let applied = step(format!("{ada} am -q ../patches/*.patch")).await;
        let [patch] = &applied.commits[..] else {
            panic!("{applied:?}")
        };
        assert_eq!(patch.subject, revert.subject);
        sh(&format!(
            "cd other && {ada} pull -q --rebase && printf v > v.txt && git add v.txt && {ada} commit -qm Upstream2 && git push -q && \
             cd ../work && printf w > w.txt && git add w.txt && {ada} commit -qm Local2"
        ));
        let merged = step(format!("{ada} pull -q --no-rebase --no-edit")).await;
        let [merge] = &merged.commits[..] else {
            panic!("{merged:?}")
        };
        assert!(
            merge.subject.starts_with("Merge branch 'main'"),
            "{merge:?}"
        );

        // A repository the command made inside this one: all of it is new.
        sh("mkdir work/sub");
        let nested = step(format!(
            "cd sub && git init -q -b main && {ada} commit -q --allow-empty -m Nested"
        ))
        .await;
        let [inner] = &nested.commits[..] else {
            panic!("{nested:?}")
        };
        assert_eq!(inner.subject, "Nested");
    }

    /// A user who shows signatures in logs gets a signature check per signed
    /// entry; the count takes none of them for entries.
    #[cfg(unix)]
    #[tokio::test]
    async fn shown_signatures_do_not_count_as_reflog_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let sh = |command: &str| {
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(command)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{command}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        // SSH signing, verified against an allowed-signers file, so git
        // prints "Good signature" lines on stdout for each signed entry.
        sh(
            "ssh-keygen -q -t ed25519 -N '' -C ada -f key && printf 'ada@example.com %s\\n' \"$(cat key.pub)\" > allowed && \
            git init -q -b main repo && cd repo && \
            git config user.name Ada && git config user.email ada@example.com && git config gpg.format ssh && \
            git config user.signingkey ../key && git config gpg.ssh.allowedSignersFile ../allowed && \
            git config commit.gpgsign true && git config log.showSignature true && \
            for n in 1 2 3; do git commit -q --allow-empty -m \"Old $n\"; done",
        );
        let repo = root.join("repo");
        let shows = std::process::Command::new("git")
            .args(["reflog", "show", "--format=%h", "HEAD"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&shows.stdout).contains("Good"),
            "signatures are shown"
        );
        let command = "git commit -q --allow-empty -m New".to_owned();
        let watch = watch(&command, runner(repo.clone())).await;
        assert_eq!(
            watch
                .as_ref()
                .and_then(|w| w.before.as_ref())
                .map(|b| b.reflog),
            Some(3)
        );
        sh("cd repo && git commit -q --allow-empty -m New");
        let made = describe(watch, &command, "", runner(repo)).await;
        let subjects: Vec<_> = made.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, ["New"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_snapshot_that_never_answers_is_none_after_its_timeout() {
        let watch = watch("git commit -qm x", |_, _| {
            std::future::pending::<Option<String>>()
        })
        .await
        .unwrap();
        assert!(watch.run.commits);
        assert!(watch.before.is_none());
    }
}
