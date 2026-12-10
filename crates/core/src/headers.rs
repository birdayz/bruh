//! Per-instance extra HTTP headers whose values may name the conversation.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Result, bail};
use http::{HeaderName, HeaderValue};

/// Names every provider sets itself for transport or authentication.
const RESERVED: &[&str] = &[
    "accept",
    "authorization",
    "connection",
    "content-length",
    "content-type",
    "host",
    "proxy-authorization",
    "transfer-encoding",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(String),
    ConversationId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: HeaderName,
    parts: Vec<Part>,
}

/// Validated `extra_headers` of one provider instance.
///
/// A value is literal text and `{conversation_id}`; `{{` and `}}` are braces.
/// `{conversation_id}` is the request's opaque routing id, so a header that
/// uses it is left out of a request that has none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderTemplates(Vec<Entry>);

impl HeaderTemplates {
    /// Parse once at startup. `reserved` adds the provider's own header names
    /// to the ones every provider owns; none of them may be configured.
    pub fn parse(headers: &BTreeMap<String, String>, reserved: &[&str]) -> Result<Self> {
        let mut seen = HashSet::new();
        let mut entries = Vec::with_capacity(headers.len());
        for (raw, template) in headers {
            let name = HeaderName::from_bytes(raw.as_bytes()).map_err(|_| {
                anyhow::anyhow!("extra_headers: `{raw}` is not a valid header name")
            })?;
            if RESERVED.contains(&name.as_str()) || reserved.contains(&name.as_str()) {
                bail!("extra_headers: `{raw}` is set by the provider and cannot be overridden");
            }
            if !seen.insert(name.clone()) {
                bail!("extra_headers: `{raw}` is given more than once");
            }
            let parts = parse_template(raw, template)?;
            let entry = Entry { name, parts };
            if entry.value(Some("conversation")).is_none() {
                bail!("extra_headers: `{raw}` does not render to a valid header value");
            }
            entries.push(entry);
        }
        Ok(Self(entries))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The headers to send on one request.
    pub fn render(&self, conversation_id: Option<&str>) -> Vec<(HeaderName, HeaderValue)> {
        self.0
            .iter()
            .filter_map(|entry| Some((entry.name.clone(), entry.value(conversation_id)?)))
            .collect()
    }
}

impl Entry {
    fn value(&self, conversation_id: Option<&str>) -> Option<HeaderValue> {
        let mut text = String::new();
        for part in &self.parts {
            match part {
                Part::Text(literal) => text.push_str(literal),
                Part::ConversationId => text.push_str(conversation_id?),
            }
        }
        HeaderValue::from_str(&text).ok()
    }
}

fn parse_template(header: &str, template: &str) -> Result<Vec<Part>> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                text.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                text.push('}');
            }
            '{' => {
                let mut variable = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(c) => variable.push(c),
                        None => bail!("extra_headers: `{header}` has an unclosed `{{`"),
                    }
                }
                if variable != "conversation_id" {
                    bail!(
                        "extra_headers: `{header}` uses unknown variable `{{{variable}}}`; \
                         only `{{conversation_id}}` exists"
                    );
                }
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                parts.push(Part::ConversationId);
            }
            '}' => {
                bail!("extra_headers: `{header}` has an unmatched `}}`; write `}}}}` for a brace")
            }
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        parts.push(Part::Text(text));
    }
    Ok(parts)
}

/// A loopback server for adapter tests: it answers every request with a 400 and
/// reports each request's headers, lowercased by name. A provider may make
/// catalog calls before the completion, so the last report is the completion's.
#[cfg(feature = "test-support")]
pub fn capture_request_headers() -> (
    String,
    std::sync::mpsc::Receiver<std::collections::HashMap<String, String>>,
) {
    use std::io::{BufRead, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (sent, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = std::io::BufReader::new(stream);
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut headers = std::collections::HashMap::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }
            let length = headers
                .get("content-length")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            let _ = reader.read_exact(&mut vec![0; length]);
            let _ = sent.send(headers);
            let _ = write!(
                reader.into_inner(),
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
        }
    });
    (origin, seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(pairs: &[(&str, &str)]) -> Result<HeaderTemplates> {
        let map = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        HeaderTemplates::parse(&map, &["x-api-key"])
    }

    fn rendered(templates: &HeaderTemplates, id: Option<&str>) -> Vec<(String, String)> {
        templates
            .render(id)
            .into_iter()
            .map(|(n, v)| (n.to_string(), v.to_str().unwrap().to_string()))
            .collect()
    }

    #[test]
    fn interpolates_the_conversation_id() {
        let t = parse(&[
            ("X-Session", "bruh-{conversation_id}-v1"),
            ("X-Team", "core"),
        ])
        .unwrap();
        assert_eq!(
            rendered(&t, Some("abc")),
            [
                ("x-session".into(), "bruh-abc-v1".into()),
                ("x-team".into(), "core".into())
            ]
        );
    }

    #[test]
    fn a_header_using_the_id_is_omitted_without_one() {
        let t = parse(&[("X-Session", "{conversation_id}"), ("X-Team", "core")]).unwrap();
        assert_eq!(rendered(&t, None), [("x-team".into(), "core".into())]);
    }

    #[test]
    fn doubled_braces_are_literal() {
        let t = parse(&[("X-A", "{{{conversation_id}}} {{x}}")]).unwrap();
        assert_eq!(
            rendered(&t, Some("id")),
            [("x-a".into(), "{id} {x}".into())]
        );
        assert!(rendered(&parse(&[("X-A", "{{conversation_id}}")]).unwrap(), None).len() == 1);
    }

    #[test]
    fn rejects_unknown_variables_and_stray_braces() {
        let error = parse(&[("X-A", "{session}")]).unwrap_err().to_string();
        assert!(
            error.contains("X-A") && error.contains("{session}"),
            "{error}"
        );
        for bad in ["{", "a{conversation_id", "}", "a}b", "{}"] {
            assert!(parse(&[("X-A", bad)]).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_invalid_names_and_values() {
        for name in ["", "bad name", "x:y", "é"] {
            assert!(parse(&[(name, "v")]).is_err(), "{name:?}");
        }
        for value in ["line\nbreak", "tab\u{7f}", "\u{1}"] {
            assert!(parse(&[("X-A", value)]).is_err(), "{value:?}");
        }
    }

    #[test]
    fn rejects_reserved_and_duplicate_names() {
        for name in ["Authorization", "content-type", "X-Api-Key", "Host"] {
            let error = parse(&[(name, "v")]).unwrap_err().to_string();
            assert!(error.contains(name), "{error}");
        }
        assert!(parse(&[("X-A", "1"), ("x-a", "2")]).is_err());
    }

    #[test]
    fn an_id_that_is_not_a_header_value_drops_the_header() {
        let t = parse(&[("X-A", "{conversation_id}")]).unwrap();
        assert!(t.render(Some("bad\nid")).is_empty());
    }
}
