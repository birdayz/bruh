//! What a script's nested calls amounted to (RFC 0036,
//! `docs/specs/scripting.md` § Presentation): each call classified into one
//! [`ActivityKind`] as it is admitted, from its full arguments, and folded into
//! one group per kind as it settles, so the groups count every call, itemized
//! or not. Only the calls still running are held one by one; a settled call
//! leaves nothing but its group's counts and bounded lists behind.

use super::Kept;
use crate::call_log::{CallGroup, LoggedCall};
use crate::tool::{
    ACTIVITY_COMMANDS, ACTIVITY_EXPLORE_ITEMS, ACTIVITY_PAGES, ActivityCommand, ActivityGroup,
    ActivityKind, Done, ExecutionCall, ExploreItem, OmittedCalls, PRESENTATION_LINE_BYTES,
    ScriptActivity, clip_to,
};
use bruh_shell::Action;
use serde_json::Value;
use std::collections::HashMap;

/// Where a command's exit status is read from when it settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    None,
    /// The `bash` tool's text: `(exit N)` on its last line when it failed.
    ShellNote,
    /// A child process's summary: its JSON `status`.
    ProcessStatus,
}

/// What one call is, before it settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Classified {
    kind: ActivityKind,
    /// For [`ActivityKind::Tool`]: the tool's name.
    name: Option<String>,
    explore: Vec<Action>,
    command: Option<String>,
    page: Option<String>,
    exit: Exit,
    /// A streaming child: it settles when it starts, and its exit comes
    /// later ([`Activity::exited`]).
    awaits_exit: bool,
}

impl Classified {
    fn of(kind: ActivityKind) -> Self {
        Self {
            kind,
            name: None,
            explore: Vec::new(),
            command: None,
            page: None,
            exit: Exit::None,
            awaits_exit: false,
        }
    }

    fn explore(actions: Vec<Action>) -> Self {
        Self {
            explore: actions,
            ..Self::of(ActivityKind::Explore)
        }
    }

    fn tool(name: &str) -> Self {
        let mut name = name.to_owned();
        clip_to(&mut name, PRESENTATION_LINE_BYTES);
        Self {
            name: Some(name),
            ..Self::of(ActivityKind::Tool)
        }
    }

    fn command(mut command: String, exit: Exit) -> Self {
        clip_to(&mut command, PRESENTATION_LINE_BYTES);
        Self {
            command: Some(command),
            exit,
            ..Self::of(ActivityKind::Command)
        }
    }

    /// A streaming child, whose exit status comes after it settles.
    pub(crate) fn awaiting_exit(mut self) -> Self {
        self.awaits_exit = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn kind(&self) -> ActivityKind {
        self.kind
    }
}

/// `fs` operations that change files, by the name the trace gives them
/// (`fs_op::Request::syscall`). Only for classifying a call by its name, as a
/// journal's itemized calls are: the live host decides from the request
/// itself (`fs_writes`), since a file written through `fs` is traced as an
/// `open` too.
fn writes(syscall: &str) -> bool {
    matches!(
        syscall,
        "write"
            | "rm"
            | "rmdir"
            | "unlink"
            | "mkdir"
            | "mkdtemp"
            | "rename"
            | "copyfile"
            | "chmod"
            | "chown"
            | "lchown"
            | "symlink"
            | "link"
            | "ftruncate"
            | "utime"
            | "lutime"
            | "futime"
            | "fchmod"
            | "fchown"
            | "fsync"
            | "fdatasync"
    )
}

/// Classify a call by the name the script SDK records and its arguments as
/// given (never an excerpt, except for a journal's itemized calls in
/// [`derive`]: arguments that do not parse were clipped, and a clipped command
/// is a command, never guessed exploration).
pub(crate) fn classify(name: &str, arguments: &str) -> Classified {
    let args: Option<Value> = serde_json::from_str(arguments).ok();
    let arg = |key: &str| args.as_ref()?.get(key)?.as_str().map(str::to_owned);
    if let Some(syscall) = name.strip_prefix("fs.") {
        return classify_fs(syscall, arg("path"), writes(syscall));
    }
    if name.starts_with("child_process.") {
        return shell(arg("command"), arguments, Exit::ProcessStatus);
    }
    match name {
        "read" => Classified::explore(
            arg("path")
                .map(|path| Action::Read {
                    path,
                    lines: args.as_ref().and_then(lines),
                })
                .into_iter()
                .collect(),
        ),
        "edit" | "write" => Classified::of(ActivityKind::Edit),
        "bash" => shell(arg("command"), arguments, Exit::ShellNote),
        "browser" => Classified {
            page: (arg("action").as_deref() == Some("navigate"))
                .then(|| arg("url"))
                .flatten(),
            ..Classified::of(ActivityKind::Browser)
        },
        "agents.send" | "agents.ask" | "sessions.send" | "sessions.ask" => {
            Classified::of(ActivityKind::Message)
        }
        "agents.spawn" => Classified::of(ActivityKind::Spawn),
        "agents" => match arg("action").as_deref() {
            Some("create" | "spawn") => Classified::of(ActivityKind::Spawn),
            Some("send" | "ask") => Classified::of(ActivityKind::Message),
            _ => Classified::tool(name),
        },
        "skills.load" => Classified::of(ActivityKind::Skill),
        "skills" if arg("action").as_deref() == Some("load") => Classified::of(ActivityKind::Skill),
        "schedule.create" | "schedule.update" | "schedule.delete" | "schedule.pause"
        | "schedule.resume" => Classified::of(ActivityKind::Schedule),
        _ => Classified::tool(name),
    }
}

/// An `fs` operation: `writes` when it changes a file (the host knows from
/// the request: an `open` for writing is named `open` too). An `open` for
/// reading is a read of its path; a directory listing lists it; the rest
/// (`fstat`, `read` and `close` on a handle, `stat`, `access`, `realpath`)
/// are exploration with nothing of their own to show.
pub(crate) fn classify_fs(syscall: &str, path: Option<String>, writes: bool) -> Classified {
    if writes {
        return Classified::of(ActivityKind::Edit);
    }
    match syscall {
        "open" => Classified::explore(
            path.map(|path| Action::Read { path, lines: None })
                .into_iter()
                .collect(),
        ),
        "scandir" | "readdir" | "opendir" => Classified::explore(vec![Action::List {
            path,
            pattern: None,
        }]),
        _ => Classified::explore(Vec::new()),
    }
}

/// The lines a `read` chose, as `bruh-shell` writes a range.
fn lines(args: &Value) -> Option<String> {
    let number = |key: &str| args.get(key)?.as_u64();
    match (number("offset"), number("limit")) {
        (None, None) => None,
        (offset, Some(limit)) => {
            let start = offset.unwrap_or(1).max(1);
            Some(format!(
                "{start}-{}",
                start.saturating_add(limit.max(1) - 1)
            ))
        }
        (Some(offset), None) => Some(format!("{}-end", offset.max(1))),
    }
}

/// A shell command: exploration when `bruh-shell` reads it as only that,
/// otherwise a command. `None` when its arguments were clipped: then it is a
/// command, shown as far as the excerpt goes.
fn shell(command: Option<String>, arguments: &str, exit: Exit) -> Classified {
    let Some(command) = command else {
        return Classified::command(clipped_command(arguments), exit);
    };
    let shell = bruh_shell::describe(&command);
    if shell.actions.is_empty() {
        return Classified::command(command, exit);
    }
    let cd = shell.cd.as_deref();
    Classified::explore(
        shell
            .actions
            .into_iter()
            .map(|action| under(action, cd))
            .collect(),
    )
}

/// `action` with its relative paths under `cd`, the directory the command
/// changed into first, so a path says where it is without the command.
fn under(action: Action, cd: Option<&str>) -> Action {
    let Some(cd) = cd else {
        return action;
    };
    let join = |path: String| -> String {
        if path.starts_with('/') || path.starts_with('~') {
            return path;
        }
        match path.trim_start_matches("./") {
            "" | "." => cd.to_owned(),
            rest => format!("{}/{rest}", cd.trim_end_matches('/')),
        }
    };
    match action {
        Action::Read { path, lines } => Action::Read {
            path: join(path),
            lines,
        },
        Action::List { path, pattern } => Action::List {
            path: Some(path.map_or_else(|| cd.to_owned(), join)),
            pattern,
        },
        Action::Search {
            pattern,
            paths,
            glob,
        } => Action::Search {
            pattern,
            paths: if paths.is_empty() {
                vec![cd.to_owned()]
            } else {
                paths.into_iter().map(join).collect()
            },
            glob,
        },
        Action::Count { path } => Action::Count { path: join(path) },
    }
}

/// The command an excerpt of `{"command":"…"}` starts with, marked as cut.
fn clipped_command(arguments: &str) -> String {
    const MARK: &str = "… [truncated]";
    let body = arguments.strip_suffix(MARK).unwrap_or(arguments);
    let Some((_, rest)) = body.split_once("\"command\":\"") else {
        return format!("{body}…");
    };
    let mut command = String::with_capacity(rest.len());
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return command,
            '\\' => match chars.next() {
                Some('n') => command.push('\n'),
                Some('t') => command.push('\t'),
                Some('r') => command.push('\r'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        command.push(c);
                    }
                }
                Some(other) => command.push(other),
                None => {}
            },
            c => command.push(c),
        }
    }
    command.push('…');
    command
}

/// The effect kinds a settled call's result carries, in the order of
/// [`ActivityKind`]; such a call is in those groups instead of its own.
pub(crate) fn effects_of(done: &Done) -> Vec<ActivityKind> {
    let mut kinds = Vec::new();
    if !done.tests().is_empty() {
        kinds.push(ActivityKind::Test);
    }
    if !done.commits().is_empty() {
        kinds.push(ActivityKind::Commit);
    }
    if !done.pushes().is_empty() {
        kinds.push(ActivityKind::Push);
    }
    kinds
}

/// The exit status `result` reports, read as `how` says.
fn exit_status(how: Exit, result: &str, is_error: bool) -> Option<i32> {
    match how {
        Exit::None => None,
        Exit::ShellNote if !is_error => Some(0),
        Exit::ShellNote => result
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("[truncated"))?
            .strip_prefix("(exit ")?
            .split([',', ')'])
            .next()?
            .parse()
            .ok(),
        Exit::ProcessStatus => serde_json::from_str::<Value>(result)
            .ok()?
            .get("status")?
            .as_i64()
            .and_then(|status| i32::try_from(status).ok()),
    }
}

/// A call's call-log record, from its admission on ([`Activity::log`]).
type Logged = (LoggedCall, std::time::Instant);

fn millis(since: std::time::Instant) -> Option<u64> {
    Some(u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX))
}

struct Call {
    classified: Classified,
    itemized: Option<usize>,
    /// Set when its result carried effects: it goes into those groups.
    effects: Vec<ActivityKind>,
    logged: Option<Logged>,
}

/// A streaming child that started and has not exited.
struct Running {
    kind: ActivityKind,
    name: Option<String>,
    /// Its record, finished when it exits.
    logged: Option<Logged>,
}

struct Group {
    /// Its earliest call's place in the audit's order.
    first: u64,
    kind: ActivityKind,
    name: Option<String>,
    calls: usize,
    failed: usize,
    itemized: Vec<usize>,
    explore: Kept<ExploreItem>,
    commands: Kept<ActivityCommand>,
    pages: Kept<String>,
}

/// The groups so far, and the calls admitted and not yet settled.
#[derive(Default)]
pub(crate) struct Activity {
    groups: Vec<Group>,
    pending: HashMap<u64, Call>,
    /// Streaming children that started and have not exited.
    running: HashMap<u64, Running>,
}

impl Activity {
    /// A call was admitted at `ordinal` (itemized as `itemized`).
    pub(crate) fn begin(&mut self, ordinal: u64, itemized: Option<usize>, classified: Classified) {
        self.pending.insert(
            ordinal,
            Call {
                classified,
                itemized,
                effects: Vec::new(),
                logged: None,
            },
        );
    }

    /// Keep `call`, the call at `ordinal` as admitted, for the call log: it
    /// comes back finished when the call settles (or exits, or never does).
    pub(crate) fn log(&mut self, ordinal: u64, call: LoggedCall) {
        if let Some(pending) = self.pending.get_mut(&ordinal) {
            pending.logged = Some((call, std::time::Instant::now()));
        }
    }

    /// What the call at `ordinal` reported before it settles.
    pub(crate) fn effects(&mut self, ordinal: u64, kinds: Vec<ActivityKind>) {
        if let Some(call) = self.pending.get_mut(&ordinal) {
            call.effects = kinds;
        }
    }

    /// The call at `ordinal` settled with `result` on `computer`: its
    /// finished call-log record, if it has one and is not a streaming child
    /// still to exit. Settling twice, or one never begun, does nothing.
    pub(crate) fn settle(
        &mut self,
        ordinal: u64,
        result: &str,
        is_error: bool,
        computer: Option<String>,
    ) -> Option<LoggedCall> {
        let call = self.pending.remove(&ordinal)?;
        self.fold(ordinal, call, Some(result), is_error, computer)
    }

    /// Count the calls still running as failed, in call order, and hand back
    /// the call-log records still held: those calls', marked not settled,
    /// and the streaming children's that have not exited, as they started.
    pub(crate) fn unsettled(&mut self) -> Vec<LoggedCall> {
        let mut unsettled: Vec<_> = self.pending.drain().collect();
        unsettled.sort_by_key(|(ordinal, _)| *ordinal);
        let mut records: Vec<_> = unsettled
            .into_iter()
            .filter_map(|(ordinal, call)| self.fold(ordinal, call, None, true, None))
            .collect();
        let mut running: Vec<_> = self
            .running
            .iter_mut()
            .filter_map(|(_, running)| running.logged.take())
            .map(|(call, _)| call)
            .collect();
        running.sort_by_key(|call| call.ordinal);
        records.extend(running);
        records
    }

    /// A streaming child that settled when it started exited: its finished
    /// call-log record, if it has one.
    pub(crate) fn exited(
        &mut self,
        ordinal: u64,
        result: &str,
        is_error: bool,
    ) -> Option<LoggedCall> {
        let Running { kind, name, logged } = self.running.remove(&ordinal)?;
        let logged = logged.map(|(call, started)| {
            let (groups, computer) = (call.groups.clone(), call.computer.clone());
            call.settled(groups, result, is_error, computer, millis(started))
        });
        let Some(group) = self
            .groups
            .iter_mut()
            .find(|g| g.kind == kind && g.name == name)
        else {
            return logged;
        };
        if is_error {
            group.failed += 1;
        }
        if let Some((_, command)) = group
            .commands
            .held
            .iter_mut()
            .find(|((at, _), _)| *at == ordinal)
        {
            command.exit = exit_status(Exit::ProcessStatus, result, is_error);
        }
        logged
    }

    fn group(&mut self, kind: ActivityKind, name: Option<String>, ordinal: u64) -> &mut Group {
        let at = match self
            .groups
            .iter()
            .position(|g| g.kind == kind && g.name == name)
        {
            Some(at) => at,
            None => {
                self.groups.push(Group {
                    first: ordinal,
                    kind,
                    name,
                    calls: 0,
                    failed: 0,
                    itemized: Vec::new(),
                    explore: Kept::new(ACTIVITY_EXPLORE_ITEMS),
                    commands: Kept::new(ACTIVITY_COMMANDS),
                    pages: Kept::new(ACTIVITY_PAGES),
                });
                self.groups.len() - 1
            }
        };
        let group = &mut self.groups[at];
        group.first = group.first.min(ordinal);
        group
    }

    /// Count a call into its groups. `result` is `None` for one that never
    /// settled: it counts as failed, as the audit counts it. Returns its
    /// finished call-log record, unless it is a streaming child to exit.
    fn fold(
        &mut self,
        ordinal: u64,
        call: Call,
        result: Option<&str>,
        is_error: bool,
        computer: Option<String>,
    ) -> Option<LoggedCall> {
        let Call {
            classified,
            itemized,
            effects,
            logged,
        } = call;
        let finish = |logged: Option<Logged>, groups: Vec<CallGroup>, computer| {
            logged.map(|(call, started)| match result {
                Some(result) => call.settled(groups, result, is_error, computer, millis(started)),
                None => call.settled(groups, super::UNSETTLED, true, None, None),
            })
        };
        let count = |group: &mut Group| {
            group.calls += 1;
            group.failed += usize::from(is_error);
            group.itemized.extend(itemized);
        };
        if !effects.is_empty() {
            let groups = effects
                .iter()
                .map(|&kind| CallGroup { kind, name: None })
                .collect();
            for kind in effects {
                count(self.group(kind, None, ordinal));
            }
            return finish(logged, groups, computer);
        }
        let Classified {
            kind,
            name,
            explore,
            command,
            page,
            exit,
            awaits_exit,
        } = classified;
        let groups = vec![CallGroup {
            kind,
            name: name.clone(),
        }];
        let mut record = None;
        if awaits_exit && result.is_some() && !is_error {
            // Recorded when it exits, its duration from its admission.
            let logged = logged.map(|(call, started)| {
                (
                    call.settled(groups, result.unwrap_or_default(), false, computer, None),
                    started,
                )
            });
            self.running.insert(
                ordinal,
                Running {
                    kind,
                    name: name.clone(),
                    logged,
                },
            );
        } else {
            record = finish(logged, groups, computer);
        }
        let group = self.group(kind, name, ordinal);
        count(group);
        // The same read (or listing, or search) again is not a new action:
        // a file opened, read and closed in a loop reads as one file.
        let fresh: Vec<_> = explore
            .into_iter()
            .filter(|action| !group.explore.held.iter().any(|(_, i)| i.action == *action))
            .map(|action| ExploreItem {
                action,
                call: itemized,
            })
            .collect();
        let mut unique: Vec<ExploreItem> = Vec::with_capacity(fresh.len());
        for item in fresh {
            if !unique.iter().any(|u| u.action == item.action) {
                unique.push(item);
            }
        }
        group.explore.keep(ordinal, unique, 0);
        if let Some(command) = command {
            let exit = result.and_then(|result| exit_status(exit, result, is_error));
            group.commands.keep(
                ordinal,
                vec![ActivityCommand {
                    command,
                    exit,
                    call: itemized,
                }],
                0,
            );
        }
        if let Some(mut page) = page {
            clip_to(&mut page, PRESENTATION_LINE_BYTES);
            group.pages.keep(ordinal, vec![page], 0);
        }
        record
    }

    /// The groups, in the order each kind first appeared; calls still
    /// running count as failed. `None` when no call was made. What settles
    /// afterwards is not counted here.
    pub(crate) fn finish(&mut self) -> Option<ScriptActivity> {
        self.unsettled();
        self.running.clear();
        let mut groups = std::mem::take(&mut self.groups);
        if groups.is_empty() {
            return None;
        }
        groups.sort_by_key(|group| group.first);
        let groups = groups
            .into_iter()
            .map(|mut group| {
                group.itemized.sort_unstable();
                let (explore, explore_omitted) = group.explore.take();
                let (commands, commands_omitted) = group.commands.take();
                let (pages, pages_omitted) = group.pages.take();
                ActivityGroup {
                    calls: group.calls,
                    failed: group.failed,
                    itemized: group.itemized,
                    name: group.name,
                    explore,
                    explore_omitted,
                    commands,
                    commands_omitted,
                    pages,
                    pages_omitted,
                    ..ActivityGroup::new(group.kind)
                }
            })
            .collect();
        Some(ScriptActivity { groups })
    }
}

/// The activity of a presentation journaled before activity was computed:
/// from its itemized calls (whose arguments are excerpts, so a clipped command
/// stays a command), and its counted calls as one tool group without a name,
/// since nothing says what they were. `None` when it made no calls.
pub(crate) fn derive(calls: &[ExecutionCall], omitted: OmittedCalls) -> Option<ScriptActivity> {
    let mut activity = Activity::default();
    for (index, call) in calls.iter().enumerate() {
        let ordinal = index as u64;
        activity.begin(ordinal, Some(index), classify(&call.name, &call.arguments));
        activity.settle(ordinal, &call.result, call.is_error, None);
    }
    let mut derived = activity.finish().unwrap_or_default();
    if !omitted.is_empty() {
        derived.groups.push(ActivityGroup {
            calls: omitted.calls,
            failed: omitted.failed,
            ..ActivityGroup::new(ActivityKind::Tool)
        });
    }
    (!derived.groups.is_empty()).then_some(derived)
}

#[cfg(test)]
#[path = "activity_tests.rs"]
mod tests;
