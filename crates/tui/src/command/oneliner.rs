//! A long shell one-liner, laid out one command per row.
//!
//! Models chain commands on a single line — `cd x && make; rg foo | head` — and
//! half of recorded bash calls are such a line, over 120 columns, which a
//! terminal wraps at whatever space falls at its edge. Here the line is broken
//! where bash itself separates commands instead. The rows are for reading and
//! for copying: each is a verbatim slice of the command ending with its
//! separator, and a break replaces only the blanks after one, where a newline
//! means what they meant, so the rows pasted together are a script bash runs
//! the same way. When anything about
//! the command is less than certain, it is not split at all.

use std::ops::Range;

use tree_sitter::{Node, Parser, Tree};
use unicode_width::UnicodeWidthStr;

/// Wider than this, in columns, a one-liner of several commands is split.
pub(crate) const SPLIT_COLUMNS: usize = 100;

/// Longer than this, in bytes, a command is not parsed to be split: a running
/// call is redrawn every frame, and a line this long is a payload, not a
/// sequence of commands to read.
const SPLIT_BYTES: usize = 16 * 1024;

/// The rows a command is shown as, as byte ranges into it, when it is a long
/// one-liner the rule applies to; `None` to show it as written.
pub(crate) fn rows(command: &str) -> Option<Vec<Range<usize>>> {
    if command.len() > SPLIT_BYTES || command.width() <= SPLIT_COLUMNS {
        return None;
    }
    split(command)
}

/// What separates one row from the next, or is part of one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Item {
    /// Text that stays whole on its row: a statement of the chain, which is a
    /// command to count when it starts the row — a command, pipeline,
    /// subshell, loop… — or the pipe, redirection or comment that follows one.
    Part { command: bool },
    /// `;`, `&&`, `||` or `&`: the row ends with it. After `;` or `&` a line
    /// break ends nothing more than the separator did; after `&&` or `||`
    /// bash reads on to the next line.
    Separator,
}

/// `command` cut at its top-level separators, without regard to its width:
/// one range per row, at least two rows, or `None`.
pub(crate) fn split(command: &str) -> Option<Vec<Range<usize>>> {
    if command.contains(['\n', '\r']) {
        return None;
    }
    let tree = parse(command)?;
    let root = tree.root_node();
    // `has_error` counts missing nodes too: `a &&` with nothing after it.
    if root.kind() != "program" || root.has_error() || has_heredoc(root) {
        return None;
    }
    let mut items = Vec::new();
    flatten(root, &mut items)?;

    // Whatever is not a node is not copied into a row, so it had better be
    // nothing but the blanks between them.
    let blank = |text: &str| text.bytes().all(|b| b == b' ' || b == b'\t');
    let mut at = 0;
    for (range, _) in &items {
        if range.start < at || !blank(&command[at..range.start]) {
            return None;
        }
        at = range.end;
    }
    if !blank(&command[at..]) {
        return None;
    }

    let mut rows = Vec::new();
    let mut row: Option<Range<usize>> = None;
    let mut commands = 0;
    for (range, item) in items {
        match item {
            Item::Part { command } => match &mut row {
                Some(row) => row.end = range.end,
                None => {
                    commands += usize::from(command);
                    row = Some(range);
                }
            },
            // A separator with nothing before it on its row is bash's syntax
            // error, not a place to break.
            Item::Separator => {
                let mut ended = row.take()?;
                ended.end = range.end;
                rows.push(ended);
            }
        }
    }
    rows.extend(row);
    // A row ending in a backslash would continue onto the next one.
    if commands < 2 || rows.iter().any(|row| command[row.clone()].ends_with('\\')) {
        return None;
    }
    Some(rows)
}

fn parse(source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    parser.parse(source, None)
}

/// The program's children in order, with each `&&`/`||` chain in it opened
/// up. Anything else is a statement and stays whole. `None` for a separator
/// the rule does not name: `;;` outside `case` parses, and bash refuses it.
///
/// The grammar hangs a pipe or redirection written after a chain's last
/// command on the whole chain: `cd x && make 2>&1 | tail` is
/// `(cd x && make) 2>&1 | tail` to it, where bash reads
/// `cd x && (make 2>&1 | tail)`. So a chain is opened up inside a pipeline or
/// redirection too, and what follows stays on its last command's row. That is
/// safe however the tree is shaped: an `&&` reached through nothing but
/// chains, pipelines and redirections is outside every quote, substitution
/// and group, and bash reads it as joining two commands.
fn flatten(node: Node, items: &mut Vec<(Range<usize>, Item)>) -> Option<()> {
    let chain = matches!(node.kind(), "program" | "list");
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let range = child.byte_range();
        if !child.is_named() {
            let item = match (node.kind(), child.kind()) {
                ("program", ";" | "&") | ("list", "&&" | "||") => Item::Separator,
                ("pipeline", "|" | "|&") => Item::Part { command: false },
                _ => return None,
            };
            items.push((range, item));
        } else if child.kind() == "list" || holds_chain(child) {
            flatten(child, items)?;
        } else {
            let command = chain && child.kind() != "comment";
            items.push((range, Item::Part { command }));
        }
    }
    Some(())
}

/// A pipeline or redirection the grammar has put a chain in.
fn holds_chain(node: Node) -> bool {
    if !matches!(node.kind(), "pipeline" | "redirected_statement") {
        return false;
    }
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| child.kind() == "list" || holds_chain(child))
}

/// A heredoc's body starts on the line after its `<<`: on a single line it
/// has none, and a break would hand it the next command.
fn has_heredoc(root: Node) -> bool {
    let mut cursor = root.walk();
    loop {
        if cursor.node().kind().starts_with("heredoc") {
            return true;
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return false;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows `command` splits into, as text.
    fn shown(command: &str) -> Option<Vec<&str>> {
        split(command).map(|rows| rows.into_iter().map(|row| &command[row]).collect())
    }

    /// How bash would run `source`, as tree-sitter reads it, written without
    /// the splitter's help so the two cannot share a mistake: the shape of the
    /// whole tree; every token in order, separators included; and the
    /// program's top-level statements with the separators between them,
    /// blanks squeezed. A line break is not a node, so it is not counted.
    fn structure(source: &str) -> (String, Vec<(String, String)>, Vec<String>) {
        fn tokens(node: Node, source: &str, out: &mut Vec<(String, String)>) {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.child_count() > 0 {
                    tokens(child, source, out);
                } else {
                    let text = source[child.byte_range()].to_string();
                    out.push((child.kind().to_string(), text));
                }
            }
        }
        fn statements(node: Node, source: &str, out: &mut Vec<String>) {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "list" {
                    statements(child, source, out);
                } else {
                    let text = &source[child.byte_range()];
                    out.push(text.split_whitespace().collect::<Vec<_>>().join(" "));
                }
            }
        }
        let tree = parse(source).unwrap();
        let root = tree.root_node();
        assert!(!root.has_error(), "{source:?} does not parse");
        let (mut all, mut top) = (Vec::new(), Vec::new());
        tokens(root, source, &mut all);
        statements(root, source, &mut top);
        (root.to_sexp(), all, top)
    }

    /// The program as bash itself reads it: the body of a function holding
    /// it, as `declare -f` prints that back. `a; b`, `a;` above `b`, and
    /// `a &&` above `b` all print as their one-line forms do; anything that changes what runs
    /// prints differently. Defining the function runs nothing.
    fn bash_reads(source: &str) -> String {
        let out = std::process::Command::new("bash")
            .args(["--norc", "--noprofile", "-c"])
            .arg("shopt -s extglob; eval \"__f() {\n$1\n}\" && declare -f __f")
            .args(["bash", source])
            .output()
            .expect("bash runs");
        assert!(out.status.success(), "bash cannot read {source:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// `command` splits into `rows`, and those rows are the same program to
    /// bash and to tree-sitter. Bash is the authority: tree-sitter-bash reads
    /// some newline-separated scripts differently from the same commands
    /// joined by `;` (a redirection on a later line can be hung on an earlier
    /// pipeline), which is also why split rows take the one-liner's colours
    /// rather than being highlighted again.
    #[track_caller]
    fn splits(command: &str, rows: &[&str]) {
        let shown = shown(command).unwrap_or_else(|| panic!("{command:?} was not split"));
        assert_eq!(shown, rows, "{command:?}");
        let script = shown.join("\n");
        assert_eq!(bash_reads(&script), bash_reads(command), "{script}");
        assert_eq!(structure(&script), structure(command), "{script}");
        // No row starts or ends in spacing, unless a backslash makes it the
        // word's own.
        for row in &shown {
            assert_eq!(*row, row.trim_start(), "{command:?}");
            assert!(
                *row == row.trim_end() || row.trim_end().ends_with('\\'),
                "{command:?}"
            );
        }
    }

    #[test]
    fn separators_break_where_bash_separates_commands() {
        splits(
            "cd /x && sed -n 1,5p a; sed -n 9,12p b; rg -n foo src | head",
            &[
                "cd /x &&",
                "sed -n 1,5p a;",
                "sed -n 9,12p b;",
                "rg -n foo src | head",
            ],
        );
        splits("a && b || c; d & e", &["a &&", "b ||", "c;", "d &", "e"]);
        // A trailing `;` or `&` stays where it was typed; only the blanks
        // after a separator go.
        splits("a; b;", &["a;", "b;"]);
        splits("a;b ;  c", &["a;", "b ;", "c"]);
        splits("sleep 1 & wait", &["sleep 1 &", "wait"]);
        splits("make & make check &", &["make &", "make check &"]);
    }

    // Linux only: the oracle is the system bash, and macOS ships bash 3.2,
    // which has no `|&` (bash 4).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pipe_of_both_streams_stays_on_its_row() {
        splits("a | b && c |& d", &["a | b &&", "c |& d"]);
    }

    #[test]
    fn nothing_inside_a_command_is_split() {
        splits(
            r#"echo "a; b && c" && echo 'x; y || z'; printf %s "$(date)""#,
            &[
                r#"echo "a; b && c" &&"#,
                "echo 'x; y || z';",
                r#"printf %s "$(date)""#,
            ],
        );
        splits(
            "x=$(cd a; ls && pwd); echo `a; b` && echo \"$x\"",
            &["x=$(cd a; ls && pwd);", "echo `a; b` &&", "echo \"$x\""],
        );
        splits(
            "(cd a; make) && (cd b; make)",
            &["(cd a; make) &&", "(cd b; make)"],
        );
        splits("{ a; b; } > log; c", &["{ a; b; } > log;", "c"]);
        splits(
            "for f in a b; do echo $f; done; echo end",
            &["for f in a b; do echo $f; done;", "echo end"],
        );
        splits(
            "if [ -f x ]; then a; else b; fi && c",
            &["if [ -f x ]; then a; else b; fi &&", "c"],
        );
        splits(
            "case $x in a) echo a;; b) echo b;; esac; echo done",
            &["case $x in a) echo a;; b) echo b;; esac;", "echo done"],
        );
        splits("f() { a; b; }; f", &["f() { a; b; };", "f"]);
        splits(
            "while read l; do echo $l; done < f; c",
            &["while read l; do echo $l; done < f;", "c"],
        );
        // Pipelines stay on one row, redirections and all.
        splits(
            "cargo build 2>&1 | tail -5; cargo test 2>&1 | grep -E 'ok|FAILED' && git status",
            &[
                "cargo build 2>&1 | tail -5;",
                "cargo test 2>&1 | grep -E 'ok|FAILED' &&",
                "git status",
            ],
        );
        // A pipe or redirection after a chain is its last command's, as bash
        // reads it, whatever the grammar hangs it on.
        splits("a && b > out; c", &["a &&", "b > out;", "c"]);
        splits(
            "cd x && make 2>&1 | tail -5 && echo ok",
            &["cd x &&", "make 2>&1 | tail -5 &&", "echo ok"],
        );
        splits(
            "find . -name '*.rs' -exec wc -l {} \\; ; echo done",
            &["find . -name '*.rs' -exec wc -l {} \\; ;", "echo done"],
        );
        splits(
            "grep x <<< \"a; b\"; echo",
            &["grep x <<< \"a; b\";", "echo"],
        );
        splits(
            "[[ -f a && -f b ]] && diff <(sort a; echo) <(sort b) || echo $((1 + 2)); echo a#b",
            &[
                "[[ -f a && -f b ]] &&",
                "diff <(sort a; echo) <(sort b) ||",
                "echo $((1 + 2));",
                "echo a#b",
            ],
        );
        splits(
            "a || { b; c; }; ! d && e",
            &["a ||", "{ b; c; };", "! d &&", "e"],
        );
        // An escaped blank is the word's own, not spacing to trim.
        splits("touch a\\ ; ls", &["touch a\\ ;", "ls"]);
    }

    #[test]
    fn a_comment_stays_on_the_row_it_ends() {
        splits("a && b; c # why", &["a &&", "b;", "c # why"]);
        splits("a; b; # why", &["a;", "b;", "# why"]);
    }

    #[test]
    fn anything_uncertain_is_shown_as_written() {
        for command in [
            // One command, however long.
            "cargo test -p bruh-tui",
            "a | b | c",
            "a 2>&1 | b > out",
            "a # b; c",
            "a; # b",
            // Parse errors and missing nodes.
            "echo \"unterminated && b; c",
            "a && ; b",
            "; a",
            "a &&",
            "(a; b",
            // Bash refuses `;;` here, though the grammar does not.
            "a;; b",
            // A heredoc would take the next row as its body.
            "cat <<EOF; echo x",
            "cat <<'EOF' > f; echo x",
            // Written over several lines already.
            "a; b\nc",
            "a; b\r",
        ] {
            assert_eq!(shown(command), None, "{command:?}");
        }
    }

    #[test]
    fn only_a_long_one_liner_is_split() {
        assert_eq!(rows("cd x && make"), None);
        let long = format!("cd x && make {}", "-j8 ".repeat(30));
        assert!(long.width() > SPLIT_COLUMNS);
        assert_eq!(rows(&long).map(|r| r.len()), Some(2));
        let multi = format!("{long}\necho done");
        assert_eq!(rows(&multi), None);
        let huge = format!("a; {}", "b".repeat(SPLIT_BYTES));
        assert_eq!(rows(&huge), None);
    }
}
