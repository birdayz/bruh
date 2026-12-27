use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use bruh_core::tool::{Done, ResultMetadata};
use bruh_core::tools::spill::{
    MAX_SPILL_BYTES, has_spill_filename, is_trusted_spill_dir, parse_marker_path,
};
use zeroize::Zeroizing;

use crate::ResolvedField;

pub struct GuardContext<'a> {
    pub agent: &'a str,
    pub tool_name: &'a str,
    pub secrets: &'a [ResolvedField],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardVerdict {
    Allow,
    Block { reason: String },
}

#[async_trait]
pub trait SecretOutputGuard: Send + Sync {
    async fn inspect(&self, ctx: &GuardContext<'_>, output: &Done) -> GuardVerdict;
}

/// Deterministic output leak detector checking exact substring, percent-encoded,
/// JSON-escaped, Base64 (standard & URL-safe, at any offset inside a longer
/// encoded string) and Hex (lower & upper) encodings across `Done::text`,
/// `Done::value`, `Done::metadata.notes`, `Done::extras_json` and any referenced
/// spill files. Base64 and hex are also matched across line breaks and spaces.
/// Images are not inspected.
#[derive(Debug, Clone)]
pub struct DeterministicLeakGuard {
    pub min_bytes: usize,
}

impl Default for DeterministicLeakGuard {
    fn default() -> Self {
        Self { min_bytes: 6 }
    }
}

impl DeterministicLeakGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_min_bytes(mut self, min_bytes: usize) -> Self {
        self.min_bytes = min_bytes;
        self
    }

    pub async fn scrub_or_block(
        &self,
        guards: &[Arc<dyn SecretOutputGuard>],
        ctx: &GuardContext<'_>,
        _secrets: &[ResolvedField],
        done: Done,
    ) -> Done {
        if let GuardVerdict::Block { reason } = self.inspect(ctx, &done).await {
            return blocked_done(done, &reason);
        }
        scrub_or_block(guards, ctx, done).await
    }

    fn build_needles(&self, secrets: &[ResolvedField]) -> Vec<Zeroizing<String>> {
        let mut seen = HashSet::new();
        let mut needles = Vec::new();
        let mut push_needle = |s: String| {
            if !s.is_empty() && seen.insert(s.clone()) {
                needles.push(Zeroizing::new(s));
            }
        };

        for field in secrets {
            if !field.sensitive || field.value.len() < self.min_bytes {
                continue;
            }
            let raw = field.value.as_str();
            let bytes = raw.as_bytes();

            // Exact substring
            push_needle(raw.to_string());

            // Base64 (standard & URL-safe) at each of the three places the
            // secret can start inside a longer encoded string: only the
            // characters its own bytes decide, so padding, a prefix (Basic
            // auth's "user:") and a trailing newline do not matter.
            for shift in 0..3 {
                let mut shifted = Zeroizing::new(vec![0u8; shift]);
                shifted.extend_from_slice(bytes);
                let start = (shift * 8).div_ceil(6);
                let end = shifted.len() * 8 / 6;
                for engine in [
                    &base64::engine::general_purpose::STANDARD_NO_PAD,
                    &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                ] {
                    let encoded = Zeroizing::new(engine.encode(shifted.as_slice()));
                    push_needle(encoded[start..end].to_string());
                }
            }

            // Hex (lowercase & uppercase)
            push_needle(hex::encode(bytes));
            push_needle(hex::encode_upper(bytes));

            // As a JSON string holds it, with non-ASCII kept or escaped.
            if let Ok(quoted) = serde_json::to_string(raw) {
                let quoted = Zeroizing::new(quoted);
                let inner = &quoted[1..quoted.len() - 1];
                // Some writers also escape "/".
                for form in [inner.to_string(), inner.replace('/', "\\/")] {
                    push_needle(ascii_escaped(&form));
                    push_needle(form);
                }
            }

            // Percent-encoded variants (RFC 3986 and form-urlencoded, upper & lower)
            push_needle(percent_encode(bytes, false, true));
            push_needle(percent_encode(bytes, false, false));
            push_needle(percent_encode(bytes, true, true));
            push_needle(percent_encode(bytes, true, false));
        }

        needles
    }

    fn sensitive_raws<'a>(&self, secrets: &'a [ResolvedField]) -> Vec<&'a [u8]> {
        secrets
            .iter()
            .filter(|f| f.sensitive && f.value.len() >= self.min_bytes)
            .map(|f| f.value.as_bytes())
            .collect()
    }
}

const SPILL_CHUNK_BYTES: usize = 64 * 1024;
/// Bound total scanned bytes per spill file (matches bash's 64 MiB spill cap).
const MAX_SPILL_SCAN_BYTES: u64 = MAX_SPILL_BYTES as u64 + 4096;

#[async_trait]
impl SecretOutputGuard for DeterministicLeakGuard {
    async fn inspect(&self, ctx: &GuardContext<'_>, output: &Done) -> GuardVerdict {
        let needles = self.build_needles(ctx.secrets);
        if needles.is_empty() {
            return GuardVerdict::Allow;
        }
        let raws = self.sensitive_raws(ctx.secrets);

        let mut matched = text_contains_leak(&output.text, &needles, &raws);

        if !matched {
            for note in &output.metadata.notes {
                if text_contains_leak(note, &needles, &raws) {
                    matched = true;
                    break;
                }
            }
        }

        if !matched && let Ok(value) = output.code_value(false) {
            matched = json_contains_leak(&value, &needles, &raws);
        }

        if !matched {
            matched = json_contains_leak(&output.extras_json(), &needles, &raws);
        }

        // A file the tool recorded but that cannot be read back unchecked is
        // refused; one only named by a marker in the text is read if trusted.
        if !matched {
            matched = output
                .spill_files()
                .iter()
                .any(|path| spill_file_contains_leak(path, &needles, &raws) != Some(false));
        }
        if !matched && let Some(path) = extract_spill_path(&output.text) {
            matched = spill_file_contains_leak(&path, &needles, &raws) == Some(true);
        }

        if matched {
            delete_spills(output);
            return GuardVerdict::Block {
                reason: "output contained a leased secret".to_string(),
            };
        }

        GuardVerdict::Allow
    }
}

pub async fn scrub_or_block(
    guards: &[Arc<dyn SecretOutputGuard>],
    ctx: &GuardContext<'_>,
    done: Done,
) -> Done {
    for guard in guards {
        if let GuardVerdict::Block { reason } = guard.inspect(ctx, &done).await {
            return blocked_done(done, &reason);
        }
    }
    done
}

/// Every overflow file a refused result names: the tool's record, and the
/// marker in its text.
fn delete_spills(done: &Done) {
    for path in done.spill_files() {
        delete_spill_file(path);
    }
    if let Some(path) = extract_spill_path(&done.text) {
        delete_spill_file(&path);
    }
}

fn blocked_done(done: Done, reason: &str) -> Done {
    delete_spills(&done);
    let mut err = Done::err(format!(
        "tool output from `{}` was blocked ({reason}); re-run without echoing credentials, headers, or verbose dumps",
        // Note: `Done` clears images, value, and metadata by construction.
        "tool"
    ));
    err.metadata = ResultMetadata::default();
    err.elapsed = done.elapsed;
    err
}

pub async fn scrub_or_block_for_tool(
    guards: &[Arc<dyn SecretOutputGuard>],
    ctx: &GuardContext<'_>,
    done: Done,
) -> Done {
    for guard in guards {
        if let GuardVerdict::Block { reason } = guard.inspect(ctx, &done).await {
            delete_spills(&done);
            let mut err = Done::err(format!(
                "tool output from `{}` was blocked ({reason}); re-run without echoing credentials, headers, or verbose dumps",
                ctx.tool_name
            ));
            err.metadata = ResultMetadata::default();
            err.elapsed = done.elapsed;
            return err;
        }
    }
    done
}

fn text_contains_leak(haystack: &str, needles: &[Zeroizing<String>], raws: &[&[u8]]) -> bool {
    if haystack.is_empty() {
        return false;
    }
    for needle in needles {
        if haystack.contains(needle.as_str()) {
            return true;
        }
    }
    // Encodings get wrapped and spaced (`base64`, `od -tx1`): match them again
    // with the layout taken out.
    if haystack.contains(|c: char| c.is_ascii_whitespace() || c == ':') {
        let joined = Zeroizing::new(without_layout(haystack));
        if needles.iter().any(|needle| {
            survives_layout_removal(needle) && joined.contains(needle.as_str())
        }) {
            return true;
        }
    }
    // Also percent-decode the haystack (handling mixed dialects like encodeURIComponent
    // or partial encoding) and scan for raw secret byte slices.
    if haystack.contains('%') || haystack.contains('+') {
        let decoded = Zeroizing::new(percent_decode_bytes(haystack.as_bytes()));
        if bytes_contain_any(&decoded, raws) {
            return true;
        }
    }
    false
}

/// Whether a needle holds only base64 and hex alphabet characters, so that it
/// can be matched with the haystack's layout removed: every such encoding, and
/// a secret spelt in that alphabet itself.
fn survives_layout_removal(needle: &str) -> bool {
    needle
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
}

/// `text` without whitespace and `:` separators, and without the offset column
/// `od` starts its lines with.
fn without_layout(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut words = line
            .split(|c: char| c.is_ascii_whitespace() || c == ':')
            .filter(|word| !word.is_empty())
            .peekable();
        if let Some(first) = words.peek()
            && first.len() >= 7
            && first.bytes().all(|b| b.is_ascii_digit())
            && line.starts_with(first)
            && line[first.len()..].starts_with(' ')
        {
            words.next();
        }
        out.extend(words);
    }
    out
}

/// A JSON string body with what is not ASCII written as `\uXXXX`.
fn ascii_escaped(body: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(body.len());
    for c in body.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

fn bytes_contain_any(haystack: &[u8], needles: &[&[u8]]) -> bool {
    needles
        .iter()
        .any(|needle| !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == *needle))
}

fn json_contains_leak(
    value: &serde_json::Value,
    needles: &[Zeroizing<String>],
    raws: &[&[u8]],
) -> bool {
    match value {
        serde_json::Value::String(s) => text_contains_leak(s, needles, raws),
        serde_json::Value::Array(arr) => arr.iter().any(|v| json_contains_leak(v, needles, raws)),
        serde_json::Value::Object(map) => map.iter().any(|(k, v)| {
            text_contains_leak(k, needles, raws) || json_contains_leak(v, needles, raws)
        }),
        _ => false,
    }
}

fn percent_encode(bytes: &[u8], space_as_plus: bool, uppercase: bool) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
    let table = if uppercase { HEX_UPPER } else { HEX_LOWER };
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if space_as_plus && b == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(table[(b >> 4) as usize] as char);
            out.push(table[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%'
            && i + 2 < input.len()
            && let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if input[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(input[i]);
        }
        i += 1;
    }
    out
}

/// Extract and validate a trailing spill file path written by
/// `bruh_core::tools::spill::Spill` markers:
/// `[truncated: SHOWN of TOTAL bytes shown; (full output|captured prefix) saved [place ]to PATH]`
///
/// Only the trailing marker is considered, and only paths accepted by
/// `has_spill_filename` inside a trusted spill directory owned by the current
/// user are accepted so untrusted tool output cannot trick the guard into
/// reading or deleting arbitrary files.
fn extract_spill_path(text: &str) -> Option<PathBuf> {
    let candidate = parse_marker_path(text)?;
    is_trusted_spill_path(&candidate).then_some(candidate)
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX `geteuid()` takes no arguments and returns the caller's effective UID.
    unsafe { geteuid() }
}

fn is_regular_non_symlink_owned(meta: &std::fs::Metadata) -> bool {
    if !meta.is_file() || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != current_euid() || meta.permissions().mode() & 0o077 != 0 {
            return false;
        }
    }
    true
}

fn is_trusted_spill_path(path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return false;
    }
    if !has_spill_filename(path) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if !is_trusted_spill_dir(parent) {
        return false;
    }
    std::fs::symlink_metadata(path)
        .map(|m| is_regular_non_symlink_owned(&m))
        .unwrap_or(false)
}

fn open_trusted_spill_file(path: &Path) -> Option<std::fs::File> {
    if !is_trusted_spill_path(path) {
        return None;
    }
    let link_meta = std::fs::symlink_metadata(path).ok()?;
    if !is_regular_non_symlink_owned(&link_meta) {
        return None;
    }
    let file = OpenOptions::new().read(true).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !is_regular_non_symlink_owned(&meta) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != link_meta.dev() || meta.ino() != link_meta.ino() {
            return None;
        }
    }
    Some(file)
}

/// Whether the file holds a leak; `None` when it could not be read to the end.
fn spill_file_contains_leak(path: &Path, needles: &[Zeroizing<String>], raws: &[&[u8]]) -> Option<bool> {
    let mut file = open_trusted_spill_file(path)?;
    let meta = file.metadata().ok()?;
    if meta.len() > MAX_SPILL_SCAN_BYTES {
        // Fail closed on unexpectedly oversized trusted spill files without loading into memory.
        return Some(true);
    }

    let max_needle = needles.iter().map(|n| n.len()).max().unwrap_or(0);
    let max_raw = raws.iter().map(|r| r.len()).max().unwrap_or(0);
    // Spaced and wrapped forms are longer than their needle.
    let overlap = max_needle.saturating_mul(2).max(max_raw.saturating_mul(3)) + 64;
    let chunk_size = SPILL_CHUNK_BYTES.max(overlap);

    let mut window: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::with_capacity(overlap + chunk_size));
    let mut read_buf: Zeroizing<Vec<u8>> = Zeroizing::new(vec![0u8; chunk_size]);
    let mut total_read: u64 = 0;

    loop {
        let n = match file.read(&mut read_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return None,
        };
        total_read = total_read.saturating_add(n as u64);
        if total_read > MAX_SPILL_SCAN_BYTES {
            return Some(true);
        }
        window.extend_from_slice(&read_buf[..n]);

        if bytes_contain_any(&window, raws) {
            return Some(true);
        }
        let lossy = Zeroizing::new(String::from_utf8_lossy(&window).into_owned());
        if text_contains_leak(&lossy, needles, raws) {
            return Some(true);
        }

        if overlap == 0 {
            window.clear();
        } else if window.len() > overlap {
            let drain = window.len() - overlap;
            window.drain(..drain);
        }
    }

    Some(false)
}

fn delete_spill_file(path: &Path) {
    if is_trusted_spill_path(path) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::FieldKind;
    use bruh_core::item::Image;
    use bruh_core::tools::spill::Spill;
    use serde_json::json;

    fn resolved(key: &str, kind: FieldKind, value: &str) -> ResolvedField {
        ResolvedField {
            handle: format!("bruh_secret_0123456789abcdef/{key}"),
            vault: "bw".into(),
            item_id: "item-1".into(),
            item_name: "GitHub".into(),
            field_key: key.into(),
            kind,
            sensitive: kind.is_sensitive(),
            value: Zeroizing::new(value.into()),
        }
    }

    #[tokio::test]
    async fn blocks_exact_url_encoded_base64_and_hex_leaks() {
        let guard = DeterministicLeakGuard::default();
        let secret = "p@ss:w0rd! secret";
        let secrets = vec![resolved("password", FieldKind::Password, secret)];
        let ctx = GuardContext {
            agent: "root",
            tool_name: "bash",
            secrets: &secrets,
        };

        // Exact
        assert!(matches!(
            guard
                .inspect(&ctx, &Done::ok(format!("val={secret}")))
                .await,
            GuardVerdict::Block { .. }
        ));

        // URL-encoded (RFC 3986 and form-urlencoded and lowercase)
        let rfc_upper = percent_encode(secret.as_bytes(), false, true);
        let rfc_lower = percent_encode(secret.as_bytes(), false, false);
        let form_plus = percent_encode(secret.as_bytes(), true, true);
        for encoded in [rfc_upper, rfc_lower, form_plus] {
            assert!(
                matches!(
                    guard.inspect(&ctx, &Done::ok(format!("q={encoded}"))).await,
                    GuardVerdict::Block { .. }
                ),
                "failed to block percent-encoded form {encoded}"
            );
        }

        // Base64 (standard, standard no-pad, url-safe, url-safe no-pad)
        for b64 in [
            base64::engine::general_purpose::STANDARD.encode(secret.as_bytes()),
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(secret.as_bytes()),
            base64::engine::general_purpose::URL_SAFE.encode(secret.as_bytes()),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret.as_bytes()),
        ] {
            assert!(
                matches!(
                    guard.inspect(&ctx, &Done::ok(format!("auth: {b64}"))).await,
                    GuardVerdict::Block { .. }
                ),
                "failed to block base64 form {b64}"
            );
        }

        // Hex (lowercase and uppercase)
        for hx in [
            hex::encode(secret.as_bytes()),
            hex::encode_upper(secret.as_bytes()),
        ] {
            assert!(
                matches!(
                    guard.inspect(&ctx, &Done::ok(format!("hex={hx}"))).await,
                    GuardVerdict::Block { .. }
                ),
                "failed to block hex form {hx}"
            );
        }

        // Value and metadata.notes
        let with_val = Done::ok("clean text").with_value(json!({ "leaked": secret }));
        assert!(matches!(
            guard.inspect(&ctx, &with_val).await,
            GuardVerdict::Block { .. }
        ));

        let mut with_note = Done::ok("clean text");
        with_note.metadata.notes.push(format!("note: {secret}"));
        assert!(matches!(
            guard.inspect(&ctx, &with_note).await,
            GuardVerdict::Block { .. }
        ));

        // Clean output is allowed
        assert_eq!(
            guard.inspect(&ctx, &Done::ok("HTTP 200 OK")).await,
            GuardVerdict::Allow
        );
    }

    /// A result that shows `secret` only in its presentation.
    fn diffed(secret: &str) -> Done {
        let mut done = Done::ok("edited");
        done.presentation = Some(bruh_core::tool::ToolPresentation::Diff(
            bruh_core::tool::Diff {
                path: Some(secret.into()),
                added: 0,
                removed: 0,
                lines: Vec::new(),
            },
        ));
        done
    }

    /// A spaced hex dump that straddles the scan's chunks.
    #[tokio::test]
    async fn a_spaced_dump_across_spill_chunks_is_found() {
        let secret = "BENIGN-marker-value-across-chunks";
        let secrets = vec![resolved("password", FieldKind::Password, secret)];
        let ctx = GuardContext {
            agent: "a",
            tool_name: "bash",
            secrets: &secrets,
        };
        let dump: String = secret.bytes().map(|b| format!(" {b:02x}")).collect();
        let mut text = "-".repeat(SPILL_CHUNK_BYTES - dump.len() + 6);
        text.push_str(&dump);
        text.push_str(&"-".repeat(SPILL_CHUNK_BYTES));
        let spilled = Spill::BASH.cap(text, 100, &std::env::temp_dir());
        let verdict = DeterministicLeakGuard::default()
            .inspect(&ctx, &Done::ok(spilled))
            .await;
        assert_ne!(verdict, GuardVerdict::Allow);
    }

    /// Marker values only.
    #[tokio::test]
    async fn encoded_wrapped_and_attached_forms_are_blocked() {
        let secret = "BENIGN\"quoted\\mar/ker\u{e9}";
        let secrets = vec![resolved("password", FieldKind::Password, secret)];
        let ctx = GuardContext {
            agent: "a",
            tool_name: "bash",
            secrets: &secrets,
        };
        let b64 = |s: String| base64::engine::general_purpose::STANDARD.encode(s);
        let long = b64(format!("{}{secret}", "p".repeat(48)));
        let spaced: String = secret.bytes().map(|b| format!(" {b:02x}")).collect();
        let (head, tail) = spaced.split_at(16 * 3);
        let commit = bruh_core::tool::Commit {
            branch: None,
            hash: "abc1234".into(),
            subject: format!("x {secret}"),
            body: String::new(),
            author: "a".into(),
            email: String::new(),
            date: String::new(),
            files: Vec::new(),
            files_omitted: 0,
            added: 0,
            removed: 0,
        };
        for done in [
            Done::ok(format!("Basic {}", b64(format!("user:{secret}")))),
            Done::ok(b64(format!("u:{secret}"))),
            Done::ok(b64(format!("ab{secret}\n"))),
            Done::ok(format!("{}\n{}", &long[..76], &long[76..])),
            Done::ok(format!("log: {}", serde_json::to_string(secret).unwrap())),
            Done::ok(r#"log: "BENIGN\"quoted\\mar/ker\u00e9""#),
            Done::ok(r#"log: "BENIGN\"quoted\\mar\/ker\u00e9""#),
            // The secret one byte past a multiple of three.
            Done::ok(b64(format!("user{secret}"))),
            Done::ok(secret.bytes().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")),
            diffed(secret),
            Done::ok(format!("0000000{head}\n0000020{tail}\n")),
            Done::ok("(no output)").with_commits(vec![commit]),
        ] {
            let text = done.text.clone();
            let verdict = DeterministicLeakGuard::default().inspect(&ctx, &done).await;
            assert_ne!(verdict, GuardVerdict::Allow, "{text}");
        }
        let verdict = DeterministicLeakGuard::default()
            .inspect(&ctx, &Done::ok(b64("nothing to see here at all".into())))
            .await;
        assert_eq!(verdict, GuardVerdict::Allow);
    }

    #[tokio::test]
    async fn exempts_non_sensitive_username_and_short_secrets() {
        let guard = DeterministicLeakGuard::default();
        let secrets = vec![
            resolved("username", FieldKind::Username, "alice@example.com"),
            resolved("field.0.pin", FieldKind::HiddenText, "12345"), // 5 bytes < min_bytes 6
        ];
        let ctx = GuardContext {
            agent: "root",
            tool_name: "bash",
            secrets: &secrets,
        };

        let done = Done::ok("logged in as alice@example.com with pin 12345");
        assert_eq!(guard.inspect(&ctx, &done).await, GuardVerdict::Allow);
    }

    #[tokio::test]
    async fn deletes_spill_file_on_leak_and_clears_done() {
        let secret = "super_secret_token_999";
        let secrets = vec![resolved("password", FieldKind::Password, secret)];
        let ctx = GuardContext {
            agent: "root",
            tool_name: "bash",
            secrets: &secrets,
        };

        let full_output = format!("prefix-only-no-secret-here\n{}\n{secret}", "x".repeat(120));
        let capped_text = Spill::BASH.cap(full_output, 20, &std::env::temp_dir());
        assert!(!capped_text.contains(secret));

        let path = extract_spill_path(&capped_text).expect("valid spill path");
        assert!(path.exists());

        let mut done = Done::ok(capped_text).with_images(vec![Image {
            media_type: "image/png".into(),
            data: "AA==".into(),
        }]);
        done.metadata.notes.push("kept".into());

        let guard = DeterministicLeakGuard::default();
        let guards: Vec<Arc<dyn SecretOutputGuard>> = vec![Arc::new(guard.clone())];
        let scrubbed = scrub_or_block_for_tool(&guards, &ctx, done).await;

        assert!(scrubbed.is_error);
        assert!(scrubbed.images.is_empty());
        assert!(scrubbed.metadata.is_empty());
        assert!(!scrubbed.text.contains(secret));
        assert!(!path.exists(), "spill file must be deleted on leak");
    }

    #[tokio::test]
    async fn ignores_untrusted_and_non_trailing_spill_markers() {
        let victim_dir = tempfile::tempdir().unwrap();
        let victim_file = victim_dir.path().join("id_ed25519");
        std::fs::write(&victim_file, "ssh-private-key-material").unwrap();

        // Also place a non-spill filename directly in temp_dir().
        let non_spill =
            std::env::temp_dir().join(format!("not-a-bruh-spill-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&non_spill, "do-not-delete-me").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&non_spill, std::fs::Permissions::from_mode(0o600));
        }

        let secret = "reflected_secret_12345";
        let secrets = vec![resolved("password", FieldKind::Password, secret)];
        let ctx = GuardContext {
            agent: "root",
            tool_name: "bash",
            secrets: &secrets,
        };
        let guard = DeterministicLeakGuard::default();

        // Attacker reflects the secret AND fake truncated markers pointing at victim_file and non_spill.
        let crafted = format!(
            "Bearer {secret}\n\n[truncated: 1 of 2 bytes shown; full output saved to {}]\n\n[truncated: 1 of 2 bytes shown; full output saved to {}]",
            victim_file.display(),
            non_spill.display()
        );
        let verdict = guard.inspect(&ctx, &Done::ok(crafted)).await;
        assert!(matches!(verdict, GuardVerdict::Block { .. }));
        assert!(victim_file.exists(), "victim file must NOT be deleted");
        assert!(non_spill.exists(), "non-spill file must NOT be deleted");

        // Attacker tries to trigger a read of victim_file containing the secret without echoing it inline.
        let secret_victim = victim_dir.path().join("bruh-bash-decoy.txt");
        std::fs::write(&secret_victim, secret).unwrap();
        let fake_marker = format!(
            "ok\n\n[truncated: 2 of 100 bytes shown; full output saved to {}]",
            secret_victim.display()
        );
        // Even with a matching filename, it's not directly in temp_dir or a scratchpad/outputs dir
        // (unless victim_dir is 0700 under temp_dir — let's put it in a nested subdir so it's untrusted).
        let nested_dir = victim_dir.path().join("nested");
        std::fs::create_dir_all(&nested_dir).unwrap();
        let nested_file = nested_dir.join("bruh-bash-decoy.txt");
        std::fs::write(&nested_file, secret).unwrap();
        let nested_marker = format!(
            "ok\n\n[truncated: 2 of 100 bytes shown; full output saved to {}]",
            nested_file.display()
        );
        assert_eq!(
            guard.inspect(&ctx, &Done::ok(nested_marker)).await,
            GuardVerdict::Allow
        );
        assert!(nested_file.exists());
        let _ = fake_marker;
        let _ = std::fs::remove_file(&non_spill);
    }

    #[tokio::test]
    async fn streams_spill_file_across_chunk_boundary_and_scratchpad_outputs() {
        let root = tempfile::tempdir().unwrap();
        let hash = "a".repeat(64);
        let outputs = root.path().join("scratch").join(&hash).join("outputs");
        std::fs::create_dir_all(&outputs).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                root.path().join("scratch").join(&hash),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            std::fs::set_permissions(&outputs, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let secret = "boundary_secret_value_789";
        let encoded = percent_encode(secret.as_bytes(), false, true);
        let secrets = vec![resolved("password", FieldKind::Password, secret)];
        let ctx = GuardContext {
            agent: "root",
            tool_name: "bash",
            secrets: &secrets,
        };

        // Place the percent-encoded secret right across the 64 KiB chunk boundary.
        let mut full = "x".repeat(SPILL_CHUNK_BYTES - 5);
        full.push_str(&encoded);
        full.push_str(&"y".repeat(200));

        let capped_text = Spill::BASH.cap(full, 20, &outputs);
        let path = extract_spill_path(&capped_text).expect("scratchpad spill path");
        assert!(path.exists());

        let guard = DeterministicLeakGuard::default();
        let verdict = guard.inspect(&ctx, &Done::ok(capped_text)).await;
        assert!(matches!(verdict, GuardVerdict::Block { .. }));
        assert!(
            !path.exists(),
            "scratchpad spill file must be deleted on leak"
        );
    }
}
