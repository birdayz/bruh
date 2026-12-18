//! Lenses and the repository's review configuration: the core lenses compiled in, the
//! repository's `.bruh/review/*.md` and `.bruh/review/config.yaml`, and path globs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use regex::Regex;

use crate::gofmt::{self, quote};
use crate::model::{SEVERITY_NAMES, Severity};
use crate::{Result, Tooling, read_file};

/// The core lens files, by file name: every review runs them.
pub const CORE_LENSES: &[(&str, &str)] = &[
    ("correctness.md", include_str!("../lenses/correctness.md")),
    ("intent.md", include_str!("../lenses/intent.md")),
    (
        "maintainability.md",
        include_str!("../lenses/maintainability.md"),
    ),
    ("tests.md", include_str!("../lenses/tests.md")),
];

/// The result schemas reviewers and the verifier follow, by file name.
pub const SCHEMAS: &[(&str, &str)] = &[
    (
        "lens-result.json",
        include_str!("../schemas/lens-result.json"),
    ),
    (
        "verification.json",
        include_str!("../schemas/verification.json"),
    ),
];

/// One file of a lens: a core lens file, or a repository file that defines or extends one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LensFile {
    /// As prompts and run.json name it.
    pub path: String,
    pub text: String,
}

/// A parsed lens: the rules one reviewer applies, and when it runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Lens {
    pub name: String,
    pub files: Vec<LensFile>,
    /// core or repo.
    pub source: String,
    pub applies: Vec<String>,
    pub references: Vec<String>,
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    pub id: String,
    pub title: String,
    pub severity: Severity,
}

/// `.bruh/review/config.yaml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub blocking: Severity,
    /// A higher blocking severity for a lens's findings, by the lens part of their rule ids
    /// (`tests` for `tests/claim`).
    pub lens_blocking: BTreeMap<String, Severity>,
    pub combine_core_below_lines: i64,
    /// Legacy configuration, parsed for compatibility but never used to split reviewers.
    pub chunk_lines: i64,
    /// Whether the repository supplied the obsolete key, so the plan can warn once.
    pub chunk_lines_configured: bool,
    /// Independent reviewers per lens, for running on different models.
    pub replicas: i64,
    /// The lowest severity the verifier checks; defaults to blocking.
    pub verify_from: Severity,
    pub disable: Vec<String>,
    pub ignore: Vec<String>,
    /// Repository lenses that review the whole change whatever their applies globs match,
    /// for a change such as an RFC that no glob describes.
    pub force: BTreeSet<String>,
}

impl Default for Config {
    fn default() -> Config {
        // Core lenses run as separate reviewers by default: one reviewer holding all of them
        // on a small diff missed what the separate lenses found.
        // The verifier checks what can change the verdict: below the blocking severity it
        // cost a tenth of a review and refuted almost nothing that was false.
        Config {
            blocking: Severity::Medium,
            lens_blocking: BTreeMap::new(),
            combine_core_below_lines: 0,
            chunk_lines: 3000,
            chunk_lines_configured: false,
            replicas: 1,
            verify_from: Severity::Medium,
            disable: Vec::new(),
            ignore: Vec::new(),
            force: BTreeSet::new(),
        }
    }
}

fn rule_heading() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Go's \s and \S are ASCII: [\t\n\f\r ].
    RE.get_or_init(|| {
        Regex::new(r"^###[\t\n\f\r ]+([^\t\n\f\r ]+)[\t\n\f\r ]+(?:—|–|-{1,2})[\t\n\f\r ]+(.+?)[\t\n\f\r ]*$").unwrap()
    })
}

/// A rule heading's id, if the line is one.
pub(crate) fn heading_rule(line: &str) -> Option<(&str, &str)> {
    let c = rule_heading().captures(line)?;
    Some((c.get(1)?.as_str(), c.get(2)?.as_str()))
}

fn rule_severity() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?i)severity:[\t\n\f\r ]*([0-9A-Za-z_]+)").unwrap())
}

// A lens name becomes a file name in the run directory and part of an agent name, and the
// lens file comes from the reviewed repository: no separators, dots or anything a shell or
// a path would interpret.
fn lens_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").unwrap())
}

/// Names the tool itself uses for reviewers and prompts.
const RESERVED_LENS_NAMES: [&str; 2] = ["core", "verifier"];

/// A frontmatter value: a scalar or a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Meta {
    Str(String),
    List(Vec<String>),
}

/// Reads the subset of YAML the lens and config files use: scalars, flow lists ([a, b])
/// and block lists (- a). Anything else is an error, not a guess.
pub(crate) fn parse_frontmatter(text: &str) -> Result<BTreeMap<String, Meta>, String> {
    let mut out = BTreeMap::new();
    let mut list_key = String::new();
    for (n, raw) in text.split('\n').enumerate() {
        let line = strip_comment(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("- ") || trimmed == "-" {
            if list_key.is_empty() {
                return Err(format!("line {}: list item without a key", n + 1));
            }
            let item = unquote(trimmed[1..].trim());
            if let Some(Meta::List(items)) = out.get_mut(&list_key) {
                items.push(item);
            }
            continue;
        }
        if line.starts_with([' ', '\t']) {
            return Err(format!(
                "line {}: unsupported nesting {}",
                n + 1,
                quote(trimmed)
            ));
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(format!(
                "line {}: expected key: value, got {}",
                n + 1,
                quote(trimmed)
            ));
        };
        let (key, value) = (key.trim().to_string(), value.trim());
        list_key.clear();
        if value.is_empty() {
            out.insert(key.clone(), Meta::List(Vec::new()));
            list_key = key;
        } else if let Some(rest) = value.strip_prefix('[') {
            let Some(inner) = rest.strip_suffix(']') else {
                return Err(format!("line {}: unterminated list for {key}", n + 1));
            };
            let items = split_flow(inner)
                .into_iter()
                .map(str::trim)
                .filter(|i| !i.is_empty())
                .map(unquote)
                .collect();
            out.insert(key, Meta::List(items));
        } else {
            out.insert(key, Meta::Str(unquote(value)));
        }
    }
    Ok(out)
}

fn strip_comment(line: &str) -> &str {
    let b = line.as_bytes();
    let mut in_quote = 0u8;
    for i in 0..b.len() {
        let c = b[i];
        if in_quote != 0 {
            if c == in_quote {
                in_quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            in_quote = c;
        } else if c == b'#' && (i == 0 || b[i - 1] == b' ' || b[i - 1] == b'\t') {
            return &line[..i];
        }
    }
    line
}

fn split_flow(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let mut parts = Vec::new();
    let mut in_quote = 0u8;
    let mut start = 0;
    for i in 0..b.len() {
        let c = b[i];
        if in_quote != 0 {
            if c == in_quote {
                in_quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            in_quote = c;
        } else if c == b',' {
            parts.push(&s[start..i]);
            start = i + 1;
        }
    }
    parts.push(&s[start..]);
    parts
}

fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        if b[0] == b'"'
            && let Some(u) = gofmt::unquote_double(s)
        {
            return u;
        }
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

/// Splits a lens file into its frontmatter and its body.
pub(crate) fn split_frontmatter<'a>(
    path: &str,
    text: &'a str,
) -> Result<(&'a str, &'a str), String> {
    let Some(rest) = text.strip_prefix("---\n") else {
        return Err(format!("{path}: missing --- frontmatter"));
    };
    rest.split_once("\n---\n")
        .ok_or_else(|| format!("{path}: unterminated frontmatter"))
}

fn string_list(meta: &BTreeMap<String, Meta>, key: &str) -> Result<Vec<String>, String> {
    Ok(match meta.get(key) {
        None => Vec::new(),
        Some(Meta::List(v)) => v.clone(),
        Some(Meta::Str(s)) => vec![s.clone()],
    })
}

/// Lines as Go's bufio.ScanLines yields them: split at \n, one trailing \r dropped, no
/// empty line after a final newline.
fn scan_lines(text: &str) -> impl Iterator<Item = &str> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let lines = if text.is_empty() {
        None
    } else {
        Some(text.split('\n'))
    };
    lines
        .into_iter()
        .flatten()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
}

pub(crate) fn parse_lens(path: &str, text: &str, source: &str) -> Result<Lens, String> {
    let (head, body) = split_frontmatter(path, text)?;
    let meta = parse_frontmatter(head).map_err(|e| format!("{path}: {e}"))?;
    let name = match meta.get("lens") {
        Some(Meta::Str(s)) => s.clone(),
        _ => String::new(),
    };
    if name.is_empty() {
        return Err(format!("{path}: frontmatter needs lens: <name>"));
    }
    if !lens_name().is_match(&name) || RESERVED_LENS_NAMES.contains(&name.as_str()) {
        return Err(format!(
            "{path}: lens name {} must be lowercase letters, digits, - and _ (at most 64), and not core or verifier",
            quote(&name)
        ));
    }
    let mut l = Lens {
        name,
        files: vec![LensFile {
            path: path.to_string(),
            text: text.to_string(),
        }],
        source: source.to_string(),
        ..Lens::default()
    };
    l.applies = string_list(&meta, "applies").map_err(|e| format!("{path}: {e}"))?;
    l.references = string_list(&meta, "references").map_err(|e| format!("{path}: {e}"))?;
    for k in meta.keys() {
        if !matches!(k.as_str(), "lens" | "applies" | "references") {
            return Err(format!("{path}: unknown frontmatter key {}", quote(k)));
        }
    }
    for g in &l.applies {
        glob_regex(g).map_err(|e| format!("{path}: {e}"))?;
    }
    let mut seen = BTreeSet::new();
    for line in scan_lines(body) {
        if let Some((id, title)) = heading_rule(line) {
            if !seen.insert(id.to_string()) {
                return Err(format!("{path}: duplicate rule id {id}"));
            }
            l.rules.push(Rule {
                id: id.to_string(),
                title: title.to_string(),
                severity: Severity::Medium,
            });
            continue;
        }
        if let Some(c) = rule_severity().captures(line.trim())
            && let Some(current) = l.rules.last_mut()
        {
            current.severity =
                Severity::parse(&c[1]).map_err(|e| format!("{path}: rule {}: {e}", current.id))?;
        }
    }
    if l.rules.is_empty() {
        return Err(format!("{path}: no rules (### <id> — <title>)"));
    }
    Ok(l)
}

pub(crate) fn load_config(repo_root: &Path) -> Result<Config> {
    let mut cfg = Config::default();
    let path = repo_root.join(".bruh").join("review").join("config.yaml");
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cfg),
        Err(_) => read_file(&path)?,
    };
    let p = path.display();
    let meta =
        parse_frontmatter(&String::from_utf8_lossy(&data)).map_err(|e| format!("{p}: {e}"))?;
    let mut verify_set = false;
    for (k, v) in &meta {
        let s = match v {
            Meta::Str(s) => s.as_str(),
            Meta::List(_) => "",
        };
        match k.as_str() {
            "blocking" => {
                cfg.blocking = Severity::parse(s).map_err(|e| format!("{p}: blocking: {e}"))?
            }
            "verify_from" => {
                cfg.verify_from =
                    Severity::parse(s).map_err(|e| format!("{p}: verify_from: {e}"))?;
                verify_set = true;
            }
            "combine_core_below_lines" | "chunk_lines" | "replicas" => {
                let n = match s.parse::<i64>() {
                    Ok(n) if n >= 0 && (k != "replicas" || (1..=5).contains(&n)) => n,
                    _ => {
                        return Err(format!(
                            "{p}: {k} must be a non-negative integer (replicas: 1 to 5)"
                        )
                        .into());
                    }
                };
                match k.as_str() {
                    "chunk_lines" => {
                        cfg.chunk_lines = n;
                        cfg.chunk_lines_configured = true;
                    }
                    "replicas" => cfg.replicas = n,
                    _ => cfg.combine_core_below_lines = n,
                }
            }
            "lens_blocking" => {
                for entry in string_list(&meta, k).map_err(|e| format!("{p}: {e}"))? {
                    let Some((lens, sev)) = entry.split_once(['=', ':']) else {
                        return Err(format!(
                            "{p}: lens_blocking: {} must be <lens>=<severity>",
                            quote(&entry)
                        )
                        .into());
                    };
                    let sev = Severity::parse(sev.trim())
                        .map_err(|e| format!("{p}: lens_blocking: {e}"))?;
                    cfg.lens_blocking.insert(lens.trim().to_string(), sev);
                }
            }
            "disable" => cfg.disable = string_list(&meta, k).map_err(|e| format!("{p}: {e}"))?,
            "ignore" => cfg.ignore = string_list(&meta, k).map_err(|e| format!("{p}: {e}"))?,
            _ => return Err(format!("{p}: unknown key {}", quote(k)).into()),
        }
    }
    if !verify_set {
        cfg.verify_from = cfg.blocking;
    }
    for g in &cfg.ignore {
        glob_regex(g).map_err(|e| format!("{p}: {e}"))?;
    }
    Ok(cfg)
}

/// The core lenses (with repository extensions folded in) and the repository lenses,
/// both sorted by name.
pub(crate) fn load_lenses(
    tooling: &Tooling,
    repo_root: &Path,
    cfg: &Config,
) -> Result<(Vec<Lens>, Vec<Lens>)> {
    let mut core = Vec::new();
    for (file, text) in CORE_LENSES {
        let path = tooling.core_lens_path(file);
        let l = parse_lens(&path, text, "core")?;
        if !l.applies.is_empty() {
            return Err(format!("{path}: a core lens always runs; remove applies").into());
        }
        core.push(l);
    }
    core.sort_by(|a, b| a.name.cmp(&b.name));
    let mut repo: Vec<Lens> = Vec::new();
    for f in repo_lens_files(repo_root) {
        let path = gofmt::path_str(&f);
        let text = String::from_utf8_lossy(&read_file(&f)?).into_owned();
        let l = parse_lens(&path, &text, "repo")?;
        if let Some(base) = core.iter_mut().find(|c| c.name == l.name) {
            if !l.applies.is_empty() {
                return Err(format!(
                    "{path}: extends core lens {}, which always runs; remove applies",
                    l.name
                )
                .into());
            }
            base.references.extend(l.references);
            base.rules.extend(l.rules);
            base.files.extend(l.files);
            continue;
        }
        if l.applies.is_empty() {
            return Err(format!("{path}: a repository lens needs applies: [globs]").into());
        }
        repo.push(l);
    }
    let disabled: BTreeSet<&str> = cfg.disable.iter().map(String::as_str).collect();
    let mut known = BTreeSet::new();
    let mut lenses = Vec::new();
    for mut l in core {
        for r in &l.rules {
            known.insert(r.id.clone());
        }
        l.rules.retain(|r| !disabled.contains(r.id.as_str()));
        if !l.rules.is_empty() {
            // a lens whose rules are all disabled has nothing to review
            lenses.push(l);
        }
    }
    for id in &cfg.disable {
        if !known.contains(id) {
            return Err(format!("config disables unknown core rule {}", quote(id)).into());
        }
    }
    Ok((lenses, repo))
}

/// `<repo>/.bruh/review/*.md`, sorted, as Go's filepath.Glob finds them.
fn repo_lens_files(repo_root: &Path) -> Vec<std::path::PathBuf> {
    let dir = repo_root.join(".bruh").join("review");
    let mut files: Vec<_> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
            .map(|e| dir.join(e.file_name()))
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    files
}

/// Compiles a path glob: ** spans directories, * and ? do not.
pub(crate) fn glob_regex(glob: &str) -> Result<Regex, String> {
    static CACHE: OnceLock<Mutex<HashMap<String, Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(re) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(glob) {
        return Ok(re.clone());
    }
    let chars: Vec<char> = glob.chars().collect();
    let mut b = String::from("^");
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '*' && chars.get(i + 1) == Some(&'*') {
            i += 1;
            if chars.get(i + 1) == Some(&'/') {
                i += 1;
                b.push_str("(?:.*/)?");
            } else {
                b.push_str(".*");
            }
        } else if c == '*' {
            b.push_str("[^/]*");
        } else if c == '?' {
            b.push_str("[^/]");
        } else {
            b.push_str(&regex::escape(&c.to_string()));
        }
        i += 1;
    }
    b.push('$');
    let re = Regex::new(&b).map_err(|e| format!("bad glob {}: {e}", quote(glob)))?;
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(glob.to_string(), re.clone());
    Ok(re)
}

/// The first glob that matches the path.
pub(crate) fn match_any<'a>(globs: &'a [String], path: &str) -> Option<&'a str> {
    globs
        .iter()
        .find(|g| glob_regex(g).is_ok_and(|re| re.is_match(path)))
        .map(String::as_str)
}

/// Every severity name, for messages.
pub(crate) fn severity_list() -> String {
    SEVERITY_NAMES.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    // The compiled-in lenses and schemas are the crate's lenses/ and schemas/ files, all of them.
    #[test]
    fn embedded_resources_are_the_skill_files() {
        let skill = Path::new(env!("CARGO_MANIFEST_DIR"));
        for (sub, files, ext) in [
            ("lenses", CORE_LENSES, ".md"),
            ("schemas", SCHEMAS, ".json"),
        ] {
            let mut on_disk: Vec<String> = std::fs::read_dir(skill.join(sub))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(ext))
                .collect();
            on_disk.sort();
            let embedded: Vec<String> = files.iter().map(|(n, _)| n.to_string()).collect();
            assert_eq!(embedded, on_disk, "{sub}");
            for (name, text) in files {
                assert_eq!(
                    &std::fs::read_to_string(skill.join(sub).join(name)).unwrap(),
                    text,
                    "{sub}/{name}"
                );
            }
        }
    }

    #[test]
    fn severity_names() {
        assert_eq!(severity_list(), "nit, low, medium, high, blocker");
        assert_eq!(Severity::parse(" High ").unwrap(), Severity::High);
        assert_eq!(
            Severity::parse("critical").unwrap_err(),
            "unknown severity \"critical\" (want one of nit, low, medium, high, blocker)"
        );
    }
}
