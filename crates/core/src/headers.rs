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
    ApiKey,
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
/// uses it is left out of a request that has none. A provider with an
/// `api_key_command` also offers `{api_key}`, the command's output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderTemplates(Vec<Entry>);

impl HeaderTemplates {
    /// Parse once at startup. `reserved` adds the provider's own header names
    /// to the ones every provider owns; none of them may be configured.
    pub fn parse(headers: &BTreeMap<String, String>, reserved: &[&str]) -> Result<Self> {
        Self::parse_variables(headers, reserved, false)
    }

    /// [`Self::parse`] for an instance whose `api_key_command` is set or not:
    /// `{api_key}` needs the command, and the command needs a header to go to.
    pub fn parse_with_api_key(
        headers: &BTreeMap<String, String>,
        reserved: &[&str],
        has_command: bool,
    ) -> Result<Self> {
        let templates = Self::parse_variables(headers, reserved, true)?;
        let used = templates.0.iter().any(Entry::uses_api_key);
        if used && !has_command {
            bail!("extra_headers: `{{api_key}}` requires api_key_command");
        }
        if has_command && !used {
            bail!(
                "api_key_command requires an extra_headers value that uses `{{api_key}}`, \
                 such as `x-gateway-key: \"{{api_key}}\"`"
            );
        }
        Ok(templates)
    }

    fn parse_variables(
        headers: &BTreeMap<String, String>,
        reserved: &[&str],
        api_key: bool,
    ) -> Result<Self> {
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
            let parts = parse_template(raw, template, api_key)?;
            let entry = Entry { name, parts };
            if entry.value(Some("conversation"), Some("key")).is_none() {
                bail!("extra_headers: `{raw}` does not render to a valid header value");
            }
            entries.push(entry);
        }
        Ok(Self(entries))
    }

    /// The headers to send on one request.
    pub fn render(&self, conversation_id: Option<&str>) -> Vec<(HeaderName, HeaderValue)> {
        self.render_with_api_key(conversation_id, None)
    }

    /// [`Self::render`] with the `api_key_command`'s output. Values that carry
    /// it are marked sensitive, so `Debug` and diagnostics redact them.
    pub fn render_with_api_key(
        &self,
        conversation_id: Option<&str>,
        api_key: Option<&str>,
    ) -> Vec<(HeaderName, HeaderValue)> {
        self.0
            .iter()
            .filter_map(|entry| Some((entry.name.clone(), entry.value(conversation_id, api_key)?)))
            .collect()
    }
}

impl Entry {
    fn uses_api_key(&self) -> bool {
        self.parts.contains(&Part::ApiKey)
    }

    fn value(&self, conversation_id: Option<&str>, api_key: Option<&str>) -> Option<HeaderValue> {
        let mut text = String::new();
        for part in &self.parts {
            match part {
                Part::Text(literal) => text.push_str(literal),
                Part::ConversationId => text.push_str(conversation_id?),
                Part::ApiKey => text.push_str(api_key?),
            }
        }
        let mut value = HeaderValue::from_str(&text).ok()?;
        value.set_sensitive(self.uses_api_key());
        Some(value)
    }
}

fn parse_template(header: &str, template: &str, api_key: bool) -> Result<Vec<Part>> {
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
                let part = match variable.as_str() {
                    "conversation_id" => Part::ConversationId,
                    "api_key" if api_key => Part::ApiKey,
                    _ => bail!(
                        "extra_headers: `{header}` uses unknown variable `{{{variable}}}`; \
                         only `{{conversation_id}}`{} exists",
                        if api_key { " or `{api_key}`" } else { "" }
                    ),
                };
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                parts.push(part);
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
    fn the_api_key_is_sensitive_and_goes_with_its_command() {
        let map = |value: &str| BTreeMap::from([("X-Gateway-Key".into(), value.to_string())]);
        let parse = |value: &str, command| {
            HeaderTemplates::parse_with_api_key(&map(value), &["x-api-key"], command)
        };
        let t = parse("Key {api_key}", true).unwrap();
        let headers = t.render_with_api_key(None, Some("fixture-secret"));
        assert_eq!(headers[0].1, "Key fixture-secret");
        assert!(headers[0].1.is_sensitive());
        assert!(!format!("{headers:?}").contains("secret"));
        assert!(t.render(None).is_empty());
        let plain = parse("core", false).unwrap().render(None);
        assert!(!plain[0].1.is_sensitive());
        for (value, command) in [("{api_key}", false), ("core", true), ("{{api_key}}", true)] {
            let error = parse(value, command).unwrap_err().to_string();
            assert!(error.contains("api_key_command"), "{error}");
        }
        assert!(HeaderTemplates::parse(&map("{api_key}"), &[]).is_err());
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
