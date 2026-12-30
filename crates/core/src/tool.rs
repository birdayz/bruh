//! The tool seam.
//!
//! Everything the model can do to the machine goes through here. Four built-in
//! implementations live in `tools`; a plugin host will register more against
//! this same trait, which is why the registry holds `Arc<dyn Tool>` rather than
//! an enum.

use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

use crate::item::Image;
use crate::managed::Managed;
use crate::provider::ToolSpec;

/// Meaning carried by one line of a tool's optional rich presentation.
/// Frontends choose colours and glyphs; core tools never emit terminal syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresentationKind {
    Context,
    Added,
    Removed,
    Hunk,
    Summary,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PresentationLine {
    pub kind: PresentationKind,
    pub text: String,
    /// 1-based line number in the file: the old file's for a removal, the new
    /// file's otherwise. `None` when the tool cannot know it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

/// A frontend-neutral alternative to printing a tool's literal output.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolPresentation {
    /// A change to one file, as `edit` and `write` make.
    Diff(Diff),
    /// A shell command, as a person reads it.
    Command(Command),
    /// Source code and its execution report, independent of engine or language.
    CodeExecution(Box<CodeExecution>),
    /// Skills a call loaded into the conversation, as the `skills` tool does.
    Skills(SkillsPresentation),
}

/// The skills one call loaded.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillsPresentation {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loads: Vec<SkillLoad>,
}

/// Skill loads one result carries at most.
pub const MAX_SKILL_LOADS: usize = 16;

/// Instruction text one skill load carries for a frontend; the rest is
/// counted. The conversation itself retains the whole instruction body.
pub const SKILL_INSTRUCTION_BYTES: usize = 8 * 1024;

/// A skill a call loaded: the instruction body the conversation now retains
/// as context, as the `loaded` fact records it, with the catalog's
/// description (docs/specs/plugins.md § Skills reference plugin).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillLoad {
    /// Its source: the SKILL.md path that identifies it.
    pub id: String,
    pub name: String,
    /// What it is for, as the catalog resolved it: its front matter's
    /// description, else its body's first paragraph, else "Instructions from <name>".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Where its relative resources resolve.
    pub directory: String,
    /// SHA-256 of the instructions retained, hex.
    pub revision: String,
    /// The instructions' full size in bytes.
    pub bytes: usize,
    /// The instructions retained, at most [`SKILL_INSTRUCTION_BYTES`] of them;
    /// `bytes` says how much more there is.
    pub instructions: String,
}

/// Messages one result carries at most.
pub const MAX_MESSAGES: usize = 16;

/// Text one sent message, and one answer to it, carries for a frontend; the
/// rest is counted. The receiver got all of it.
pub const MESSAGE_TEXT_BYTES: usize = 8 * 1024;

/// A message a call sent to another agent of the session or to another session
/// (docs/specs/agents.md, docs/specs/session-messaging.md), as the receiver's
/// inbox accepted it, and for a call that awaited it, what came back.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageSent {
    pub to: MessageTarget,
    pub kind: MessageKind,
    /// The request's id: an agent request's number (`3` for request #3), a
    /// session request's receipt id; empty for a note.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub request: String,
    /// What was sent, at most [`MESSAGE_TEXT_BYTES`] of it.
    pub body: String,
    /// The body's full size in bytes.
    pub bytes: usize,
    /// Whether the call awaited the answer (`agents.ask`, `sessions.ask`).
    /// Unawaited, an agent's answer reaches the sender's inbox as a reply; a
    /// session's is read with `sessions.wait` and the request's id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaited: bool,
    /// What an awaited request came to, when its execution saw it end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<MessageOutcome>,
    /// The execution's handoff ticket an awaited answer comes through, until
    /// the execution reads the outcome from it. Not part of the message: never
    /// serialized with it.
    #[serde(skip)]
    pub handoff: Option<u64>,
}

/// Where a message went.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageTarget {
    /// An agent of this session, by name.
    Agent(String),
    /// Another session this one may message, by its `sessions` id, with the
    /// last title the catalog listed it with (empty when it had none or none
    /// was at hand).
    Session {
        id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    /// Owes a reply.
    Request,
    /// Expects none.
    Note,
}

/// What an awaited request came to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageOutcome {
    /// The request's answer (possibly saved held-work text), bounded to
    /// [`MESSAGE_TEXT_BYTES`], and its full size.
    Answer { text: String, bytes: usize },
    /// Why the request could not be answered.
    Failure(String),
}

/// At most `max` bytes of `text`, cut on a character boundary, allocating
/// only what is kept.
fn prefix(text: &str, max: usize) -> String {
    text[..text.floor_char_boundary(max)].to_owned()
}

impl MessageSent {
    /// A message as sent: its body kept within [`MESSAGE_TEXT_BYTES`], its
    /// size whole.
    pub fn new(to: MessageTarget, kind: MessageKind, request: String, body: &str) -> Self {
        Self {
            to,
            kind,
            request,
            body: prefix(body, MESSAGE_TEXT_BYTES),
            bytes: body.len(),
            awaited: false,
            outcome: None,
            handoff: None,
        }
    }

    /// The same message, awaited by its call, which saw `outcome` (if it saw
    /// one yet).
    pub fn awaited(mut self, outcome: Option<MessageOutcome>) -> Self {
        self.awaited = true;
        self.outcome = outcome;
        self
    }

    fn bound(&mut self) {
        match &mut self.to {
            MessageTarget::Agent(name) => clip_to(name, PRESENTATION_LINE_BYTES),
            MessageTarget::Session { id, title } => {
                clip_to(id, PRESENTATION_LINE_BYTES);
                clip_to(title, PRESENTATION_LINE_BYTES);
            }
        }
        clip_to(&mut self.request, PRESENTATION_LINE_BYTES);
        clip_to(&mut self.body, MESSAGE_TEXT_BYTES);
        match &mut self.outcome {
            Some(MessageOutcome::Answer { text, .. }) => clip_to(text, MESSAGE_TEXT_BYTES),
            Some(MessageOutcome::Failure(reason)) if reason.len() > MESSAGE_TEXT_BYTES => {
                self.outcome = Some(MessageOutcome::failure(reason));
            }
            _ => {}
        }
    }
}

impl MessageOutcome {
    /// An answer kept within [`MESSAGE_TEXT_BYTES`], its size whole.
    pub fn answer(text: &str) -> Self {
        MessageOutcome::Answer {
            text: prefix(text, MESSAGE_TEXT_BYTES),
            bytes: text.len(),
        }
    }

    /// A failure kept within [`MESSAGE_TEXT_BYTES`]; one cut short says how
    /// much is missing.
    pub fn failure(reason: &str) -> Self {
        if reason.len() <= MESSAGE_TEXT_BYTES {
            return MessageOutcome::Failure(reason.to_owned());
        }
        let note = |more: usize| format!("\n… {more} more bytes");
        let room = MESSAGE_TEXT_BYTES - note(reason.len()).len();
        let mut kept = prefix(reason, room);
        kept.push_str(&note(reason.len() - kept.len()));
        MessageOutcome::Failure(kept)
    }

    /// What a handed-over value came to: a string answer as it is, any other
    /// value as JSON, an error as the failure.
    pub fn of(value: &Result<serde_json::Value, String>) -> Self {
        match value {
            Ok(serde_json::Value::String(text)) => Self::answer(text),
            Ok(value) => Self::answer(&value.to_string()),
            Err(reason) => Self::failure(reason),
        }
    }
}

/// A diff line longer than this is clipped where it is shown.
pub const PRESENTATION_LINE_BYTES: usize = 1024;
/// Diff text one presentation carries at most, over all its files. Every
/// transcript page and snapshot has to carry a whole result, so this bounds
/// what a frontend is sent, whatever a tool wrote.
pub const PRESENTATION_DIFF_BYTES: usize = 256 * 1024;
/// Commit text (bodies, paths) one presentation carries at most, over all its
/// commits; files past it are counted in `files_omitted`. Each commit's header
/// (subject, author, email, branch, each at most [`PRESENTATION_LINE_BYTES`]) is
/// kept beyond it, so at most [`MAX_COMMITS`] of those come on top.
pub const PRESENTATION_COMMIT_BYTES: usize = 128 * 1024;

impl ToolPresentation {
    pub fn diff(&self) -> Option<&Diff> {
        match self {
            ToolPresentation::Diff(diff) => Some(diff),
            ToolPresentation::Command(_)
            | ToolPresentation::CodeExecution(_)
            | ToolPresentation::Skills(_) => None,
        }
    }

    /// Within [`PRESENTATION_LINE_BYTES`] per line, [`PRESENTATION_DIFF_BYTES`]
    /// of diff text, [`PRESENTATION_COMMIT_BYTES`] of commits,
    /// [`PRESENTATION_PUSH_COMMITS`] pushed hashes and a script's activity
    /// lists ([`ScriptActivity`]); counts stay whole. A script presentation
    /// with calls but no activity (journaled before activity existed) gets
    /// one derived from its itemized calls.
    pub fn bounded(mut self) -> Self {
        let mut budget = PRESENTATION_DIFF_BYTES;
        match &mut self {
            ToolPresentation::Diff(diff) => diff.bound(&mut budget),
            ToolPresentation::CodeExecution(execution) => {
                for diff in &mut execution.files {
                    diff.bound(&mut budget);
                }
                bound_commits(&mut execution.commits);
                bound_pushes(&mut execution.pushes);
                bound_skills(&mut execution.skills);
                let over = execution.messages.len().saturating_sub(MAX_MESSAGES);
                execution.messages.truncate(MAX_MESSAGES);
                execution.messages_omitted += over;
                for message in &mut execution.messages {
                    message.bound();
                }
                for change in &mut execution.schedules {
                    clip_to(&mut change.name, PRESENTATION_LINE_BYTES);
                    clip_to(&mut change.message, 8 * 1024);
                    if let Some(was) = change.previous.as_deref_mut() {
                        clip_to(&mut was.name, PRESENTATION_LINE_BYTES);
                        clip_to(&mut was.message, 8 * 1024);
                    }
                }
                // A journal from before activity was computed: derived from
                // its itemized calls, so every frontend can rely on it.
                if execution.activity.is_none()
                    && (!execution.calls.is_empty() || !execution.omitted.is_empty())
                {
                    execution.activity =
                        crate::execution::activity::derive(&execution.calls, execution.omitted);
                }
                if let Some(activity) = &mut execution.activity {
                    activity.bound();
                }
            }
            ToolPresentation::Command(command) => {
                bound_commits(&mut command.commits);
                bound_pushes(&mut command.pushes);
            }
            ToolPresentation::Skills(skills) => bound_skills(&mut skills.loads),
        }
        self
    }
}

/// The longest source path, directory and description the skills plugin
/// admits (it checks with this); a presentation keeps them, and the shorter
/// name, whole within it, so a source stays its identity.
pub const SKILL_METADATA_BYTES: usize = 4096;

/// Each load keeps its source, directory, name and description within
/// [`SKILL_METADATA_BYTES`] (the plugin's own bounds) and its instructions
/// within [`SKILL_INSTRUCTION_BYTES`]; `bytes` stays whole.
fn bound_skills(loads: &mut Vec<SkillLoad>) {
    loads.truncate(MAX_SKILL_LOADS);
    for load in loads {
        for field in [
            &mut load.id,
            &mut load.name,
            &mut load.directory,
            &mut load.description,
        ] {
            clip_to(field, SKILL_METADATA_BYTES);
        }
        clip_to(&mut load.instructions, SKILL_INSTRUCTION_BYTES);
    }
}

/// Commit hashes one presentation lists over all its pushes; older ones are
/// counted in `commits_omitted`.
pub const PRESENTATION_PUSH_COMMITS: usize = 1024;

/// Each push keeps its remote and branch (at most [`PRESENTATION_LINE_BYTES`]
/// each) and its newest commits while [`PRESENTATION_PUSH_COMMITS`] lasts; the
/// older ones are counted.
fn bound_pushes(pushes: &mut [Push]) {
    let mut left = PRESENTATION_PUSH_COMMITS;
    for push in pushes {
        clip_to(&mut push.remote, PRESENTATION_LINE_BYTES);
        clip_to(&mut push.branch, PRESENTATION_LINE_BYTES);
        let keep = push.commits.len().min(left);
        let older = push.commits.len() - keep;
        push.commits.drain(..older);
        push.commits_omitted += older;
        left -= keep;
    }
}

/// Each commit keeps its header (its body clipped to what is left), then as
/// many files as fit, each path at most [`PRESENTATION_LINE_BYTES`]; the rest
/// are counted. Totals stay whole.
fn bound_commits(commits: &mut [Commit]) {
    let mut budget = PRESENTATION_COMMIT_BYTES;
    for commit in commits {
        for field in [&mut commit.subject, &mut commit.author, &mut commit.email] {
            clip_to(field, PRESENTATION_LINE_BYTES);
        }
        if let Some(branch) = &mut commit.branch {
            clip_to(branch, PRESENTATION_LINE_BYTES);
        }
        let branch = commit.branch.as_ref().map_or(0, String::len);
        let header = commit.subject.len()
            + commit.author.len()
            + commit.email.len()
            + commit.date.len()
            + branch
            + 128;
        budget = budget.saturating_sub(header);
        clip_to(&mut commit.body, budget);
        budget -= commit.body.len();
        let mut kept = 0;
        for file in &mut commit.files {
            clip_to(&mut file.path, PRESENTATION_LINE_BYTES);
            if let Some(from) = &mut file.from {
                clip_to(from, PRESENTATION_LINE_BYTES);
            }
            let cost = file.path.len() + file.from.as_ref().map_or(0, String::len) + 48;
            if cost > budget {
                break;
            }
            budget -= cost;
            kept += 1;
        }
        commit.files_omitted += commit.files.len() - kept;
        commit.files.truncate(kept);
    }
}

/// `text` cut to at most `max` bytes, on a character boundary.
pub(crate) fn clip_to(text: &mut String, max: usize) {
    if text.len() > max {
        text.truncate(text.floor_char_boundary(max));
    }
}

/// Source code and a completed execution report. Literal tool output remains
/// authoritative; this durable projection lets frontends group code, returned
/// values, diagnostics and nested activity without reconstructing tool calls.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodeExecution {
    pub language: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    pub logs: Vec<String>,
    pub error: Option<String>,
    pub calls: Vec<ExecutionCall>,
    /// Calls after the itemized prefix of `calls`; totals include them.
    #[serde(default, skip_serializing_if = "OmittedCalls::is_empty")]
    pub omitted: OmittedCalls,
    /// What the execution did to files, one diff per file, as `edit` shows
    /// its change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Diff>,
    /// Commits its nested commands made, in the order their calls were made
    /// (not the order they finished); a counted call's after every itemized
    /// one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<Commit>,
    /// Pushes its nested commands sent, in the order of their calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pushes: Vec<Push>,
    /// Test runs its nested commands reported, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests: Vec<TestReport>,
    /// Project schedules its nested calls created, changed or deleted, in the
    /// order their calls reached the host (the audit's order), at most
    /// [`MAX_SCHEDULE_CHANGES`]: the earliest by that order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<ScheduleChange>,
    /// Successful schedule changes after the listed ones: made, not shown.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub schedules_omitted: usize,
    /// Skills its nested calls loaded, in the order their calls reached the
    /// host (the audit's order), at most [`MAX_SKILL_LOADS`]: the earliest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillLoad>,
    /// Loads after the listed ones: made, not shown.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub skills_omitted: usize,
    /// Messages its nested calls sent, in the order their calls reached the
    /// host (the audit's order), at most [`MAX_MESSAGES`]: the earliest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<MessageSent>,
    /// Messages sent after the listed ones: sent, not shown.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub messages_omitted: usize,
    /// What its nested calls amounted to: every call, itemized or counted,
    /// in one group per kind (RFC 0036). Absent for an execution that made no
    /// calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<ScriptActivity>,
}

/// Explore actions one activity group lists; the rest are counted.
pub const ACTIVITY_EXPLORE_ITEMS: usize = 64;
/// Commands one activity group lists; the rest are counted.
pub const ACTIVITY_COMMANDS: usize = 32;
/// Pages one activity group lists; the rest are counted.
pub const ACTIVITY_PAGES: usize = 32;

/// What a script's nested calls amounted to: one group per kind (one per
/// tool name for [`ActivityKind::Tool`]), in the order each first appeared.
/// Computed by core as the calls settle, from their full arguments and
/// results (`crate::execution::activity`), and journaled with the
/// presentation.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScriptActivity {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<ActivityGroup>,
}

/// What kind of thing a nested call did. A call is in exactly one group,
/// except that one whose result carries several effects (a commit and a
/// push) is in each of those groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Explore,
    Edit,
    Command,
    Test,
    Commit,
    Push,
    Merge,
    Message,
    Spawn,
    Skill,
    Schedule,
    Browser,
    Tool,
}

/// One kind's calls.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActivityGroup {
    pub kind: ActivityKind,
    /// Every call of this kind, itemized or counted.
    pub calls: usize,
    /// Those that failed. An unsettled call counts as failed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: usize,
    /// Its calls among the itemized ones, as indexes into the presentation's
    /// `calls`, in order. Fewer than `calls` when some fell past the
    /// itemized prefix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub itemized: Vec<usize>,
    /// For [`ActivityKind::Tool`]: the tool's name. A tool group without one
    /// holds calls whose names are not known (a journal's counted remainder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// For [`ActivityKind::Explore`]: what it read, listed, searched and
    /// counted, in call order, at most [`ACTIVITY_EXPLORE_ITEMS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explore: Vec<ExploreItem>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub explore_omitted: usize,
    /// For [`ActivityKind::Command`]: each command and how it ended, in call
    /// order, at most [`ACTIVITY_COMMANDS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<ActivityCommand>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub commands_omitted: usize,
    /// For [`ActivityKind::Browser`]: the pages it navigated to, in call
    /// order, at most [`ACTIVITY_PAGES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pages: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pages_omitted: usize,
}

impl ActivityGroup {
    pub fn new(kind: ActivityKind) -> Self {
        Self {
            kind,
            calls: 0,
            failed: 0,
            itemized: Vec::new(),
            name: None,
            explore: Vec::new(),
            explore_omitted: 0,
            commands: Vec::new(),
            commands_omitted: 0,
            pages: Vec::new(),
            pages_omitted: 0,
        }
    }
}

/// One thing an exploring call did, as `bruh-shell` describes it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExploreItem {
    pub action: bruh_shell::Action,
    /// The itemized call it came from, when it was itemized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<usize>,
}

/// One command a script ran that did more than explore.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActivityCommand {
    /// As written, at most [`PRESENTATION_LINE_BYTES`].
    pub command: String,
    /// Its exit status, when it ended with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// The itemized call it came from, when it was itemized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<usize>,
}

impl ScriptActivity {
    /// Within [`ACTIVITY_EXPLORE_ITEMS`], [`ACTIVITY_COMMANDS`] and
    /// [`ACTIVITY_PAGES`] per group, each string within
    /// [`PRESENTATION_LINE_BYTES`]; what is cut is counted.
    fn bound(&mut self) {
        for group in &mut self.groups {
            if let Some(name) = &mut group.name {
                clip_to(name, PRESENTATION_LINE_BYTES);
            }
            group.explore_omitted += group.explore.len().saturating_sub(ACTIVITY_EXPLORE_ITEMS);
            group.explore.truncate(ACTIVITY_EXPLORE_ITEMS);
            for item in &mut group.explore {
                clip_action(&mut item.action);
            }
            group.commands_omitted += group.commands.len().saturating_sub(ACTIVITY_COMMANDS);
            group.commands.truncate(ACTIVITY_COMMANDS);
            for command in &mut group.commands {
                clip_to(&mut command.command, PRESENTATION_LINE_BYTES);
            }
            group.pages_omitted += group.pages.len().saturating_sub(ACTIVITY_PAGES);
            group.pages.truncate(ACTIVITY_PAGES);
            for page in &mut group.pages {
                clip_to(page, PRESENTATION_LINE_BYTES);
            }
        }
    }
}

/// Every string of `action` within [`PRESENTATION_LINE_BYTES`].
fn clip_action(action: &mut bruh_shell::Action) {
    use bruh_shell::Action;
    let clip = |text: &mut String| clip_to(text, PRESENTATION_LINE_BYTES);
    match action {
        Action::Read { path, lines } => {
            clip(path);
            lines.iter_mut().for_each(clip);
        }
        Action::List { path, pattern } => {
            path.iter_mut().for_each(clip);
            pattern.iter_mut().for_each(clip);
        }
        Action::Search {
            pattern,
            paths,
            glob,
        } => {
            clip(pattern);
            paths.truncate(ACTIVITY_EXPLORE_ITEMS);
            paths.iter_mut().for_each(clip);
            glob.iter_mut().for_each(clip);
        }
        Action::Count { path } => clip(path),
    }
}

/// Nested calls a bounded audit counted without itemizing. An unsettled call
/// counts as failed, as an itemized one stays marked uncertain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OmittedCalls {
    pub calls: usize,
    pub failed: usize,
}

impl OmittedCalls {
    pub fn is_empty(&self) -> bool {
        self.calls == 0
    }
}

/// An operation performed inside one code execution, not a provider tool call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExecutionCall {
    pub name: String,
    pub arguments: String,
    pub result: String,
    pub is_error: bool,
    /// Resolved nested target, separate from the clipped result excerpt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer: Option<String>,
    /// How long the call took, from admission to its result. Absent while
    /// unsettled and in traces recorded before durations were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// How many images the call attached to the execution's result. Those
    /// follow the images of earlier itemized calls, so a frontend could show
    /// each with the call that produced it; none does at present (the web
    /// shows a script's images together in its `script` tab).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub images: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Lines added to and removed from one file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Diff {
    pub added: usize,
    pub removed: usize,
    pub lines: Vec<PresentationLine>,
    /// The file shown, as the tool was given it. Frontends may pick a syntax
    /// highlighter from its extension; core names no language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Diff {
    fn bound(&mut self, budget: &mut usize) {
        let mut kept = 0;
        for line in &mut self.lines {
            if line.text.len() > PRESENTATION_LINE_BYTES {
                let cut = line
                    .text
                    .floor_char_boundary(PRESENTATION_LINE_BYTES - '…'.len_utf8());
                line.text.truncate(cut);
                line.text.push('…');
            }
            if line.text.len() > *budget {
                break;
            }
            *budget -= line.text.len();
            kept += 1;
        }
        if kept < self.lines.len() {
            let omitted = self.lines.len() - kept;
            self.lines.truncate(kept);
            self.lines.push(PresentationLine {
                kind: PresentationKind::Summary,
                text: format!("… {omitted} more lines"),
                line: None,
            });
        }
    }
}

/// A shell command: the directory it changed into first, the rest of it, what
/// it read, listed and searched when that is all it did, the commits it made
/// and the tests it ran.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Command {
    pub shell: bruh_shell::Shell,
    /// Lines the command printed, not counting the tool's own notes about
    /// its exit status or truncation.
    pub output_lines: usize,
    /// The exit status of a command that failed with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// Commits the command made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<Commit>,
    /// Pushes the command sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pushes: Vec<Push>,
    /// The tests it ran, as its output reported them. Boxed: most commands
    /// run none, and a presentation stays small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<Box<TestReport>>,
}

/// Tests a command ran, read from its output by
/// [`crate::tools::test_report`]: totals, the suites, and why each failure
/// failed, bounded.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestReport {
    /// Who reported them.
    pub runner: TestRunner,
    /// What the counts count: tests, or (when the runner reported only those,
    /// such as `go test` without `-v` or `bazel test`) packages or targets.
    #[serde(default, skip_serializing_if = "TestUnit::is_tests")]
    pub unit: TestUnit,
    pub passed: usize,
    pub failed: usize,
    /// Skipped, ignored, or expected to fail.
    pub skipped: usize,
    /// The run's own wall time, when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suites: Vec<TestSuite>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub suites_omitted: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<TestFailure>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failures_omitted: usize,
    /// Tests the runner's filter left out, where it said (libtest's
    /// `N filtered out`, summed over binaries). With no counts, a filter
    /// that matched nothing.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub filtered: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestRunner {
    /// libtest, as `cargo test` prints it.
    Cargo,
    Nextest,
    Go,
    Pytest,
    Jest,
    Vitest,
    Bazel,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestUnit {
    #[default]
    Tests,
    Packages,
    Targets,
}

impl TestUnit {
    fn is_tests(&self) -> bool {
        *self == Self::Tests
    }
}

/// A file, package, binary or target of tests, with its own counts when the
/// runner gave them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestSuite {
    pub name: String,
    /// Whether any of it failed.
    pub failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<TestCounts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestCounts {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl TestCounts {
    /// Both, added.
    pub fn plus(self, other: Self) -> Self {
        Self {
            passed: self.passed + other.passed,
            failed: self.failed + other.failed,
            skipped: self.skipped + other.skipped,
        }
    }
}

/// One test that failed, and what it printed about why, cut short.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestFailure {
    pub name: String,
    /// The suite it belongs to, when the output said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suite: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
}

/// A commit a command made, as `git show` describes it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Commit {
    /// The full object name; when `git show` could not describe it, what named
    /// it: a summary line's abbreviation or a reflog entry's full name.
    pub hash: String,
    /// The branch git named in its summary line, else the one `HEAD` was on
    /// after the command, else `detached HEAD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub subject: String,
    /// The message after the subject, trimmed; empty when there is none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub author: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
    /// The author date, ISO 8601 with offset.
    pub date: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<CommitFile>,
    /// Files past the listed ones; their counts are not in `files`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub files_omitted: usize,
    /// Lines added and removed over all its files, listed or not (binaries
    /// count none).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub added: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub removed: usize,
}

/// One file a commit changed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommitFile {
    pub path: String,
    pub status: CommitFileStatus,
    /// The old path of a renamed or copied file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Lines added and removed; `None` for a binary file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
}

/// Commits one result carries at most; more are not listed.
pub const MAX_COMMITS: usize = 16;

/// Pushes (remote branches moved) one result carries at most.
pub const MAX_PUSHES: usize = 16;

/// Commits one push lists at most; the rest are counted.
pub const MAX_PUSH_COMMITS: usize = 256;

/// A remote branch a push moved, as its remote-tracking ref shows it. A
/// frontend marks the commits it lists, wherever they were shown, as pushed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Push {
    /// The remote's name (`origin`).
    pub remote: String,
    /// The branch on it (`main`).
    pub branch: String,
    /// Where this command's pushes started the ref: its value after any fetch
    /// in the same command; `None` when the push created the branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Where it is now: the full object name.
    pub to: String,
    /// The full object names of the commits it brought to that branch, oldest
    /// first (for a new branch: those on no other branch of the remote), at
    /// most [`MAX_PUSH_COMMITS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<String>,
    /// Older commits past the listed ones.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub commits_omitted: usize,
}

/// Test reports one result carries at most (a script's nested commands).
pub const MAX_TEST_REPORTS: usize = 8;

/// Schedule changes one result carries at most.
pub const MAX_SCHEDULE_CHANGES: usize = 16;

/// Fire times a recurring schedule's change lists ahead.
pub const SCHEDULE_UPCOMING: usize = 3;

/// A project schedule a call created, changed or deleted, as the scheduler
/// stored it afterwards (docs/specs/project-schedules.md): what will be sent,
/// when, and where. Not what the call asked for: what holds now.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScheduleChange {
    pub action: ScheduleAction,
    pub id: String,
    pub name: String,
    pub timing: ScheduleTiming,
    pub target: ScheduleTarget,
    /// The message each run delivers.
    pub message: String,
    /// After the change; a deleted schedule keeps the state it had.
    pub state: ScheduleState,
    /// The next run, Unix milliseconds; none while paused, finished or deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at: Option<i64>,
    /// A recurring schedule's next runs after `next_at`, at most
    /// [`SCHEDULE_UPCOMING`], Unix milliseconds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upcoming: Vec<i64>,
    /// What an update changed; empty for any other action.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<ScheduleField>,
    /// What it was before an update that changed something, so a frontend
    /// can say "from … to …".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Box<SchedulePrevious>>,
}

/// A schedule's definition before an update.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SchedulePrevious {
    pub name: String,
    pub timing: ScheduleTiming,
    pub target: ScheduleTarget,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleAction {
    Created,
    /// An update that neither paused nor resumed it. `changed` says which
    /// fields differ; empty (and no `previous`) when the update changed
    /// nothing, as an id-only update or enabling an active schedule does.
    Updated,
    /// Stopped from running, with or without other changes.
    Paused,
    /// Armed again, with or without other changes.
    Resumed,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleTiming {
    /// Once, at an RFC 3339 time with its offset, as given.
    At(String),
    /// Five cron fields in an IANA timezone.
    Cron { cron: String, timezone: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleTarget {
    /// A fresh conversation in the project on every run.
    New,
    /// The conversation the call was made from.
    This,
    /// Another saved conversation of the project, by its `sessions` id.
    Session(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleState {
    Active,
    Paused,
    /// No further occurrence: a one-off whose run was claimed (not proof it
    /// succeeded; see its runs), or a schedule with no time left.
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleField {
    Name,
    Message,
    Timing,
    Target,
}

/// What a call did beyond its text; see [`Done::file_changes`],
/// [`Done::commits`], [`Done::pushes`], [`Done::tests`], [`Done::schedules`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Effects {
    pub(crate) files: Vec<Diff>,
    pub(crate) commits: Vec<Commit>,
    pub(crate) pushes: Vec<Push>,
    pub(crate) tests: Vec<TestReport>,
    pub(crate) schedules: Vec<ScheduleChange>,
    pub(crate) schedules_omitted: usize,
    pub(crate) skills: Vec<SkillLoad>,
    pub(crate) skills_omitted: usize,
    pub(crate) messages: Vec<MessageSent>,
    pub(crate) messages_omitted: usize,
    pub(crate) activity: Option<ScriptActivity>,
    pub(crate) spills: Vec<std::path::PathBuf>,
}

/// Optional bespoke presentation implemented by a tool, not by a frontend's
/// name switch. The ordinary `Done::text` remains what the model receives.
///
/// Called for failed results too: a renderer that has nothing to add to an
/// error returns `None`, and the error is shown as written.
pub trait ToolRenderer: Send + Sync {
    fn render(&self, args: &serde_json::Value, done: &Done) -> Option<ToolPresentation>;
}

/// What a tool is allowed to assume about the world.
pub struct ToolCtx {
    pub cwd: PathBuf,
}

/// Whether a tool may hand its work back to the runtime to finish.
///
/// Three, because each produces a different response shape and the host can
/// advertise only one per tool: the result, a `future_id`, or either. The model
/// never sees this enum — under `Sometimes` it gets a boolean, and otherwise
/// nothing. A three-valued knob in front of a model is one it stops setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Async {
    /// The result is the point, or returning early would be unsafe.
    #[default]
    Never,
    /// Every call is deferred. For work that does not finish.
    Always,
    /// The caller chooses, per call, with `background`.
    Sometimes,
}

/// How direct tool calls are batched within one provider response.
///
/// Consecutive parallel calls run together; an exclusive call forms its own
/// ordered batch. This is sequencing, not lifetime-wide exclusion: background
/// operations, nested calls and other agents may still run concurrently.
/// Tool I/O is optimistic and this policy supplies no file isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Concurrency {
    /// Shares a batch with adjacent parallel calls, including calls to itself.
    Parallel,
    /// Forms its own ordered direct-response batch. The conservative default.
    #[default]
    Exclusive,
}

/// What running a call again after an exit would do (RFC 0035). Recovery
/// reruns a call that may have started only when its tool says that is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Effect {
    /// Observes without changing anything: run it again freely.
    ReadOnly,
    /// Changes the world, but running it again with the same call id changes
    /// nothing more (known file content, keyed requests).
    Idempotent,
    /// May change the world in ways a second run would repeat. Never rerun:
    /// a call cut off while running is reported lost. The conservative default.
    #[default]
    Effectful,
    /// Runs under a supervisor that outlives bruh and reattaches by call id;
    /// running it again reattaches, or starts it if it provably never started.
    /// Recovery reruns a started one only when its spool proves it ran here
    /// (`spool::ran_here`); without one it is lost.
    Detached,
}

/// The argument the host injects into a `Sometimes` tool's schema.
///
/// Named here so no tool can misspell it, mark it required, or forget it.
pub const BACKGROUND_ARG: &str = "background";

/// How long a direct call waits for foreground work that set no deadline of
/// its own before that work becomes a background task. Moved, never stopped:
/// a long build or a server is ordinary, and killing it at a deadline nobody
/// asked for only makes the model start it again.
pub const FOREGROUND_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// One published version of a tool's definition.
///
/// The host derives the provider advertisement from this whole value. A source
/// replaces definitions atomically; core never reads these fields piecemeal.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: serde_json::Value,
    pub asyncness: Async,
    pub concurrency: Concurrency,
}

/// The encoding of the single authoritative result body. A JSON body is
/// explicitly declared, never inferred from text that happens to look like JSON.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    #[default]
    Text,
    Json,
    RawText,
}

impl OutputKind {
    pub fn is_text(&self) -> bool {
        *self == Self::Text
    }
}

/// Host-authored provenance and completeness, separate from result content.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResultMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<Box<ReadMetadata>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl ResultMetadata {
    pub fn is_empty(&self) -> bool {
        self.computer.is_none() && self.read.is_none() && self.notes.is_empty()
    }
}

/// Byte ranges are half-open and refer to the original UTF-8 file. Selected
/// ranges retain original terminators; a cap never masquerades as a complete read.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReadMetadata {
    pub path: String,
    pub file_bytes: usize,
    pub total_lines: usize,
    pub start_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    pub selected_end_byte: usize,
    pub truncated: bool,
}

/// Validate explicit transport bodies at both live execution and replay. This
/// is not validation against today's catalog: historical contracts can differ.
pub fn validate_result_body(
    kind: OutputKind,
    body: &str,
    metadata: &ResultMetadata,
) -> Result<(), String> {
    decode_result_body(kind, body, metadata).map(|_| ())
}

/// A JSON object or array printed as text, or `None`. Scalars stay text: a
/// tool that prints `42` or `true` means the words.
fn parse_json_text(text: &str) -> Option<serde_json::Value> {
    let trimmed = text.trim_start();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) || text.len() > 8 * 1024 * 1024 {
        return None;
    }
    serde_json::from_str(text).ok()
}

fn decode_result_body(
    kind: OutputKind,
    body: &str,
    metadata: &ResultMetadata,
) -> Result<Option<serde_json::Value>, String> {
    if kind != OutputKind::RawText && metadata.read.is_some() {
        return Err("read metadata requires raw text output".into());
    }
    match kind {
        OutputKind::Text => Ok(None),
        OutputKind::Json => {
            if body.len() > 8 * 1024 * 1024 {
                return Err("JSON tool result exceeds 8 MiB transport limit".into());
            }
            serde_json::from_str(body)
                .map(Some)
                .map_err(|error| format!("invalid JSON tool result: {error}"))
        }
        OutputKind::RawText => {
            let read = metadata
                .read
                .as_ref()
                .ok_or("raw text tool result is missing read metadata")?;
            if read.start_line == 0
                || read.start_byte > read.end_byte
                || read.end_byte > read.selected_end_byte
                || read.selected_end_byte > read.file_bytes
                || read.end_byte - read.start_byte != body.len()
                || read.truncated != (read.end_byte < read.selected_end_byte)
                || (read.file_bytes == 0) != (read.total_lines == 0)
                || read.total_lines > read.file_bytes
                || (read.start_line > read.total_lines && read.start_byte != read.file_bytes)
            {
                return Err("raw text tool result has inconsistent read metadata".into());
            }
            Ok(None)
        }
    }
}

/// A finished tool result. Failure is data, not an `Err`: the model is supposed
/// to see what went wrong and try something else, so only a bug in the harness
/// itself should abort the turn.
///
/// `images` is what a tool drew rather than described. A screenshot is not
/// prose about a screenshot, and a tool that can only return text makes a
/// model driving a browser click from memory. Providers that cannot carry an
/// image in a tool result say so in their own crate; none of them may drop it
/// in silence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Done {
    /// The single authoritative body, encoded according to `output_kind`.
    pub text: String,
    pub output_kind: OutputKind,
    pub metadata: ResultMetadata,
    /// Proposed durable facts, accepted atomically with this immediate result.
    pub records: Vec<crate::plugin::PluginRecord>,
    pub(crate) records_owner: Option<String>,
    /// Reply acknowledgements carried with this result, not its receipt.
    pub(crate) taken_reply_keys: Vec<String>,
    pub(crate) execution_trace: Vec<ExecutionCall>,
    pub(crate) execution_omitted: OmittedCalls,
    /// What the call did beyond its text: files a coordinator's execution
    /// changed, commits a shell command (or a coordinator's nested calls)
    /// made and tests it ran. Boxed: most results have none, and `ToolOut`
    /// stays small.
    pub(crate) effects: Option<Box<Effects>>,
    /// The value code receives when it is not what the body decodes to; see
    /// [`Done::code_value`]. Ephemeral: never journaled or sent to a model.
    pub(crate) value: Option<Box<serde_json::Value>>,
    /// Shell outcome provenance for nested code, not the result body: set on
    /// a failure that is the shell's own nonzero exit, which code receives as
    /// data (`value`) rather than as a rejection.
    pub(crate) shell_exit: Option<ShellExit>,
    /// A contract failure after execution; unlike NeverRan, this never claims
    /// effects were absent. Nested callers reject it instead of consuming data.
    pub(crate) protocol_error: Option<String>,
    pub is_error: bool,
    pub images: Vec<Image>,
    pub presentation: Option<ToolPresentation>,
    /// Set when the host produced the result without executing the tool.
    pub synthetic: Option<crate::item::Synthetic>,
    /// Wall-clock time measured by the runtime. A collected background result
    /// keeps the task's duration, not the time spent looking it up.
    pub elapsed: Option<std::time::Duration>,
}

/// A nonzero status the shell itself exited with. A launcher's status (SSH,
/// an elevation broker) is never one: it can fail before the shell starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellExit {
    Known(std::num::NonZeroU32),
}

pub(crate) type Work = Pin<Box<dyn Future<Output = Done> + Send>>;
pub(crate) type ResultMap = Box<dyn FnOnce(Done) -> Work + Send>;

/// Admission of work is distinct from a call's preference for observing it.
/// This is carried through tool wrappers, never inferred from a tool name.
pub(crate) enum WaitMode {
    /// A coordinator owns work but never consumes a leaf execution slot. In
    /// the background it is promoted at once, like any background call.
    Coordinate {
        background: bool,
        /// May give the turn back for a queued human request.
        interactive: bool,
        ending: Option<crate::execution::Ending>,
        /// Signalled when the coordinator is handed off to the background,
        /// so the calls it awaits give their foreground permits back.
        handoff: tokio::sync::watch::Sender<bool>,
    },
    New {
        background: bool,
    },
    Collect {
        tasks: crate::task::Tasks,
        id: u64,
    },
}

/// Owned continuation plus its observation contract. Awaiting it directly is
/// useful to tool tests; the agent instead admits it to the operation manager.
pub struct Pending {
    /// Granted by the local executor, never inferred from caller arguments.
    pub(crate) supervised: bool,
    pub(crate) future: Work,
    pub(crate) mode: WaitMode,
    pub(crate) started: tokio::time::Instant,
    pub(crate) maps: std::collections::VecDeque<ResultMap>,
    /// For a direct call's foreground work: how long the call waits before the
    /// work becomes a background task instead. Nested calls always wait.
    pub(crate) yield_after: Option<std::time::Duration>,
}

impl Pending {
    /// Run the work with what it reads kept out of every live output
    /// ([`crate::task::output::withhold`]), for work whose output is only
    /// safe once checked as a whole.
    pub fn withhold_output(mut self) -> Self {
        self.supervised = false;
        self.future = Box::pin(crate::task::output::withhold(self.future));
        self
    }

    /// Transform the eventual result without changing ownership or wait policy.
    pub fn map<F, Fut>(mut self, map: F) -> Self
    where
        F: FnOnce(Done) -> Fut + Send + 'static,
        Fut: Future<Output = Done> + Send + 'static,
    {
        self.maps
            .push_back(Box::new(move |done| Box::pin(map(done))));
        self
    }
}

impl Future for Pending {
    type Output = Done;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Done> {
        loop {
            let done = std::task::ready!(self.future.as_mut().poll(cx));
            match self.maps.pop_front() {
                Some(map) => self.future = map(done),
                None => {
                    if let WaitMode::Coordinate { ending, .. } = &mut self.mode
                        && let Some(ending) = ending.take()
                    {
                        ending.finish(!done.is_error);
                    }
                    return std::task::Poll::Ready(done);
                }
            }
        }
    }
}

/// What a tool hands back: an answer, or the rest of the work.
///
/// A tool never mints an id, keeps a table, polls, or cancels. It returns a
/// value or a future and the runtime owns everything after that.
// Done is the common case and moves once per call; boxing it would cost an
// allocation on every tool call to shrink the rare Deferred.
#[allow(clippy::large_enum_variant)]
pub enum ToolOut {
    Done(Done),
    /// Started, and handed to the runtime to finish.
    Deferred(Pending),
}

impl ToolOut {
    pub fn ok(text: impl Into<String>) -> Self {
        ToolOut::Done(Done::ok(text))
    }
    pub fn err(text: impl Into<String>) -> Self {
        ToolOut::Done(Done::err(text))
    }
    /// Hand work to the runtime and promptly return its operation receipt.
    pub fn deferred(f: impl Future<Output = Done> + Send + 'static) -> Self {
        Self::owned(f, true)
    }

    /// Admit foreground work and await its final result. Queued input does not
    /// release the wait. Execution deadlines belong inside the owned future.
    pub fn foreground(f: impl Future<Output = Done> + Send + 'static) -> Self {
        Self::owned(f, false)
    }

    /// Foreground work that a direct call waits for only `after`: still
    /// running then, it becomes a background task and the call returns its
    /// receipt. A call nested in a coordinator waits for the result regardless.
    pub fn foreground_yielding(
        f: impl Future<Output = Done> + Send + 'static,
        after: std::time::Duration,
    ) -> Self {
        let Self::Deferred(mut pending) = Self::owned(f, false) else {
            unreachable!()
        };
        pending.yield_after = Some(after);
        Self::Deferred(pending)
    }

    /// A coordinator yields for human input, never for elapsed time.
    pub(crate) fn coordinate(
        started: tokio::time::Instant,
        background: bool,
        interactive: bool,
        ending: Option<crate::execution::Ending>,
        handoff: tokio::sync::watch::Sender<bool>,
        f: impl Future<Output = Done> + Send + 'static,
    ) -> Self {
        let Self::Deferred(mut pending) = Self::foreground(f) else {
            unreachable!()
        };
        pending.mode = WaitMode::Coordinate {
            background,
            interactive,
            ending,
            handoff,
        };
        pending.started = started;
        Self::Deferred(pending)
    }

    fn owned(f: impl Future<Output = Done> + Send + 'static, background: bool) -> Self {
        Self::Deferred(Pending {
            supervised: false,
            future: Box::pin(f),
            mode: WaitMode::New { background },
            started: tokio::time::Instant::now(),
            maps: Default::default(),
            yield_after: None,
        })
    }

    pub(crate) fn collect(
        tasks: crate::task::Tasks,
        id: u64,
        limit: Option<std::time::Duration>,
    ) -> Self {
        let observed = tasks.clone();
        Self::Deferred(Pending {
            supervised: false,
            future: Box::pin(async move {
                match limit {
                    Some(limit) => observed.collect_for(id, limit).await,
                    None => observed.wait_result(id).await,
                }
            }),
            mode: WaitMode::Collect { tasks, id },
            started: tokio::time::Instant::now(),
            maps: Default::default(),
            yield_after: None,
        })
    }
}

impl Done {
    /// Host-owned nested audit data. This is presentation metadata, never part
    /// of the model-visible result unless the guest explicitly exports it.
    pub fn execution_trace(&self) -> &[ExecutionCall] {
        &self.execution_trace
    }

    /// Nested calls after the itemized trace: counted in the audit, not
    /// itemized; the call log records them.
    pub fn execution_omitted(&self) -> OmittedCalls {
        self.execution_omitted
    }

    /// Files a coordinator's execution changed, one diff per file.
    pub fn file_changes(&self) -> &[Diff] {
        self.effects.as_deref().map_or(&[], |e| &e.files)
    }

    /// The overflow files this result names, so that whoever refuses the
    /// result can remove them. Not part of the result: never journaled.
    pub fn spill_files(&self) -> &[std::path::PathBuf] {
        self.effects.as_deref().map_or(&[], |e| &e.spills)
    }

    /// Everything this result carries for a reader besides its text, value and
    /// notes: what the call did and the presentation, as JSON. For whoever
    /// inspects a result for what it must not show.
    pub fn extras_json(&self) -> serde_json::Value {
        let effects = self.effects.as_deref().map(|effects| {
            // Exhaustive, so a new field is not left out unnoticed.
            let Effects {
                files,
                commits,
                pushes,
                tests,
                schedules,
                schedules_omitted: _,
                skills,
                skills_omitted: _,
                messages,
                messages_omitted: _,
                activity,
                spills: _,
            } = effects;
            serde_json::json!([files, commits, pushes, tests, schedules, skills, messages, activity])
        });
        serde_json::json!([effects, self.presentation])
    }

    pub(crate) fn with_spill_files(mut self, files: Vec<std::path::PathBuf>) -> Self {
        if !files.is_empty() {
            self.effects_mut().spills = files;
        }
        self
    }

    /// Commits the call made.
    pub fn commits(&self) -> &[Commit] {
        self.effects.as_deref().map_or(&[], |e| &e.commits)
    }

    /// The same result, carrying the commits it made (at most [`MAX_COMMITS`]).
    pub fn with_commits(mut self, mut commits: Vec<Commit>) -> Self {
        commits.truncate(MAX_COMMITS);
        self.effects_mut().commits = commits;
        self.tidy_effects();
        self
    }

    pub(crate) fn set_file_changes(&mut self, files: Vec<Diff>) {
        self.effects_mut().files = files;
        self.tidy_effects();
    }

    /// Test runs the call reported, in order: one for a shell command, each of
    /// a script's.
    pub fn tests(&self) -> &[TestReport] {
        self.effects.as_deref().map_or(&[], |e| &e.tests)
    }

    /// The same result, carrying the test runs it reported (at most
    /// [`MAX_TEST_REPORTS`]).
    pub fn with_tests(mut self, mut tests: Vec<TestReport>) -> Self {
        tests.truncate(MAX_TEST_REPORTS);
        self.effects_mut().tests = tests;
        self.tidy_effects();
        self
    }

    /// Takes the test reports out, leaving the result without them.
    pub(crate) fn take_tests(&mut self) -> Vec<TestReport> {
        let tests = self
            .effects
            .as_deref_mut()
            .map(|e| std::mem::take(&mut e.tests));
        self.tidy_effects();
        tests.unwrap_or_default()
    }

    /// Pushes the call sent.
    pub fn pushes(&self) -> &[Push] {
        self.effects.as_deref().map_or(&[], |e| &e.pushes)
    }

    /// The same result, carrying the pushes it sent (at most [`MAX_PUSHES`]).
    pub fn with_pushes(mut self, mut pushes: Vec<Push>) -> Self {
        pushes.truncate(MAX_PUSHES);
        self.effects_mut().pushes = pushes;
        self.tidy_effects();
        self
    }

    /// Takes the pushes out, leaving the result without them.
    pub(crate) fn take_pushes(&mut self) -> Vec<Push> {
        let pushes = self
            .effects
            .as_deref_mut()
            .map(|e| std::mem::take(&mut e.pushes));
        self.tidy_effects();
        pushes.unwrap_or_default()
    }

    /// What a coordinator's nested calls amounted to.
    pub fn activity(&self) -> Option<&ScriptActivity> {
        self.effects.as_deref().and_then(|e| e.activity.as_ref())
    }

    /// The same result, carrying what its nested calls amounted to.
    pub fn with_activity(mut self, activity: Option<ScriptActivity>) -> Self {
        self.effects_mut().activity = activity;
        self.tidy_effects();
        self
    }

    /// Takes the commits out, leaving the result without them.
    pub(crate) fn take_commits(&mut self) -> Vec<Commit> {
        let commits = self
            .effects
            .as_deref_mut()
            .map(|e| std::mem::take(&mut e.commits));
        self.tidy_effects();
        commits.unwrap_or_default()
    }

    /// Skills the call loaded.
    pub fn skills(&self) -> &[SkillLoad] {
        self.effects.as_deref().map_or(&[], |e| &e.skills)
    }

    /// Skill loads made after the listed ones, counted.
    pub fn skills_omitted(&self) -> usize {
        self.effects.as_deref().map_or(0, |e| e.skills_omitted)
    }

    /// The same result, carrying the skills it loaded: the first
    /// [`MAX_SKILL_LOADS`] listed, the rest (with `omitted` more) counted.
    pub fn with_skills(mut self, mut skills: Vec<SkillLoad>, omitted: usize) -> Self {
        let over = skills.len().saturating_sub(MAX_SKILL_LOADS);
        skills.truncate(MAX_SKILL_LOADS);
        let effects = self.effects_mut();
        effects.skills = skills;
        effects.skills_omitted = omitted + over;
        self.tidy_effects();
        self
    }

    /// Takes the skill loads out, and the count of those not listed.
    pub(crate) fn take_skills(&mut self) -> (Vec<SkillLoad>, usize) {
        let skills = self.effects.as_deref_mut().map(|e| {
            (
                std::mem::take(&mut e.skills),
                std::mem::take(&mut e.skills_omitted),
            )
        });
        self.tidy_effects();
        skills.unwrap_or_default()
    }

    /// Messages the call sent.
    pub fn messages(&self) -> &[MessageSent] {
        self.effects.as_deref().map_or(&[], |e| &e.messages)
    }

    /// Messages sent after the listed ones, counted.
    pub fn messages_omitted(&self) -> usize {
        self.effects.as_deref().map_or(0, |e| e.messages_omitted)
    }

    /// The same result, carrying the messages it sent: the first
    /// [`MAX_MESSAGES`] listed, the rest (with `omitted` more) counted.
    pub fn with_messages(mut self, mut messages: Vec<MessageSent>, omitted: usize) -> Self {
        let over = messages.len().saturating_sub(MAX_MESSAGES);
        messages.truncate(MAX_MESSAGES);
        let effects = self.effects_mut();
        effects.messages = messages;
        effects.messages_omitted = omitted + over;
        self.tidy_effects();
        self
    }

    /// Takes the messages out, and the count of those not listed.
    pub(crate) fn take_messages(&mut self) -> (Vec<MessageSent>, usize) {
        let messages = self.effects.as_deref_mut().map(|e| {
            (
                std::mem::take(&mut e.messages),
                std::mem::take(&mut e.messages_omitted),
            )
        });
        self.tidy_effects();
        messages.unwrap_or_default()
    }

    /// Project schedules the call created, changed or deleted.
    pub fn schedules(&self) -> &[ScheduleChange] {
        self.effects.as_deref().map_or(&[], |e| &e.schedules)
    }

    /// Schedule changes made after the listed ones, counted.
    pub fn schedules_omitted(&self) -> usize {
        self.effects.as_deref().map_or(0, |e| e.schedules_omitted)
    }

    /// The same result, carrying the schedule changes it made, the first
    /// [`MAX_SCHEDULE_CHANGES`] listed and the rest (with `omitted` more)
    /// counted.
    pub fn with_schedules(mut self, mut schedules: Vec<ScheduleChange>, omitted: usize) -> Self {
        let over = schedules.len().saturating_sub(MAX_SCHEDULE_CHANGES);
        schedules.truncate(MAX_SCHEDULE_CHANGES);
        let effects = self.effects_mut();
        effects.schedules = schedules;
        effects.schedules_omitted = omitted + over;
        self.tidy_effects();
        self
    }

    /// Takes the schedule changes out, leaving the result without them.
    pub(crate) fn take_schedules(&mut self) -> (Vec<ScheduleChange>, usize) {
        let schedules = self.effects.as_deref_mut().map(|e| {
            (
                std::mem::take(&mut e.schedules),
                std::mem::take(&mut e.schedules_omitted),
            )
        });
        self.tidy_effects();
        schedules.unwrap_or_default()
    }

    fn effects_mut(&mut self) -> &mut Effects {
        self.effects.get_or_insert_with(Default::default)
    }

    fn tidy_effects(&mut self) {
        if self.effects.as_deref().is_some_and(|e| {
            e.files.is_empty()
                && e.spills.is_empty()
                && e.commits.is_empty()
                && e.pushes.is_empty()
                && e.tests.is_empty()
                && e.schedules.is_empty()
                && e.schedules_omitted == 0
                && e.skills.is_empty()
                && e.skills_omitted == 0
                && e.messages.is_empty()
                && e.messages_omitted == 0
                && e.activity.is_none()
        }) {
            self.effects = None;
        }
    }

    pub fn ok(text: impl Into<String>) -> Self {
        Done {
            text: text.into(),
            output_kind: OutputKind::Text,
            metadata: ResultMetadata::default(),
            records: Vec::new(),
            records_owner: None,
            taken_reply_keys: Vec::new(),
            execution_trace: Vec::new(),
            execution_omitted: OmittedCalls::default(),
            effects: None,
            value: None,
            shell_exit: None,
            protocol_error: None,
            is_error: false,
            images: Vec::new(),
            presentation: None,
            synthetic: None,
            elapsed: None,
        }
    }
    pub fn err(text: impl Into<String>) -> Self {
        Done {
            text: text.into(),
            output_kind: OutputKind::Text,
            metadata: ResultMetadata::default(),
            records: Vec::new(),
            records_owner: None,
            taken_reply_keys: Vec::new(),
            execution_trace: Vec::new(),
            execution_omitted: OmittedCalls::default(),
            effects: None,
            value: None,
            shell_exit: None,
            protocol_error: None,
            is_error: true,
            images: Vec::new(),
            presentation: None,
            synthetic: None,
            elapsed: None,
        }
    }
    /// Encode a declared JSON value once; journal and provider transport retain
    /// this body rather than storing another copy of its structured value.
    pub fn json(value: serde_json::Value) -> Self {
        Self {
            output_kind: OutputKind::Json,
            ..Self::ok(value.to_string())
        }
    }

    pub fn raw_text(text: impl Into<String>, read: ReadMetadata) -> Self {
        Self {
            output_kind: OutputKind::RawText,
            metadata: ResultMetadata {
                read: Some(Box::new(read)),
                ..ResultMetadata::default()
            },
            ..Self::ok(text)
        }
    }

    /// Set the value code receives, when it is not what the body decodes to:
    /// structured output whose model-facing body was shortened, say. The body
    /// stays what the model and history see.
    pub fn with_value(mut self, value: serde_json::Value) -> Self {
        self.value = Some(Box::new(value));
        self
    }

    /// What a shell command gives code, without changing the model-facing
    /// text: `{exitCode, stdout, stderr}`. Only for a status the shell itself
    /// exited with; a nonzero one on a failed result makes the failure data
    /// for code (see [`Done::code_value`]), not a rejection.
    pub fn with_shell_result(self, exit_code: u32, stdout: String, stderr: String) -> Self {
        self.with_shell_result_from(exit_code, stdout, stderr, None)
    }

    /// A known local shell was started as its own process group leader.
    pub(crate) fn with_shell_result_from(
        mut self,
        exit_code: u32,
        stdout: String,
        stderr: String,
        leader: Option<i32>,
    ) -> Self {
        let mut value = serde_json::json!({
            "exitCode": exit_code,
            "stdout": stdout,
            "stderr": stderr,
        });
        if let Some(pid) = leader {
            value["pid"] = pid.into();
            value["pgid"] = pid.into();
        }
        self.value = Some(Box::new(value));
        self.shell_exit = std::num::NonZeroU32::new(exit_code)
            .filter(|_| self.is_error)
            .map(ShellExit::Known);
        self
    }

    /// Forget a shell status that a launcher, not the shell, may have
    /// reported: the result is a failure for code again.
    pub fn without_shell_result(mut self) -> Self {
        self.value = None;
        self.shell_exit = None;
        self
    }

    /// Whether the body is a valid instance of its declared encoding.
    /// Malformed canonical bodies are harness errors, never successful nulls.
    pub fn check_encoding(&self) -> Result<(), String> {
        decode_result_body(self.output_kind, &self.text, &self.metadata).map(|_| ())
    }

    /// What code receives from this call, by one rule for every tool
    /// (`docs/specs/tools.md#results`): a failure is an `Err` carrying the
    /// body, except a shell's own nonzero exit, which is its explicit value;
    /// otherwise the explicit value, a declared-JSON body, a raw read as
    /// `{text, read}`, JSON text when the tool `declared` no output schema,
    /// or the text itself (`null` when empty).
    pub fn code_value(&self, declared: bool) -> Result<serde_json::Value, String> {
        let decoded = decode_result_body(self.output_kind, &self.text, &self.metadata)?;
        if self.is_error
            && self.shell_exit.is_some()
            && let Some(value) = &self.value
        {
            return Ok(value.as_ref().clone());
        }
        if self.is_error {
            return Err(if self.text.trim().is_empty() {
                "tool failed without a message".into()
            } else {
                self.text.clone()
            });
        }
        if let Some(value) = &self.value {
            return Ok(value.as_ref().clone());
        }
        match self.output_kind {
            OutputKind::Json => Ok(decoded.expect("JSON decoding produced a value")),
            OutputKind::RawText => {
                let read = self
                    .metadata
                    .read
                    .as_ref()
                    .ok_or("raw text tool result is missing read metadata")?;
                Ok(serde_json::json!({"text": self.text, "read": read}))
            }
            OutputKind::Text if self.text.is_empty() => Ok(serde_json::Value::Null),
            OutputKind::Text => Ok((!declared)
                .then(|| parse_json_text(&self.text))
                .flatten()
                .unwrap_or_else(|| serde_json::Value::String(self.text.clone()))),
        }
    }

    /// Attach what the tool drew. The text still has to stand on its own: a
    /// provider that cannot carry the image sends only the words.
    pub fn with_images(mut self, images: Vec<Image>) -> Self {
        self.images = images;
        self
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    /// A native plugin binding is installed afresh with its owning plugin in
    /// agents that use that plugin. Such agents do not inherit this executor.
    fn plugin_namespace(&self) -> Option<&str> {
        None
    }

    /// What running a call again after an exit would do. Wrappers forward it.
    fn effect(&self) -> Effect {
        Effect::Effectful
    }

    /// A fresh executor for a child agent, when this tool owns agent-local
    /// state. `None` shares the existing executor. Copy configuration only:
    /// processes, tasks and other external resources must remain lazy.
    /// `agent` names the child that will own the executor, for tools whose
    /// frontends address per-agent state. Wrappers forward this hook around
    /// the replacement executor.
    fn fork_for_agent(&self, _agent: &str) -> Option<Arc<dyn Tool>> {
        None
    }

    /// Pin a computer-routed executor to an agent's selected target and working
    /// directory. `None` leaves target-independent tools unchanged. A routed
    /// replacement must preserve capability checks and target revocation, and
    /// apply the same scope to its filesystem and process interfaces.
    fn scoped_to_computer(&self, _computer: &str, _cwd: &std::path::Path) -> Option<Arc<dyn Tool>> {
        None
    }

    /// The computer a computer-routed executor's calls go to now: `local` or
    /// the ID its agent attached (RFC 0035 journals it as `Attached`). `None`
    /// for a tool that does not route by computer. Wrappers forward it.
    fn attached_computer(&self) -> Option<String> {
        None
    }

    /// Put a computer-routed executor's agent back on `computer`, as its
    /// journal recorded, without connecting: its calls are refused until it
    /// attaches again or detaches, never run anywhere else. Returns whether
    /// the agent is now on `computer` with no connection; `local` detaches the
    /// agent (unless it is pinned) and returns false. A replay calls it
    /// before it classifies cut-off calls. Wrappers forward it.
    fn restore_attachment(&self, _computer: &str) -> bool {
        false
    }

    /// The executor that runs this tool on the controller, for reattaching a
    /// call whose spool proves it ran here (`spool::ran_here`), wherever the
    /// agent is attached now. Never a fallback for anything else: routing has
    /// none. `None`: this executor itself. Wrappers forward it.
    fn local_executor(&self) -> Option<Arc<dyn Tool>> {
        None
    }

    /// A coordinator is admitted by core with an invocation-scoped host. Calling
    /// `run` directly never grants this capability.
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        None
    }

    /// Whether this executor may run inside an owned coordinator. Immediate
    /// native facts use core's acknowledged, agent-owned settlement boundary.
    fn supports_nested(&self) -> bool {
        true
    }

    /// Structured child processes under this tool's authority, for a
    /// coordinator's host. Only a shell tool offers it; core admits each call
    /// (catalog, gates, generation) before the runner sees it.
    fn process(&self) -> Option<&dyn crate::process_run::Runner> {
        None
    }

    /// Filesystem operations under this tool's authority, for a coordinator's
    /// host. The `read` and `write` tools offer it; core admits each path
    /// (catalog, gates, generation) as one of them before the filesystem sees
    /// it. See [`crate::fs_op`].
    fn files(&self) -> Option<&dyn crate::fs_op::FileSystem> {
        None
    }

    /// Optional contract for the actual `Done::bridge_value`, including ordinary
    /// failure branches. Snapshotted with the executor; absent native contracts
    /// describe the ordinary `{text, is_error}` envelope, not inferred JSON.
    fn output_schema(&self) -> Option<serde_json::Value> {
        None
    }

    /// Optional semantic renderer for this tool's successful result.
    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        None
    }

    /// MCP `(server, remote_tool)` origin when published by an MCP source.
    fn mcp_origin(&self) -> Option<(&str, &str)> {
        None
    }

    /// This tool as `settings` make it, when they change what it does or
    /// what its definition `def` says: a new executor and the revised
    /// definition. `None` when they do not concern it. The registry asks at
    /// its catalog boundary, so a changed setting applies from the next
    /// snapshot. Wrappers forward this hook around the replacement executor
    /// and keep what they added to the definition.
    fn configure(
        &self,
        _settings: &BuiltinSettings,
        _def: &ToolDef,
    ) -> Option<(Arc<dyn Tool>, ToolDef)> {
        None
    }

    /// Run this call against `computer` rather than this machine, for a tool
    /// whose semantics are the same on every computer (`read`, `write`,
    /// `edit`). `None`: this tool cannot.
    async fn run_on_computer(
        &self,
        _args: serde_json::Value,
        _ctx: &ToolCtx,
        _computer: &dyn crate::computer::Computer,
    ) -> Option<ToolOut> {
        None
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut;
}

/// Why a tool-set publication could not be accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    /// Two tools claiming one name. Silently keeping the second leaves the
    /// first telling the model to call something that is no longer its own.
    DuplicateName(String),
    /// The producer outlived the registry it published into.
    RegistryDropped,
    /// This source was explicitly revoked and cannot publish again.
    SourceClosed,
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Rejected::DuplicateName(n) => {
                write!(f, "two tools are both called `{n}`")
            }
            Rejected::RegistryDropped => write!(f, "the tool registry was dropped"),
            Rejected::SourceClosed => write!(f, "the tool source was closed"),
        }
    }
}

impl std::error::Error for Rejected {}

/// Whether a source's tools are provider tools or reachable only through a
/// coordinator. See `docs/specs/tools.md#exposure`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Exposure {
    /// Advertised to the provider; callable directly and from coordinators.
    #[default]
    Direct,
    /// Callable only from a coordinator, which advertises it in its own
    /// description. Advertised directly when no coordinator is in the catalog.
    /// Executors that cannot run nested retain direct exposure instead.
    Nested,
}

/// Application-wide eligibility for direct exposure, independent of source
/// exposure and tool selection. Without a coordinator, nested tools still
/// fall back to direct advertisement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ExposurePolicy {
    /// Keep each source's exposure.
    #[default]
    Source,
    /// Only these names may be direct, except executors that cannot run nested.
    /// A source's nestable tools keep their nested exposure.
    DirectOnly(BTreeSet<String>),
}

/// A managed tools setting the registry applies at its catalog boundary: the
/// exposure policy, plus whatever the value also carries for the built-ins.
pub trait ToolPolicy: Send + Sync + 'static {
    fn exposure(&self) -> &ExposurePolicy;
    /// How the built-in tools are configured; `None` leaves them as
    /// registered.
    fn builtins(&self) -> Option<BuiltinSettings> {
        None
    }
}

/// What configuration chooses about the built-in tools themselves
/// (`tools.edit`, `tools.write`, `tools.script`, `tools.read.max_bytes`). Part of the catalog
/// snapshot: the registry reconfigures its tools through [`Tool::configure`]
/// when it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinSettings {
    pub edit: crate::tools::EditStrategy,
    pub write: crate::tools::WriteExisting,
    /// `tools.script.text`: `script` takes named raw text blocks (default on).
    pub script_text: bool,
    /// `tools.read.max_bytes`: the text cap of one `read`.
    pub read_max_bytes: usize,
}

impl Default for BuiltinSettings {
    fn default() -> Self {
        Self {
            edit: crate::tools::EditStrategy::default(),
            write: crate::tools::WriteExisting::default(),
            script_text: true,
            read_max_bytes: crate::tools::DEFAULT_READ_MAX_BYTES,
        }
    }
}

impl ToolPolicy for ExposurePolicy {
    fn exposure(&self) -> &ExposurePolicy {
        self
    }
}

/// The application's `tools` configuration as core consumes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSettings {
    pub exposure: ExposurePolicy,
    pub builtins: BuiltinSettings,
}

impl ToolPolicy for ToolSettings {
    fn exposure(&self) -> &ExposurePolicy {
        &self.exposure
    }
    fn builtins(&self) -> Option<BuiltinSettings> {
        Some(self.builtins)
    }
}

type PolicySource =
    Arc<dyn Fn() -> Option<(ExposurePolicy, Option<BuiltinSettings>)> + Send + Sync>;

/// One definition and the implementation that answers it.
#[derive(Clone)]
pub struct ToolBinding {
    pub(crate) tool: Arc<dyn Tool>,
    pub(crate) def: ToolDef,
}

impl ToolBinding {
    pub fn new(tool: Arc<dyn Tool>, def: ToolDef) -> Self {
        ToolBinding { tool, def }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSummary {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub output_schema: Option<serde_json::Value>,
}

/// The complete current value published by one tool source.
///
/// Replacing the set is atomic. A missing binding is a removal, not an event
/// that core has to reconcile with earlier updates.
#[derive(Clone, Default)]
pub struct ToolSet {
    pub(crate) bindings: Vec<ToolBinding>,
}

impl ToolSet {
    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Each tool's contract, in publication order.
    pub fn described(&self) -> Vec<ToolSummary> {
        self.bindings
            .iter()
            .map(|binding| ToolSummary {
                name: binding.def.name.clone(),
                description: binding.def.description.clone(),
                input_schema: binding.def.parameters.clone(),
                output_schema: binding.tool.output_schema(),
            })
            .collect()
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn one(tool: Arc<dyn Tool>, def: ToolDef) -> Self {
        ToolSet {
            bindings: vec![ToolBinding::new(tool, def)],
        }
    }

    pub fn push(&mut self, tool: Arc<dyn Tool>, def: ToolDef) -> &mut Self {
        self.bindings.push(ToolBinding::new(tool, def));
        self
    }

    /// Keep only the bindings whose definition `keep` accepts.
    pub fn filter(mut self, mut keep: impl FnMut(&ToolDef) -> bool) -> Self {
        self.bindings.retain(|binding| keep(&binding.def));
        self
    }

    /// Replace every executor, keeping its definition: how a source owner
    /// wraps tools it did not build, such as capping their output.
    pub fn map_tools(
        mut self,
        mut f: impl FnMut(&ToolDef, Arc<dyn Tool>) -> Arc<dyn Tool>,
    ) -> Self {
        for binding in &mut self.bindings {
            let tool = Arc::clone(&binding.tool);
            binding.tool = f(&binding.def, tool);
        }
        self
    }
}

/// A registered tool: one published definition and its executor.
struct Entry {
    tool: Arc<dyn Tool>,
    /// The definition as published, before advertisement: what
    /// [`Tool::configure`] revises.
    def: ToolDef,
    spec: ToolSpec,
    asyncness: Async,
    concurrency: Concurrency,
    output_schema: Option<serde_json::Value>,
    mcp: Option<crate::execution::McpTool>,
    // A malformed published schema does not remove an ordinary tool, but nested
    // execution must refuse it rather than silently weakening the contract.
    // Compiled when first needed: most tools are never called in a given
    // conversation, and compiling every schema made building one slow.
    input_validator: std::sync::OnceLock<Result<crate::execution::validation::Validator, String>>,
    output_validator: std::sync::OnceLock<Result<crate::execution::validation::Validator, String>>,
}

impl Entry {
    fn input_validator(&self) -> &Result<crate::execution::validation::Validator, String> {
        self.input_validator
            .get_or_init(|| crate::execution::validation::Validator::new(&self.spec.parameters))
    }

    /// An undeclared tool promises nothing about its value.
    fn output_validator(&self) -> &Result<crate::execution::validation::Validator, String> {
        self.output_validator.get_or_init(|| {
            crate::execution::validation::Validator::new(
                self.output_schema
                    .as_ref()
                    .unwrap_or(&serde_json::Value::Bool(true)),
            )
        })
    }
}

/// One immutable catalog used for one complete model step.
#[derive(Clone, Default)]
pub struct CatalogSnapshot {
    revision: u64,
    tools: Arc<BTreeMap<String, Arc<Entry>>>,
    /// Tools whose source has nested exposure, before application policy.
    source_nested: Arc<BTreeSet<String>>,
    /// Tools with effective nested exposure, whether or not a coordinator
    /// is present to carry them.
    nested: Arc<BTreeSet<String>>,
    coordinators: Arc<Vec<String>>,
    /// What the provider is told, computed once per catalog revision, when
    /// first asked: building a conversation registers its tools one source at
    /// a time, and each registration is a revision nobody advertises.
    advertised: Arc<std::sync::OnceLock<Vec<ToolSpec>>>,
}

impl CatalogSnapshot {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).map(|e| Arc::clone(&e.tool))
    }

    pub fn output_schema(&self, name: &str) -> Option<serde_json::Value> {
        self.tools
            .get(name)
            .and_then(|entry| entry.output_schema.clone())
    }

    pub fn mcp(&self, name: &str) -> Option<crate::execution::McpTool> {
        self.tools.get(name).and_then(|entry| entry.mcp.clone())
    }

    pub fn asyncness(&self, name: &str) -> Option<Async> {
        self.tools.get(name).map(|e| e.asyncness)
    }

    /// Where this agent's computer-routed tools run now; `None` without any.
    /// Every routed tool of one agent shares its attachment, so any one answers.
    pub fn attached_computer(&self) -> Option<String> {
        self.tools.values().find_map(|e| e.tool.attached_computer())
    }

    /// Restore this agent's journaled attachment through its routed tools
    /// ([`Tool::restore_attachment`]): whether it is now on `computer`, not
    /// connected.
    pub fn restore_attachment(&self, computer: &str) -> bool {
        self.tools
            .values()
            .find(|e| e.tool.attached_computer().is_some())
            .is_some_and(|e| e.tool.restore_attachment(computer))
    }

    /// A tool this catalog does not know is effectful.
    pub fn effect(&self, name: &str) -> Effect {
        self.tools
            .get(name)
            .map_or(Effect::Effectful, |e| e.tool.effect())
    }

    pub fn concurrency(&self, name: &str) -> Concurrency {
        self.tools
            .get(name)
            .map_or(Concurrency::Exclusive, |e| e.concurrency)
    }

    /// The provider advertisement: direct tools, each coordinator's pointer to
    /// the nested tools it reaches, and nested tools only when no coordinator is
    /// present to carry them.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.advertised
            .get_or_init(|| advertisement(&self.tools, &self.nested, !self.coordinators.is_empty()))
            .clone()
    }

    /// Every tool's own definition, whatever its exposure: the operations a
    /// coordinator reaches, or the source of a derived catalog.
    pub fn all_specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|e| e.spec.clone()).collect()
    }

    /// Effective exposure after executor compatibility and application policy,
    /// before the no-coordinator fallback used by advertisement and direct routing.
    pub fn exposure(&self, name: &str) -> Option<Exposure> {
        self.tools.get(name).map(|_| {
            if self.nested.contains(name) {
                Exposure::Nested
            } else {
                Exposure::Direct
            }
        })
    }

    /// The publishing source's exposure, without application policy. Derived
    /// registries copy this value so a policy change can restore direct tools.
    pub fn source_exposure(&self, name: &str) -> Option<Exposure> {
        self.tools.get(name).map(|_| {
            if self.source_nested.contains(name) {
                Exposure::Nested
            } else {
                Exposure::Direct
            }
        })
    }

    /// For a nested tool a direct call cannot reach: the coordinators that can.
    pub(crate) fn nested_only(&self, name: &str) -> Option<&[String]> {
        (self.nested.contains(name) && !self.coordinators.is_empty())
            .then_some(self.coordinators.as_slice())
    }

    pub(crate) fn validate_arguments(
        &self,
        name: &str,
        arguments: &serde_json::Value,
    ) -> Result<(), String> {
        let entry = self
            .tools
            .get(name)
            .ok_or_else(|| format!("unknown operation: {name}"))?;
        entry
            .input_validator()
            .as_ref()
            .map_err(Clone::clone)?
            .validate(arguments)
    }

    pub(crate) fn validate_output_contract(&self, name: &str) -> Result<(), String> {
        self.tools
            .get(name)
            .ok_or_else(|| format!("unknown operation: {name}"))?
            .output_validator()
            .as_ref()
            .map(|_| ())
            .map_err(Clone::clone)
    }

    pub(crate) fn validate_output(
        &self,
        name: &str,
        value: &serde_json::Value,
    ) -> Result<(), String> {
        self.tools
            .get(name)
            .ok_or_else(|| format!("unknown operation: {name}"))?
            .output_validator()
            .as_ref()
            .map_err(Clone::clone)?
            .validate(value)
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// Brings a producer's published definitions up to date when a turn begins.
///
/// Core awaits every live refresher concurrently before every model step's
/// [`CatalogSnapshot`]. A refresher publishes through its
/// ordinary [`Definitions`]; there is no other path into the catalog. It must
/// bound its own wait and never fail the turn: it returns human-only
/// diagnostics, which core reports as notices rather than conversation items.
#[async_trait]
pub trait CatalogRefresher: Send + Sync {
    async fn refresh(&self) -> Vec<String>;
}

/// A producer that follows its own sources into the registry of every child
/// agent derived from the registry it publishes into, instead of having the
/// bindings of the moment copied: an MCP hub mount, whose executors a
/// reconnect replaces. See `docs/specs/tools.md#exposure`.
pub trait Inherited: Send + Sync {
    /// Whether `tool`, bound in the registry this producer is registered
    /// on, must not be copied into a child because this producer mounts its
    /// kind there: for MCP, any binding with an MCP origin, including one
    /// whose generation was revoked since the snapshot was taken.
    fn publishes(&self, tool: &dyn Tool) -> bool;

    /// Publish into `child`, a registry derived for the agent `agent`,
    /// keeping only `keep` when given, and follow later publications until
    /// the returned guard is dropped.
    fn mount_for_agent(
        &self,
        child: &Registry,
        agent: &str,
        keep: Option<&BTreeSet<String>>,
    ) -> Box<dyn std::any::Any + Send + Sync>;
}

#[derive(Default)]
struct Inner {
    next_source: u64,
    /// Weak, so dropping a refresher's owner unregisters it.
    refreshers: Vec<(String, Weak<dyn CatalogRefresher>)>,
    /// Weak, so dropping a producer's mount unregisters it.
    inherited: Vec<Weak<dyn Inherited>>,
    sources: BTreeMap<u64, BTreeMap<String, Arc<Entry>>>,
    /// Sources published with non-default exposure.
    exposures: BTreeMap<u64, Exposure>,
    keep: Option<BTreeSet<String>>,
    policy: Option<PolicySource>,
    applied_policy: ExposurePolicy,
    /// The built-in settings the entries in `sources` are configured for.
    applied_builtins: Option<BuiltinSettings>,
    catalog: CatalogSnapshot,
}

/// The push side of one registered source's current tool set.
///
/// `set` is value replacement, not an event. Core owns catalog merging and the
/// model-step boundary at which the newest accepted value becomes visible.
#[derive(Clone)]
pub struct Definitions {
    lease: Arc<SourceLease>,
}

struct SourceLease {
    source: u64,
    registry: Weak<Mutex<Inner>>,
}

impl Definitions {
    /// Revoke this source and every definition it currently publishes.
    ///
    /// Clones are publisher capabilities, not lifetime votes: closing through
    /// any owner closes the source, and later `set` calls cannot resurrect it.
    pub fn close(&self) {
        let Some(registry) = self.lease.registry.upgrade() else {
            return;
        };
        let mut inner = registry.lock().unwrap();
        inner.exposures.remove(&self.lease.source);
        if inner.sources.remove(&self.lease.source).is_some() {
            rebuild(&mut inner);
        }
    }

    /// Replace this source's exposure, keeping its current set. Applies from
    /// the next snapshot, like a publication.
    pub fn set_exposure(&self, exposure: Exposure) -> Result<(), Rejected> {
        let registry = self
            .lease
            .registry
            .upgrade()
            .ok_or(Rejected::RegistryDropped)?;
        let mut inner = registry.lock().unwrap();
        if !inner.sources.contains_key(&self.lease.source) {
            return Err(Rejected::SourceClosed);
        }
        let previous = match exposure {
            Exposure::Direct => inner.exposures.remove(&self.lease.source),
            Exposure::Nested => inner.exposures.insert(self.lease.source, exposure),
        };
        if previous.unwrap_or_default() != exposure {
            rebuild(&mut inner);
        }
        Ok(())
    }

    pub fn set(&self, tools: ToolSet) -> Result<(), Rejected> {
        let entries = entries(tools)?;
        let registry = self
            .lease
            .registry
            .upgrade()
            .ok_or(Rejected::RegistryDropped)?;
        let mut inner = registry.lock().unwrap();
        if !inner.sources.contains_key(&self.lease.source) {
            return Err(Rejected::SourceClosed);
        }
        reject_collisions(&inner, self.lease.source, &entries)?;
        let entries = configured(entries, inner.applied_builtins.as_ref());
        inner.sources.insert(self.lease.source, entries);
        rebuild(&mut inner);
        Ok(())
    }
}

/// The push side of one ordinary tool's current definition.
#[derive(Clone)]
pub struct Definition {
    tool: Arc<dyn Tool>,
    definitions: Definitions,
}

impl Definition {
    /// Replace this tool's current definition without changing its executor.
    pub fn set(&self, def: ToolDef) -> Result<(), Rejected> {
        self.definitions
            .set(ToolSet::one(Arc::clone(&self.tool), def))
    }

    /// See [`Definitions::set_exposure`].
    pub fn set_exposure(&self, exposure: Exposure) -> Result<(), Rejected> {
        self.definitions.set_exposure(exposure)
    }
}

/// Reactive tool sources merged into one current catalog.
#[derive(Clone, Default)]
pub struct Registry {
    inner: Arc<Mutex<Inner>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a constant or independently updated one-tool source.
    pub fn register(&self, tool: Arc<dyn Tool>, def: ToolDef) -> Result<Definition, Rejected> {
        let definitions = self.register_set(ToolSet::one(Arc::clone(&tool), def))?;
        Ok(Definition { tool, definitions })
    }

    /// Register one source and its complete initial tool set.
    ///
    /// The returned handle may replace the set from any thread or task. An
    /// empty initial set is valid for a source whose discovery has not finished.
    pub fn register_set(&self, tools: ToolSet) -> Result<Definitions, Rejected> {
        let entries = entries(tools)?;
        let mut inner = self.inner.lock().unwrap();
        let source = inner.next_source;
        reject_collisions(&inner, source, &entries)?;
        inner.next_source += 1;
        let entries = configured(entries, inner.applied_builtins.as_ref());
        inner.sources.insert(source, entries);
        rebuild(&mut inner);
        Ok(Definitions {
            lease: Arc::new(SourceLease {
                source,
                registry: Arc::downgrade(&self.inner),
            }),
        })
    }

    /// Share a live application exposure policy. A closed handle preserves the
    /// last accepted policy rather than restoring source exposure.
    pub fn set_exposure_policy<P: ToolPolicy>(&self, policy: Managed<P>) {
        let source: PolicySource = Arc::new(move || {
            let lease = policy.pin().ok()?;
            Some((lease.exposure().clone(), lease.builtins()))
        });
        let mut inner = self.inner.lock().unwrap();
        inner.policy = Some(source);
        refresh_policy(&mut inner);
    }

    /// Share a parent's live policy and its last accepted value. Seeding the
    /// cache keeps a newly derived registry from broadening exposure when the
    /// managed policy has already closed.
    pub fn inherit_exposure_policy(&self, parent: &Registry) {
        let (policy, applied_policy, applied_builtins) = {
            let mut parent = parent.inner.lock().unwrap();
            refresh_policy(&mut parent);
            (
                parent.policy.clone(),
                parent.applied_policy.clone(),
                parent.applied_builtins,
            )
        };
        let mut inner = self.inner.lock().unwrap();
        inner.policy = policy;
        let mut changed = false;
        if inner.applied_policy != applied_policy {
            inner.applied_policy = applied_policy;
            changed = true;
        }
        if let Some(builtins) = applied_builtins
            && inner.applied_builtins != Some(builtins)
        {
            changed |= configure_sources(&mut inner, builtins);
        }
        if changed {
            rebuild(&mut inner);
        }
    }

    /// Register a [`CatalogRefresher`] for the turns of every agent using this
    /// registry. Held weakly: dropping it unregisters it. `source` names its
    /// diagnostics.
    pub fn add_refresher(&self, source: impl Into<String>, refresher: Weak<dyn CatalogRefresher>) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .refreshers
            .retain(|(_, refresher)| refresher.strong_count() > 0);
        inner.refreshers.push((source.into(), refresher));
    }

    /// Register an [`Inherited`] producer: a registry derived from this one
    /// for a child agent mounts it instead of copying its tools. Held weakly:
    /// dropping it unregisters it.
    pub fn add_inherited(&self, producer: Weak<dyn Inherited>) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .inherited
            .retain(|producer| producer.strong_count() > 0);
        inner.inherited.push(producer);
    }

    /// The live [`Inherited`] producers registered on this registry.
    pub fn inherited(&self) -> Vec<Arc<dyn Inherited>> {
        let mut inner = self.inner.lock().unwrap();
        inner
            .inherited
            .retain(|producer| producer.strong_count() > 0);
        inner.inherited.iter().filter_map(Weak::upgrade).collect()
    }

    /// Run every live refresher concurrently, before a model step. Returns their
    /// diagnostics as `(source, message)`.
    pub async fn refresh(&self) -> Vec<(String, String)> {
        let live: Vec<(String, Arc<dyn CatalogRefresher>)> = {
            let mut inner = self.inner.lock().unwrap();
            inner
                .refreshers
                .retain(|(_, refresher)| refresher.strong_count() > 0);
            inner
                .refreshers
                .iter()
                .filter_map(|(source, refresher)| Some((source.clone(), refresher.upgrade()?)))
                .collect()
        };
        if live.is_empty() {
            return Vec::new();
        }
        futures_util::future::join_all(live.into_iter().map(|(source, refresher)| async move {
            refresher
                .refresh()
                .await
                .into_iter()
                .map(move |message| (source.clone(), message))
                .collect::<Vec<_>>()
        }))
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    /// The immutable catalog to advertise and route for one model step.
    pub fn snapshot(&self) -> CatalogSnapshot {
        let mut inner = self.inner.lock().unwrap();
        refresh_policy(&mut inner);
        inner.catalog.clone()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.snapshot().get(name)
    }

    /// Keep only the named tools. Returns the names that matched nothing, so a
    /// caller can refuse a typo rather than silently offering less than asked.
    ///
    /// The selection remains policy on future publications: a source cannot
    /// reintroduce a tool that was filtered out here.
    pub fn retain(&self, keep: &[String]) -> Vec<String> {
        let mut inner = self.inner.lock().unwrap();
        let known: BTreeSet<&str> = inner
            .sources
            .values()
            .flat_map(|source| source.keys().map(String::as_str))
            .collect();
        let unknown = keep
            .iter()
            .filter(|name| !known.contains(name.as_str()))
            .cloned()
            .collect();
        inner.keep = Some(keep.iter().cloned().collect());
        rebuild(&mut inner);
        unknown
    }

    pub fn names(&self) -> Vec<String> {
        self.snapshot().tools.keys().cloned().collect()
    }

    /// Add a core-owned late registration to an existing selection policy.
    pub(crate) fn include_in_retain(&self, name: impl Into<String>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(keep) = &mut inner.keep {
            keep.insert(name.into());
            rebuild(&mut inner);
        }
    }

    pub fn asyncness(&self, name: &str) -> Option<Async> {
        self.snapshot().asyncness(name)
    }

    pub fn concurrency(&self, name: &str) -> Concurrency {
        self.snapshot().concurrency(name)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.snapshot().specs()
    }

    pub fn all_specs(&self) -> Vec<ToolSpec> {
        self.snapshot().all_specs()
    }

    pub fn is_empty(&self) -> bool {
        self.snapshot().is_empty()
    }
}

fn entries(tools: ToolSet) -> Result<BTreeMap<String, Arc<Entry>>, Rejected> {
    let mut entries = BTreeMap::new();
    for ToolBinding { tool, def } in tools.bindings {
        if entries.contains_key(&def.name) {
            return Err(Rejected::DuplicateName(def.name));
        }
        entries.insert(def.name.clone(), entry(tool, def));
    }
    Ok(entries)
}

fn entry(tool: Arc<dyn Tool>, def: ToolDef) -> Arc<Entry> {
    let spec = advertise(&def);
    let output_schema = tool.output_schema();
    let mcp = tool
        .mcp_origin()
        .map(|(server, remote)| crate::execution::McpTool {
            server: server.to_owned(),
            tool: remote.to_owned(),
        });
    Arc::new(Entry {
        tool,
        spec,
        asyncness: def.asyncness,
        concurrency: def.concurrency,
        def,
        output_schema,
        mcp,
        input_validator: std::sync::OnceLock::new(),
        output_validator: std::sync::OnceLock::new(),
    })
}

/// `entries` as `builtins` make them; unchanged without settings.
fn configured(
    mut entries: BTreeMap<String, Arc<Entry>>,
    builtins: Option<&BuiltinSettings>,
) -> BTreeMap<String, Arc<Entry>> {
    if let Some(builtins) = builtins {
        reconfigure(&mut entries, builtins);
    }
    entries
}

/// Whether any entry changed.
fn reconfigure(entries: &mut BTreeMap<String, Arc<Entry>>, builtins: &BuiltinSettings) -> bool {
    let mut changed = false;
    for current in entries.values_mut() {
        if let Some((tool, def)) = current.tool.configure(builtins, &current.def) {
            *current = entry(tool, def);
            changed = true;
        }
    }
    changed
}

/// Reconfigure every source for new built-in settings; whether any tool
/// changed.
fn configure_sources(inner: &mut Inner, builtins: BuiltinSettings) -> bool {
    inner.applied_builtins = Some(builtins);
    let mut changed = false;
    for entries in inner.sources.values_mut() {
        changed |= reconfigure(entries, &builtins);
    }
    changed
}

fn reject_collisions(
    inner: &Inner,
    replacing: u64,
    entries: &BTreeMap<String, Arc<Entry>>,
) -> Result<(), Rejected> {
    for name in entries.keys() {
        if inner
            .sources
            .iter()
            .any(|(source, tools)| *source != replacing && tools.contains_key(name))
        {
            return Err(Rejected::DuplicateName(name.clone()));
        }
    }
    Ok(())
}

fn refresh_policy(inner: &mut Inner) {
    let Some((policy, builtins)) = inner.policy.as_ref().and_then(|policy| policy()) else {
        return;
    };
    let mut changed = false;
    if policy != inner.applied_policy {
        inner.applied_policy = policy;
        changed = true;
    }
    if let Some(builtins) = builtins
        && inner.applied_builtins != Some(builtins)
    {
        changed |= configure_sources(inner, builtins);
    }
    if changed {
        rebuild(inner);
    }
}

fn rebuild(inner: &mut Inner) {
    let mut tools = BTreeMap::new();
    let mut source_nested = BTreeSet::new();
    let mut nested = BTreeSet::new();
    for (source, entries) in &inner.sources {
        let exposure = inner.exposures.get(source).copied().unwrap_or_default();
        for (name, entry) in entries {
            if inner.keep.as_ref().is_none_or(|keep| keep.contains(name)) {
                tools.insert(name.clone(), Arc::clone(entry));
                if exposure == Exposure::Nested {
                    source_nested.insert(name.clone());
                }
                // Coordinators and direct-only executors cannot be carried by
                // another coordinator, regardless of the requested exposure.
                if (exposure == Exposure::Nested
                    || matches!(&inner.applied_policy, ExposurePolicy::DirectOnly(names) if !names.contains(name)))
                    && entry.tool.coordinator().is_none()
                    && entry.tool.supports_nested()
                {
                    nested.insert(name.clone());
                }
            }
        }
    }
    let coordinators: Vec<String> = tools
        .iter()
        .filter(|(name, entry)| !nested.contains(*name) && entry.tool.coordinator().is_some())
        .map(|(name, _)| name.clone())
        .collect();
    inner.catalog = CatalogSnapshot {
        revision: inner.catalog.revision + 1,
        tools: Arc::new(tools),
        source_nested: Arc::new(source_nested),
        nested: Arc::new(nested),
        coordinators: Arc::new(coordinators),
        advertised: Arc::default(),
    };
}

/// Direct tools as defined, coordinators with their pointer to the nested
/// tools they reach, and nested tools directly when nothing could carry them.
fn advertisement(
    tools: &BTreeMap<String, Arc<Entry>>,
    nested: &BTreeSet<String>,
    carried: bool,
) -> Vec<ToolSpec> {
    if !carried || nested.is_empty() {
        return tools.values().map(|entry| entry.spec.clone()).collect();
    }
    let operations: Vec<crate::execution::Operation> = nested
        .iter()
        .map(|name| {
            let entry = &tools[name];
            crate::execution::Operation {
                name: name.clone(),
                description: entry.spec.description.clone(),
                input_schema: entry.spec.parameters.clone(),
                output_schema: entry.output_schema.clone(),
                mcp: entry.mcp.clone(),
            }
        })
        .collect();
    tools
        .iter()
        .filter(|(name, _)| !nested.contains(*name))
        .map(|(_, entry)| {
            let mut spec = entry.spec.clone();
            if let Some(coordinator) = entry.tool.coordinator() {
                let pointer = coordinator.describe_nested(&operations);
                if !pointer.is_empty() {
                    spec.description.push_str("\n\n");
                    spec.description.push_str(&pointer);
                }
            }
            spec
        })
        .collect()
}

const ALWAYS_ADVERTISED: &str = "This tool always runs in the background. It returns \
    {\"future_id\": \"<id>\"} immediately, never a result. You \
    will receive a completion notice; collect the result with that future_id. \
    A one-shot run waits for unfinished work to report back, with no deadline \
    unless a wait limit is configured.";

const SOMETIMES_ADVERTISED: &str = "With \"background\": true this returns \
    {\"future_id\": \"<id>\"} immediately instead of a result. A \
    user message notifies you when it finishes; collect the result with that future_id. \
    Input arriving during a foreground wait queues for the next model request \
    after the current tool batch results. A one-shot run waits for unfinished finite \
    work to report back, with no deadline unless a wait limit is configured.";

/// Turn a definition into what the provider is told.
///
/// The host owns this end to end — the sentence, the injected argument, the
/// wording — so that tools of the same declaration share the guidance and no
/// tool author can misname, omit, or require the flag.
///
/// Neither provider accepts a tool *output* schema, so the shape of a result
/// cannot be declared as a schema and has to be said in the description.
fn advertise(def: &ToolDef) -> ToolSpec {
    let mut parameters = def.parameters.clone();
    let mut description = def.description.clone();

    match def.asyncness {
        Async::Never => {}
        Async::Always => {
            if !description.contains(ALWAYS_ADVERTISED) {
                description.push_str("\n\n");
                description.push_str(ALWAYS_ADVERTISED);
            }
        }
        Async::Sometimes => {
            if let Some(props) = parameters
                .get_mut("properties")
                .and_then(serde_json::Value::as_object_mut)
            {
                let mut background_description = String::from(
                    "Default false. Independent foreground tool calls in the same \
                     response already run concurrently. Example: to run tests and lint, \
                     call bash twice with background=false in one response, then read \
                     both results; do NOT use background=true followed by tasks collect. \
                     Slow commands alone do not need background mode. For finite work, \
                     opt in only when another model step must do useful independent work \
                     before the result is needed (such as reading code and deciding on \
                     an edit).",
                );
                if def.name == "bash" && props.contains_key("service") {
                    background_description.push_str(
                        " For a local session-owned service, use background: true and service: true; \
                         one-shot runs do not wait for the service to exit. Inspect its status or \
                         recent output to check readiness rather than collecting its exit result.",
                    );
                }
                if def.name == "bash" && props.contains_key("detach") {
                    background_description.push_str(
                        " Stops at one-shot exit; use detach: true on local Unix only if \
                         the service must outlive the session.",
                    );
                }
                props.insert(
                    BACKGROUND_ARG.to_string(),
                    serde_json::json!({"type": "boolean", "description": background_description}),
                );
            }
            if !description.contains(SOMETIMES_ADVERTISED) {
                description.push_str("\n\n");
                description.push_str(SOMETIMES_ADVERTISED);
            }
        }
    }

    ToolSpec {
        name: def.name.clone(),
        description,
        parameters,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn added(text: String, lines: usize) -> Diff {
        Diff {
            added: lines,
            removed: 0,
            lines: (1..=lines)
                .map(|line| PresentationLine {
                    kind: PresentationKind::Added,
                    text: text.clone(),
                    line: Some(line),
                })
                .collect(),
            path: Some("part".into()),
        }
    }

    /// A test run's JSON, as the journal keeps it; the web crate carries the
    /// same fixture onto the wire (`bruh_web::effects`).
    #[test]
    fn test_reports_serialize_as_the_journal_keeps_them() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/test-report-presentation.json")).unwrap();
        let counts = |passed, failed, skipped| {
            Some(TestCounts {
                passed,
                failed,
                skipped,
            })
        };
        let presentation = ToolPresentation::Command(Command {
            shell: bruh_shell::describe("cargo test"),
            output_lines: 40,
            exit: Some(101),
            commits: Vec::new(),
            pushes: Vec::new(),
            tests: Some(Box::new(TestReport {
                runner: TestRunner::Cargo,
                unit: TestUnit::Tests,
                passed: 12,
                failed: 1,
                skipped: 2,
                duration_ms: Some(1750),
                suites: vec![
                    TestSuite {
                        name: "bruh_core src/lib.rs".into(),
                        failed: true,
                        counts: counts(10, 1, 2),
                        duration_ms: Some(250),
                    },
                    TestSuite {
                        name: "attach tests/attach.rs".into(),
                        failed: false,
                        counts: counts(2, 0, 0),
                        duration_ms: None,
                    },
                ],
                suites_omitted: 1,
                failures: vec![TestFailure {
                    name: "agent::tests::stamps".into(),
                    suite: Some("bruh_core src/lib.rs".into()),
                    message: "thread 'agent::tests::stamps' panicked\n  left: 1\n right: 2".into(),
                }],
                failures_omitted: 3,
                filtered: 0,
            })),
        });
        let json = serde_json::to_value(&presentation).unwrap();
        assert_eq!(json["tests"], fixture["tests"]);
        let back: ToolPresentation = serde_json::from_value(json).unwrap();
        assert_eq!(back, presentation);
    }

    /// Commits' and pushes' JSON, as the journal keeps it; the web crate
    /// carries the same fixture onto the wire (`bruh_web::effects`).
    #[test]
    fn commits_serialize_as_the_journal_keeps_them() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/commit-presentation.json")).unwrap();
        let file =
            |path: &str, status, from: Option<&str>, counts: Option<(usize, usize)>| CommitFile {
                path: path.into(),
                status,
                from: from.map(Into::into),
                added: counts.map(|c| c.0),
                removed: counts.map(|c| c.1),
            };
        let presentation = ToolPresentation::Command(Command {
            shell: bruh_shell::describe("git commit -am 'Add the parser'"),
            output_lines: 2,
            exit: None,
            tests: None,
            pushes: vec![Push {
                remote: "origin".into(),
                branch: "main".into(),
                from: Some("0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c".into()),
                to: "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b".into(),
                commits: vec!["1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b".into()],
                commits_omitted: 3,
            }],
            commits: vec![
                Commit {
                    hash: "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b".into(),
                    branch: Some("main".into()),
                    subject: "Add the parser".into(),
                    body: "It reads tokens.".into(),
                    author: "Ada Lovelace".into(),
                    email: "ada@example.com".into(),
                    date: "2026-12-13T02:30:00+01:00".into(),
                    files: vec![
                        file("src/lib.rs", CommitFileStatus::Modified, None, Some((7, 2))),
                        file(
                            "moved.rs",
                            CommitFileStatus::Renamed,
                            Some("old.rs"),
                            Some((1, 1)),
                        ),
                        file("logo.png", CommitFileStatus::Added, None, None),
                    ],
                    files_omitted: 2,
                    added: 30,
                    removed: 5,
                },
                Commit {
                    hash: "5e6f7a8".into(),
                    branch: Some("main".into()),
                    subject: "Summary only".into(),
                    body: String::new(),
                    author: String::new(),
                    email: String::new(),
                    date: String::new(),
                    files: Vec::new(),
                    files_omitted: 0,
                    added: 0,
                    removed: 0,
                },
            ],
        });
        let json = serde_json::to_value(&presentation).unwrap();
        assert_eq!(json["commits"], fixture["commits"]);
        assert_eq!(json["pushes"], fixture["pushes"]);
        assert_eq!(json["kind"], fixture["kind"]);
        // And back, as a journal reads it.
        let back: ToolPresentation = serde_json::from_value(json).unwrap();
        assert_eq!(back, presentation);
    }

    #[test]
    fn pushes_keep_their_newest_commits_within_the_bound() {
        let push = |n: usize| Push {
            remote: "origin".into(),
            branch: "b".repeat(PRESENTATION_LINE_BYTES + 10),
            from: None,
            to: "t".into(),
            commits: (0..n).map(|i| format!("{i:040}")).collect(),
            commits_omitted: 5,
        };
        let presentation = ToolPresentation::Command(Command {
            shell: bruh_shell::describe("git push"),
            output_lines: 0,
            exit: None,
            commits: Vec::new(),
            pushes: vec![push(1000), push(100)],
            tests: None,
        })
        .bounded();
        let ToolPresentation::Command(command) = presentation else {
            unreachable!()
        };
        let [first, second] = command.pushes.as_slice() else {
            unreachable!()
        };
        assert_eq!(first.branch.len(), PRESENTATION_LINE_BYTES);
        assert_eq!((first.commits.len(), first.commits_omitted), (1000, 5));
        // What is left for the second: its newest 24, the older 76 counted.
        assert_eq!((second.commits.len(), second.commits_omitted), (24, 81));
        assert_eq!(second.commits[0], format!("{:040}", 76));
    }

    #[test]
    fn a_result_carries_at_most_eight_test_runs_the_first_in_call_order() {
        let run = |passed| TestReport {
            runner: TestRunner::Cargo,
            unit: TestUnit::Tests,
            passed,
            failed: 0,
            skipped: 0,
            duration_ms: None,
            suites: Vec::new(),
            suites_omitted: 0,
            failures: Vec::new(),
            failures_omitted: 0,
            filtered: 0,
        };
        let done = Done::ok("").with_tests((0..10).map(run).collect());
        let kept: Vec<_> = done.tests().iter().map(|r| r.passed).collect();
        assert_eq!(kept, (0..MAX_TEST_REPORTS).collect::<Vec<_>>());
    }

    #[test]
    fn a_result_carries_at_most_sixteen_commits_and_a_scripts_are_bounded_too() {
        let commit = |n: usize| Commit {
            hash: format!("{n:07x}"),
            branch: Some("b".repeat(5000)),
            subject: "s".repeat(5000),
            body: String::new(),
            author: "a".repeat(5000),
            email: String::new(),
            date: String::new(),
            files: Vec::new(),
            files_omitted: 0,
            added: 0,
            removed: 0,
        };
        let done = Done::ok("").with_commits((0..17).map(commit).collect());
        assert_eq!(done.commits().len(), MAX_COMMITS);
        let execution = CodeExecution {
            language: "typescript".into(),
            source: String::new(),
            value: None,
            logs: Vec::new(),
            error: None,
            calls: Vec::new(),
            omitted: Default::default(),
            files: Vec::new(),
            pushes: done.pushes().to_vec(),
            commits: done.commits().to_vec(),
            tests: Vec::new(),
            schedules: Vec::new(),
            schedules_omitted: 0,
            skills: Vec::new(),
            skills_omitted: 0,
            messages: Vec::new(),
            messages_omitted: 0,
            activity: None,
        };
        let ToolPresentation::CodeExecution(bounded) =
            ToolPresentation::CodeExecution(Box::new(execution)).bounded()
        else {
            unreachable!()
        };
        let first = &bounded.commits[0];
        assert!(first.subject.len() <= PRESENTATION_LINE_BYTES);
        assert!(first.author.len() <= PRESENTATION_LINE_BYTES);
        assert!(first.branch.as_ref().unwrap().len() <= PRESENTATION_LINE_BYTES);
    }

    #[test]
    fn commits_are_bounded_files_counted_and_totals_kept() {
        let commit = |n: usize| Commit {
            hash: format!("{n:040x}"),
            branch: None,
            subject: "s".into(),
            body: "b".repeat(8 * 1024),
            author: "a".into(),
            email: String::new(),
            date: String::new(),
            files: (0..300)
                .map(|i| CommitFile {
                    path: format!("{}/{i}", "p".repeat(2000)),
                    status: CommitFileStatus::Renamed,
                    from: Some("f".repeat(2000)),
                    added: Some(1),
                    removed: Some(1),
                })
                .collect(),
            files_omitted: 5,
            added: 999,
            removed: 7,
        };
        let presentation = ToolPresentation::Command(Command {
            shell: bruh_shell::describe("git cherry-pick a..b"),
            output_lines: 0,
            exit: None,
            tests: None,
            pushes: Vec::new(),
            commits: (0..MAX_COMMITS).map(commit).collect(),
        })
        .bounded();
        let ToolPresentation::Command(command) = &presentation else {
            unreachable!()
        };
        assert!(
            serde_json::to_string(&presentation).unwrap().len()
                < PRESENTATION_COMMIT_BYTES + 16 * 1024
        );
        let first = &command.commits[0];
        assert!(
            first
                .files
                .iter()
                .all(|f| f.path.len() <= PRESENTATION_LINE_BYTES)
        );
        assert_eq!(first.files.len() + first.files_omitted, 305);
        assert_eq!((first.added, first.removed), (999, 7));
        // Every commit keeps its header, past the budget too.
        assert_eq!(command.commits.len(), MAX_COMMITS);
        assert_eq!(command.commits[15].files.len(), 0);
        assert_eq!(command.commits[15].files_omitted, 305);
    }

    #[test]
    fn a_presentation_is_bounded_however_much_a_script_wrote() {
        let execution = CodeExecution {
            language: "typescript".into(),
            source: String::new(),
            value: None,
            logs: Vec::new(),
            error: None,
            calls: Vec::new(),
            omitted: OmittedCalls::default(),
            files: std::iter::once(added("é".repeat(350_000), 1))
                .chain((1..56).map(|_| added("é".repeat(600), 10)))
                .collect(),
            commits: Vec::new(),
            pushes: Vec::new(),
            tests: Vec::new(),
            schedules: Vec::new(),
            schedules_omitted: 0,
            skills: Vec::new(),
            skills_omitted: 0,
            messages: Vec::new(),
            messages_omitted: 0,
            activity: None,
        };
        let bounded = ToolPresentation::CodeExecution(Box::new(execution)).bounded();
        let ToolPresentation::CodeExecution(execution) = &bounded else {
            panic!("not an execution");
        };

        assert_eq!(execution.files.len(), 56);
        let first = &execution.files[0].lines[0].text;
        assert!(first.len() <= PRESENTATION_LINE_BYTES && first.ends_with('…'));
        let shown: usize = execution
            .files
            .iter()
            .flat_map(|diff| &diff.lines)
            .filter(|line| line.kind == PresentationKind::Added)
            .map(|line| line.text.len())
            .sum();
        assert!(shown <= PRESENTATION_DIFF_BYTES);
        let last = execution.files.last().unwrap();
        assert_eq!(last.added, 10);
        assert_eq!(last.lines.len(), 1);
        assert_eq!(last.lines[0].kind, PresentationKind::Summary);
        assert_eq!(last.lines[0].text, "… 10 more lines");
        assert!(serde_json::to_string(&bounded).unwrap().len() < 2 * PRESENTATION_DIFF_BYTES);
    }

    #[test]
    fn a_short_diff_is_left_as_it_is() {
        let diff = ToolPresentation::Diff(added("fn main() {}".into(), 3));
        assert_eq!(diff.clone().bounded(), diff);
    }

    struct Stub;

    #[async_trait]
    impl Tool for Stub {
        async fn run(&self, _a: serde_json::Value, _c: &ToolCtx) -> ToolOut {
            ToolOut::ok("ok")
        }
    }

    struct NonNested;

    #[async_trait]
    impl Tool for NonNested {
        fn supports_nested(&self) -> bool {
            false
        }
        async fn run(&self, _a: serde_json::Value, _c: &ToolCtx) -> ToolOut {
            ToolOut::ok("ok")
        }
    }

    fn def(name: &str, a: Async) -> ToolDef {
        ToolDef {
            name: name.into(),
            description: "does a thing".into(),
            parameters: json!({
                "type": "object",
                "properties": { "x": { "type": "string" } }
            }),
            asyncness: a,
            concurrency: Concurrency::Parallel,
        }
    }

    struct Carrier;
    #[async_trait]
    impl crate::execution::Coordinator for Carrier {
        async fn execute(
            &self,
            _: serde_json::Value,
            _: Arc<dyn crate::execution::Host>,
        ) -> Result<serde_json::Value, String> {
            Ok(json!(null))
        }
        fn describe_nested(&self, operations: &[crate::execution::Operation]) -> String {
            let names: Vec<&str> = operations.iter().map(|op| op.name.as_str()).collect();
            format!("reaches: {}", names.join(", "))
        }
    }
    #[async_trait]
    impl Tool for Carrier {
        fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
            Some(self)
        }
        async fn run(&self, _a: serde_json::Value, _c: &ToolCtx) -> ToolOut {
            ToolOut::err("coordinators are admitted with a host")
        }
    }

    fn advertised(registry: &Registry) -> BTreeMap<String, String> {
        registry
            .specs()
            .into_iter()
            .map(|spec| (spec.name, spec.description))
            .collect()
    }

    #[test]
    fn code_values_follow_one_rule_for_every_tool() {
        use serde_json::Value;
        // Failures are not values.
        assert_eq!(
            Done::err("no such file").code_value(false),
            Err("no such file".into())
        );
        assert_eq!(
            Done::err("").code_value(false),
            Err("tool failed without a message".into())
        );
        let mut failed_json = Done::json(json!({"detail": 1}));
        failed_json.is_error = true;
        assert_eq!(failed_json.code_value(true), Err(r#"{"detail":1}"#.into()));
        // Declared JSON is its value; an explicit value wins over the body.
        assert_eq!(
            Done::json(json!({"a": 1})).code_value(true),
            Ok(json!({"a": 1}))
        );
        assert_eq!(
            Done::ok("{\"a\":1}… [truncated]")
                .with_value(json!({"a": 1}))
                .code_value(false),
            Ok(json!({"a": 1}))
        );
        // Undeclared JSON objects and arrays printed as text are parsed.
        assert_eq!(
            Done::ok("{\"holidays\":[]}").code_value(false),
            Ok(json!({"holidays": []}))
        );
        assert_eq!(Done::ok("  [1, 2]\n").code_value(false), Ok(json!([1, 2])));
        // ...but not when the tool declared its output, nor scalars or near misses.
        assert_eq!(
            Done::ok("{\"a\":1}").code_value(true),
            Ok(Value::String("{\"a\":1}".into()))
        );
        for text in ["42", "true", "\"quoted\"", "{not json", "[1/3] Compiling"] {
            assert_eq!(
                Done::ok(text).code_value(false),
                Ok(Value::String(text.into())),
                "{text}"
            );
        }
        assert_eq!(Done::ok("").code_value(false), Ok(Value::Null));
    }

    #[test]
    fn declared_schemas_validate_success_values_only() {
        struct Typed;
        #[async_trait]
        impl Tool for Typed {
            fn output_schema(&self) -> Option<serde_json::Value> {
                Some(json!({"type": "object", "required": ["n"]}))
            }
            async fn run(&self, _a: serde_json::Value, _c: &ToolCtx) -> ToolOut {
                ToolOut::ok("unused")
            }
        }
        let registry = Registry::new();
        registry
            .register(Arc::new(Typed), def("typed", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("plain", Async::Never))
            .unwrap();
        let snapshot = registry.snapshot();
        assert!(snapshot.validate_output("typed", &json!({"n": 1})).is_ok());
        assert!(
            snapshot
                .validate_output("typed", &json!({"text": "x", "is_error": false}))
                .is_err()
        );
        // An undeclared tool promises nothing.
        for value in [json!("text"), json!(null), json!({"any": "shape"})] {
            assert!(snapshot.validate_output("plain", &value).is_ok());
        }
    }

    #[test]
    fn nested_tools_are_advertised_through_the_coordinator_only() {
        let registry = Registry::new();
        registry
            .register(Arc::new(Stub), def("direct", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Carrier), def("script", Async::Never))
            .unwrap();
        let mut set = ToolSet::new();
        set.push(Arc::new(Stub), def("docs.search", Async::Never));
        set.push(Arc::new(Stub), def("docs.read", Async::Never));
        let source = registry.register_set(set).unwrap();
        let before = registry.snapshot().revision();
        source.set_exposure(Exposure::Nested).unwrap();
        let snapshot = registry.snapshot();
        assert!(snapshot.revision() > before);

        let shown = advertised(&registry);
        assert_eq!(shown.keys().collect::<Vec<_>>(), ["direct", "script"]);
        assert_eq!(
            shown["script"],
            "does a thing\n\nreaches: docs.read, docs.search"
        );
        assert_eq!(shown["direct"], "does a thing");
        // Still operations, with their own definitions.
        let all: Vec<String> = snapshot.all_specs().into_iter().map(|s| s.name).collect();
        assert_eq!(all, ["direct", "docs.read", "docs.search", "script"]);
        assert!(snapshot.get("docs.search").is_some());
        assert_eq!(snapshot.exposure("docs.search"), Some(Exposure::Nested));
        assert_eq!(snapshot.exposure("direct"), Some(Exposure::Direct));
        assert_eq!(
            snapshot.nested_only("docs.search"),
            Some(&["script".to_owned()][..])
        );
        assert_eq!(snapshot.nested_only("direct"), None);

        // A publication keeps the source's exposure.
        let mut set = ToolSet::new();
        set.push(Arc::new(Stub), def("docs.search", Async::Never));
        source.set(set).unwrap();
        assert_eq!(
            advertised(&registry)["script"],
            "does a thing\n\nreaches: docs.search"
        );

        // Unchanged exposure does not publish a new catalog.
        let revision = registry.snapshot().revision();
        source.set_exposure(Exposure::Nested).unwrap();
        assert_eq!(registry.snapshot().revision(), revision);

        source.set_exposure(Exposure::Direct).unwrap();
        let shown = advertised(&registry);
        assert_eq!(
            shown.keys().collect::<Vec<_>>(),
            ["direct", "docs.search", "script"]
        );
        assert_eq!(shown["script"], "does a thing");

        source.close();
        assert_eq!(
            source.set_exposure(Exposure::Nested),
            Err(Rejected::SourceClosed)
        );
    }

    #[test]
    fn nested_tools_are_advertised_directly_when_nothing_carries_them() {
        let registry = Registry::new();
        registry
            .register(Arc::new(Carrier), def("script", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("docs.search", Async::Never))
            .unwrap()
            .set_exposure(Exposure::Nested)
            .unwrap();
        assert_eq!(advertised(&registry).len(), 1);
        assert!(registry.retain(&["docs.search".into()]).is_empty());
        let snapshot = registry.snapshot();
        assert_eq!(
            advertised(&registry).keys().collect::<Vec<_>>(),
            ["docs.search"]
        );
        assert_eq!(snapshot.exposure("docs.search"), Some(Exposure::Nested));
        assert_eq!(snapshot.nested_only("docs.search"), None);
    }

    fn direct_only(names: &[&str]) -> ExposurePolicy {
        ExposurePolicy::DirectOnly(names.iter().map(|name| (*name).to_owned()).collect())
    }

    #[test]
    fn application_exposure_applies_per_tool_without_promoting_nested_sources() {
        let registry = Registry::new();
        registry
            .register(Arc::new(Carrier), def("script", Async::Never))
            .unwrap();
        let mut mixed = ToolSet::new();
        mixed.push(Arc::new(Stub), def("bash", Async::Never));
        mixed.push(Arc::new(Stub), def("browser", Async::Never));
        registry.register_set(mixed).unwrap();
        registry
            .register(Arc::new(Stub), def("docs.search", Async::Never))
            .unwrap()
            .set_exposure(Exposure::Nested)
            .unwrap();
        registry.set_exposure_policy(Managed::fixed(direct_only(&[
            "bash",
            "script",
            "docs.search",
        ])));

        let snapshot = registry.snapshot();
        let shown = advertised(&registry);
        assert_eq!(shown.keys().collect::<Vec<_>>(), ["bash", "script"]);
        assert_eq!(
            shown["script"],
            "does a thing\n\nreaches: browser, docs.search"
        );
        assert_eq!(snapshot.exposure("bash"), Some(Exposure::Direct));
        assert_eq!(snapshot.exposure("browser"), Some(Exposure::Nested));
        assert_eq!(snapshot.source_exposure("browser"), Some(Exposure::Direct));
        assert_eq!(snapshot.exposure("docs.search"), Some(Exposure::Nested));
        assert_eq!(
            snapshot.source_exposure("docs.search"),
            Some(Exposure::Nested)
        );
        assert_eq!(snapshot.source_exposure("missing"), None);
        assert_eq!(
            snapshot.nested_only("browser"),
            Some(&["script".to_owned()][..])
        );
        assert!(snapshot.get("browser").is_some());
        assert_eq!(snapshot.all_specs().len(), 4);
    }

    #[test]
    fn application_exposure_keeps_non_nestable_executors_direct() {
        let registry = Registry::new();
        registry
            .register(Arc::new(Carrier), def("script", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(NonNested), def("load", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("browser", Async::Never))
            .unwrap();
        registry.set_exposure_policy(Managed::fixed(direct_only(&["script"])));

        let snapshot = registry.snapshot();
        let shown = advertised(&registry);
        assert_eq!(shown.keys().collect::<Vec<_>>(), ["load", "script"]);
        assert_eq!(shown["script"], "does a thing\n\nreaches: browser");
        assert_eq!(snapshot.source_exposure("load"), Some(Exposure::Direct));
        assert_eq!(snapshot.exposure("load"), Some(Exposure::Direct));
        assert_eq!(snapshot.nested_only("load"), None);
        assert!(!snapshot.get("load").unwrap().supports_nested());
        assert_eq!(
            snapshot.nested_only("browser"),
            Some(&["script".to_owned()][..])
        );
    }

    #[test]
    fn application_exposure_keeps_custom_coordinators_direct() {
        let registry = Registry::new();
        registry
            .register(Arc::new(Carrier), def("program", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("browser", Async::Never))
            .unwrap();
        registry.set_exposure_policy(Managed::fixed(direct_only(&["script"])));

        let snapshot = registry.snapshot();
        let shown = advertised(&registry);
        assert_eq!(shown.keys().collect::<Vec<_>>(), ["program"]);
        assert_eq!(shown["program"], "does a thing\n\nreaches: browser");
        assert_eq!(snapshot.source_exposure("program"), Some(Exposure::Direct));
        assert_eq!(snapshot.exposure("program"), Some(Exposure::Direct));
        assert_eq!(snapshot.nested_only("program"), None);
        assert_eq!(
            snapshot.nested_only("browser"),
            Some(&["program".to_owned()][..])
        );
    }

    #[test]
    fn incompatible_source_nested_executors_stay_direct_without_promoting_nestable_leaves() {
        for policy in [ExposurePolicy::Source, direct_only(&["browser"])] {
            let registry = Registry::new();
            let mut mixed = ToolSet::new();
            mixed.push(Arc::new(NonNested), def("load", Async::Never));
            mixed.push(Arc::new(Carrier), def("program", Async::Never));
            mixed.push(Arc::new(Stub), def("browser", Async::Never));
            registry
                .register_set(mixed)
                .unwrap()
                .set_exposure(Exposure::Nested)
                .unwrap();
            registry.set_exposure_policy(Managed::fixed(policy));

            let snapshot = registry.snapshot();
            let shown = advertised(&registry);
            assert_eq!(shown.keys().collect::<Vec<_>>(), ["load", "program"]);
            assert_eq!(shown["program"], "does a thing\n\nreaches: browser");
            for name in ["load", "program"] {
                assert_eq!(snapshot.source_exposure(name), Some(Exposure::Nested));
                assert_eq!(snapshot.exposure(name), Some(Exposure::Direct));
                assert_eq!(snapshot.nested_only(name), None);
            }
            assert_eq!(snapshot.source_exposure("browser"), Some(Exposure::Nested));
            assert_eq!(snapshot.exposure("browser"), Some(Exposure::Nested));
            assert_eq!(
                snapshot.nested_only("browser"),
                Some(&["program".to_owned()][..])
            );

            assert!(
                registry
                    .retain(&["load".into(), "browser".into()])
                    .is_empty()
            );
            let fallback = registry.snapshot();
            assert_eq!(
                advertised(&registry).keys().collect::<Vec<_>>(),
                ["browser", "load"]
            );
            assert_eq!(fallback.exposure("load"), Some(Exposure::Direct));
            assert_eq!(fallback.exposure("browser"), Some(Exposure::Nested));
            assert_eq!(fallback.nested_only("browser"), None);
        }
    }

    #[test]
    fn application_exposure_covers_future_publications_and_late_registrations() {
        let registry = Registry::new();
        registry.set_exposure_policy(Managed::fixed(direct_only(&["bash", "script", "tasks"])));
        registry
            .register(Arc::new(Carrier), def("script", Async::Never))
            .unwrap();
        let source = registry.register_set(ToolSet::new()).unwrap();
        let mut published = ToolSet::new();
        published.push(Arc::new(Stub), def("bash", Async::Never));
        published.push(Arc::new(Stub), def("browser", Async::Never));
        source.set(published).unwrap();
        assert_eq!(
            advertised(&registry).keys().collect::<Vec<_>>(),
            ["bash", "script"]
        );

        let mut published = ToolSet::new();
        published.push(Arc::new(Stub), def("bash", Async::Always));
        published.push(Arc::new(Stub), def("browser", Async::Never));
        published.push(Arc::new(Stub), def("new.operation", Async::Never));
        source.set(published).unwrap();
        registry
            .register(Arc::new(Stub), def("tasks", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("skills", Async::Never))
            .unwrap();

        let snapshot = registry.snapshot();
        assert_eq!(
            advertised(&registry).keys().collect::<Vec<_>>(),
            ["bash", "script", "tasks"]
        );
        assert_eq!(snapshot.asyncness("bash"), Some(Async::Always));
        for name in ["browser", "new.operation", "skills"] {
            assert_eq!(snapshot.exposure(name), Some(Exposure::Nested));
            assert_eq!(snapshot.source_exposure(name), Some(Exposure::Direct));
            assert!(snapshot.get(name).is_some());
        }
        assert_eq!(snapshot.exposure("tasks"), Some(Exposure::Direct));
    }

    #[test]
    fn managed_exposure_changes_pin_snapshots_without_unchanged_revision_churn() {
        let registry = Registry::new();
        registry
            .register(Arc::new(Carrier), def("script", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("browser", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("docs.search", Async::Never))
            .unwrap()
            .set_exposure(Exposure::Nested)
            .unwrap();
        let (policy, publisher) = crate::managed::channel(ExposurePolicy::Source);
        let original = registry.snapshot();
        registry.set_exposure_policy(policy.clone());
        assert_eq!(registry.snapshot().revision(), original.revision());

        publisher.replace(direct_only(&["script"]));
        let minimal = registry.snapshot();
        assert!(minimal.revision() > original.revision());
        assert_eq!(minimal.exposure("browser"), Some(Exposure::Nested));
        assert_eq!(original.exposure("browser"), Some(Exposure::Direct));
        assert_eq!(original.specs().len(), 2);
        assert_eq!(minimal.specs().len(), 1);
        assert_eq!(registry.snapshot().revision(), minimal.revision());
        publisher.replace(direct_only(&["script"]));
        assert_eq!(registry.snapshot().revision(), minimal.revision());
        registry.set_exposure_policy(policy);
        assert_eq!(registry.snapshot().revision(), minimal.revision());

        publisher.replace(ExposurePolicy::Source);
        let restored = registry.snapshot();
        assert!(restored.revision() > minimal.revision());
        assert_eq!(restored.exposure("browser"), Some(Exposure::Direct));
        assert_eq!(restored.exposure("docs.search"), Some(Exposure::Nested));
        assert_eq!(restored.specs().len(), 2);
        assert_eq!(minimal.exposure("browser"), Some(Exposure::Nested));
        assert_eq!(minimal.specs().len(), 1);
    }

    /// `tools.read.max_bytes` is part of the snapshot, not a process global:
    /// two conversations with their own managed `tools` values (as the daemon
    /// gives each) never change the cap of each other's pinned steps (#106).
    #[tokio::test]
    async fn the_read_cap_is_part_of_each_registrys_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.txt");
        std::fs::write(&file, "0123456789abcdef\n".repeat(3_000)).unwrap(); // 51,000 bytes
        let settings = |read_max_bytes| ToolSettings {
            exposure: ExposurePolicy::Source,
            builtins: BuiltinSettings {
                read_max_bytes,
                ..BuiltinSettings::default()
            },
        };
        let read_len = async |tool: &Arc<dyn Tool>| {
            let ToolOut::Done(done) = tool
                .run(
                    json!({ "path": file.to_string_lossy() }),
                    &ToolCtx { cwd: "/tmp".into() },
                )
                .await
            else {
                panic!("read deferred")
            };
            assert!(!done.is_error, "{}", done.text);
            done.text.len()
        };

        let (a, b) = (Registry::new(), Registry::new());
        for registry in [&a, &b] {
            let read = crate::tools::Read::default();
            registry.register(Arc::new(read), read.definition()).unwrap();
        }
        let (policy_a, publisher_a) = crate::managed::channel(settings(1_000));
        let (policy_b, publisher_b) = crate::managed::channel(settings(1_000));
        a.set_exposure_policy(policy_a);
        b.set_exposure_policy(policy_b);

        // A's step pins its snapshot.
        let read_a = a.snapshot().get("read").unwrap();
        assert_eq!(read_len(&read_a).await, 1_000);

        // B takes up a larger cap and starts a step: A's step keeps its cap.
        publisher_b.replace(settings(100_000));
        let read_b = b.snapshot().get("read").unwrap();
        assert_eq!(read_len(&read_b).await, 51_000);
        assert_eq!(read_len(&read_a).await, 1_000, "A's pinned step keeps its cap");

        // A's next snapshot, still at the old generation, leaves B's step alone.
        let _ = a.snapshot();
        assert_eq!(read_len(&read_b).await, 51_000, "B's pinned step keeps its cap");

        // A takes up the new cap at its next snapshot, not before.
        publisher_a.replace(settings(100_000));
        assert_eq!(read_len(&read_a).await, 1_000);
        let next_a = a.snapshot().get("read").unwrap();
        assert_eq!(read_len(&next_a).await, 51_000);
    }

    /// `tools.edit.strategy` and `tools.write.existing` are part of the
    /// snapshot: a reload swaps executor and definition at the next one,
    /// and a snapshot already taken keeps what it advertised.
    #[tokio::test]
    async fn builtin_settings_reconfigure_tools_at_the_next_snapshot() {
        use crate::tools::{EditStrategy, WriteExisting};
        let registry = crate::tools::builtin();
        let settings = |edit, write| ToolSettings {
            exposure: ExposurePolicy::Source,
            builtins: BuiltinSettings {
                edit,
                write,
                ..BuiltinSettings::default()
            },
        };
        let (policy, publisher) =
            crate::managed::channel(settings(EditStrategy::ExactFeedback, WriteExisting::Warn));
        let original = registry.snapshot();
        registry.set_exposure_policy(policy);
        let feedback = registry.snapshot();
        assert_eq!(
            feedback.revision(),
            original.revision(),
            "defaults change nothing"
        );
        let edit_spec = |snapshot: &CatalogSnapshot| {
            snapshot
                .specs()
                .into_iter()
                .find(|spec| spec.name == "edit")
                .unwrap()
        };
        assert!(edit_spec(&feedback).parameters["properties"]["patch"].is_object());

        publisher.replace(settings(EditStrategy::Exact, WriteExisting::Warn));
        let exact = registry.snapshot();
        assert!(exact.revision() > feedback.revision());
        let spec = edit_spec(&exact);
        assert_eq!(spec.description, EditStrategy::Exact.description());
        assert!(spec.parameters["properties"].get("patch").is_none());

        let dir = tempfile::TempDir::new().unwrap();
        let ctx = ToolCtx {
            cwd: dir.path().to_path_buf(),
        };
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        let call = |snapshot: &CatalogSnapshot| {
            let tool = snapshot.get("edit").unwrap();
            let ctx = &ctx;
            async move {
                match tool
                    .run(
                        serde_json::json!({"path": "a.txt", "old": "one", "new": "ONE"}),
                        ctx,
                    )
                    .await
                {
                    ToolOut::Done(done) => done.text,
                    ToolOut::Deferred(_) => unreachable!(),
                }
            }
        };
        let text = call(&exact).await;
        assert_eq!(text.lines().count(), 1, "exact: {text}");
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        let text = call(&feedback).await;
        assert!(
            text.contains("1\tONE"),
            "the older snapshot keeps its executor: {text}"
        );

        // A derived registry, as a child agent's, takes the same settings.
        let child = Registry::new();
        child.inherit_exposure_policy(&registry);
        let edit = Arc::new(crate::tools::Edit::default());
        child.register(edit.clone(), edit.definition()).unwrap();
        assert_eq!(
            edit_spec(&child.snapshot()).description,
            EditStrategy::Exact.description()
        );

        publisher.replace(settings(EditStrategy::Exact, WriteExisting::Warn));
        assert_eq!(registry.snapshot().revision(), exact.revision());
        publisher.replace(settings(EditStrategy::ExactFeedback, WriteExisting::Warn));
        let back = edit_spec(&registry.snapshot());
        assert_eq!(back.description, EditStrategy::ExactFeedback.description());
    }

    #[test]
    fn a_closed_exposure_policy_keeps_its_last_accepted_value() {
        let registry = Registry::new();
        let (policy, publisher) = crate::managed::channel(direct_only(&["script"]));
        registry.set_exposure_policy(policy);
        registry
            .register(Arc::new(Carrier), def("script", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("browser", Async::Never))
            .unwrap();
        let before = registry.snapshot();
        publisher.close();
        assert_eq!(registry.snapshot().revision(), before.revision());
        registry
            .register(Arc::new(Stub), def("skills", Async::Never))
            .unwrap();

        let snapshot = registry.snapshot();
        assert_eq!(advertised(&registry).keys().collect::<Vec<_>>(), ["script"]);
        for name in ["browser", "skills"] {
            assert_eq!(snapshot.exposure(name), Some(Exposure::Nested));
        }
    }

    #[test]
    fn application_exposure_preserves_the_no_coordinator_fallback() {
        let registry = Registry::new();
        registry.set_exposure_policy(Managed::fixed(direct_only(&["script"])));
        registry
            .register(Arc::new(Stub), def("browser", Async::Never))
            .unwrap();
        registry
            .register(Arc::new(Stub), def("docs.search", Async::Never))
            .unwrap()
            .set_exposure(Exposure::Nested)
            .unwrap();
        let snapshot = registry.snapshot();
        assert_eq!(
            advertised(&registry).keys().collect::<Vec<_>>(),
            ["browser", "docs.search"]
        );
        assert_eq!(snapshot.exposure("browser"), Some(Exposure::Nested));
        assert_eq!(snapshot.nested_only("browser"), None);
        assert_eq!(snapshot.nested_only("docs.search"), None);

        registry
            .register(Arc::new(Carrier), def("script", Async::Never))
            .unwrap();
        assert_eq!(advertised(&registry).keys().collect::<Vec<_>>(), ["script"]);
        assert!(
            registry
                .retain(&["browser".into(), "docs.search".into()])
                .is_empty()
        );
        let selected = registry.snapshot();
        assert_eq!(
            advertised(&registry).keys().collect::<Vec<_>>(),
            ["browser", "docs.search"]
        );
        assert_eq!(selected.nested_only("browser"), None);
        assert_eq!(selected.nested_only("docs.search"), None);
    }

    fn spec_of(a: Async) -> ToolSpec {
        let r = Registry::new();
        r.register(Arc::new(Stub), def("t", a)).unwrap();
        r.specs().pop().unwrap()
    }

    #[test]
    fn snapshot_validation_uses_the_advertised_schema() {
        let registry = Registry::new();
        let mut definition = def("t", Async::Sometimes);
        definition.parameters["additionalProperties"] = json!(false);
        registry.register(Arc::new(Stub), definition).unwrap();
        let snapshot = registry.snapshot();
        snapshot
            .validate_arguments("t", &json!({"x":"ok","background":true}))
            .unwrap();
        assert!(
            snapshot
                .validate_arguments("t", &json!({"background":"true"}))
                .is_err()
        );
        assert!(
            snapshot
                .validate_arguments("t", &json!({"extra":true}))
                .is_err()
        );
        assert!(snapshot.validate_arguments("missing", &json!({})).is_err());
    }

    #[test]
    fn invalid_schema_refuses_nested_calls_without_removing_tool() {
        let registry = Registry::new();
        let mut definition = def("t", Async::Never);
        definition.parameters = json!({"type":"invalid"});
        registry.register(Arc::new(Stub), definition).unwrap();
        let snapshot = registry.snapshot();
        assert!(snapshot.get("t").is_some());
        assert!(
            snapshot
                .validate_arguments("t", &json!({}))
                .unwrap_err()
                .contains("invalid schema")
        );
    }

    #[test]
    fn a_never_tool_is_advertised_exactly_as_written() {
        let s = spec_of(Async::Never);
        assert_eq!(s.description, "does a thing");
        assert!(s.parameters["properties"].get(BACKGROUND_ARG).is_none());
    }

    /// Only `Sometimes` gives the model a knob, because only `Sometimes` has a
    /// choice to make. `Always` defers every call.
    #[test]
    fn only_sometimes_gets_the_background_argument() {
        let always = spec_of(Async::Always);
        assert!(
            always.parameters["properties"]
                .get(BACKGROUND_ARG)
                .is_none()
        );
        assert!(always.description.contains("always runs in the background"));

        let sometimes = spec_of(Async::Sometimes);
        let flag = &sometimes.parameters["properties"][BACKGROUND_ARG];
        assert_eq!(flag["type"], "boolean");
        let guidance = flag["description"].as_str().unwrap();
        assert!(guidance.contains("Default false"));
        assert!(guidance.contains("another model step"));
        assert!(guidance.contains("foreground tool calls"));
        assert!(guidance.contains("background=false"));
        assert!(guidance.contains("Slow commands alone do not need background mode"));
        assert!(!guidance.contains("more than a few seconds"));
        assert!(sometimes.description.contains("future_id"));
        assert!(sometimes.description.contains("notifies you"));
    }

    /// The host injects it, so it cannot be marked required by a tool author
    /// who would thereby force every call to carry it.
    #[test]
    fn the_injected_argument_is_never_required() {
        let s = spec_of(Async::Sometimes);
        let required = s.parameters.get("required").and_then(|r| r.as_array());
        assert!(
            required.is_none_or(|r| !r.iter().any(|v| v == BACKGROUND_ARG)),
            "background was made required: {:?}",
            s.parameters
        );
    }

    /// A map insert let the second registration win in silence, leaving the
    /// first tool's owner advertising something that no longer answers.
    #[test]
    fn a_duplicate_name_is_refused_rather_than_overwriting() {
        let r = Registry::new();
        r.register(Arc::new(Stub), def("same", Async::Never))
            .unwrap();

        let err = r.register(Arc::new(Stub), def("same", Async::Always)).err();

        assert_eq!(err, Some(Rejected::DuplicateName("same".into())));
        // And the first one is still the one that answers.
        assert_eq!(r.asyncness("same"), Some(Async::Never));
    }

    #[test]
    fn a_source_push_replaces_its_complete_current_set() {
        let r = Registry::new();
        let updates = r
            .register(Arc::new(Stub), def("old", Async::Never))
            .unwrap();

        updates.set(def("new", Async::Always)).unwrap();

        assert!(r.get("old").is_none());
        assert_eq!(r.asyncness("new"), Some(Async::Always));
    }

    #[test]
    fn a_set_source_can_start_empty_and_publish_a_complete_list() {
        let r = Registry::new();
        let updates = r.register_set(ToolSet::new()).unwrap();
        assert!(r.is_empty());

        let mut discovered = ToolSet::new();
        discovered.push(Arc::new(Stub), def("one", Async::Never));
        discovered.push(Arc::new(Stub), def("two", Async::Never));
        updates.set(discovered).unwrap();
        assert_eq!(r.names(), vec!["one", "two"]);

        updates.set(ToolSet::new()).unwrap();
        assert!(r.is_empty());
    }

    #[test]
    fn a_rejected_push_leaves_the_previous_set_current() {
        let r = Registry::new();
        r.register(Arc::new(Stub), def("taken", Async::Never))
            .unwrap();
        let updates = r
            .register(Arc::new(Stub), def("mine", Async::Never))
            .unwrap();

        let err = updates.set(def("taken", Async::Always)).unwrap_err();

        assert_eq!(err, Rejected::DuplicateName("taken".into()));
        assert_eq!(r.asyncness("mine"), Some(Async::Never));
        assert_eq!(r.asyncness("taken"), Some(Async::Never));
    }

    #[test]
    fn an_old_snapshot_keeps_the_definition_it_advertised() {
        let r = Registry::new();
        let updates = r
            .register(Arc::new(Stub), def("tool", Async::Never))
            .unwrap();
        let old = r.snapshot();

        updates.set(def("tool", Async::Always)).unwrap();

        assert_eq!(old.asyncness("tool"), Some(Async::Never));
        assert_eq!(r.asyncness("tool"), Some(Async::Always));
        assert!(r.snapshot().revision() > old.revision());
    }

    #[test]
    fn closing_a_source_revokes_its_tools_and_all_its_clones() {
        let r = Registry::new();
        let source = r
            .register_set(ToolSet::one(Arc::new(Stub), def("remote", Async::Never)))
            .unwrap();
        let other_owner = source.clone();
        let before = r.snapshot();

        source.close();

        assert!(r.get("remote").is_none());
        assert_eq!(
            other_owner.set(ToolSet::one(Arc::new(Stub), def("late", Async::Never))),
            Err(Rejected::SourceClosed),
        );
        assert!(r.snapshot().revision() > before.revision());
        assert!(
            before.get("remote").is_some(),
            "revocation mutated an already pinned snapshot"
        );
    }

    #[test]
    fn retained_names_stay_filtered_after_a_later_push() {
        let r = Registry::new();
        let updates = r
            .register_set(ToolSet::one(Arc::new(Stub), def("kept", Async::Never)))
            .unwrap();
        assert!(r.retain(&["kept".into()]).is_empty());

        let mut next = ToolSet::new();
        next.push(Arc::new(Stub), def("kept", Async::Never));
        next.push(Arc::new(Stub), def("new", Async::Never));
        updates.set(next).unwrap();

        assert!(r.get("kept").is_some());
        assert!(r.get("new").is_none());
    }

    #[test]
    fn bash_background_option_points_to_detach_only_when_available() {
        fn background_description(spec: &ToolSpec) -> &str {
            spec.parameters["properties"][BACKGROUND_ARG]["description"]
                .as_str()
                .unwrap()
        }

        let mut bash = crate::tools::Bash::default().definition();
        let spec = advertise(&bash);
        let description = background_description(&spec);
        assert!(description.contains("use background: true and service: true"));
        assert!(description.contains("one-shot runs do not wait for the service to exit"));
        if cfg!(unix) {
            assert!(description.contains(
                "Stops at one-shot exit; use detach: true on local Unix only if \
                 the service must outlive the session."
            ));
        } else {
            assert!(!description.contains("detach"));
        }
        bash.parameters["properties"]
            .as_object_mut()
            .unwrap()
            .remove("detach");
        assert!(!background_description(&advertise(&bash)).contains("detach"));
        let mut other = def("other", Async::Sometimes);
        other.parameters["properties"]["detach"] = json!({"type": "boolean"});
        assert!(!background_description(&advertise(&other)).contains("detach"));
    }

    #[test]
    fn derived_catalogs_built_from_all_specs_do_not_repeat_background_paragraphs() {
        let base = Registry::new();
        base.register(Arc::new(Stub), def("sometimes", Async::Sometimes))
            .unwrap();
        base.register(Arc::new(Stub), def("always", Async::Always))
            .unwrap();

        let mut derived = base.clone();
        for _ in 0..2 {
            let next = Registry::new();
            for spec in derived.all_specs() {
                let tool = derived.get(&spec.name).unwrap();
                let rebuilt = ToolDef {
                    asyncness: derived.asyncness(&spec.name).unwrap(),
                    concurrency: derived.concurrency(&spec.name),
                    name: spec.name,
                    description: spec.description,
                    parameters: spec.parameters,
                };
                next.register(tool, rebuilt).unwrap();
            }
            derived = next;
        }

        let specs = advertised(&derived);
        assert_eq!(
            specs["sometimes"].matches(SOMETIMES_ADVERTISED).count(),
            1,
            "{}",
            specs["sometimes"]
        );
        assert_eq!(
            specs["always"].matches(ALWAYS_ADVERTISED).count(),
            1,
            "{}",
            specs["always"]
        );
    }
}
