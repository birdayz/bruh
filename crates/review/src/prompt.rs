//! The reviewer and verifier prompts: each a whole task, "Read `<prompt>` and follow it."

use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;

use crate::gofmt::{join, quote};
use crate::lens::{Lens, Rule, heading_rule, split_frontmatter};
use crate::model::{Assignment, Finding, RecheckThread, Report, Run, Target, short};
use crate::target::{FileChange, diff_command};
use crate::{Tooling, shell_quote};

/// Warns that file names are untrusted input to a shell.
const QUOTE_PATHS: &str =
    "File names come from the change: put every path in a command in single quotes.";

/// Tells a reviewer how to read a file as reviewed: the checkout may be elsewhere.
fn reading_instructions(t: &Target) -> String {
    if t.kind == "worktree" {
        return format!(
            "The working tree is what you review: read files directly, and grep with `git grep -n <pattern>` or `rg`. {QUOTE_PATHS}"
        );
    }
    let h = &t.head;
    format!(
        "The checkout may be at another commit. Read files as reviewed with `git show '{h}:<path>'`, \
         search them with `git grep -n <pattern> {h}`, and list them with `git ls-tree -r --name-only {h}`. \
         Do not trust the files on disk. {QUOTE_PATHS}"
    )
}

const HOW_TO_REVIEW: &str =
    "- Read the whole diff for your scope first, then the code around it. When a rule is about
  behaviour, follow the change to its callers and callees, including code outside the diff.
- Read narrowly. Everything you read stays in your context and is paid for again on every
  later step. Find code with `git grep -n`, then show only the lines you need (a function,
  or about 40 lines around a hit), not whole files or long ranges. Put independent commands
  in one call, and do not read again what you already have.
- Many defects are outside the changed lines: callers that relied on the old behaviour,
  and comments, tests and docs elsewhere that still describe it. Your scope is the change,
  not only its hunks; a finding may point at any file in the reviewed version.
- Report only defects this change introduces: wrong in the reviewed version and not wrong
  the same way at the base. Before you write a finding, look at the base (named under The change)
  for the same failure. A defect is introduced when the change creates it, or makes an
  existing one reachable from a path the change adds; a new instance in new code counts.
  A limitation of an existing mechanism that the change merely uses is not introduced, nor is
  an old defect in code the change touches or would be a natural place to fix. Those are not
  findings, at any severity: do not ask a change to fix what it did not break. You may name
  one in your summary in a sentence.
- When a rule fires, sweep your whole scope for every other instance of it before you
  write the result: one finding per instance (or one naming every location, when they share
  a cause), all in this round. A later review should not find more of what this one saw.
- Every finding needs evidence you actually read: file:line in the reviewed code, and in a
  reference when a rule names one. If you could not confirm something, say so in the body
  and lower the severity; do not guess.
- Weigh every finding: how likely it is, what it costs when it happens, and what fixing it
  costs. Report what a careful maintainer would want fixed before merging: real bugs on
  paths people use, data loss, security holes, broken compatibility. Do not report
  theoretical interleavings, unlikely input or polish whose fix outweighs the gain. A
  finding whose only fix adds a new concept (a layer, state machine, protocol, persisted
  marker or format, cross-cutting mechanism) for a marginal or rare benefit is low at most:
  say the trade-off and suggest documenting the limitation instead.
- Suggest the smallest fix that removes the failure. When no small fix exists, say so.
- Severity is the rule's default unless the concrete impact is clearly higher or lower:
  blocker (data loss or corruption, persisted or wire incompatibility, security hole),
  high (wrong behaviour on a supported path, a race, a test that does not prove the main
  claim), medium (wrong behaviour on an edge path, a fix without a regression, a false
  comment on a contract), low (maintainability, weak tests), nit (wording, style).
- No finding is a valid result. Do not pad the report.
";

const REVIEW_PROSE: &str = "\n## Writing\n\n\
- Lead with the concrete failure, its trigger and impact. Keep titles short; make summaries,
  evidence and actionable fixes compact.
- Critique the code, never the author. No abuse, praise, walkthroughs, filler hedging
  or process narration.
- State genuine uncertainty, missing evidence and failed or incomplete verification explicitly;
  never imply more certainty than the evidence supports.
- Keep all evidence needed to verify each finding: file:line, references, relevant snippets
  and links. Never drop findings, change severity or reduce coverage for brevity.
";

/// One reviewer's prompt. `out` is the run directory.
pub(crate) fn reviewer_prompt(
    out: &str,
    tooling: &Tooling,
    run: &Run,
    a: &Assignment,
    lenses: &[Lens],
    prev: Option<&Report>,
    files: &[FileChange],
) -> String {
    let mut b = String::new();
    let result = join(out, &a.result);
    b += &format!("# Code review: lens `{}`\n\n", a.name);
    b += "You are one reviewer in a code review run. Review only. Do not edit, stage, commit or push \
          anything, do not comment on GitHub, and write no file except your result file below.\n\n";

    b += "## The change\n\n";
    b += &format!(
        "- Repository: `{}`; run every command from there.\n",
        run.repo_root
    );
    b += &format!("- Target: {}.\n", run.target.describe());
    let changes: Vec<&FileChange> = files
        .iter()
        .filter(|f| f.paths().any(|p| a.scope.contains(p)))
        .collect();
    let diff_paths: Vec<String> = changes.iter().flat_map(|f| f.paths()).cloned().collect();
    b += &format!(
        "- Your diff: `{}`\n",
        diff_command(&run.target, &diff_paths)
    );
    b += &format!("- {}\n", reading_instructions(&run.target));
    b += "- Line numbers you report refer to the reviewed version of the file (the new side of the diff).\n";
    b += &base_line(&run.target);
    if !run.intent.is_empty() {
        b += &format!(
            "\nWhat the change claims to do:\n\n{}\n",
            quote_intent(&run.intent, &join(out, "run.json"))
        );
    } else {
        b += "\nNo description was given; infer the intent from the diff, and treat a change whose intent you cannot tell as a finding under the intent rules if your lens has them.\n";
    }
    if a.carry.is_empty() {
        b += &format!(
            "\nYour scope is these {} changed files. Review every one; account for each in `scope`:\n\n",
            a.scope.len()
        );
        for p in &a.scope {
            b += &format!("- `{p}`\n");
        }
    } else {
        let review: Vec<&String> = a.scope.iter().filter(|p| !a.carry.contains(p)).collect();
        let since = short(&run.delta_base);
        b += &format!(
            "\nYour scope is these {} changed files; account for each in `scope`.",
            a.scope.len()
        );
        if review.is_empty() {
            b += " All of them";
        } else {
            b += &format!(
                " Review every one of these {}, which changed since the earlier review or are new to your lens:\n\n",
                review.len()
            );
            for p in review {
                b += &format!("- `{p}`\n");
            }
            b += &format!("\nThese {}", a.carry.len());
        }
        b += &format!(
            " are unchanged since `{since}`, and the earlier review's `{}` lens covered them there. \
             Their coverage carries over: you need not review them again, so spend your effort on the delta, \
             and read them where it leads you. List each one you do not review under `scope.not_reviewed` \
             with the reason `unchanged since {since}`; it is reported as carried, not as reviewed.\n\n",
            a.lens
        );
        for p in &a.carry {
            b += &format!("- `{p}`\n");
        }
    }
    if changes.iter().any(|f| f.old_path.is_some()) {
        b += "\nReview each rename and its content delta together. The diff command includes both names, \
              even when one is ignored; account only for the scope paths above. An old name need not \
              exist in the reviewed tree; report findings at the new path.\n";
    }

    if let Some(prev) = prev {
        b += "\n## This is a re-review\n\n";
        b += &format!(
            "An earlier review covered {}. Since then: `git diff {} {} --find-renames`. \
             Review that delta in full against your rules, and re-check each earlier open finding below: \
             report it again only if it still holds.\n\n",
            short(&run.delta_base),
            run.delta_base,
            run.target.head
        );
        let mut n = 0;
        for f in earlier_findings(run, a, prev) {
            n += 1;
            b += &format!(
                "- {} [{}] `{}` {}: {}\n",
                f.id,
                f.severity,
                f.rule,
                f.location(),
                f.title
            );
        }
        if n == 0 {
            b += "- (none for this lens)\n";
        }
        let mut old = prev
            .findings
            .iter()
            .filter(|f| {
                f.status == "preexisting"
                    && a.rules.contains(&f.rule)
                    && owns_finding(run, a, &f.path)
            })
            .peekable();
        if old.peek().is_some() {
            b += "\nThe earlier review found these already on the base: not this change's, so do not report them again.\n\n";
            for f in old {
                b += &format!("- `{}` {}: {}\n", f.rule, f.location(), f.title);
            }
        }
    }

    let threads: Vec<_> = rechecked_threads(run, a).collect();
    if !threads.is_empty() {
        b += "\n## Open findings on this pull request\n\n";
        b += "Earlier reviews of this pull request left these findings open. Re-check each against \
              the reviewed code: if it still holds, report it again with the same rule, file and line; \
              if it is fixed, leave it out.\n\n";
        for t in threads {
            let at = match t.line {
                Some(l) => format!("{}:{l}", t.path),
                None if t.path.is_empty() => "(no file)".to_string(),
                None => t.path.clone(),
            };
            let sev = if t.severity.is_empty() {
                String::new()
            } else {
                format!("[{}] ", t.severity)
            };
            let title = if t.title.is_empty() {
                "(untitled)"
            } else {
                t.title.as_str()
            };
            b += &format!(
                "- {sev}`{}` {at}: {}\n",
                t.rule,
                title.replace('\u{200b}', "")
            );
        }
    }

    b += "\n## Your lens\n\n";
    b += "Apply exactly these rules. Each says what to check, how to verify a suspicion, and what is not a finding.\n\n";
    for l in lenses {
        for f in &l.files {
            let body = split_frontmatter(&f.path, &f.text)
                .map(|(_, body)| body)
                .unwrap_or_default();
            b += &format!(
                "<!-- {} -->\n{}\n",
                f.path,
                enabled_rules(body, &l.rules).trim()
            );
        }
        if !l.references.is_empty() {
            b += "\nReferences for this lens; read them where a rule needs them:\n\n";
            for r in &l.references {
                b += &format!("- {r}\n");
            }
        }
        b += "\n";
    }
    if !a.rules.is_empty() {
        b += &format!("Rule ids you may cite: {}.\n", sorted(&a.rules).join(", "));
    }

    b += "\n## How to review\n\n";
    b += HOW_TO_REVIEW;
    b += REVIEW_PROSE;

    b += "\n## Result\n\n";
    b += &format!(
        "Write one JSON object to `{result}`, following `{}`:\n\n",
        tooling.schema("lens-result.json")
    );
    b += &format!("```json\n{}\n```\n\n", lens_result_example(a, &run.target));
    b += "Every field is required; use null for `start_line` and `line` when a finding has no line, and an empty string for `path` when it has no file. \
          `scope.reviewed` plus `scope.not_reviewed` must list every file in your scope; give a reason for each file you did not review. \
          A file with nothing in it to review, such as a binary, is reviewed once you have seen that: list it under `scope.reviewed`. \
          `scope.not_reviewed` is for a file that needed review you did not give; it leaves the review incomplete.\n\n";
    b += &format!(
        "Then run `{} validate {}` and fix the file until it passes. ",
        tooling.launcher,
        shell_quote(&result)
    );
    b += "Finally reply with one line: the result path and the number of findings.\n";
    b
}

/// Ends a rule's section. A deeper heading belongs to the rule above it, as the lens parser
/// reads it.
fn section_heading() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#{1,2}[\t\n\f\r ]").unwrap())
}

/// A lens file's body without the sections of rules the config disabled: a reviewer must
/// not be told to apply a rule it may not cite.
pub(crate) fn enabled_rules(body: &str, rules: &[Rule]) -> String {
    let enabled: BTreeSet<&str> = rules.iter().map(|r| r.id.as_str()).collect();
    let mut out = Vec::new();
    let mut skip = false;
    for line in body.split('\n') {
        if let Some((id, _)) = heading_rule(line) {
            skip = !enabled.contains(id);
        } else if section_heading().is_match(line) {
            skip = false;
        }
        if !skip {
            out.push(line);
        }
    }
    out.join("\n")
}

fn lens_result_example(a: &Assignment, t: &Target) -> String {
    let rule = a.rules.first().map_or("<rule id>", String::as_str);
    let path = a.scope.first().map_or("<path>", String::as_str);
    format!(
        r#"{{
  "lens": {},
  "reviewed": {},
  "scope": {{
    "reviewed": [{}],
    "not_reviewed": []
  }},
  "summary": "Compact result: the failure and impact, or no findings.",
  "findings": [
    {{
      "rule": {},
      "severity": "high",
      "path": {},
      "start_line": 40,
      "line": 42,
      "title": "Short title naming the failure",
      "body": "Concrete failure, trigger and impact.",
      "evidence": "file:line, references and facts needed to verify the failure.",
      "fix": "One actionable correction."
    }}
  ]
}}"#,
        quote(&a.name),
        quote(&t.reviewed()),
        quote(path),
        quote(rule),
        quote(path)
    )
}

const HOW_TO_VERIFY: &str = "## How to verify

- Read the code the finding points at, and whatever else you need to settle it: callers,
  tests, references. Do not take the reviewer's evidence on trust; re-read it.
- Read narrowly: `git grep -n`, then only the lines that settle the claim. Everything you
  read is paid for again on every later step. Put independent commands in one call.
- **confirmed**: the defect is real in the reviewed code, as described or with a correction
  you state in the evidence.
- **refuted**: the claim is false. Say exactly what the reviewer got wrong (the code does
  something else, a caller already handles it, a test covers it). When the facts hold,
  the finding is confirmed even if you would weigh it differently, for example because it
  follows an existing convention or seems minor; say so in the evidence instead.
- **preexisting**: the defect is real, but the base already has it: the same failure, the
  same trigger, in code or a mechanism the change did not introduce (see the base above;
  check it before you confirm anything). Only defects the change introduces block it: a
  new instance in new code, or an old one the change newly makes reachable, is
  **confirmed**. Say in the evidence where the base shows it.
- **duplicate**: the same defect as another finding in this list; set `duplicate_of`
  to that finding's id and give that one confirmed or refuted. Keep the more severe of the
  two, or the clearer one when they are equally severe: a finding can only be a duplicate of
  one that is at least as severe and is not itself a duplicate.
- Leave a finding out only if you genuinely cannot decide; it then stays unverified.
";

/// The verifier's prompt for the findings `ids`. `out` is the run directory.
pub(crate) fn verifier_prompt(
    out: &str,
    tooling: &Tooling,
    run: &Run,
    rep: &Report,
    ids: &[String],
) -> String {
    let mut b = String::new();
    let result = join(out, "verification.json");
    b += "# Code review: verify findings\n\n";
    b += "Other reviewers reported the findings below about a change. Your job is to check each one against \
          the code and decide whether it is real. Review only. Do not edit, stage, commit or push anything, do not \
          comment on GitHub, and write no file except your result file below.\n\n";
    b += &format!(
        "- Repository: `{}`; run every command from there.\n",
        run.repo_root
    );
    b += &format!("- Target: {}.\n", run.target.describe());
    b += &format!("- The diff: `{}`\n", diff_command(&run.target, &[]));
    b += &format!("- {}\n", reading_instructions(&run.target));
    b += &base_line(&run.target);
    if !run.intent.is_empty() {
        b += &format!(
            "\nWhat the change claims to do:\n\n{}\n",
            quote_intent(&run.intent, &join(out, "run.json"))
        );
    }
    b += "\n## Findings to check\n\n";
    for f in rep.findings.iter().filter(|f| ids.contains(&f.id)) {
        b += &format!(
            "### {} — [{}] `{}` at {}\n\n{}\n\n{}\n\nEvidence given: {}\n\nSuggested fix: {}\n\n",
            f.id,
            f.severity,
            f.rule,
            f.location(),
            f.title,
            f.body,
            f.evidence,
            f.fix
        );
    }
    b += HOW_TO_VERIFY;
    b += REVIEW_PROSE;
    b += "\n## Result\n\n";
    b += &format!(
        "Write one JSON object to `{result}`, following `{}`:\n\n",
        tooling.schema("verification.json")
    );
    let example = ids.first().map_or("F1", String::as_str);
    b += &format!(
        "```json\n{{\n  \"reviewed\": {},\n  \"verdicts\": [\n    {{\"id\": {}, \"status\": \"confirmed\", \"duplicate_of\": null,\n     \"evidence\": \"Concrete facts that confirm or refute the failure, with file:line.\"}}\n  ]\n}}\n```\n\n",
        quote(&run.target.reviewed()),
        quote(example)
    );
    b += &format!(
        "Then run `{} validate {}` and fix the file until it passes. ",
        tooling.launcher,
        shell_quote(&result)
    );
    b += "Finally reply with one line: the result path and how many findings you confirmed, refuted and found already on the base.\n";
    b
}

/// Where the change started, for telling what it introduced from what was already there.
fn base_line(t: &Target) -> String {
    if t.base.is_empty() {
        return String::new();
    }
    format!(
        "- The base, before the change: `{b}`. Read a file there with `git show '{b}:<path>'` and search it with `git grep -n <pattern> {b}`.\n",
        b = t.base
    )
}

/// Quotes what the change claims. A long text is cut on a character boundary, and the
/// reader is told where the whole of it is.
pub(crate) fn quote_intent(s: &str, run_file: &str) -> String {
    const LIMIT: usize = 4000;
    let mut s = s.trim();
    let mut note = String::new();
    if s.len() > LIMIT {
        let mut cut = LIMIT;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        note = format!(
            "\n\nThat is the first {cut} of {} bytes. Read the whole text, the `intent` field of `{run_file}`, \
             before you judge what the change claims.",
            s.len()
        );
        s = &s[..cut];
    }
    s.split('\n')
        .map(|l| format!("> {l}"))
        .collect::<Vec<_>>()
        .join("\n")
        + &note
}

pub(crate) fn sorted(s: &[String]) -> Vec<String> {
    let mut c = s.to_vec();
    c.sort();
    c
}

/// The previous report's open findings reviewer `a` re-checks: under its rules, on its files.
pub(crate) fn earlier_findings<'a>(
    run: &'a Run,
    a: &'a Assignment,
    prev: &'a Report,
) -> impl Iterator<Item = &'a Finding> + 'a {
    prev.findings
        .iter()
        .filter(move |f| f.open() && a.rules.contains(&f.rule) && owns_finding(run, a, &f.path))
}

/// The pull request's open bruh threads reviewer `a` re-checks: under its rules, on its files.
pub(crate) fn rechecked_threads<'a>(
    run: &'a Run,
    a: &'a Assignment,
) -> impl Iterator<Item = &'a RecheckThread> + 'a {
    run.threads
        .iter()
        .flatten()
        .filter(move |t| a.rules.contains(&t.rule) && owns_finding(run, a, &t.path))
}

/// Sends an earlier finding to its file's reviewer. A finding on a file outside the
/// lens's scope, or on no file, goes to the lens's first reviewer.
pub(crate) fn owns_finding(run: &Run, a: &Assignment, path: &str) -> bool {
    if a.scope.iter().any(|p| p == path) {
        return true;
    }
    let same_lens = || run.reviewers.iter().filter(|o| o.lens == a.lens);
    if same_lens().any(|o| o.scope.iter().any(|p| p == path)) {
        return false;
    }
    same_lens().next().is_some_and(|o| o.name == a.name)
}

#[cfg(test)]
#[path = "tests/prompt.rs"]
mod tests;
