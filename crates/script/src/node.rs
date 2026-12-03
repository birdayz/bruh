//! Module resolution for scripts, and the synchronous child process request
//! the realm's `spawn_sync` binding submits (`realm/bindings/child_process.js`).
//! Node's own library owns argument normalization, defaults and error shapes;
//! this side never trusts it and re-validates every request before it reaches
//! the host.
use bruh_core::process_run::{self, Output, Stream};
use serde::Deserialize;
use std::time::Duration;

/// Canonical module names, keyed by every accepted spelling.
pub(crate) fn canonical(name: &str) -> Option<&'static str> {
    match name {
        "bruh" => Some("bruh"),
        _ => None,
    }
}

const APIS: [&str; 3] = [
    "child_process.spawnSync",
    "child_process.execSync",
    "child_process.execFileSync",
];

/// The normalized request `spawn_sync` submits.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Call {
    pub api: String,
    file: String,
    args: Vec<String>,
    cwd: Option<String>,
    env: Option<Vec<(String, String)>>,
    /// Milliseconds; zero means none, as in Node.
    timeout: f64,
    kill_signal: i32,
    /// Bytes per stream; null means unbounded in Node, which is the heap here.
    max_buffer: Option<f64>,
}

impl Call {
    pub(crate) fn parse(
        json: &str,
        input: Option<Vec<u8>>,
        heap_bytes: usize,
    ) -> Result<(String, process_run::Request), String> {
        let call: Call = serde_json::from_str(json).map_err(|e| e.to_string())?;
        if !APIS.contains(&call.api.as_str()) {
            return Err("unknown child_process API".into());
        }
        let strings = std::iter::once(&call.file)
            .chain(&call.args)
            .chain(call.cwd.iter())
            .chain(call.env.iter().flatten().flat_map(|(k, v)| [k, v]));
        for text in strings {
            if text.contains('\0') {
                return Err("child_process strings must not contain null bytes".into());
            }
        }
        if call.file.is_empty() {
            return Err("child_process file must not be empty".into());
        }
        if process_run::signal_name(call.kill_signal).is_none() {
            return Err(format!("unknown signal {}", call.kill_signal));
        }
        if !(call.timeout.is_finite() && call.timeout >= 0.0) {
            return Err("child_process timeout must be a non-negative integer".into());
        }
        let max_buffer = match call.max_buffer {
            Some(value) if value.is_nan() || value < 0.0 => {
                return Err("child_process maxBuffer must be a non-negative number".into());
            }
            Some(value) if value < heap_bytes as f64 => value as usize,
            _ => heap_bytes,
        };
        // Node passes `key=value` strings: a key containing `=` names a shorter
        // variable, and nothing can name the empty one.
        let env = call.env.map(|pairs| {
            pairs
                .into_iter()
                .filter_map(|(key, value)| {
                    let joined = format!("{key}={value}");
                    let (key, value) = joined.split_once('=')?;
                    (!key.is_empty()).then(|| (key.to_owned(), value.to_owned()))
                })
                .collect()
        });
        Ok((
            call.api,
            process_run::Request {
                file: call.file,
                args: call.args,
                cwd: call.cwd.map(Into::into),
                env,
                input,
                timeout: (call.timeout >= 1.0).then(|| Duration::from_millis(call.timeout as u64)),
                kill_signal: call.kill_signal,
                max_buffer,
            },
        ))
    }
}

/// Everything but the stream bytes, for `spawn_sync` to shape into Node's result.
pub(crate) fn meta(output: &Output) -> String {
    serde_json::json!({
        "pid": output.pid,
        "status": output.status,
        "signal": output.signal.map(|signal| process_run::signal_name(signal).map_or_else(|| signal.to_string(), str::to_owned)),
        "errno": output.spawn_error,
        "code": output.spawn_error.map(process_run::errno_code),
        "timedOut": output.timed_out,
        "overflow": output.overflow.map(|stream| match stream {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        }),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_revalidated_and_bounded_by_the_heap() {
        let parse = |json: serde_json::Value| Call::parse(&json.to_string(), None, 4096);
        let base = serde_json::json!({"api":"child_process.execSync","file":"/bin/sh","args":["-c","true"],"cwd":null,"env":null,"timeout":0,"killSignal":15,"maxBuffer":null});
        let (api, request) = parse(base.clone()).unwrap();
        assert_eq!(api, "child_process.execSync");
        assert_eq!(request.max_buffer, 4096);
        assert_eq!(request.timeout, None);
        for (field, value) in [
            ("api", serde_json::json!("child_process.spawn")),
            ("killSignal", serde_json::json!(0)),
            ("file", serde_json::json!("")),
            ("cwd", serde_json::json!("a\u{0}b")),
            ("timeout", serde_json::json!(-1)),
            ("maxBuffer", serde_json::json!(-1)),
            ("unknown", serde_json::json!(1)),
        ] {
            let mut json = base.clone();
            json[field] = value;
            assert!(parse(json).is_err(), "{field}");
        }
        let mut json = base;
        json["maxBuffer"] = serde_json::json!(10.7);
        json["timeout"] = serde_json::json!(25);
        json["env"] = serde_json::json!([["A=B", "c"], ["", "x"], ["K", "v"]]);
        let (_, request) = parse(json).unwrap();
        assert_eq!(request.max_buffer, 10);
        assert_eq!(request.timeout, Some(Duration::from_millis(25)));
        assert_eq!(
            request.env.unwrap(),
            [("A".into(), "B=c".into()), ("K".into(), "v".into())]
        );
    }
}
