//! What a shell command does, in the terms of someone watching an agent work.
//!
//! Models explore a codebase through `bash`: across bruh's recorded sessions,
//! over four in ten shell calls do nothing but print files, list directories
//! and search them, and many of those begin by changing into the directory the
//! session is already in. A transcript that shows the command line shows
//! `cd /home/me/project && sed -n '120,350p' src/x.go && rg -n 'fn main' src`.
//! What the person watching wants to know is *read `src/x.go` lines 120–350,
//! searched `src` for `fn main`*. [`describe`] produces that.
//!
//! # Conservative by construction
//!
//! A frontend that draws actions instead of the command hides the command, so a
//! command is described as exploration only when everything it runs is
//! understood and reads without writing: every program in every pipeline stage,
//! every redirection, every command substitution. An unknown program, an output
//! redirection to a file, a `sed -i`, a `find -delete`, a parse error — any of
//! them and [`Shell::actions`] is empty, and the command is shown as written.
//! A missed exploration costs a line of noise; a write drawn as a read would
//! hide what the agent did.

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use tree_sitter::{Node, Parser, Tree};

mod commands;

/// One thing an exploring command did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Printed all or part of a file.
    Read {
        path: String,
        /// Which lines, as the command chose them: `120-350`, `1-10`,
        /// `last 30`, `40-end`, `/start/-/end/`. `None` is the whole file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<String>,
    },
    /// Listed a directory or looked for files by name.
    List {
        /// `None` is the directory the command ran in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        /// The names it looked for: `*.rs`, a `find -name`, a filter `grep`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pattern: Option<String>,
    },
    /// Searched file contents.
    Search {
        pattern: String,
        /// Empty is the directory the command ran in, or whatever was piped in.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
        /// Which files: a `--glob`, `--type` or `--include`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        glob: Option<String>,
    },
    /// Counted a file's lines, words or bytes.
    Count { path: String },
}

/// A shell command, split into what a person reading a transcript needs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Shell {
    /// The directory the command changes into before doing anything else, as
    /// written. Usually the session's own directory, which says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cd: Option<String>,
    /// The command after that `cd`, as written.
    pub command: String,
    /// What the command reads, lists and searches, in order, with paths
    /// relative to `cd`. Empty unless that is *all* it does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
}

/// Describe `command`. Never fails: a command this cannot read is returned as
/// written with no actions.
pub fn describe(command: &str) -> Shell {
    let Some(tree) = parse(command) else {
        return Shell {
            cd: None,
            command: command.to_string(),
            actions: Vec::new(),
        };
    };
    let src = command.as_bytes();
    let root = tree.root_node();
    if root.has_error() {
        return Shell {
            cd: None,
            command: command.to_string(),
            actions: Vec::new(),
        };
    }
    let mut elems = Vec::new();
    if flatten(root, &mut elems).is_none() {
        return Shell {
            cd: None,
            command: command.trim().to_string(),
            actions: Vec::new(),
        };
    }
    let leading = leading_cd(&elems, src);
    let (cd, rest, elems) = match &leading {
        Some((dir, rest)) => (Some(dir.clone()), command[*rest..].trim_end(), &elems[2..]),
        None => (None, command.trim(), &elems[..]),
    };
    let mut walk = Walk {
        src,
        dir: None,
        actions: Vec::new(),
    };
    let actions = match walk.sequence(elems) {
        Some(()) => walk.actions,
        None => Vec::new(),
    };
    Shell {
        cd,
        command: rest.to_string(),
        actions,
    }
}

/// One simple command somewhere in a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// The program, as a reader names it: `/usr/bin/git` is `git`, a
    /// script by path (`./git`) has none.
    pub name: Option<String>,
    /// Its arguments, unquoted; `None` for one that is not literal (an
    /// expansion or substitution).
    pub args: Vec<Option<String>>,
    /// Where the command line's own `cd`s have moved it by the time this
    /// runs, as written and joined (`cd a; cd b` is `a/b`): `None` while it
    /// is still where the command line started, or where that cannot be told.
    /// Only a `cd` the command line itself runs counts, one with one literal
    /// operand among the commands joined by `;`, `&&`, `||` and newlines.
    /// One in a pipeline, a subshell, `if` or a loop does not, and one with
    /// another operand (`cd "$dir"`, `cd -`, `cd`) leaves the rest unknown.
    pub dir: Option<String>,
}

/// Every simple command in `command`, wherever it runs (lists, pipelines,
/// subshells, `if`, loops, substitutions), in source order, its `NAME=value`
/// assignments left out. Empty for a command that does not parse.
pub fn invocations(command: &str) -> Vec<Invocation> {
    let Some(tree) = parse(command) else {
        return Vec::new();
    };
    let root = tree.root_node();
    if root.has_error() {
        return Vec::new();
    }
    let src = command.as_bytes();
    let moves = cd_moves(root, src);
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "command" && node.child_by_field_name("name").is_some() {
            let at = node.start_byte();
            found.push((
                at,
                Invocation {
                    name: command_name(node, src),
                    args: arguments(node)
                        .into_iter()
                        .map(|arg| literal(arg, src))
                        .collect(),
                    dir: moves
                        .iter()
                        .rev()
                        .find(|(from, _)| *from <= at)
                        .and_then(|(_, dir)| dir.clone()),
                },
            ));
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    found.sort_by_key(|(at, _)| *at);
    found
        .into_iter()
        .map(|(_, invocation)| invocation)
        .collect()
}

/// Where the command line's own `cd`s (see [`Invocation::dir`]) have moved
/// it from each byte offset on, in order. Empty when it has none, or when its
/// commands cannot be told apart.
fn cd_moves(root: Node, src: &[u8]) -> Vec<(usize, Option<String>)> {
    let mut elems = Vec::new();
    if flatten(root, &mut elems).is_none() {
        return Vec::new();
    }
    let mut moves = Vec::new();
    // `Some(None)` once a `cd` went somewhere this cannot name.
    let mut dir: Option<Option<String>> = None;
    for (i, elem) in elems.iter().enumerate() {
        let Elem::Run { node, redirects } = elem else {
            continue;
        };
        let piped =
            |at: Option<&Elem>| matches!(at, Some(Elem::Op(Op::Pipe | Op::Background)));
        let alone =
            !piped(i.checked_sub(1).and_then(|j| elems.get(j))) && !piped(elems.get(i + 1));
        if !alone
            || node.kind() != "command"
            || command_name(*node, src).as_deref() != Some("cd")
        {
            continue;
        }
        let target = redirects
            .is_empty()
            .then(|| cd_target(*node, src))
            .flatten();
        dir = Some(match (dir, target) {
            (Some(None), _) | (_, None) => None,
            (Some(Some(at)), Some(target)) => Some(join(Some(&at), &target)),
            (None, Some(target)) => Some(target),
        });
        // In effect from the end of the `cd` on.
        moves.push((node.end_byte(), dir.clone().flatten()));
    }
    moves
}

thread_local! {
    static PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
}

fn parse(src: &str) -> Option<Tree> {
    PARSER.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            let mut parser = Parser::new();
            parser
                .set_language(&tree_sitter_bash::LANGUAGE.into())
                .ok()?;
            *cell = Some(parser);
        }
        cell.as_mut()?.parse(src, None)
    })
}

/// A command line as bash runs it: commands, each with the redirections that
/// are really its own, between the operators that join them.
///
/// The grammar's tree is not quite that. It hangs a redirection written after
/// the last command of a list on the whole list, so `cd x && make 2>&1 | tail`
/// parses as `(cd x && make) 2>&1 | tail`, where bash runs
/// `cd x && (make 2>&1 | tail)`. Flattening the tree and moving each
/// redirection onto the command it follows gives back bash's reading: a
/// pipeline is the run of commands between two operators that are not `|`.
#[derive(Debug, Clone)]
enum Elem<'t> {
    /// A simple command, or a compound one (`( … )`, `{ … }`, `for`), with
    /// the redirections that follow it.
    Run {
        node: Node<'t>,
        redirects: Vec<Node<'t>>,
    },
    Op(Op),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Pipe,
    And,
    Or,
    /// `;` or a newline.
    Then,
    /// `&`: a background job, which nothing here describes.
    Background,
}

fn flatten<'t>(node: Node<'t>, out: &mut Vec<Elem<'t>>) -> Option<()> {
    match node.kind() {
        "program" | "do_group" | "compound_statement_body" => statements(node, out),
        "list" | "pipeline" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.is_named() {
                    if child.kind() != "comment" {
                        flatten(child, out)?;
                    }
                    continue;
                }
                out.push(Elem::Op(match child.kind() {
                    "&&" => Op::And,
                    "||" => Op::Or,
                    "|" | "|&" => Op::Pipe,
                    _ => return None,
                }));
            }
            Some(())
        }
        "redirected_statement" => {
            flatten(node.child_by_field_name("body")?, out)?;
            let Some(Elem::Run { redirects, .. }) = out.last_mut() else {
                return None;
            };
            let mut cursor = node.walk();
            redirects.extend(node.children_by_field_name("redirect", &mut cursor));
            Some(())
        }
        _ => {
            out.push(Elem::Run {
                node,
                redirects: Vec::new(),
            });
            Some(())
        }
    }
}

/// Statements one after another, joined by `;`, `&` or a newline.
fn statements<'t>(node: Node<'t>, out: &mut Vec<Elem<'t>>) -> Option<()> {
    let mut cursor = node.walk();
    let mut pending = false;
    for child in node.children(&mut cursor) {
        if child.kind() == "comment" {
            continue;
        }
        if !child.is_named() {
            match child.kind() {
                ";" | "\n" => {
                    if pending {
                        out.push(Elem::Op(Op::Then));
                        pending = false;
                    }
                }
                "&" => {
                    out.push(Elem::Op(Op::Background));
                    pending = false;
                }
                // `do`, `done`, `{`, `}`: the frame, not the contents.
                _ => {}
            }
            continue;
        }
        if pending {
            out.push(Elem::Op(Op::Then));
        }
        flatten(child, out)?;
        pending = true;
    }
    Some(())
}

/// `cd DIR && rest` or `cd DIR; rest` at the very start: the directory, and
/// the byte offset where the rest begins.
fn leading_cd(elems: &[Elem], src: &[u8]) -> Option<(String, usize)> {
    let [
        Elem::Run { node, redirects },
        Elem::Op(Op::And | Op::Then),
        Elem::Run { node: next, .. },
        ..,
    ] = elems
    else {
        return None;
    };
    if !redirects.is_empty() || node.kind() != "command" {
        return None;
    }
    let dir = cd_target(*node, src)?;
    Some((dir, next.start_byte()))
}

/// The directory of a `cd` with one literal operand.
fn cd_target(node: Node, src: &[u8]) -> Option<String> {
    if command_name(node, src)? != "cd" {
        return None;
    }
    let args = arguments(node);
    let [dir] = args.as_slice() else {
        return None;
    };
    let dir = literal(*dir, src)?;
    (dir != "-").then_some(dir)
}

struct Walk<'a> {
    src: &'a [u8],
    /// Where later `cd`s have moved to, relative to the leading one.
    dir: Option<String>,
    actions: Vec<Action>,
}

/// What a pipeline stage does with its input and output.
enum Stage {
    /// Did something worth showing.
    Actions(Vec<Action>),
    /// Prints without reading any file: `echo`, `pwd`, `true`.
    Quiet,
    /// Reshapes what is piped into it: `head`, `sort`, `wc -l`.
    Filter,
    /// Keeps the piped lines that match: `grep pattern` with no files.
    Grep(String),
    /// Keeps some of the piped lines by number: `head -50`, `sed -n 30,60p`.
    Slice(String),
    /// Runs a command on each piped line: `xargs rg pattern`.
    Each(Vec<Action>),
}

impl<'a> Walk<'a> {
    fn text(&self, node: Node) -> &'a str {
        node.utf8_text(self.src).unwrap_or("")
    }

    /// Pipelines joined by `&&`, `||` and `;`, all of which run here in turn.
    fn sequence(&mut self, elems: &[Elem]) -> Option<()> {
        for part in elems.split(|e| matches!(e, Elem::Op(op) if *op != Op::Pipe)) {
            if part.is_empty() {
                continue;
            }
            let stages: Vec<(Node, &[Node])> = part
                .iter()
                .filter_map(|e| match e {
                    Elem::Run { node, redirects } => Some((*node, redirects.as_slice())),
                    Elem::Op(_) => None,
                })
                .collect();
            self.pipeline(&stages)?;
        }
        if elems.iter().any(|e| matches!(e, Elem::Op(Op::Background))) {
            return None;
        }
        Some(())
    }

    fn pipeline(&mut self, stages: &[(Node, &[Node])]) -> Option<()> {
        let ((first, redirects), rest) = stages.split_first()?;
        if rest.is_empty() {
            match first.kind() {
                "command" => {}
                "subshell" | "compound_statement" => {
                    for redirect in *redirects {
                        self.redirect(*redirect)?;
                    }
                    let saved = self.dir.clone();
                    let mut inner = Vec::new();
                    statements(*first, &mut inner)?;
                    self.sequence(&inner)?;
                    if first.kind() == "subshell" {
                        self.dir = saved;
                    }
                    return Some(());
                }
                "for_statement" => {
                    for redirect in *redirects {
                        self.redirect(*redirect)?;
                    }
                    return self.for_loop(*first);
                }
                _ => return None,
            }
            if redirects.is_empty()
                && let Some(dir) = cd_target(*first, self.src)
            {
                self.dir = Some(join(self.dir.as_deref(), &dir));
                return Some(());
            }
        }
        let mut actions = match self.stage(*first, redirects)? {
            Stage::Actions(actions) | Stage::Each(actions) => actions,
            Stage::Quiet | Stage::Filter | Stage::Grep(_) | Stage::Slice(_) => Vec::new(),
        };
        for (stage, redirects) in rest {
            let stage = match self.stage(*stage, redirects)? {
                // A search given no paths searches what is piped into it.
                Stage::Actions(found) => match <[Action; 1]>::try_from(found) {
                    Ok([Action::Search { pattern, paths, .. }]) if paths.is_empty() => {
                        Stage::Grep(pattern)
                    }
                    Ok(one) => Stage::Actions(one.into()),
                    Err(many) => Stage::Actions(many),
                },
                other => other,
            };
            match stage {
                Stage::Quiet | Stage::Filter => {}
                Stage::Grep(pattern) => narrow(&mut actions, pattern),
                Stage::Slice(lines) => {
                    // `nl -ba f | sed -n 30,60p` reads lines 30 to 60 of f.
                    if let [
                        Action::Read {
                            lines: whole @ None,
                            ..
                        },
                    ] = actions.as_mut_slice()
                    {
                        *whole = Some(lines);
                    }
                }
                Stage::Actions(more) | Stage::Each(more) => actions.extend(more),
            }
        }
        self.actions.extend(actions);
        Some(())
    }

    /// One stage of a pipeline: a simple command and its redirections.
    fn stage(&mut self, node: Node, redirects: &[Node]) -> Option<Stage> {
        if node.kind() != "command" {
            return None;
        }
        for redirect in redirects {
            self.redirect(*redirect)?;
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "command_name" => {}
                "variable_assignment" => {
                    self.substitutions(child)?;
                }
                "file_redirect" | "heredoc_redirect" | "herestring_redirect" => {
                    self.redirect(child)?;
                }
                _ => {}
            }
        }
        let name = command_name(node, self.src)?;
        let mut args = Vec::new();
        for arg in arguments(node) {
            self.substitutions(arg)?;
            args.push(word(arg, self.src)?);
        }
        let stage = commands::classify(&name, &args)?;
        Some(match stage {
            Stage::Actions(actions) => Stage::Actions(self.relative(actions)),
            Stage::Each(actions) => Stage::Each(self.relative(actions)),
            other => other,
        })
    }

    /// Only redirections that leave the filesystem alone.
    fn redirect(&mut self, node: Node) -> Option<()> {
        if node.kind() != "file_redirect" {
            return None;
        }
        let mut cursor = node.walk();
        let operator = node
            .children(&mut cursor)
            .find(|c| !c.is_named())
            .map(|c| self.text(c))?;
        let destination = node.child_by_field_name("destination")?;
        let destination = literal(destination, self.src)?;
        match operator {
            ">" | ">>" | "&>" | "&>>" | ">|" => (destination == "/dev/null").then_some(()),
            ">&" | "<&" => destination
                .chars()
                .all(|c| c.is_ascii_digit() || c == '-')
                .then_some(()),
            // Reading a file into a filter is reading it, but rare enough not to
            // describe; and it must still not hide a substitution.
            "<" => None,
            _ => None,
        }
    }

    /// Every command substitution inside `node` must itself be exploration.
    /// What it found is part of the argument, already shown as written.
    fn substitutions(&mut self, node: Node) -> Option<()> {
        if matches!(node.kind(), "command_substitution" | "process_substitution") {
            let mut inner = Walk {
                src: self.src,
                dir: self.dir.clone(),
                actions: Vec::new(),
            };
            let mut elems = Vec::new();
            statements(node, &mut elems)?;
            return inner.sequence(&elems);
        }
        for child in named(node) {
            self.substitutions(child)?;
        }
        Some(())
    }

    /// `for f in a b; do sed -n 1,20p "$f"; done`: the body once per value.
    fn for_loop(&mut self, node: Node) -> Option<()> {
        let variable = self.text(node.child_by_field_name("variable")?).to_string();
        let mut cursor = node.walk();
        let mut values = Vec::new();
        for value in node.children_by_field_name("value", &mut cursor) {
            self.substitutions(value)?;
            values.push(word(value, self.src)?.text);
        }
        let body = node.child_by_field_name("body")?;
        if values.is_empty() {
            return None;
        }
        // Walk the body once to learn its shape, then substitute each value
        // into the actions it produced: the paths are text, and `$f` is text.
        let before = self.actions.len();
        let mut elems = Vec::new();
        statements(body, &mut elems)?;
        self.sequence(&elems)?;
        let template: Vec<Action> = self.actions.drain(before..).collect();
        let names = [format!("${{{variable}}}"), format!("${variable}")];
        for value in &values {
            for action in &template {
                self.actions.push(substitute(action, &names, value));
            }
        }
        Some(())
    }

    fn relative(&self, actions: Vec<Action>) -> Vec<Action> {
        let Some(dir) = self.dir.as_deref() else {
            return actions;
        };
        let at = |path: String| join(Some(dir), &path);
        actions
            .into_iter()
            .map(|action| match action {
                Action::Read { path, lines } => Action::Read {
                    path: at(path),
                    lines,
                },
                Action::List { path, pattern } => Action::List {
                    path: Some(path.map_or_else(|| dir.to_string(), at)),
                    pattern,
                },
                Action::Search {
                    pattern,
                    paths,
                    glob,
                } => Action::Search {
                    pattern,
                    paths: if paths.is_empty() {
                        vec![dir.to_string()]
                    } else {
                        paths.into_iter().map(at).collect()
                    },
                    glob,
                },
                Action::Count { path } => Action::Count { path: at(path) },
            })
            .collect()
    }
}

/// A filter `grep` after something else: a listing filtered by name, or a
/// file read only for its matching lines.
fn narrow(actions: &mut [Action], pattern: String) {
    match actions {
        [Action::List { pattern: p, .. }] if p.is_none() => *p = Some(pattern),
        [Action::Read { path, .. }] => {
            let path = std::mem::take(path);
            actions[0] = Action::Search {
                pattern,
                paths: vec![path],
                glob: None,
            };
        }
        _ => {}
    }
}

fn substitute(action: &Action, names: &[String], value: &str) -> Action {
    let sub = |s: &str| {
        let mut s = s.to_string();
        for name in names {
            s = s.replace(name.as_str(), value);
        }
        s
    };
    match action {
        Action::Read { path, lines } => Action::Read {
            path: sub(path),
            lines: lines.clone(),
        },
        Action::List { path, pattern } => Action::List {
            path: path.as_deref().map(sub),
            pattern: pattern.clone(),
        },
        Action::Search {
            pattern,
            paths,
            glob,
        } => Action::Search {
            pattern: pattern.clone(),
            paths: paths.iter().map(|p| sub(p)).collect(),
            glob: glob.clone(),
        },
        Action::Count { path } => Action::Count { path: sub(path) },
    }
}

fn join(dir: Option<&str>, path: &str) -> String {
    let Some(dir) = dir else {
        return path.to_string();
    };
    if path.starts_with('/') || path.starts_with('~') {
        return path.to_string();
    }
    let path = path.strip_prefix("./").unwrap_or(path);
    if path.is_empty() || path == "." {
        return dir.to_string();
    }
    format!("{}/{}", dir.trim_end_matches('/'), path)
}

fn named(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn arguments(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.children_by_field_name("argument", &mut cursor)
        .collect()
}

fn command_name(node: Node, src: &[u8]) -> Option<String> {
    let name = node.child_by_field_name("name")?;
    let name = named(name).into_iter().next()?;
    program_name(&literal(name, src)?)
}

/// The program a command word runs, as a reader names it: `/usr/bin/cat` is
/// `cat`; `./cat` is somebody's script and has none.
pub fn program_name(word: &str) -> Option<String> {
    let name = word.trim_start_matches('\\');
    if name.contains('/') && !["/usr/", "/bin/"].iter().any(|p| name.starts_with(p)) {
        return None;
    }
    Some(name.rsplit('/').next().unwrap_or(name).to_string())
}

/// One shell word, unquoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Word {
    pub text: String,
    /// No expansion or substitution: the text is exactly what the program got.
    pub literal: bool,
}

fn literal(node: Node, src: &[u8]) -> Option<String> {
    let word = word(node, src)?;
    word.literal.then_some(word.text)
}

fn word(node: Node, src: &[u8]) -> Option<Word> {
    let text = node.utf8_text(src).ok()?;
    let lit = |text: String| {
        Some(Word {
            text,
            literal: true,
        })
    };
    match node.kind() {
        "word" | "number" => lit(unescape(text)),
        "raw_string" => lit(text.get(1..text.len().saturating_sub(1))?.to_string()),
        "ansi_c_string" => lit(text.get(2..text.len().saturating_sub(1))?.to_string()),
        "string" => {
            let inner = text.get(1..text.len().saturating_sub(1))?;
            let literal = named(node).iter().all(|c| c.kind() == "string_content");
            Some(Word {
                text: if literal {
                    unescape_double(inner)
                } else {
                    inner.to_string()
                },
                literal,
            })
        }
        "concatenation" => {
            let mut out = Word {
                text: String::new(),
                literal: true,
            };
            for child in named(node) {
                let part = word(child, src)?;
                out.text.push_str(&part.text);
                out.literal &= part.literal;
            }
            // Concatenated pieces the grammar does not name, like `=` in
            // `--glob=*.rs`, are covered by the named ones' gaps.
            if out.text.len() < text.len() && !text.contains(['"', '\'', '\\', '$']) {
                out.text = text.to_string();
            }
            Some(out)
        }
        "simple_expansion"
        | "expansion"
        | "command_substitution"
        | "process_substitution"
        | "arithmetic_expansion"
        | "translated_string" => Some(Word {
            text: text.to_string(),
            literal: false,
        }),
        "brace_expression" => lit(text.to_string()),
        _ => None,
    }
}

fn unescape(text: &str) -> String {
    if !text.contains('\\') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape_double(text: &str) -> String {
    if !text.contains('\\') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('"' | '\\' | '$' | '`' | '\n')) {
            out.push(chars.next().unwrap_or('\\'));
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests;
