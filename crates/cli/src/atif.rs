//! The journal as an ATIF trajectory (docs/specs/session.md, "Trajectory
//! export (ATIF)"): `bruh session atif <journal> [--out <path>]`.
//!
//! Offline and read-only: it replays the journal file, and the agents' journals
//! beside it, and touches nothing else.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use bruh_core::item::{MessageOrigin, Role};
use bruh_core::session::{ExecutionTrace, Loaded, SessionRecord};
use bruh_core::tool::ExecutionCall;
use bruh_core::{Item, Usage};
use serde_json::{Map, Value, json};

pub(crate) const SCHEMA_VERSION: &str = "ATIF-v1.7";

/// The root journal and every agent it created, as one trajectory.
pub(crate) fn export(journal: &Path) -> Result<Value> {
    let loaded = bruh_session_store::load(journal)
        .with_context(|| format!("replay {}", journal.display()))?;
    let session_id = journal
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "session".into());
    let mut root = trajectory(&loaded);
    root.insert("session_id".into(), json!(session_id));
    let subagents = subagents(journal, &session_id);
    if !subagents.is_empty() {
        root.insert("subagent_trajectories".into(), Value::Array(subagents));
    }
    Ok(Value::Object(root))
}

/// `bruh session atif`: the trajectory of `journal` to `out`, or to `stdout`
/// without one.
pub(crate) fn emit(
    journal: &Path,
    out: Option<&Path>,
    stdout: &mut dyn std::io::Write,
) -> Result<()> {
    let trajectory = export(journal)?;
    match out {
        Some(out) => write(out, &trajectory),
        None => {
            serde_json::to_writer_pretty(&mut *stdout, &trajectory)?;
            stdout.write_all(b"\n")?;
            Ok(())
        }
    }
}

/// Write `value` to `out` through a temporary file beside it.
pub(crate) fn write(out: &Path, value: &Value) -> Result<()> {
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("create a temporary file in {}", dir.display()))?;
    serde_json::to_writer_pretty(&mut tmp, value)?;
    use std::io::Write as _;
    tmp.write_all(b"\n")?;
    tmp.persist(out)
        .with_context(|| format!("write {}", out.display()))?;
    Ok(())
}

fn subagents(journal: &Path, session_id: &str) -> Vec<Value> {
    let dir = bruh_agents::agents_dir(journal);
    let specs = match bruh_agents::read_manifest(&dir) {
        Ok(specs) => specs,
        Err(error) => {
            eprintln!("bruh session atif: {error:#}; agents left out");
            return Vec::new();
        }
    };
    let mut specs = specs;
    specs.sort_by_key(|spec| spec.created);
    let mut out = Vec::new();
    for spec in specs {
        // The manifest records the path the run used; the file is looked up
        // by name in this directory, so a copied logs directory exports too.
        let Some(file) = spec.journal.as_deref().and_then(Path::file_name) else {
            continue;
        };
        let path: PathBuf = dir.join(file);
        let loaded = match bruh_session_store::load(&path) {
            Ok(loaded) => loaded,
            Err(error) => {
                eprintln!(
                    "bruh session atif: agent {}: {}: {error:#}; left out",
                    spec.name,
                    path.display()
                );
                continue;
            }
        };
        let mut sub = trajectory(&loaded);
        sub.insert("session_id".into(), json!(session_id));
        sub.insert(
            "trajectory_id".into(),
            json!(format!("{}-{}", spec.name, spec.created)),
        );
        sub.insert(
            "extra".into(),
            json!({"name": spec.name, "parent": spec.parent, "created": spec.created}),
        );
        out.push(Value::Object(sub));
    }
    out
}

#[derive(Default)]
struct Totals {
    prompt: u64,
    completion: u64,
    cached: u64,
    cache_write: u64,
    reasoning: u64,
    elapsed_ms: u64,
    auxiliary_calls: u64,
    auxiliary_prompt: u64,
    auxiliary_completion: u64,
}

/// One agent step still collecting a round trip. Its step is already in
/// place (at `index`), so results of its calls can attach before it closes.
struct Pending {
    index: usize,
    text: Vec<String>,
    reasoning: Vec<String>,
    calls: Vec<Value>,
}

fn open<'a>(
    pending: &'a mut Option<Pending>,
    steps: &mut Vec<Map<String, Value>>,
) -> &'a mut Pending {
    pending.get_or_insert_with(|| {
        steps.push(Map::new());
        Pending {
            index: steps.len() - 1,
            text: Vec::new(),
            reasoning: Vec::new(),
            calls: Vec::new(),
        }
    })
}

/// Fill in the pending round trip's agent step; returns its index.
fn close(steps: &mut [Map<String, Value>], pending: Pending, model: &str) -> usize {
    let step = &mut steps[pending.index];
    let observation = step.remove("observation");
    step.insert("source".into(), json!("agent"));
    step.insert("model_name".into(), json!(model));
    let text: Vec<&str> = pending
        .text
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty())
        .collect();
    step.insert("message".into(), json!(text.join("\n\n")));
    let reasoning: Vec<&str> = pending
        .reasoning
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty())
        .collect();
    if !reasoning.is_empty() {
        step.insert("reasoning_content".into(), json!(reasoning.join("\n\n")));
    }
    if !pending.calls.is_empty() {
        step.insert("tool_calls".into(), Value::Array(pending.calls));
    }
    if let Some(observation) = observation {
        step.insert("observation".into(), observation);
    }
    step.insert("llm_call_count".into(), json!(1));
    pending.index
}

/// One journal's trajectory, without `session_id` or subagents.
fn trajectory(loaded: &Loaded) -> Map<String, Value> {
    let model = loaded.meta.model.clone();
    // Execution records pair with results in journal order, never by id
    // alone: a provider may reuse a call id in a later round trip. The core
    // writes a result, then its execution record, and a script that runs
    // across agent boundaries (background, or yielded) writes one cumulative
    // snapshot per boundary after its receipt: each supersedes the one before
    // on the latest result of its id. A record before any result of its id
    // waits for that result; the latest such record wins.
    // call id -> (step, result) of its latest result
    let mut latest: HashMap<String, (usize, usize)> = HashMap::new();
    let mut early: HashMap<&str, &ExecutionTrace> = HashMap::new();

    let mut steps: Vec<Map<String, Value>> = Vec::new();
    let mut pending: Option<Pending> = None;
    // call id -> index of the step that made it
    let mut owner: HashMap<String, usize> = HashMap::new();
    let mut totals = Totals::default();

    for record in &loaded.records {
        match record {
            SessionRecord::Item(item) => match item {
                Item::Message {
                    role: Role::User,
                    text,
                    origin,
                    ..
                } => {
                    if let Some(p) = pending.take() {
                        close(&mut steps, p, &model);
                    }
                    let mut step = Map::new();
                    match origin {
                        Some(MessageOrigin::Runtime) | Some(MessageOrigin::Compaction) => {
                            step.insert("source".into(), json!("system"));
                        }
                        Some(MessageOrigin::Agent) => {
                            step.insert("source".into(), json!("user"));
                            step.insert("extra".into(), json!({"origin": "agent"}));
                        }
                        None => {
                            step.insert("source".into(), json!("user"));
                        }
                    }
                    step.insert("message".into(), json!(text));
                    steps.push(step);
                }
                Item::Message { text, .. } => {
                    open(&mut pending, &mut steps).text.push(text.clone())
                }
                Item::Reasoning { text, .. } => {
                    open(&mut pending, &mut steps).reasoning.push(text.clone())
                }
                Item::ToolCall { id, name, args, .. } => {
                    let p = open(&mut pending, &mut steps);
                    owner.insert(id.clone(), p.index);
                    p.calls.push(json!({
                        "tool_call_id": id,
                        "function_name": name,
                        "arguments": arguments(args),
                    }));
                }
                Item::ToolResult {
                    id,
                    output,
                    elapsed,
                    is_error,
                    synthetic,
                    ..
                } => {
                    let Some(&index) = owner.get(id) else {
                        continue;
                    };
                    let mut extra = Map::new();
                    extra.insert("is_error".into(), json!(is_error));
                    if let Some(elapsed) = elapsed {
                        extra.insert("elapsed_ms".into(), json!(elapsed.as_millis() as u64));
                    }
                    if let Some(synthetic) = synthetic {
                        extra.insert(
                            "synthetic".into(),
                            serde_json::to_value(synthetic).unwrap_or(Value::Null),
                        );
                    }
                    let mut result =
                        json!({"source_call_id": id, "content": output, "extra": extra});
                    if let Some(trace) = early.remove(id.as_str()) {
                        attach(&mut result, trace);
                    }
                    let observation = steps[index]
                        .entry("observation")
                        .or_insert_with(|| json!({"results": []}));
                    if let Some(results) = observation["results"].as_array_mut() {
                        results.push(result);
                        latest.insert(id.clone(), (index, results.len() - 1));
                    }
                }
            },
            SessionRecord::Usage(sample) => {
                open(&mut pending, &mut steps);
                let index = close(&mut steps, pending.take().expect("opened"), &model);
                let usage: &Usage = &sample.usage;
                let mut extra = Map::new();
                extra.insert("cache_write".into(), json!(usage.cache_write));
                extra.insert("reasoning".into(), json!(usage.reasoning));
                if let Some(elapsed) = sample.elapsed {
                    extra.insert("elapsed_ms".into(), json!(elapsed.as_millis() as u64));
                    totals.elapsed_ms += elapsed.as_millis() as u64;
                }
                if let Some(ttft) = sample.ttft {
                    extra.insert("ttft_ms".into(), json!(ttft.as_millis() as u64));
                }
                steps[index].insert(
                    "metrics".into(),
                    json!({
                        "prompt_tokens": usage.input,
                        "completion_tokens": usage.output,
                        "cached_tokens": usage.cached_input,
                        "extra": extra,
                    }),
                );
                totals.prompt += usage.input;
                totals.completion += usage.output;
                totals.cached += usage.cached_input;
                totals.cache_write += usage.cache_write;
                totals.reasoning += usage.reasoning;
            }
            SessionRecord::AuxiliaryUsage(sample) => {
                totals.auxiliary_calls += 1;
                totals.auxiliary_prompt += sample.usage.input;
                totals.auxiliary_completion += sample.usage.output;
            }
            SessionRecord::Compacted(items) => {
                if let Some(p) = pending.take() {
                    close(&mut steps, p, &model);
                }
                let summary = items.iter().find_map(|item| match item {
                    Item::Message {
                        text,
                        origin: Some(MessageOrigin::Compaction),
                        ..
                    } => Some(text.clone()),
                    _ => None,
                });
                let mut step = Map::new();
                step.insert("source".into(), json!("system"));
                step.insert(
                    "message".into(),
                    json!(summary.unwrap_or_else(|| "context compacted".into())),
                );
                step.insert(
                    "extra".into(),
                    json!({"compaction": true, "items_kept": items.len()}),
                );
                steps.push(step);
            }
            SessionRecord::Execution(trace) => match latest.get(&trace.call_id) {
                Some(&(step, at)) => attach(&mut steps[step]["observation"]["results"][at], trace),
                None => {
                    early.insert(&trace.call_id, trace);
                }
            },
            SessionRecord::Plugin(_) | SessionRecord::Auxiliary(_) | SessionRecord::Durable(_) => {}
        }
    }
    if let Some(p) = pending.take() {
        close(&mut steps, p, &model);
    }
    if steps.is_empty() {
        // ATIF requires one step; an empty journal still says what it was.
        let mut step = Map::new();
        step.insert("source".into(), json!("system"));
        step.insert("message".into(), json!("empty session"));
        steps.push(step);
    }
    for (i, step) in steps.iter_mut().enumerate() {
        step.insert("step_id".into(), json!(i + 1));
    }

    let mut out = Map::new();
    out.insert("schema_version".into(), json!(SCHEMA_VERSION));
    out.insert(
        "agent".into(),
        json!({
            "name": "bruh",
            "version": env!("CARGO_PKG_VERSION"),
            "model_name": model,
            "extra": {"provider": loaded.meta.provider.to_string()},
        }),
    );
    let total_steps = steps.len();
    out.insert(
        "steps".into(),
        Value::Array(steps.into_iter().map(Value::Object).collect()),
    );
    out.insert(
        "final_metrics".into(),
        json!({
            "total_prompt_tokens": totals.prompt,
            "total_completion_tokens": totals.completion,
            "total_cached_tokens": totals.cached,
            "total_steps": total_steps,
            "extra": {
                "total_cache_write_tokens": totals.cache_write,
                "total_reasoning_tokens": totals.reasoning,
                "total_model_elapsed_ms": totals.elapsed_ms,
                "auxiliary_calls": totals.auxiliary_calls,
                "auxiliary_prompt_tokens": totals.auxiliary_prompt,
                "auxiliary_completion_tokens": totals.auxiliary_completion,
            },
        }),
    );
    out
}

/// A tool call's argument string as an ATIF arguments object.
fn arguments(args: &str) -> Value {
    match serde_json::from_str::<Value>(args) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(other) => json!({"value": other}),
        Err(_) => json!({"raw": args}),
    }
}

/// A call's execution record onto its result: the nested calls and how many
/// more were only counted. Replaces what an earlier snapshot attached.
fn attach(result: &mut Value, trace: &ExecutionTrace) {
    let Some(extra) = result.get_mut("extra").and_then(Value::as_object_mut) else {
        return;
    };
    extra.remove("nested_calls");
    extra.remove("omitted_calls");
    if !trace.calls.is_empty() {
        extra.insert(
            "nested_calls".into(),
            Value::Array(trace.calls.iter().map(nested_call).collect()),
        );
    }
    if trace.omitted.calls > 0 {
        extra.insert("omitted_calls".into(), json!(trace.omitted.calls));
    }
}

fn nested_call(call: &ExecutionCall) -> Value {
    let mut out = json!({
        "name": call.name,
        "arguments": arguments(&call.arguments),
        "result": call.result,
        "is_error": call.is_error,
    });
    if let Some(ms) = call.elapsed_ms {
        out["elapsed_ms"] = json!(ms);
    }
    out
}

#[cfg(test)]
#[path = "atif_tests.rs"]
mod tests;
