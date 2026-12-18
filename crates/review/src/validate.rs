//! Strict checks of what reviewers and the verifier write: the shape their schema gives
//! (every field present and no other, null only where the schema allows it), then the
//! content (this reviewer's, of this target, pointing at real places).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::gofmt::{self, path_str, quote};
use crate::lens::severity_list;
use crate::model::{
    Assignment, LensResult, Report, Run, SEVERITY_NAMES, Severity, Verification, findings_to_verify,
};
use crate::prompt::sorted;
use crate::target::git_bytes;
use crate::{Error, Result, io_error, read_file, read_json};

/// The JSON shape of a result type, as its schema describes it.
#[derive(Debug)]
pub(crate) enum Shape {
    Object(&'static [(&'static str, Shape)]),
    Array(&'static Shape),
    Str,
    Int,
    Nullable(&'static Shape),
}

const NOT_REVIEWED: Shape = Shape::Object(&[("path", Shape::Str), ("reason", Shape::Str)]);
const RESULT_SCOPE: Shape = Shape::Object(&[
    ("reviewed", Shape::Array(&Shape::Str)),
    ("not_reviewed", Shape::Array(&NOT_REVIEWED)),
]);
const FINDING_INPUT: Shape = Shape::Object(&[
    ("rule", Shape::Str),
    ("severity", Shape::Str),
    ("path", Shape::Str),
    ("start_line", Shape::Nullable(&Shape::Int)),
    ("line", Shape::Nullable(&Shape::Int)),
    ("title", Shape::Str),
    ("body", Shape::Str),
    ("evidence", Shape::Str),
    ("fix", Shape::Str),
]);
/// [`LensResult`]: `schemas/lens-result.json`.
pub(crate) const LENS_RESULT: Shape = Shape::Object(&[
    ("lens", Shape::Str),
    ("reviewed", Shape::Str),
    ("scope", RESULT_SCOPE),
    ("summary", Shape::Str),
    ("findings", Shape::Array(&FINDING_INPUT)),
]);
const FINDING_VERDICT: Shape = Shape::Object(&[
    ("id", Shape::Str),
    ("status", Shape::Str),
    ("duplicate_of", Shape::Nullable(&Shape::Str)),
    ("evidence", Shape::Str),
]);
/// [`Verification`]: `schemas/verification.json`.
pub(crate) const VERIFICATION: Shape = Shape::Object(&[
    ("reviewed", Shape::Str),
    ("verdicts", Shape::Array(&FINDING_VERDICT)),
]);

/// Locates run.json for a file inside a run directory (or its results/).
fn find_run(file: &Path) -> Result<(PathBuf, Run)> {
    let abs = gofmt::abs(file).map_err(|e| io_error("abs", file, &e))?;
    let mut dir = abs.parent().unwrap_or(Path::new("/")).to_path_buf();
    loop {
        let path = dir.join("run.json");
        if path.exists() {
            let run =
                read_json(&path).map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
            return Ok((dir, run));
        }
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => {
                return Err(Error::from(format!(
                    "{} is not inside a run directory (no run.json above it)",
                    file.display()
                )));
            }
        }
    }
}

/// Decodes one JSON object after checking it against `shape`.
pub(crate) fn decode_strict<T: serde::de::DeserializeOwned>(
    data: &[u8],
    shape: &Shape,
) -> Result<T, Vec<String>> {
    let data = go_readable(data);
    let data = data.as_bytes();
    let mut values = serde_json::Deserializer::from_slice(data).into_iter::<Value>();
    let raw = match values.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => return Err(vec![format!("not valid JSON: {e}")]),
        None => return Err(vec!["not valid JSON: EOF".to_string()]),
    };
    // Anything but whitespace after the object is refused.
    if !String::from_utf8_lossy(&data[values.byte_offset()..])
        .trim()
        .is_empty()
    {
        return Err(vec!["trailing data after the JSON object".to_string()]);
    }
    let errs = check_shape(&raw, shape, "");
    if !errs.is_empty() {
        return Err(errs.into_iter().map(|e| format!("schema: {e}")).collect());
    }
    serde_json::from_value(raw).map_err(|e| vec![e.to_string()])
}

/// The input as Go's decoder reads it where serde_json would refuse it: invalid UTF-8 and
/// lone UTF-16 surrogate escapes become U+FFFD.
fn go_readable(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    if !text.contains("\\u") {
        return text.into_owned();
    }
    let hex = |s: &str, at: usize| -> Option<u32> {
        let h = s.get(at..at + 4)?;
        if h.bytes().all(|b| b.is_ascii_hexdigit()) {
            u32::from_str_radix(h, 16).ok()
        } else {
            None
        }
    };
    let (b, mut out, mut i, mut in_string) =
        (text.as_bytes(), String::with_capacity(text.len()), 0, false);
    while i < b.len() {
        let c = b[i];
        if !in_string {
            in_string = c == b'"';
        } else if c == b'"' {
            in_string = false;
        } else if c == b'\\' && b.get(i + 1) == Some(&b'u') {
            if let Some(v) = hex(&text, i + 2) {
                let surrogate = (0xd800..=0xdfff).contains(&v);
                let paired = (0xd800..=0xdbff).contains(&v)
                    && b.get(i + 6) == Some(&b'\\')
                    && b.get(i + 7) == Some(&b'u')
                    && hex(&text, i + 8).is_some_and(|w| (0xdc00..=0xdfff).contains(&w));
                let n = if paired { 12 } else { 6 };
                out.push_str(if surrogate && !paired {
                    "\\ufffd"
                } else {
                    &text[i..i + n]
                });
                i += n;
                continue;
            }
        } else if c == b'\\' {
            // any other escape: copied, and an escaped quote does not end the string
            out.push('\\');
            i += 1;
            if let Some(next) = text[i..].chars().next() {
                out.push(next);
                i += next.len_utf8();
            }
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Holds a JSON value to its shape: every field present and no other, null only where the
/// field is nullable, and every value of its type. Decoding alone would read a missing
/// field or null as an empty list or string.
pub(crate) fn check_shape(raw: &Value, shape: &Shape, at_path: &str) -> Vec<String> {
    let at = if at_path.is_empty() {
        "result"
    } else {
        at_path
    };
    match shape {
        Shape::Nullable(inner) => {
            if raw.is_null() {
                Vec::new()
            } else {
                check_shape(raw, inner, at_path)
            }
        }
        Shape::Object(fields) => {
            let Some(m) = raw.as_object() else {
                return vec![format!("{at}: must be an object")];
            };
            let mut errs = Vec::new();
            for (name, s) in *fields {
                let field = if at_path.is_empty() {
                    name.to_string()
                } else {
                    format!("{at_path}.{name}")
                };
                match m.get(*name) {
                    None => errs.push(format!("{at}: missing field {}", quote(name))),
                    Some(v) => errs.extend(check_shape(v, s, &field)),
                }
            }
            let known: BTreeSet<&str> = fields.iter().map(|(n, _)| *n).collect();
            let unknown: BTreeSet<&String> =
                m.keys().filter(|k| !known.contains(k.as_str())).collect();
            for k in unknown {
                errs.push(format!("{at}: unknown field {}", quote(k)));
            }
            errs
        }
        Shape::Array(item) => {
            let Some(items) = raw.as_array() else {
                return vec![format!("{at}: must be an array")];
            };
            items
                .iter()
                .enumerate()
                .flat_map(|(i, v)| check_shape(v, item, &format!("{at_path}[{i}]")))
                .collect()
        }
        Shape::Str if !raw.is_string() => vec![format!("{at}: must be a string")],
        Shape::Int if raw.as_i64().is_none() => vec![format!("{at}: must be an integer")],
        Shape::Str | Shape::Int => Vec::new(),
    }
}

/// Checks one reviewer's result.
pub(crate) fn validate_lens_result(
    data: &[u8],
    run: &Run,
    a: &Assignment,
) -> Result<LensResult, Vec<String>> {
    let res: LensResult = decode_strict(data, &LENS_RESULT)?;
    let mut errs = Vec::new();
    if res.lens != a.name {
        errs.push(format!(
            "lens is {}; this file belongs to {}",
            quote(&res.lens),
            quote(&a.name)
        ));
    }
    let reviewed = run.target.reviewed();
    if res.reviewed != reviewed {
        errs.push(format!(
            "reviewed is {}; the run reviews {}",
            quote(&res.reviewed),
            quote(&reviewed)
        ));
    }
    if res.summary.trim().is_empty() {
        errs.push("summary is empty".to_string());
    }
    let mut accounted: BTreeSet<&str> = res.scope.reviewed.iter().map(String::as_str).collect();
    for (i, nr) in res.scope.not_reviewed.iter().enumerate() {
        accounted.insert(&nr.path);
        if nr.reason.trim().is_empty() {
            errs.push(format!(
                "scope.not_reviewed[{i}] ({}): give a reason",
                nr.path
            ));
        }
    }
    let missing: Vec<&str> = a
        .scope
        .iter()
        .map(String::as_str)
        .filter(|p| !accounted.contains(p))
        .collect();
    if !missing.is_empty() {
        errs.push(format!(
            "scope: {} files in your scope are in neither scope.reviewed nor scope.not_reviewed: {}",
            missing.len(),
            missing.join(", ")
        ));
    }
    for (i, f) in res.findings.iter().enumerate() {
        let at = format!("findings[{i}]");
        if !SEVERITY_NAMES.contains(&f.severity.as_str()) {
            errs.push(format!(
                "{at}: severity {} must be one of {}",
                quote(&f.severity),
                severity_list()
            ));
        }
        if !a.rules.contains(&f.rule) {
            errs.push(format!(
                "{at}: rule {} is not one of your lens's rules ({})",
                quote(&f.rule),
                sorted(&a.rules).join(", ")
            ));
        }
        for (name, v) in [
            ("title", &f.title),
            ("body", &f.body),
            ("evidence", &f.evidence),
            ("fix", &f.fix),
        ] {
            if v.trim().is_empty() {
                errs.push(format!("{at}: {name} is empty"));
            }
        }
        if f.title.contains('\n') {
            errs.push(format!("{at}: title must be one line"));
        }
        if f.path.is_empty() && (f.line.is_some() || f.start_line.is_some()) {
            errs.push(format!("{at}: a finding without a path cannot have lines"));
        }
        if f.line.is_none() && f.start_line.is_some() {
            errs.push(format!("{at}: start_line without line"));
        }
        if f.line.is_some_and(|l| l < 1) {
            errs.push(format!("{at}: line must be >= 1"));
        }
        if let (Some(s), Some(l)) = (f.start_line, f.line)
            && (s < 1 || s > l)
        {
            errs.push(format!("{at}: start_line must be between 1 and line"));
        }
        if !f.path.is_empty() {
            match file_lines(run, &f.path) {
                None => errs.push(format!(
                    "{at}: path {} does not exist in the reviewed version",
                    f.path
                )),
                Some(n) => {
                    if let Some(l) = f.line.filter(|&l| l > n) {
                        errs.push(format!(
                            "{at}: line {l} is past the end of {} ({n} lines in the reviewed version)",
                            f.path
                        ));
                    }
                }
            }
        }
    }
    if errs.is_empty() { Ok(res) } else { Err(errs) }
}

/// Counts the lines of `path` in the reviewed version.
fn file_lines(run: &Run, path: &str) -> Option<i64> {
    let root = Path::new(&run.repo_root);
    let data = if run.target.kind == "worktree" {
        std::fs::read(gofmt::join_path(root, path)).ok()?
    } else {
        git_bytes(
            Some(root),
            &["show", &format!("{}:{path}", run.target.head)],
        )
        .ok()?
    };
    let mut n = data.iter().filter(|&&b| b == b'\n').count() as i64;
    if data.last().is_some_and(|&b| b != b'\n') {
        n += 1;
    }
    Some(n)
}

/// Checks the verifier's result against the report it verifies.
pub(crate) fn validate_verification(
    data: &[u8],
    run: &Run,
    rep: &Report,
) -> Result<Verification, Vec<String>> {
    let v: Verification = decode_strict(data, &VERIFICATION)?;
    let mut errs = Vec::new();
    let reviewed = run.target.reviewed();
    if v.reviewed != reviewed {
        errs.push(format!(
            "reviewed is {}; the run reviews {}",
            quote(&v.reviewed),
            quote(&reviewed)
        ));
    }
    let severity: BTreeMap<&str, Severity> = rep
        .findings
        .iter()
        .map(|f| (f.id.as_str(), f.severity()))
        .collect();
    let sev = |id: &str| severity.get(id).copied().unwrap_or(Severity::Nit);
    let verify: BTreeSet<String> = findings_to_verify(run, rep).into_iter().collect();
    let status: BTreeMap<&str, &str> = v
        .verdicts
        .iter()
        .map(|fv| (fv.id.as_str(), fv.status.as_str()))
        .collect();
    let mut seen = BTreeSet::new();
    for (i, fv) in v.verdicts.iter().enumerate() {
        let at = format!("verdicts[{i}] ({})", fv.id);
        if !severity.contains_key(fv.id.as_str()) {
            errs.push(format!("{at}: no such finding"));
        } else if !verify.contains(&fv.id) {
            errs.push(format!("{at}: not one of the findings to verify"));
        }
        if !seen.insert(fv.id.as_str()) {
            errs.push(format!("{at}: duplicate verdict for this finding"));
        }
        match fv.status.as_str() {
            "confirmed" | "refuted" | "preexisting" => {
                if fv.duplicate_of.is_some() {
                    errs.push(format!(
                        "{at}: duplicate_of must be null unless status is duplicate"
                    ));
                }
            }
            "duplicate" => {
                // A duplicate stops blocking, so the finding it points at must carry the
                // verdict: a finding to verify, not itself a duplicate, at least as severe.
                match fv.duplicate_of.as_deref() {
                    Some(to) if to != fv.id && verify.contains(to) => {
                        if status.get(to) == Some(&"duplicate") {
                            errs.push(format!("{at}: {to} is itself marked duplicate; point at the finding you keep"));
                        } else if sev(to) < sev(&fv.id) {
                            errs.push(format!(
                                "{at}: {to} is less severe ({}) than this finding ({}); keep the more severe one and mark {to} duplicate of {}",
                                sev(to),
                                sev(&fv.id),
                                fv.id
                            ));
                        }
                    }
                    _ => errs.push(format!(
                        "{at}: duplicate_of must name another of the findings to verify"
                    )),
                }
            }
            _ => errs.push(format!(
                "{at}: status {} must be confirmed, refuted, preexisting or duplicate",
                quote(&fv.status)
            )),
        }
        if fv.evidence.trim().is_empty() {
            errs.push(format!("{at}: evidence is empty"));
        }
    }
    if errs.is_empty() { Ok(v) } else { Err(errs) }
}

/// The outcome of [`validate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Validation {
    /// `ok: <n> findings` or `ok: <n> verdicts`.
    Valid(String),
    /// What to fix.
    Invalid(Vec<String>),
}

impl Validation {
    pub fn is_valid(&self) -> bool {
        matches!(self, Validation::Valid(_))
    }

    /// What the agent that wrote the file is told, as the Go tool's `validate` printed it.
    pub fn message(&self) -> String {
        match self {
            Validation::Valid(ok) => format!("{ok}\n"),
            Validation::Invalid(errs) => {
                let mut s = format!(
                    "invalid: {} problems; fix them and run validate again:\n",
                    errs.len()
                );
                for e in errs {
                    s += &format!("  - {e}\n");
                }
                s
            }
        }
    }
}

/// Checks a reviewer's `results/<name>.json`, or the verifier's `verification.json`, in
/// place. The run directory is the nearest one above the file.
pub fn validate(file: &Path) -> Result<Validation> {
    let data = read_file(file)?;
    let (dir, run) = find_run(file)?;
    let abs = gofmt::abs(file).map_err(|e| io_error("abs", file, &e))?;
    let rel = path_str(abs.strip_prefix(&dir).unwrap_or(&abs));
    if rel == "verification.json" {
        let rep: Report = read_json(&dir.join("report.json"))
            .map_err(|e| Error::from(format!("report.json: {e} (run merge first)")))?;
        return Ok(match validate_verification(&data, &run, &rep) {
            Ok(v) => Validation::Valid(format!("ok: {} verdicts", v.verdicts.len())),
            Err(errs) => Validation::Invalid(errs),
        });
    }
    if let Some(a) = run.reviewers.iter().find(|a| a.result == rel) {
        return Ok(match validate_lens_result(&data, &run, a) {
            Ok(res) => Validation::Valid(format!("ok: {} findings", res.findings.len())),
            Err(errs) => Validation::Invalid(errs),
        });
    }
    Err(Error::from(format!(
        "{rel} is not a result file of this run (expected results/<lens>.json or verification.json)"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    // What Go's decoder accepts, as U+FFFD: invalid UTF-8 and lone surrogate escapes.
    // Pairs, other escapes and escaped quotes stay as they are.
    #[test]
    fn go_readable_text() {
        let cases: [(&[u8], &str); 5] = [
            (br#"{"a": "x\ud83dy"}"#, r#"{"a": "x\ufffdy"}"#),
            (
                br#"{"a": "\ude00\ud83d\ude00"}"#,
                r#"{"a": "\ufffd\ud83d\ude00"}"#,
            ),
            (b"{\"a\": \"\xff\"}", "{\"a\": \"\u{fffd}\"}"),
            (
                "{\"a\": \"\\\"\\ud800\\\\ä\"}".as_bytes(),
                r#"{"a": "\"\ufffd\\ä"}"#,
            ),
            (br#"{"\ud800": 1}"#, r#"{"\ufffd": 1}"#),
        ];
        for (input, want) in cases {
            assert_eq!(
                go_readable(input),
                want,
                "{}",
                String::from_utf8_lossy(input)
            );
        }
        let v: Value = decode_strict(
            br#"{"a": "x\ud83dy"}"#,
            &Shape::Object(&[("a", Shape::Str)]),
        )
        .unwrap();
        assert_eq!(v["a"], "x\u{fffd}y");
    }
}
