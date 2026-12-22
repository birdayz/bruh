//! Old, large tool results are replaced in the request by a one-line stub that
//! names a file holding the full text (`tools.results.stub`, see
//! `docs/specs/context.md`).
//!
//! A pure request-assembly transform: history and the journal keep every
//! result whole; only the copy sent to the provider is shortened. Which results
//! are stubbed is a function of the history and the policy alone, so the same
//! history always yields the same request, on resume as before it, and a cached
//! prompt prefix changes only on the step where a batch of stubs is applied.

use std::path::{Path, PathBuf};

use crate::item::{Item, Role};

/// Bytes of result text counted as one token when deciding whether a batch is
/// worth a cache rewrite. An estimate; the provider never sees it.
pub const BYTES_PER_TOKEN: usize = 4;

/// The longest first line a stub quotes, in characters.
const FIRST_LINE_CHARS: usize = 120;

/// When old results become stubs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StubPolicy {
    /// A result is old once this many later model responses have seen it.
    pub after_steps: usize,
    /// Only results of at least this many bytes are stubbed.
    pub min_bytes: usize,
    /// Old, large results are stubbed together, and only once their estimated
    /// size reaches this many tokens, so the prompt cache is invalidated
    /// rarely and each invalidation saves at least this much.
    pub batch_tokens: usize,
}

impl Default for StubPolicy {
    fn default() -> Self {
        Self {
            after_steps: 10,
            min_bytes: 4096,
            batch_tokens: 20_000,
        }
    }
}

/// What stubbing removed from one request, for the usage journal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stubbed {
    /// Results sent as stubs.
    pub results: u64,
    /// The size of those results as history holds them.
    pub bytes: u64,
}

impl Stubbed {
    pub fn is_empty(&self) -> bool {
        self.results == 0
    }
}

/// Indices into `items` of the results the next request sends as stubs.
///
/// Replays every request this history was sent in, one before each model
/// response it holds and the next one: at each, the results that are old and
/// large and not yet stubbed form a candidate batch, applied when it reaches
/// `batch_tokens`. A stubbed result stays stubbed. Results carrying images
/// are never stubbed: a file cannot hold what the model was shown.
pub fn select(items: &[Item], policy: &StubPolicy) -> Vec<usize> {
    // Where each model response starts: a model item after anything else.
    let mut responses = Vec::new();
    let mut in_response = false;
    for (index, item) in items.iter().enumerate() {
        let from_model = matches!(
            item,
            Item::Reasoning { .. }
                | Item::ToolCall { .. }
                | Item::Message {
                    role: Role::Assistant,
                    ..
                }
        );
        if from_model && !in_response {
            responses.push(index);
        }
        in_response = from_model;
    }
    let mut candidates: Vec<(usize, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            Item::ToolResult { output, images, .. }
                if images.is_empty() && output.len() >= policy.min_bytes.max(1) =>
            {
                Some((index, output.len()))
            }
            _ => None,
        })
        .collect();
    let mut stubbed = Vec::new();
    let ends = responses.iter().copied().chain([items.len()]);
    for end in ends {
        // Responses that followed a result, among those sent before `end`.
        let before_end = responses.partition_point(|&r| r < end);
        let seen_by =
            |index: usize| before_end.saturating_sub(responses.partition_point(|&r| r <= index));
        let old: Vec<(usize, usize)> = candidates
            .iter()
            .copied()
            .filter(|&(index, _)| index < end && seen_by(index) >= policy.after_steps)
            .collect();
        let bytes: usize = old.iter().map(|&(_, bytes)| bytes).sum();
        if old.is_empty() || bytes / BYTES_PER_TOKEN < policy.batch_tokens {
            continue;
        }
        candidates.retain(|candidate| !old.contains(candidate));
        stubbed.extend(old.into_iter().map(|(index, _)| index));
    }
    stubbed.sort_unstable();
    stubbed
}

/// Replace the results [`select`] picks with stubs, saving each full text in
/// `dir` first. A result whose file cannot be written stays whole. Blocking
/// file I/O: async callers use `spawn_blocking`.
pub fn apply(items: &mut [Item], policy: &StubPolicy, dir: &Path) -> Stubbed {
    let mut stubbed = Stubbed::default();
    for index in select(items, policy) {
        let Item::ToolResult { id, output, .. } = &mut items[index] else {
            continue;
        };
        let Ok(path) = save(id, output, dir) else {
            continue;
        };
        stubbed.results += 1;
        stubbed.bytes += output.len() as u64;
        *output = stub(output, &path);
    }
    stubbed
}

/// The one line a stubbed result becomes: its size, its first line, and where
/// the whole of it is.
pub fn stub(output: &str, path: &Path) -> String {
    let lines = output.lines().count();
    let first = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut quoted: String = first
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(FIRST_LINE_CHARS)
        .collect();
    if first.chars().count() > FIRST_LINE_CHARS {
        quoted.push('…');
    }
    format!(
        "[older tool result omitted to save context: {} bytes, {lines} lines, first line: {quoted:?}; full text in {}]",
        output.len(),
        path.display()
    )
}

/// The file holding a stubbed result: named by the call and the text, so the
/// same result always names the same file and is written once.
fn save(id: &str, output: &str, dir: &Path) -> std::io::Result<PathBuf> {
    let name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let path = dir.join(format!("bruh-result-{name}-{:016x}.txt", fnv1a(output)));
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return Ok(path);
    }
    // A private temporary file, then a rename that never replaces another
    // writer's: the content for one name is always the same.
    let mut file = tempfile::Builder::new()
        .prefix("bruh-result-")
        .tempfile_in(dir)?;
    std::io::Write::write_all(&mut file, output.as_bytes())?;
    match file.persist_noclobber(&path) {
        Ok(_) => Ok(path),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(path),
        Err(error) => Err(error.error),
    }
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests;
