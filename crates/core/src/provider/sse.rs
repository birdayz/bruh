//! Incremental, bounded server-sent event framing.
//!
//! Blank lines delimit events; multiple `data:` fields join with newlines, while
//! comments and unrelated fields do not become payloads. Payloads are decoded as
//! strict UTF-8 without replacement across arbitrary chunk boundaries.

use anyhow::{Context, Result, bail};

/// Default per-event byte cap (8 MiB) covering line bytes, field names, and
/// multiline payloads between blank lines.
pub const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;

/// How the parser handles a `data: [DONE]` payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DoneSentinel {
    /// Ignore `data: [DONE]` payloads and continue reading.
    #[default]
    Ignore,
    /// Deliver `data: [DONE]` to the consumer like any other payload.
    Pass,
    /// Stop immediately upon `data: [DONE]` and mark [`Parser::is_done`].
    Stop,
}

/// Incremental, bounded SSE line/event parser.
pub struct Parser {
    line: Vec<u8>,
    data: String,
    event_bytes: usize,
    max_event_bytes: usize,
    after_cr: bool,
    first_line: bool,
    done_mode: DoneSentinel,
    done: bool,
    label: Option<&'static str>,
}

impl Default for Parser {
    fn default() -> Self {
        Self {
            line: Vec::new(),
            data: String::new(),
            event_bytes: 0,
            max_event_bytes: MAX_EVENT_BYTES,
            after_cr: false,
            first_line: true,
            done_mode: DoneSentinel::Ignore,
            done: false,
            label: None,
        }
    }
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the per-event byte cap (e.g., for larger base64 image payloads).
    pub fn with_limit(mut self, max_event_bytes: usize) -> Self {
        self.max_event_bytes = max_event_bytes;
        self
    }

    /// Configure how `data: [DONE]` events are handled.
    pub fn with_done(mut self, done_mode: DoneSentinel) -> Self {
        self.done_mode = done_mode;
        self
    }

    /// Prefix parser error messages with a caller-supplied label.
    pub fn with_label(mut self, label: &'static str) -> Self {
        self.label = Some(label);
        self
    }

    /// Whether [`DoneSentinel::Stop`] observed `data: [DONE]`.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Feed a chunk and return all completed `data:` payloads.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>> {
        let mut out = Vec::new();
        self.push_until(chunk, |payload| {
            out.push(payload);
            Ok(false)
        })?;
        Ok(out)
    }

    /// Deliver each complete event before inspecting subsequent bytes.
    ///
    /// Returns `Ok(true)` immediately if `accept` returns `Ok(true)` or when
    /// [`DoneSentinel::Stop`] sees `data: [DONE]`.
    pub fn push_until(
        &mut self,
        chunk: &[u8],
        mut accept: impl FnMut(String) -> Result<bool>,
    ) -> Result<bool> {
        for &byte in chunk {
            if self.done {
                return Ok(true);
            }
            if self.after_cr {
                self.after_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.after_cr = true;
                    if self.accept_line(&mut accept)? {
                        return Ok(true);
                    }
                }
                b'\n' => {
                    if self.accept_line(&mut accept)? {
                        return Ok(true);
                    }
                }
                _ => {
                    self.count_byte()?;
                    self.line.push(byte);
                }
            }
        }
        Ok(self.done)
    }

    /// Dispatch any complete final event at EOF without a blank line or
    /// trailing newline. Truncated UTF-8 or oversized framing still fails.
    pub fn finish(&mut self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let mut accept = |payload| {
            out.push(payload);
            Ok(false)
        };
        if !self.line.is_empty() {
            self.accept_line(&mut accept)?;
        }
        if !self.done {
            self.dispatch(&mut accept)?;
        }
        Ok(out)
    }

    fn count_byte(&mut self) -> Result<()> {
        if self.event_bytes == self.max_event_bytes {
            match self.label {
                Some(label) => bail!(
                    "{label}: SSE event exceeds {}-byte limit",
                    self.max_event_bytes
                ),
                None => bail!("SSE event exceeds {}-byte limit", self.max_event_bytes),
            }
        }
        self.event_bytes += 1;
        Ok(())
    }

    fn accept_line(&mut self, accept: &mut impl FnMut(String) -> Result<bool>) -> Result<bool> {
        let bytes = if self.first_line {
            self.first_line = false;
            self.line
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&self.line)
        } else {
            &self.line
        };
        let line = std::str::from_utf8(bytes).with_context(|| match self.label {
            Some(label) => format!("{label}: invalid UTF-8 in SSE stream"),
            None => "invalid UTF-8 in SSE stream".to_string(),
        })?;
        let blank = line.is_empty();
        if !blank {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            if field == "data" {
                self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
                self.data.push('\n');
            }
        }
        self.line.clear();
        if blank {
            self.dispatch(accept)
        } else {
            self.count_byte()?;
            Ok(false)
        }
    }

    fn dispatch(&mut self, accept: &mut impl FnMut(String) -> Result<bool>) -> Result<bool> {
        let mut data = std::mem::take(&mut self.data);
        data.pop();
        self.event_bytes = 0;
        let trimmed = data.trim();
        if trimmed == "[DONE]" {
            match self.done_mode {
                DoneSentinel::Ignore => return Ok(false),
                DoneSentinel::Stop => {
                    self.done = true;
                    return Ok(true);
                }
                DoneSentinel::Pass => {}
            }
        }
        if !trimmed.is_empty() {
            accept(data)
        } else {
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatches_at_blank_lines_and_handles_done_modes() {
        let mut ignore = Parser::new();
        assert!(ignore.push(b"data: {\"a\":1}\n").unwrap().is_empty());
        assert_eq!(ignore.push(b"\n").unwrap(), vec!["{\"a\":1}"]);
        assert_eq!(
            ignore.push(b"data:{\"a\":1}\n\n").unwrap(),
            vec!["{\"a\":1}"]
        );
        assert_eq!(ignore.push(b"data:  value \n\n").unwrap(), vec![" value "]);
        assert!(
            ignore
                .push(b"data: [DONE]\n\ndata: \n\ndata\n\n")
                .unwrap()
                .is_empty()
        );

        let mut pass = Parser::new().with_done(DoneSentinel::Pass);
        assert_eq!(pass.push(b"data: [DONE]\n\n").unwrap(), vec!["[DONE]"]);

        let mut stop = Parser::new().with_done(DoneSentinel::Stop);
        let mut seen = Vec::new();
        assert!(
            stop.push_until(b"data: x\n\ndata: [DONE]\n\ndata: \xff\n\n", |payload| {
                seen.push(payload);
                Ok(false)
            })
            .unwrap()
        );
        assert!(stop.is_done());
        assert_eq!(seen, vec!["x"]);
    }

    #[test]
    fn multiline_unicode_bom_and_every_line_ending_survive_every_chunk_boundary() {
        for newline in ["\n", "\r\n", "\r"] {
            let expected = "{\"type\":\n\"completed\",\"text\":\"héllo 🦀 世界\"}";
            let wire = format!(
                "\u{feff}event: done{newline}data: {{\"type\":{newline}data: \"completed\",\"text\":\"héllo 🦀 世界\"}}{newline}{newline}"
            );
            for split in 0..=wire.len() {
                let mut p = Parser::new();
                let mut out = p.push(&wire.as_bytes()[..split]).unwrap();
                out.extend(p.push(&wire.as_bytes()[split..]).unwrap());
                out.extend(p.finish().unwrap());
                assert_eq!(out, vec![expected], "newline {newline:?}, split {split}");
            }
        }
    }

    #[test]
    fn invalid_utf8_and_event_byte_cap_fail_with_label() {
        for wire in [
            &b"data: {\"encrypted_content\":\"\xff\"}\n\n"[..],
            &b"data: \xc3\n\n"[..],
            &b": \xff\n\n"[..],
        ] {
            let mut p = Parser::new().with_label("demo");
            let err = p.push(wire).unwrap_err();
            assert!(err.to_string().contains("demo: invalid UTF-8"), "{err}");
        }

        let mut truncated = Parser::new().with_label("demo");
        assert!(truncated.push(b"data: \xf0\x9f").unwrap().is_empty());
        let err = truncated.finish().unwrap_err();
        assert!(err.to_string().contains("demo: invalid UTF-8"), "{err}");

        let mut capped = Parser::new().with_limit(16).with_label("demo");
        assert!(capped.push(&[b'x'; 16]).unwrap().is_empty());
        let err = capped.push(b"x").unwrap_err();
        assert!(
            err.to_string()
                .contains("demo: SSE event exceeds 16-byte limit"),
            "{err}"
        );
        assert_eq!(capped.line.len(), 16);
        assert_eq!(capped.event_bytes, 16);

        let mut full = Parser::new();
        assert!(full.push(&vec![b'x'; MAX_EVENT_BYTES]).unwrap().is_empty());
        assert!(
            full.push(b"x")
                .unwrap_err()
                .to_string()
                .contains("byte limit")
        );
        assert_eq!(full.line.len(), MAX_EVENT_BYTES);
        assert_eq!(full.event_bytes, MAX_EVENT_BYTES);

        let mut multi = Parser::new();
        let half = format!("data: {}\n", "x".repeat(MAX_EVENT_BYTES / 2 - 7));
        assert!(multi.push(half.as_bytes()).unwrap().is_empty());
        assert!(multi.push(half.as_bytes()).unwrap().is_empty());
        assert_eq!(multi.event_bytes, MAX_EVENT_BYTES);
        assert!(multi.push(b"data: x\n").is_err());
        assert!(multi.line.len() + multi.data.len() <= MAX_EVENT_BYTES);
    }

    #[test]
    fn crlf_split_eof_and_budget_release_work_across_events() {
        let mut p = Parser::new();
        assert!(p.push(b"data: one\r").unwrap().is_empty());
        assert!(p.push(b"\ndata: two\r").unwrap().is_empty());
        assert_eq!(p.push(b"\n\r").unwrap(), vec!["one\ntwo"]);
        assert!(p.push(b"\n").unwrap().is_empty());
        assert!(p.finish().unwrap().is_empty());

        for suffix in ["", "\n", "\r", "\r\n"] {
            let mut p = Parser::new();
            assert!(
                p.push(format!("data: {{\"a\":1}}{suffix}").as_bytes())
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(p.finish().unwrap(), vec!["{\"a\":1}"]);
        }

        let mut p = Parser::new();
        for _ in 0..100 {
            assert_eq!(p.push(b"data: x\n\n").unwrap(), vec!["x"]);
            assert!(p.line.is_empty() && p.data.is_empty());
            assert_eq!(p.event_bytes, 0);
        }

        let mut stop = Parser::new().with_done(DoneSentinel::Stop);
        assert!(stop.push(b"data: [DONE]\n").unwrap().is_empty());
        assert!(!stop.is_done());
        assert!(stop.finish().unwrap().is_empty());
        assert!(stop.is_done());
    }
}
