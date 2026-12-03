//! Run `describe` over every bash call in recorded sessions and report how it did.
//!
//! ```text
//! cargo run -p bruh-shell --example backtest --release -- [--samples N] [--misses N] [SESSION.jsonl ...]
//! ```
//!
//! With no files, reads `~/.bruh/sessions/*.jsonl`. Reports coverage (how many
//! calls are described as exploration), what they did, and samples of both the
//! described and the near misses — commands that start with a reading program
//! but were not described — for a person to judge precision and recall by eye.

use bruh_core::provider::ProviderId;
use bruh_shell::{Action, describe};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const READERS: &[&str] = &[
    "cat",
    "sed",
    "head",
    "tail",
    "nl",
    "awk",
    "rg",
    "grep",
    "ls",
    "find",
    "fd",
    "tree",
    "wc",
    "git grep",
    "git ls-files",
];

fn main() {
    let mut args = std::env::args().skip(1);
    let mut samples = 25usize;
    let mut misses = 40usize;
    let mut files = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--samples" => samples = args.next().and_then(|n| n.parse().ok()).unwrap_or(samples),
            "--misses" => misses = args.next().and_then(|n| n.parse().ok()).unwrap_or(misses),
            _ => files.push(std::path::PathBuf::from(arg)),
        }
    }
    if files.is_empty() {
        let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".bruh/sessions");
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.path().extension().is_some_and(|e| e == "jsonl") {
                files.push(entry.path());
            }
        }
        files.sort();
    }

    let mut calls = Vec::new();
    let mut results: std::collections::HashMap<String, String> = Default::default();
    for file in &files {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        if let Err(error) = import_session(&text, &mut calls, &mut results) {
            eprintln!("{}: invalid provider identity: {error}", file.display());
        }
    }

    let mut explored = 0usize;
    let mut with_cd = 0usize;
    let mut by_provider = ProviderTotals::default();
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    let mut per_call: BTreeMap<usize, usize> = BTreeMap::new();
    let mut near_misses: Vec<&str> = Vec::new();
    let mut miss_programs: BTreeMap<String, usize> = BTreeMap::new();
    let mut described: Vec<(&str, Vec<Action>)> = Vec::new();
    let mut slowest = (Duration::ZERO, "");
    let started = Instant::now();
    // Transcript rows, as the TUI draws them: a heading and up to three lines
    // of output with a "more" line before; a heading and one row per merged
    // action after.
    let (mut rows_before, mut rows_after) = (0usize, 0usize);
    let (mut explore_rows_before, mut explore_rows_after) = (0usize, 0usize);
    let (mut head_before, mut head_after, mut headings) = (0usize, 0usize, 0usize);
    for (provider, command, id) in &calls {
        let at = Instant::now();
        let shell = describe(command);
        let took = at.elapsed();
        if took > slowest.0 {
            slowest = (took, command);
        }
        let output = results.get(id).map(String::as_str).unwrap_or("");
        let total = output.lines().count();
        let before = 1 + if total == 0 {
            1
        } else {
            total.min(3) + usize::from(total > 3)
        };
        rows_before += before;
        let merged = merged_len(&shell.actions);
        let after = match merged {
            0 => before,
            1 => 1,
            n => 1 + n,
        };
        rows_after += after;
        if merged > 0 {
            explore_rows_before += before;
            explore_rows_after += after;
        }
        if let Some(cd) = &shell.cd {
            headings += 1;
            // Columns of the heading the `cd` took, and how much of the
            // command a 100-column heading showed before and after.
            head_before += command
                .trim_start()
                .len()
                .saturating_sub(shell.command.len())
                .min(100);
            let _ = cd;
            head_after += 1;
        }
        by_provider.record(provider, !shell.actions.is_empty());
        if shell.cd.is_some() {
            with_cd += 1;
        }
        if shell.actions.is_empty() {
            let first = first_program(&shell.command);
            if READERS.contains(&first.as_str()) {
                near_misses.push(command);
                *miss_programs.entry(first).or_default() += 1;
            }
            continue;
        }
        explored += 1;
        *per_call.entry(shell.actions.len().min(10)).or_default() += 1;
        for action in &shell.actions {
            *kinds
                .entry(match action {
                    Action::Read { .. } => "read",
                    Action::List { .. } => "list",
                    Action::Search { .. } => "search",
                    Action::Count { .. } => "count",
                })
                .or_default() += 1;
        }
        described.push((command, shell.actions));
    }
    let elapsed = started.elapsed();

    let total = calls.len().max(1);
    println!("{} sessions, {} bash calls", files.len(), calls.len());
    println!(
        "described as exploration: {explored} ({:.1}%)",
        100.0 * explored as f64 / total as f64
    );
    println!(
        "leading cd split off:     {with_cd} ({:.1}%)",
        100.0 * with_cd as f64 / total as f64
    );
    println!(
        "near misses (starts with a reader, not described): {} ({:.1}%)",
        near_misses.len(),
        100.0 * near_misses.len() as f64 / total as f64
    );
    println!(
        "time: {:.0} ms total, {:.1} µs per call, slowest {:.2} ms",
        elapsed.as_secs_f64() * 1000.0,
        elapsed.as_secs_f64() * 1e6 / total as f64,
        slowest.0.as_secs_f64() * 1000.0
    );
    println!(
        "transcript rows: {rows_before} -> {rows_after} ({:.0}% fewer); exploring calls alone: \
         {explore_rows_before} -> {explore_rows_after} ({:.0}% fewer)",
        100.0 * (1.0 - rows_after as f64 / rows_before.max(1) as f64),
        100.0 * (1.0 - explore_rows_after as f64 / explore_rows_before.max(1) as f64),
    );
    println!(
        "a leading cd took {:.0} of a heading's 100 columns, on average over {} calls",
        head_before as f64 / headings.max(1) as f64,
        head_after,
    );
    print!("{}", by_provider.render());
    println!("\nactions: {kinds:?}");
    println!("actions per exploring call: {per_call:?}");
    println!("\nnear misses by first program:");
    let mut programs: Vec<_> = miss_programs.into_iter().collect();
    programs.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (program, n) in programs {
        println!("  {program:12} {n}");
    }

    println!("\n=== sample of described commands ===");
    for (command, actions) in pick(&described, samples, |(c, _)| c) {
        println!("\n$ {}", clip(command));
        for action in actions {
            println!("    {action:?}");
        }
    }
    println!("\n=== sample of near misses ===");
    let short: Vec<&str> = near_misses
        .iter()
        .copied()
        .filter(|c| c.len() < 160 && !c.contains("<<"))
        .collect();
    for command in pick(&short, misses, |c| c) {
        println!("\n$ {}", clip(command));
    }
}

fn import_session(
    text: &str,
    calls: &mut Vec<(ProviderId, String, String)>,
    results: &mut std::collections::HashMap<String, String>,
) -> serde_json::Result<()> {
    let mut provider = None;
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(meta) = value.get("meta") {
            provider = Some(serde_json::from_value::<ProviderId>(
                meta["provider"].clone(),
            )?);
            continue;
        }
        let items = match value["kind"].as_str() {
            Some("batch") => value["data"].as_array().cloned().unwrap_or_default(),
            _ => vec![value],
        };
        for item in items {
            let data = &item["data"];
            if data["type"] == "tool_result" {
                if let (Some(id), Some(output)) = (data["id"].as_str(), data["output"].as_str()) {
                    results.insert(id.to_string(), output.to_string());
                }
                continue;
            }
            if data["type"] != "tool_call" || data["name"] != "bash" {
                continue;
            }
            let args = match &data["args"] {
                serde_json::Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
                other => other.clone(),
            };
            if let (Some(provider), Some(command)) = (&provider, args["command"].as_str()) {
                let id = data["id"].as_str().unwrap_or_default().to_string();
                calls.push((provider.clone(), command.to_string(), id));
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct ProviderTotals(BTreeMap<ProviderId, (usize, usize)>);

impl ProviderTotals {
    fn record(&mut self, provider: &ProviderId, explored: bool) {
        let entry = self.0.entry(provider.clone()).or_default();
        entry.0 += 1;
        entry.1 += usize::from(explored);
    }

    fn render(&self) -> String {
        let mut output = "\nby provider (explored / calls):\n".to_string();
        for (provider, (calls, explored)) in &self.0 {
            let provider = provider.to_string();
            output.push_str(&format!(
                "  {provider:22} {explored:6} / {calls:6} = {:.0}%\n",
                100.0 * *explored as f64 / (*calls).max(1) as f64
            ));
        }
        output
    }
}

/// How many rows the TUI draws for these actions once neighbouring reads of
/// one file and searches for one pattern are merged.
fn merged_len(actions: &[Action]) -> usize {
    let mut n = 0;
    let mut last: Option<&Action> = None;
    for action in actions {
        let same = match (last, action) {
            (
                Some(Action::Read {
                    path: a,
                    lines: Some(_),
                }),
                Action::Read {
                    path: b,
                    lines: Some(_),
                },
            ) => a == b,
            (
                Some(Action::Search {
                    pattern: a,
                    glob: g,
                    paths: p,
                }),
                Action::Search {
                    pattern: b,
                    glob: h,
                    paths: q,
                },
            ) => a == b && g == h && !p.is_empty() && !q.is_empty(),
            _ => false,
        };
        if !same {
            n += 1;
        }
        last = Some(action);
    }
    n
}

/// A deterministic spread across the list, so reruns compare like with like.
fn pick<T>(items: &[T], n: usize, key: impl Fn(&T) -> &str) -> Vec<&T> {
    let mut keyed: Vec<(u64, &T)> = items.iter().map(|i| (fnv(key(i)), i)).collect();
    keyed.sort_by_key(|(h, _)| *h);
    keyed.into_iter().take(n).map(|(_, i)| i).collect()
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    })
}

fn first_program(command: &str) -> String {
    let words: Vec<&str> = command.split_whitespace().collect();
    match words.as_slice() {
        ["git", sub, ..] => format!("git {sub}"),
        [first, ..] => first.rsplit('/').next().unwrap_or(first).to_string(),
        [] => String::new(),
    }
}

fn clip(command: &str) -> String {
    let flat = command.replace('\n', "⏎ ");
    if flat.chars().count() > 400 {
        let cut: String = flat.chars().take(400).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

#[cfg(test)]
#[path = "backtest/tests.rs"]
mod tests;
