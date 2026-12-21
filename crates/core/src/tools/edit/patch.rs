//! Patch bodies `edit` accepts besides `old`/`new`: a Codex `apply_patch`
//! body and aider SEARCH/REPLACE blocks. Both are parsed here into file
//! operations; [`super`] turns each hunk or block into an exact replacement
//! of a span of the file, so the rest of the tool (atomic write, result
//! excerpt, nearest-match errors) is the same for every input form.

/// A parsed patch body.
#[derive(Debug, PartialEq)]
pub(super) enum Patch {
    /// `*** Begin Patch` … `*** End Patch` (Codex's V4A grammar).
    Codex(Vec<FileOp>),
    /// aider's `<<<<<<< SEARCH` / `=======` / `>>>>>>> REPLACE` blocks.
    SearchReplace(Vec<Block>),
}

#[derive(Debug, PartialEq)]
pub(super) enum FileOp {
    Add {
        path: String,
        content: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<Hunk>,
    },
}

impl FileOp {
    pub(super) fn path(&self) -> &str {
        match self {
            FileOp::Add { path, .. } | FileOp::Delete { path } | FileOp::Update { path, .. } => {
                path
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Context,
    Removed,
    Added,
}

/// One `@@` hunk of an update.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Hunk {
    /// The text after `@@ `: a line (a function or class header) the hunk
    /// comes after.
    pub(super) context: Option<String>,
    pub(super) lines: Vec<(Kind, String)>,
    /// `*** End of File`: the old lines end the file.
    pub(super) end_of_file: bool,
}

impl Hunk {
    /// The lines the file has now: context and removed.
    pub(super) fn old(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter(|(k, _)| *k != Kind::Added)
            .map(|(_, l)| l.as_str())
            .collect()
    }
}

/// One SEARCH/REPLACE block. Both texts end in a newline unless empty.
#[derive(Debug, PartialEq)]
pub(super) struct Block {
    pub(super) path: Option<String>,
    pub(super) search: String,
    pub(super) replace: String,
}

fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|l| !l.is_empty())
}

pub(super) fn parse(text: &str) -> Result<Patch, String> {
    let first = first_line(text);
    if first == Some("*** Begin Patch") || matches!(first, Some("<<EOF" | "<<'EOF'" | "<<\"EOF\""))
    {
        return parse_codex(text).map(Patch::Codex);
    }
    if text.lines().any(is_search) {
        return parse_search_replace(text).map(Patch::SearchReplace);
    }
    Err(
        "`patch` is neither a Codex patch (`*** Begin Patch` … `*** End Patch`) \
         nor SEARCH/REPLACE blocks (`<<<<<<< SEARCH` … `=======` … `>>>>>>> REPLACE`)"
            .into(),
    )
}

/// Codex's lenient V4A parser (codex-rs/apply-patch `parser.rs`): CRLF
/// tolerated, a heredoc wrapper stripped, blank lines between sections
/// skipped, a hunk's first `@@` optional.
fn parse_codex(text: &str) -> Result<Vec<FileOp>, String> {
    let mut lines: Vec<&str> = text
        .trim()
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.len() >= 4
        && matches!(lines[0].trim(), "<<EOF" | "<<'EOF'" | "<<\"EOF\"")
        && lines[lines.len() - 1].trim().ends_with("EOF")
    {
        lines = lines[1..lines.len() - 1].to_vec();
    }
    if lines.first().map(|l| l.trim()) != Some("*** Begin Patch") {
        return Err("invalid patch: the first line must be `*** Begin Patch`".into());
    }
    if lines.len() < 2 || lines.last().map(|l| l.trim()) != Some("*** End Patch") {
        return Err("invalid patch: the last line must be `*** End Patch`".into());
    }
    let body = &lines[1..lines.len() - 1];
    // Patch line numbers, 1-based, as the model wrote them.
    let at = |i: usize| i + 2;
    let mut ops = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let header = body[i].trim();
        if header.is_empty() {
            i += 1;
            continue;
        }
        if let Some(path) = header.strip_prefix("*** Add File: ") {
            i += 1;
            let mut content = String::new();
            while i < body.len() && body[i].starts_with('+') {
                content.push_str(&body[i][1..]);
                content.push('\n');
                i += 1;
            }
            ops.push(FileOp::Add {
                path: path.trim().to_string(),
                content,
            });
            continue;
        }
        if let Some(path) = header.strip_prefix("*** Delete File: ") {
            ops.push(FileOp::Delete {
                path: path.trim().to_string(),
            });
            i += 1;
            continue;
        }
        let Some(path) = header.strip_prefix("*** Update File: ") else {
            return Err(format!(
                "invalid patch at line {}: `{header}` is not a file header; expected \
                 `*** Add File: <path>`, `*** Delete File: <path>` or `*** Update File: <path>`",
                at(i)
            ));
        };
        let path = path.trim().to_string();
        let header_line = at(i);
        i += 1;
        let mut move_to = None;
        if let Some(to) = body
            .get(i)
            .and_then(|l| l.trim_end().strip_prefix("*** Move to: "))
        {
            move_to = Some(to.trim().to_string());
            i += 1;
        }
        let mut hunks: Vec<Hunk> = Vec::new();
        while i < body.len() {
            let line = body[i];
            let trimmed = line.trim_end();
            if ["*** Add File: ", "*** Delete File: ", "*** Update File: "]
                .iter()
                .any(|h| trimmed.trim_start().starts_with(h))
            {
                break;
            }
            if trimmed == "*** End of File" {
                match hunks.last_mut() {
                    Some(h) if !h.lines.is_empty() => h.end_of_file = true,
                    _ => {
                        return Err(format!(
                            "invalid patch at line {}: `*** End of File` ends a hunk with no lines",
                            at(i)
                        ));
                    }
                }
                i += 1;
                continue;
            }
            if trimmed == "@@" || trimmed.starts_with("@@ ") {
                if hunks.last().is_some_and(|h| h.lines.is_empty()) {
                    return Err(format!(
                        "invalid patch at line {}: the hunk before this `@@` has no lines",
                        at(i)
                    ));
                }
                hunks.push(Hunk {
                    context: trimmed
                        .strip_prefix("@@ ")
                        .map(str::to_string)
                        .filter(|c| !c.trim().is_empty()),
                    ..Hunk::default()
                });
                i += 1;
                continue;
            }
            let (kind, text) = match line.chars().next() {
                None => (Kind::Context, ""),
                Some(' ') => (Kind::Context, &line[1..]),
                Some('-') => (Kind::Removed, &line[1..]),
                Some('+') => (Kind::Added, &line[1..]),
                Some(_) => {
                    return Err(format!(
                        "invalid patch at line {}: `{line}` is not a hunk line; every line of \
                         an update hunk starts with ' ' (context), '-' (removed) or '+' (added)",
                        at(i)
                    ));
                }
            };
            if hunks.last().is_none_or(|h| h.end_of_file) {
                hunks.push(Hunk::default());
            }
            hunks
                .last_mut()
                .expect("pushed above")
                .lines
                .push((kind, text.to_string()));
            i += 1;
        }
        // A trailing blank line is the separator before the next section,
        // not a context line the file must have.
        if let Some(h) = hunks.last_mut() {
            while h.lines.len() > 1 && h.lines.last() == Some(&(Kind::Context, String::new())) {
                h.lines.pop();
            }
        }
        if (hunks.is_empty() && move_to.is_none()) || hunks.iter().any(|h| h.lines.is_empty()) {
            return Err(format!(
                "invalid patch at line {header_line}: `*** Update File: {path}` has an empty hunk"
            ));
        }
        if move_to.is_none()
            && hunks
                .iter()
                .all(|h| h.lines.iter().all(|(k, _)| *k == Kind::Context))
        {
            return Err(format!(
                "invalid patch at line {header_line}: `*** Update File: {path}` changes \
                 nothing; mark removed lines with '-' and added lines with '+'"
            ));
        }
        ops.push(FileOp::Update {
            path,
            move_to,
            hunks,
        });
    }
    if ops.is_empty() {
        return Err(
            "invalid patch: no file sections between `*** Begin Patch` and `*** End Patch`".into(),
        );
    }
    Ok(ops)
}

fn is_search(line: &str) -> bool {
    marker(line, '<', "SEARCH")
}

/// A `<<<<<<< SEARCH`-style marker: five to nine of `c`, then `word`.
fn marker(line: &str, c: char, word: &str) -> bool {
    let line = line.trim();
    let n = line.chars().take_while(|&x| x == c).count();
    (5..=9).contains(&n) && line[n..].trim() == word
}

fn is_divider(line: &str) -> bool {
    let line = line.trim();
    (5..=9).contains(&line.len()) && line.chars().all(|c| c == '=')
}

/// aider's edit-block grammar: an optional file name line, an optional
/// fence, then SEARCH, divider, REPLACE. A name applies to the blocks after
/// it until the next one.
fn parse_search_replace(text: &str) -> Result<Vec<Block>, String> {
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut blocks = Vec::new();
    let mut path: Option<String> = None;
    // The last line that could name a file, since the last block.
    let mut candidate: Option<&str> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if !is_search(line) {
            let t = line.trim();
            if !t.is_empty() && !t.starts_with("```") {
                candidate = Some(t);
            }
            i += 1;
            continue;
        }
        let start = i + 1;
        if let Some(name) = candidate.take() {
            path = Some(file_name(name));
        }
        i += 1;
        let mut search = String::new();
        while i < lines.len() && !is_divider(lines[i]) {
            if is_search(lines[i]) || marker(lines[i], '>', "REPLACE") {
                return Err(format!(
                    "SEARCH/REPLACE block at line {start}: expected `=======` before line {}",
                    i + 1
                ));
            }
            search.push_str(lines[i]);
            search.push('\n');
            i += 1;
        }
        if i == lines.len() {
            return Err(format!(
                "SEARCH/REPLACE block at line {start}: no `=======` divider"
            ));
        }
        i += 1;
        let mut replace = String::new();
        while i < lines.len() && !marker(lines[i], '>', "REPLACE") {
            if is_search(lines[i]) || is_divider(lines[i]) {
                return Err(format!(
                    "SEARCH/REPLACE block at line {start}: expected `>>>>>>> REPLACE` before line {}",
                    i + 1
                ));
            }
            replace.push_str(lines[i]);
            replace.push('\n');
            i += 1;
        }
        if i == lines.len() {
            return Err(format!(
                "SEARCH/REPLACE block at line {start}: no `>>>>>>> REPLACE` line"
            ));
        }
        i += 1;
        blocks.push(Block {
            path: path.clone(),
            search,
            replace,
        });
    }
    Ok(blocks)
}

/// A file name as models write it above a block: possibly in backticks or
/// bold, possibly with a trailing colon.
fn file_name(line: &str) -> String {
    line.trim()
        .trim_end_matches(':')
        .trim_matches(|c| c == '`' || c == '*' || c == '#' || c == ' ')
        .to_string()
}

/// Where a hunk's old lines are.
#[derive(Debug, PartialEq)]
pub(super) enum Found {
    At(usize),
    Missing,
    /// Matches at these line indices.
    Ambiguous(Vec<usize>),
}

/// Codex's typographic folding: dashes, quotes and spaces to ASCII.
fn fold(c: char) -> char {
    match c {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{00a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        c => c,
    }
}

/// Find `pattern` among `lines` (line terminators stripped) at or after
/// `from`, as Codex's `seek_sequence` does: exact, then ignoring trailing
/// whitespace, then surrounding whitespace, then with typographic
/// punctuation folded. Unlike Codex, which takes the first match, more than
/// one match at the first level that has any is reported, not guessed.
pub(super) fn seek(lines: &[&str], pattern: &[&str], from: usize, end_of_file: bool) -> Found {
    if pattern.is_empty() || pattern.len() > lines.len() {
        return Found::Missing;
    }
    let last = lines.len() - pattern.len();
    let first = if end_of_file { last.max(from) } else { from };
    if first > last {
        return Found::Missing;
    }
    let levels: [fn(&str) -> String; 4] = [
        |s| s.to_string(),
        |s| s.trim_end().to_string(),
        |s| s.trim().to_string(),
        |s| s.trim().chars().map(fold).collect(),
    ];
    for key in levels {
        let want: Vec<String> = pattern.iter().map(|p| key(p)).collect();
        let hits: Vec<usize> = (first..=last)
            .filter(|&at| (0..want.len()).all(|j| key(lines[at + j]) == want[j]))
            .collect();
        match hits.len() {
            0 => continue,
            1 => return Found::At(hits[0]),
            _ => return Found::Ambiguous(hits),
        }
    }
    Found::Missing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(text: &str) -> Vec<Hunk> {
        match parse(text).unwrap() {
            Patch::Codex(mut ops) => match ops.remove(0) {
                FileOp::Update { hunks, .. } => hunks,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_a_codex_update_with_context_and_two_hunks() {
        let hunks = update(
            "*** Begin Patch\n*** Update File: src/app.py\n@@ def greet():\n-print(\"Hi\")\n+print(\"Hello\")\n@@\n a\n-b\n+c\n*** End Patch\n",
        );
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].context.as_deref(), Some("def greet():"));
        assert_eq!(hunks[0].old(), ["print(\"Hi\")"]);
        assert_eq!(hunks[1].old(), ["a", "b"]);
        assert_eq!(
            hunks[1].lines,
            [
                (Kind::Context, "a".into()),
                (Kind::Removed, "b".into()),
                (Kind::Added, "c".into())
            ]
        );
    }

    #[test]
    fn parses_add_delete_move_and_end_of_file() {
        let Patch::Codex(ops) = parse(
            "*** Begin Patch\r\n*** Add File: new.txt\r\n+one\r\n+two\r\n*** Delete File: old.txt\r\n\
             *** Update File: a.rs\r\n*** Move to: b.rs\r\n@@\r\n-x\r\n+y\r\n*** End of File\r\n*** End Patch",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(
            ops[0],
            FileOp::Add {
                path: "new.txt".into(),
                content: "one\ntwo\n".into()
            }
        );
        assert_eq!(
            ops[1],
            FileOp::Delete {
                path: "old.txt".into()
            }
        );
        let FileOp::Update {
            path,
            move_to,
            hunks,
        } = &ops[2]
        else {
            panic!()
        };
        assert_eq!((path.as_str(), move_to.as_deref()), ("a.rs", Some("b.rs")));
        assert!(hunks[0].end_of_file);
    }

    #[test]
    fn a_heredoc_wrapper_and_a_missing_first_at_at_are_accepted() {
        let hunks =
            update("<<'EOF'\n*** Begin Patch\n*** Update File: a\n-x\n+y\n*** End Patch\nEOF\n");
        assert_eq!(hunks[0].old(), ["x"]);
    }

    #[test]
    fn malformed_codex_patches_say_what_is_wrong() {
        for (text, says) in [
            (
                "*** Begin Patch\n*** Update File: a\n-x\n",
                "last line must be `*** End Patch`",
            ),
            (
                "*** Begin Patch\n*** Frobnicate: a\n*** End Patch",
                "line 2: `*** Frobnicate: a` is not a file header",
            ),
            (
                "*** Begin Patch\n*** Update File: a\n@@\n-x\nbad\n*** End Patch",
                "line 5: `bad` is not a hunk line",
            ),
            (
                "*** Begin Patch\n*** Update File: a\n@@\n@@\n-x\n*** End Patch",
                "has no lines",
            ),
            (
                "*** Begin Patch\n*** Update File: a\n a\n*** End Patch",
                "changes nothing",
            ),
            ("*** Begin Patch\n*** End Patch", "no file sections"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.contains(says), "{text:?}: {error}");
        }
    }

    #[test]
    fn parses_search_replace_blocks_with_and_without_names_and_fences() {
        let text = "src/a.py\n```python\n<<<<<<< SEARCH\nx = 1\n=======\nx = 2\n>>>>>>> REPLACE\n```\n\n<<<<<<< SEARCH\ny\n=======\n>>>>>>> REPLACE\n\n`b.py`:\n<<<<<<< SEARCH\n=======\nnew\n>>>>>>> REPLACE\n";
        let Patch::SearchReplace(blocks) = parse(text).unwrap() else {
            panic!()
        };
        assert_eq!(
            blocks,
            [
                Block {
                    path: Some("src/a.py".into()),
                    search: "x = 1\n".into(),
                    replace: "x = 2\n".into()
                },
                Block {
                    path: Some("src/a.py".into()),
                    search: "y\n".into(),
                    replace: String::new()
                },
                Block {
                    path: Some("b.py".into()),
                    search: String::new(),
                    replace: "new\n".into()
                },
            ]
        );
    }

    #[test]
    fn an_unterminated_search_replace_block_is_an_error() {
        let error = parse("<<<<<<< SEARCH\nx\n=======\ny\n").unwrap_err();
        assert!(error.contains("no `>>>>>>> REPLACE`"), "{error}");
        let error = parse("<<<<<<< SEARCH\nx\n>>>>>>> REPLACE\n").unwrap_err();
        assert!(error.contains("expected `=======`"), "{error}");
    }

    #[test]
    fn other_text_is_not_a_patch() {
        assert!(parse("just text").unwrap_err().contains("neither"));
    }

    #[test]
    fn seek_falls_back_like_codex_but_refuses_to_guess() {
        let lines = ["fn a() {", "    x();  ", "}", "fn b() {", "    x();", "}"];
        assert_eq!(seek(&lines, &["    x();  "], 0, false), Found::At(1));
        // The first level with any match decides.
        assert_eq!(
            seek(&lines, &["fn a() {  ", "    x();"], 0, false),
            Found::At(0)
        );
        assert_eq!(
            seek(&lines, &["x();"], 0, false),
            Found::Ambiguous(vec![1, 4])
        );
        assert_eq!(seek(&lines, &["x();"], 2, false), Found::At(4));
        assert_eq!(seek(&lines, &["}"], 0, true), Found::At(5));
        assert_eq!(
            seek(
                &["say \u{201c}hi\u{201d} \u{2014} ok"],
                &["say \"hi\" - ok"],
                0,
                false
            ),
            Found::At(0)
        );
        assert_eq!(seek(&lines, &["nope"], 0, false), Found::Missing);
    }
}
