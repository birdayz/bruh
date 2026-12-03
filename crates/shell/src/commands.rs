//! The programs an exploring command is made of, one at a time.
//!
//! Each knows which of its options take a value, because that is what decides
//! whether the next word is a file. An option this does not know is assumed to
//! take none; a program this does not know is not exploration.

use crate::{Action, Stage, Word};

pub(crate) fn classify(name: &str, args: &[Word]) -> Option<Stage> {
    let text: Vec<&str> = args.iter().map(|a| a.text.as_str()).collect();
    match name {
        // Wrappers: what they run is what counts.
        "command" => match text.first() {
            Some(&"-v") | Some(&"-V") => Some(Stage::Quiet),
            Some(_) => classify(&args[0].text, &args[1..]),
            None => None,
        },
        "timeout" => {
            let opts = Opts::parse(args, "sk", &["signal", "kill-after"]);
            let (_duration, rest) = opts.rest.split_first()?;
            run(rest)
        }
        "nice" => {
            let opts = Opts::parse(args, "n", &["adjustment"]);
            run(&opts.rest)
        }
        "env" => {
            let opts = Opts::parse(args, "uS", &["unset", "split-string"]);
            if opts.has("i") || opts.has("C") || opts.has("chdir") {
                return None;
            }
            let rest: Vec<Word> = opts
                .rest
                .into_iter()
                .skip_while(|w| w.text.contains('='))
                .collect();
            run(&rest)
        }

        "echo" | "printf" | "true" | ":" | "pwd" | "which" | "type" => Some(Stage::Quiet),
        "set" => text
            .iter()
            .all(|a| a.starts_with('-') || a.starts_with('+') || *a == "pipefail")
            .then_some(Stage::Quiet),

        "cat" | "tac" | "strings" | "hexdump" | "od" | "zcat" => {
            let opts = Opts::parse(args, "", &[]);
            reads(opts.files(), |_| None)
        }
        "less" | "more" => {
            let opts = Opts::parse(args, "oO", &["log-file", "LOG-FILE"]);
            if opts.has("o") || opts.has("O") || opts.has("log-file") || opts.has("LOG-FILE") {
                return None;
            }
            reads(opts.files(), |_| None)
        }
        "xxd" => xxd(args),
        "bat" | "batcat" => {
            let opts = Opts::parse(
                args,
                "lHrm",
                &[
                    "language",
                    "highlight-line",
                    "line-range",
                    "map-syntax",
                    "style",
                    "theme",
                    "paging",
                    "color",
                    "decorations",
                    "wrap",
                    "tabs",
                    "terminal-width",
                    "file-name",
                ],
            );
            let lines = opts
                .value("r")
                .or_else(|| opts.value("line-range"))
                .map(|r| r.replace(':', "-"));
            slices(opts.files(), lines)
        }
        "nl" => {
            let opts = Opts::parse(args, "bdfhilnsvw", &[]);
            reads(opts.files(), |_| None)
        }
        "head" => {
            let args = numeric_count(args);
            let opts = Opts::parse(&args, "nc", &["lines", "bytes"]);
            let count = opts.value("n").or_else(|| opts.value("lines"));
            let lines = match count {
                _ if opts.value("c").is_some() || opts.value("bytes").is_some() => None,
                Some(n) if n.starts_with('-') => None,
                Some(n) => Some(format!("1-{n}")),
                None => Some("1-10".to_string()),
            };
            slices(opts.files(), lines)
        }
        "tail" => {
            let args = numeric_count(args);
            let opts = Opts::parse(&args, "ncs", &["lines", "bytes", "sleep-interval", "pid"]);
            if opts.has("f") || opts.has("F") || opts.has("follow") || opts.has("retry") {
                return None;
            }
            let count = opts.value("n").or_else(|| opts.value("lines"));
            let lines = match count {
                _ if opts.value("c").is_some() || opts.value("bytes").is_some() => None,
                Some(n) => match n.strip_prefix('+') {
                    Some(from) => Some(format!("{from}-end")),
                    None => Some(format!("last {}", n.trim_start_matches('-'))),
                },
                None => Some("last 10".to_string()),
            };
            slices(opts.files(), lines)
        }
        "sed" => sed(args),
        "awk" | "gawk" | "mawk" => awk(args),

        "wc" => {
            let opts = Opts::parse(args, "", &[]);
            if opts.has("files0-from") {
                return None;
            }
            let files = opts.files();
            if files.is_empty() {
                return Some(Stage::Filter);
            }
            Some(Stage::Actions(
                files
                    .into_iter()
                    .map(|path| Action::Count { path })
                    .collect(),
            ))
        }
        "sort" => {
            let opts = Opts::parse(
                args,
                "ktSTo",
                &[
                    "key",
                    "field-separator",
                    "buffer-size",
                    "temporary-directory",
                    "output",
                    "parallel",
                    "batch-size",
                    "files0-from",
                ],
            );
            if opts.has("o") || opts.has("output") || opts.has("compress-program") {
                return None;
            }
            reads(opts.files(), |_| None)
        }
        "uniq" => {
            let opts = Opts::parse(args, "fsw", &["skip-fields", "skip-chars", "check-chars"]);
            // A second operand is where uniq writes.
            if opts.rest.len() + opts.after_dashes.len() > 1 {
                return None;
            }
            reads(opts.files(), |_| None)
        }
        "cut" => {
            let opts = Opts::parse(
                args,
                "dfcb",
                &[
                    "delimiter",
                    "fields",
                    "characters",
                    "bytes",
                    "output-delimiter",
                ],
            );
            reads(opts.files(), |_| None)
        }
        "column" => {
            let opts = Opts::parse(args, "scoNRHWldtr", &[]);
            reads(opts.files(), |_| None)
        }
        "fmt" | "fold" => {
            let opts = Opts::parse(args, "wpgt", &["width"]);
            reads(opts.files(), |_| None)
        }
        "tr" | "rev" | "expand" | "unexpand" | "paste" if is_filter_only(name, &text) => {
            Some(Stage::Filter)
        }
        "jq" => jq(args),

        "ls" | "eza" | "exa" | "lsd" => {
            let opts = Opts::parse(
                args,
                "IwT",
                &[
                    "ignore",
                    "hide",
                    "width",
                    "tabsize",
                    "format",
                    "sort",
                    "time",
                    "time-style",
                    "indicator-style",
                    "quoting-style",
                    "block-size",
                    "level",
                ],
            );
            lists(opts.files(), None)
        }
        "tree" => {
            let opts = Opts::parse(
                args,
                "LIPoHT",
                &[
                    "charset",
                    "filelimit",
                    "timefmt",
                    "sort",
                    "gitfile",
                    "infofile",
                ],
            );
            if opts.has("o") {
                return None;
            }
            let pattern = opts.value("P");
            lists(opts.files(), pattern)
        }
        "du" | "stat" | "file" | "realpath" | "readlink" => {
            let opts = Opts::parse(
                args,
                "dBtcfm",
                &[
                    "max-depth",
                    "block-size",
                    "threshold",
                    "exclude",
                    "time-style",
                    "format",
                    "printf",
                ],
            );
            if name == "file" && (opts.has("C") || opts.has("compile")) {
                return None;
            }
            if name == "realpath" || name == "readlink" {
                return Some(Stage::Quiet);
            }
            lists(opts.files(), None)
        }
        "find" => find(args),
        "fd" | "fdfind" => {
            let opts = Opts::parse(
                args,
                "etEdcjSo",
                &[
                    "extension",
                    "type",
                    "exclude",
                    "max-depth",
                    "min-depth",
                    "exact-depth",
                    "color",
                    "threads",
                    "size",
                    "changed-within",
                    "changed-before",
                    "base-directory",
                    "path-separator",
                    "search-path",
                    "ignore-file",
                    "max-results",
                    "owner",
                ],
            );
            if opts.has("x") || opts.has("X") || opts.has("exec") || opts.has("exec-batch") {
                return None;
            }
            let mut rest = opts.rest.iter().map(|w| w.text.clone());
            let pattern = rest.next().or_else(|| {
                opts.value("e")
                    .or_else(|| opts.value("extension"))
                    .map(|e| format!("*.{e}"))
            });
            let paths: Vec<String> = rest.collect();
            lists(paths, pattern)
        }

        "rg" | "ripgrep" => rg(args),
        "grep" | "egrep" | "fgrep" => grep(args),
        "ag" | "ack" | "pt" => {
            let opts = Opts::parse(args, "ABCGgm", &["ignore", "file-search-regex"]);
            if let Some(pattern) = opts.value("g") {
                return lists(opts.files(), Some(pattern));
            }
            let mut rest = opts.rest.iter().map(|w| w.text.clone());
            let pattern = rest.next()?;
            searches(pattern, rest.collect(), opts.value("G"))
        }

        "git" => git(args),
        "xargs" => xargs(args),
        _ => None,
    }
}

/// The program a wrapper runs, with its own arguments.
fn run(rest: &[Word]) -> Option<Stage> {
    let (name, args) = rest.split_first()?;
    if !name.literal {
        return None;
    }
    classify(&name.text, args)
}

/// A reader that picks lines: given no files, it picks them from the pipe.
fn slices(files: Vec<String>, lines: Option<String>) -> Option<Stage> {
    match lines {
        Some(lines) if files.is_empty() => Some(Stage::Slice(lines)),
        lines => reads(files, |_| lines.clone()),
    }
}

fn reads(files: Vec<String>, lines: impl Fn(&str) -> Option<String>) -> Option<Stage> {
    if files.is_empty() {
        return Some(Stage::Filter);
    }
    Some(Stage::Actions(
        files
            .into_iter()
            .map(|path| Action::Read {
                lines: lines(&path),
                path,
            })
            .collect(),
    ))
}

fn lists(paths: Vec<String>, pattern: Option<String>) -> Option<Stage> {
    if paths.is_empty() {
        return Some(Stage::Actions(vec![Action::List {
            path: None,
            pattern,
        }]));
    }
    Some(Stage::Actions(
        paths
            .into_iter()
            .map(|path| Action::List {
                path: Some(path),
                pattern: pattern.clone(),
            })
            .collect(),
    ))
}

fn searches(pattern: String, paths: Vec<String>, glob: Option<String>) -> Option<Stage> {
    Some(Stage::Actions(vec![Action::Search {
        pattern,
        paths,
        glob,
    }]))
}

fn is_filter_only(name: &str, args: &[&str]) -> bool {
    match name {
        // tr's operands are sets of characters, never files.
        "tr" => true,
        _ => args.iter().all(|a| a.starts_with('-')),
    }
}

/// `head -20` is `head -n 20`.
fn numeric_count(args: &[Word]) -> Vec<Word> {
    args.iter()
        .flat_map(|w| {
            let digits = w
                .text
                .strip_prefix('-')
                .filter(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()));
            match digits {
                Some(n) => vec![
                    Word {
                        text: "-n".into(),
                        literal: true,
                    },
                    Word {
                        text: n.into(),
                        literal: true,
                    },
                ],
                None => vec![w.clone()],
            }
        })
        .collect()
}

fn sed(args: &[Word]) -> Option<Stage> {
    let opts = Opts::parse(args, "efl", &["expression", "file", "line-length"]);
    if opts.has("i") || opts.has("in-place") || opts.has("f") || opts.has("file") {
        return None;
    }
    let quiet = opts.has("n") || opts.has("quiet") || opts.has("silent");
    let mut scripts: Vec<String> = opts.values("e").chain(opts.values("expression")).collect();
    let mut rest = opts.rest.iter();
    if scripts.is_empty() {
        scripts.push(rest.next()?.text.clone());
    }
    let files: Vec<String> = rest.map(|w| w.text.clone()).collect();
    let script = scripts.join(";");
    // A script that writes files or runs commands is not a read.
    if !quiet {
        if !sed_harmless(&script) {
            return None;
        }
        return reads(files, |_| None);
    }
    slices(files, Some(sed_print_ranges(&script)?))
}

/// `sed -n` scripts made only of printing addresses: `120,350p`, `5p`,
/// `40,$p`, `/start/,/end/p`, with `q` allowed to stop early.
fn sed_print_ranges(script: &str) -> Option<String> {
    let mut ranges = Vec::new();
    for part in script.split([';', '\n']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(addr) = part.strip_suffix('q') {
            if addr.trim().chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            return None;
        }
        let body = part
            .strip_suffix('p')
            .or_else(|| part.strip_suffix("{p}"))?
            .trim();
        let (from, to) = match split_address(body) {
            Some((from, to)) => (from, Some(to)),
            None => (body, None),
        };
        if !address(from) {
            return None;
        }
        let shown = |a: &str| {
            if a == "$" {
                "end".to_string()
            } else {
                a.to_string()
            }
        };
        ranges.push(match to {
            // GNU `40,+10`: ten lines after the fortieth.
            Some(to) if to.starts_with('+') => {
                let count: usize = to[1..].parse().ok()?;
                let start: usize = from.parse().ok()?;
                format!("{start}-{}", start + count)
            }
            Some(to) if address(to) => format!("{}-{}", shown(from), shown(to)),
            Some(_) => return None,
            None => shown(from),
        });
    }
    if ranges.is_empty() {
        return None;
    }
    Some(ranges.join(","))
}

/// The comma between two addresses, not one inside `/a,b/`.
fn split_address(body: &str) -> Option<(&str, &str)> {
    let mut in_regex = false;
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '/' => in_regex = !in_regex,
            ',' if !in_regex => return Some((body[..i].trim(), body[i + 1..].trim())),
            _ => {}
        }
    }
    None
}

fn address(a: &str) -> bool {
    a == "$" || (!a.is_empty() && a.chars().all(|c| c.is_ascii_digit())) || regex_address(a)
}

fn regex_address(a: &str) -> bool {
    let Some(inner) = a.strip_prefix('/').and_then(|s| s.strip_suffix('/')) else {
        return false;
    };
    let mut escaped = false;
    for c in inner.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '/' => return false,
            _ => {}
        }
    }
    !escaped
}

/// A sed script without `-n` that cannot write a file or run a command.
fn sed_harmless(script: &str) -> bool {
    // `w`, `W`, `e`, `r` and `R` commands, and the `w`/`e` substitution flags. A
    // crude test that refuses anything with those letters after a delimiter
    // is enough: these scripts are almost always one `s///`.
    let script = script.trim();
    if let Some(rest) = script.strip_prefix('s') {
        let Some(delim) = rest.chars().next() else {
            return false;
        };
        let parts: Vec<&str> = rest[delim.len_utf8()..].split(delim).collect();
        return parts.len() == 3 && !parts[2].contains(['w', 'W', 'e', 'r', 'R']);
    }
    false
}

fn xxd(args: &[Word]) -> Option<Stage> {
    // xxd does not use getopt option clustering: `-ps` is postscript output,
    // not `-p -s`, and option parsing stops at the first non-option operand.
    let mut it = args.iter();
    let mut operands = Vec::new();
    while let Some(w) = it.next() {
        let t = w.text.as_str();
        if t == "--" {
            operands.extend(it.map(|w| w.text.as_str()));
            break;
        }
        if !t.starts_with('-') || t == "-" {
            operands.push(t);
            operands.extend(it.map(|w| w.text.as_str()));
            break;
        }
        if !w.literal {
            return None;
        }
        if matches!(
            t,
            "-a" | "-b"
                | "-C"
                | "-d"
                | "-E"
                | "-e"
                | "-h"
                | "-i"
                | "-p"
                | "-ps"
                | "-t"
                | "-u"
                | "-v"
        ) {
            continue;
        }
        if let Some(rest) = t
            .strip_prefix("-c")
            .or_else(|| t.strip_prefix("-g"))
            .or_else(|| t.strip_prefix("-l"))
            .or_else(|| t.strip_prefix("-n"))
            .or_else(|| t.strip_prefix("-o"))
            .or_else(|| t.strip_prefix("-s"))
            .or_else(|| t.strip_prefix("-R"))
        {
            if rest.is_empty() {
                it.next()?;
            }
            continue;
        }
        return None;
    }
    if operands.len() > 1 {
        return None;
    }
    let files = operands
        .into_iter()
        .filter(|&s| s != "-")
        .map(str::to_string)
        .collect();
    reads(files, |_| None)
}

fn awk(args: &[Word]) -> Option<Stage> {
    let opts = Opts::parse(args, "Fvf", &["field-separator", "assign", "file"]);
    if opts.has("f") || opts.has("file") {
        return None;
    }
    let after_dashes = opts.after_dashes_words();
    let mut rest = opts.rest;
    rest.extend(after_dashes);
    let (program, files) = rest.split_first()?;
    let program = program.text.as_str();
    if !awk_harmless(program) {
        return None;
    }
    let files: Vec<String> = files
        .iter()
        .filter(|w| !w.text.contains('=') && w.text != "-")
        .map(|w| w.text.clone())
        .collect();
    slices(files, awk_range(program))
}

fn awk_harmless(program: &str) -> bool {
    if has_awk_system_or_getline(program) {
        return false;
    }
    let bytes = program.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut prev_was_operand = false;
    let mut paren_stack: Vec<bool> = Vec::new();
    #[derive(Clone, Copy, Default)]
    enum Pending {
        #[default]
        None,
        CondParen,
        AfterCase,
    }
    let mut pending_token = Pending::None;
    while i < bytes.len() {
        let pending = std::mem::take(&mut pending_token);
        let b = bytes[i];
        match b {
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                let mut escaped = false;
                let mut closed = false;
                while i < bytes.len() {
                    let c = bytes[i];
                    i += 1;
                    if escaped {
                        escaped = false;
                    } else if c == b'\\' {
                        escaped = true;
                    } else if c == b'"' {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return false;
                }
                prev_was_operand = true;
            }
            // `case /...` is a regex in gawk and division in mawk/BWK/`gawk --traditional`.
            b'/' if matches!(pending, Pending::AfterCase) => return false,
            b'/' if !prev_was_operand => {
                i += 1;
                let mut escaped = false;
                let mut in_class = false;
                let mut class_pos = 0usize;
                let mut closed = false;
                while i < bytes.len() {
                    let c = bytes[i];
                    i += 1;
                    if escaped {
                        escaped = false;
                        if in_class && class_pos < 2 {
                            class_pos = 2;
                        }
                    } else if c == b'\\' {
                        escaped = true;
                        if in_class && class_pos < 2 {
                            class_pos = 2;
                        }
                    } else if in_class {
                        if c == b'\n' {
                            return false;
                        }
                        if class_pos == 0 {
                            class_pos = if c == b'^' { 1 } else { 2 };
                        } else if class_pos == 1 {
                            class_pos = 2;
                        } else if c == b']' {
                            in_class = false;
                        }
                    } else if c == b'[' {
                        in_class = true;
                        class_pos = 0;
                    } else if c == b'/' {
                        closed = true;
                        break;
                    } else if c == b'\n' {
                        return false;
                    }
                }
                if !closed {
                    return false;
                }
                prev_was_operand = true;
            }
            b'/' => {
                prev_was_operand = false;
                i += 1;
            }
            b'{' => {
                depth += 1;
                prev_was_operand = false;
                i += 1;
            }
            b'}' => {
                let Some(next) = depth.checked_sub(1) else {
                    return false;
                };
                depth = next;
                prev_was_operand = false;
                i += 1;
            }
            b'>' if depth > 0 => return false,
            b'|' => {
                if bytes.get(i + 1) == Some(&b'|') {
                    prev_was_operand = false;
                    i += 2;
                    continue;
                }
                if depth > 0 {
                    return false;
                }
                prev_was_operand = false;
                i += 1;
            }
            b'(' => {
                paren_stack.push(matches!(pending, Pending::CondParen));
                prev_was_operand = false;
                i += 1;
            }
            b')' => {
                let Some(is_cond) = paren_stack.pop() else {
                    return false;
                };
                prev_was_operand = !is_cond;
                i += 1;
            }
            b']' => {
                prev_was_operand = true;
                i += 1;
            }
            b'+' | b'-' if bytes.get(i + 1) == Some(&b) => {
                i += 2;
            }
            b'\\' if bytes.get(i + 1) == Some(&b'\n') => {
                pending_token = pending;
                i += 2;
            }
            b' ' | b'\t' | b'\r' => {
                pending_token = pending;
                i += 1;
            }
            _ if b.is_ascii_digit() => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                    i += 1;
                }
                prev_was_operand = true;
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let ident = &program[start..i];
                if ident == "system" || ident == "getline" {
                    return false;
                }
                pending_token = match ident {
                    "if" | "while" | "for" => Pending::CondParen,
                    "case" => Pending::AfterCase,
                    _ => Pending::None,
                };
                prev_was_operand = !matches!(
                    ident,
                    "print" | "printf" | "return" | "else" | "do" | "exit" | "if" | "while" | "for"
                );
            }
            _ => {
                prev_was_operand = false;
                i += 1;
            }
        }
    }
    depth == 0 && paren_stack.is_empty()
}

/// Raw backstop so `system(...)` or `getline` can never hide behind misparsed delimiters.
fn has_awk_system_or_getline(program: &str) -> bool {
    let bytes = program.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &program[start..i];
            if ident == "getline" {
                return true;
            }
            if ident == "system" {
                let mut j = i;
                while j < bytes.len() {
                    if matches!(bytes[j], b' ' | b'\t' | b'\r') {
                        j += 1;
                    } else if bytes[j] == b'\\' && bytes.get(j + 1) == Some(&b'\n') {
                        j += 2;
                    } else {
                        break;
                    }
                }
                if bytes.get(j) == Some(&b'(') {
                    return true;
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

/// `NR>=10 && NR<=20`, `NR==5`, `NR==10,NR==20`, `NR>40`.
fn awk_range(program: &str) -> Option<String> {
    let pattern = program.split('{').next()?.replace(' ', "");
    let pattern = pattern.replace("FNR", "NR");
    let num = |s: &str| s.chars().all(|c| c.is_ascii_digit()) && !s.is_empty();
    if let Some((a, b)) = pattern.split_once("&&") {
        let from = a.strip_prefix("NR>=")?;
        let to = b.strip_prefix("NR<=")?;
        return (num(from) && num(to)).then(|| format!("{from}-{to}"));
    }
    if let Some((a, b)) = pattern.split_once(',') {
        let from = a.strip_prefix("NR==")?;
        let to = b.strip_prefix("NR==")?;
        return (num(from) && num(to)).then(|| format!("{from}-{to}"));
    }
    if let Some(n) = pattern.strip_prefix("NR==") {
        return num(n).then(|| n.to_string());
    }
    if let Some(n) = pattern.strip_prefix("NR>=") {
        return num(n).then(|| format!("{n}-end"));
    }
    None
}

fn jq(args: &[Word]) -> Option<Stage> {
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(w) = it.next() {
        match w.text.as_str() {
            "--arg" | "--argjson" | "--slurpfile" | "--rawfile" => {
                it.next()?;
                it.next()?;
            }
            "--indent" | "-L" => {
                it.next()?;
            }
            "-f" | "--from-file" => return None,
            t if t.starts_with('-') && t.len() > 1 => {}
            _ => rest.push(w.text.clone()),
        }
    }
    let mut rest = rest.into_iter();
    rest.next()?;
    reads(rest.collect(), |_| None)
}

fn find(args: &[Word]) -> Option<Stage> {
    let mut paths = Vec::new();
    let mut it = args.iter().peekable();
    while let Some(w) = it.peek() {
        if w.text.starts_with('-') || w.text == "(" || w.text == "!" {
            break;
        }
        paths.push(w.text.clone());
        it.next();
    }
    let mut pattern = None;
    while let Some(w) = it.next() {
        match w.text.as_str() {
            "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fprint" | "-fprint0"
            | "-fprintf" | "-fls" => return None,
            "-name" | "-iname" | "-path" | "-ipath" | "-wholename" | "-regex" | "-iregex" => {
                let value = it.next()?;
                pattern.get_or_insert_with(|| value.text.clone());
            }
            _ => {}
        }
    }
    lists(paths, pattern)
}

fn rg(args: &[Word]) -> Option<Stage> {
    let opts = Opts::parse(
        args,
        "efgtTABCmMdjEr",
        &[
            "regexp",
            "file",
            "glob",
            "iglob",
            "type",
            "type-not",
            "type-add",
            "type-clear",
            "after-context",
            "before-context",
            "context",
            "max-count",
            "max-columns",
            "max-depth",
            "maxdepth",
            "threads",
            "encoding",
            "replace",
            "sort",
            "sortr",
            "color",
            "colors",
            "context-separator",
            "field-match-separator",
            "field-context-separator",
            "path-separator",
            "pre",
            "pre-glob",
            "max-filesize",
            "dfa-size-limit",
            "regex-size-limit",
            "engine",
            "ignore-file",
        ],
    );
    if opts.has("pre") {
        return None;
    }
    let glob = opts
        .value("g")
        .or_else(|| opts.value("glob"))
        .or_else(|| opts.value("iglob"))
        .or_else(|| opts.value("t").map(|t| format!("*.{t}")))
        .or_else(|| opts.value("type").map(|t| format!("*.{t}")));
    if opts.has("files") {
        return lists(opts.files(), glob);
    }
    if opts.has("type-list") || opts.has("version") || opts.has("help") {
        return Some(Stage::Quiet);
    }
    if opts.has("f") || opts.has("file") {
        return None;
    }
    pattern_search(&opts, glob)
}

fn grep(args: &[Word]) -> Option<Stage> {
    let opts = Opts::parse(
        args,
        "efABCmdD",
        &[
            "regexp",
            "file",
            "after-context",
            "before-context",
            "context",
            "max-count",
            "directories",
            "devices",
            "include",
            "exclude",
            "exclude-dir",
            "exclude-from",
            "label",
            "binary-files",
            "color",
            "colour",
            "group-separator",
        ],
    );
    if opts.has("f") || opts.has("file") {
        return None;
    }
    let glob = opts.value("include");
    let recursive = opts.has("r") || opts.has("R") || opts.has("recursive");
    // Lines that do not match are not a search for anything: a file printed
    // without some lines, or a pipe thinned out.
    if opts.has("v") || opts.has("invert-match") {
        let mut rest = opts.rest.iter().map(|w| w.text.clone());
        if opts.values("e").next().is_none() && opts.values("regexp").next().is_none() {
            rest.next()?;
        }
        return reads(rest.collect(), |_| None);
    }
    let stage = pattern_search(&opts, glob)?;
    // Without files or `-r`, grep reads what is piped into it.
    match stage {
        Stage::Actions(actions) if !recursive => match actions.as_slice() {
            [Action::Search { pattern, paths, .. }] if paths.is_empty() => {
                Some(Stage::Grep(pattern.clone()))
            }
            _ => Some(Stage::Actions(actions)),
        },
        other => Some(other),
    }
}

fn pattern_search(opts: &Opts, glob: Option<String>) -> Option<Stage> {
    let explicit: Vec<String> = opts.values("e").chain(opts.values("regexp")).collect();
    // `rg -- '--- FAIL' log`: after `--` the pattern is an operand like any other.
    let mut rest = opts
        .rest
        .iter()
        .map(|w| w.text.clone())
        .chain(opts.after_dashes.iter().cloned());
    let pattern = if explicit.is_empty() {
        rest.next()?
    } else {
        explicit.join(" | ")
    };
    searches(pattern, rest.collect(), glob)
}

fn git(args: &[Word]) -> Option<Stage> {
    // Options before the subcommand: only the harmless ones.
    let mut args = args;
    while let Some((first, rest)) = args.split_first() {
        match first.text.as_str() {
            "--no-pager" | "-P" => args = rest,
            "-C" => return None,
            _ => break,
        }
    }
    let (sub, args) = args.split_first()?;
    match sub.text.as_str() {
        "grep" => {
            let opts = Opts::parse(
                args,
                "efABCmO",
                &[
                    "regexp",
                    "file",
                    "after-context",
                    "before-context",
                    "context",
                    "max-count",
                    "max-depth",
                    "threads",
                    "open-files-in-pager",
                ],
            );
            if opts.has("O") || opts.has("open-files-in-pager") || opts.has("f") {
                return None;
            }
            let explicit: Vec<String> = opts.values("e").chain(opts.values("regexp")).collect();
            let mut rest = opts.rest.iter().map(|w| w.text.clone());
            let pattern = if explicit.is_empty() {
                rest.next()?
            } else {
                explicit.join(" | ")
            };
            let paths = if opts.after_dashes.is_empty() {
                rest.collect()
            } else {
                opts.after_dashes.clone()
            };
            searches(pattern, paths, None)
        }
        "ls-files" => {
            let opts = Opts::parse(args, "xX", &["exclude", "exclude-from", "format"]);
            lists(opts.files(), None)
        }
        _ => None,
    }
}

fn xargs(args: &[Word]) -> Option<Stage> {
    let opts = Opts::parse_until_operand(
        args,
        "nILPdsEai",
        &[
            "max-args",
            "replace",
            "max-lines",
            "max-procs",
            "delimiter",
            "max-chars",
            "eof",
            "arg-file",
        ],
    );
    if opts.has("a") || opts.has("arg-file") {
        return None;
    }
    let (name, args) = opts.rest.split_first()?;
    if !name.literal {
        return None;
    }
    match classify(&name.text, args)? {
        // A reader given each piped line reads files this cannot name.
        Stage::Filter => None,
        Stage::Slice(_) => None,
        Stage::Grep(pattern) => Some(Stage::Each(vec![Action::Search {
            pattern,
            paths: Vec::new(),
            glob: None,
        }])),
        Stage::Actions(actions) | Stage::Each(actions) => Some(Stage::Each(actions)),
        Stage::Quiet => Some(Stage::Quiet),
    }
}

/// Options and operands, getopt-style.
struct Opts {
    /// `(name, value)`: one letter for a short option, the word without `--`
    /// for a long one.
    flags: Vec<(String, Option<String>)>,
    rest: Vec<Word>,
    /// Operands after a bare `--`.
    after_dashes: Vec<String>,
}

impl Opts {
    fn parse(args: &[Word], short_values: &str, long_values: &[&str]) -> Opts {
        Self::parse_inner(args, short_values, long_values, false)
    }

    /// Stop at the first operand: everything after it belongs to a command.
    fn parse_until_operand(args: &[Word], short_values: &str, long_values: &[&str]) -> Opts {
        Self::parse_inner(args, short_values, long_values, true)
    }

    fn parse_inner(
        args: &[Word],
        short_values: &str,
        long_values: &[&str],
        stop_at_operand: bool,
    ) -> Opts {
        let mut flags = Vec::new();
        let mut rest = Vec::new();
        let mut after_dashes = Vec::new();
        let mut it = args.iter();
        while let Some(w) = it.next() {
            let t = w.text.as_str();
            if t == "--" {
                after_dashes.extend(it.by_ref().map(|w| w.text.clone()));
                break;
            }
            if let Some(long) = t.strip_prefix("--") {
                match long.split_once('=') {
                    Some((name, value)) => flags.push((name.to_string(), Some(value.to_string()))),
                    None if long_values.contains(&long) => {
                        let value = it.next().map(|w| w.text.clone());
                        flags.push((long.to_string(), value));
                    }
                    None => flags.push((long.to_string(), None)),
                }
                continue;
            }
            if t.len() > 1 && t.starts_with('-') && w.literal {
                let cluster = &t[1..];
                for (i, c) in cluster.char_indices() {
                    if short_values.contains(c) {
                        let attached = &cluster[i + c.len_utf8()..];
                        let value = if attached.is_empty() {
                            it.next().map(|w| w.text.clone())
                        } else {
                            Some(attached.to_string())
                        };
                        flags.push((c.to_string(), value));
                        break;
                    }
                    flags.push((c.to_string(), None));
                }
                continue;
            }
            rest.push(w.clone());
            if stop_at_operand {
                rest.extend(it.by_ref().cloned());
                break;
            }
        }
        Opts {
            flags,
            rest,
            after_dashes,
        }
    }

    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(n, _)| n == name)
    }

    fn value(&self, name: &str) -> Option<String> {
        self.flags
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, v)| v.clone())
    }

    fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = String> + 'a {
        self.flags
            .iter()
            .filter(move |(n, _)| n == name)
            .filter_map(|(_, v)| v.clone())
    }

    /// Operands, which for most programs are files. `-` is standard input.
    fn files(&self) -> Vec<String> {
        self.rest
            .iter()
            .chain(self.after_dashes_words().iter())
            .map(|w| w.text.clone())
            .filter(|t| t != "-")
            .collect()
    }

    fn after_dashes_words(&self) -> Vec<Word> {
        self.after_dashes
            .iter()
            .map(|t| Word {
                text: t.clone(),
                literal: true,
            })
            .collect()
    }
}
