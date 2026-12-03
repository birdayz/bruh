//! The bridge between Node's process bindings (`process_wrap`, `pipe_wrap`,
//! `spawn_sync`) and the host's streaming child processes
//! ([`bruh_core::process_run::spawn`]). JavaScript describes a request as
//! JSON; answers and events come back as `(ok, meta JSON, bytes)`.
use bruh_core::process_run::{Event, Pipes, Request};
use serde::Deserialize;

/// What the guest asks of a child.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Op {
    /// Start one; the answer carries its handle (the call id) and pid.
    Spawn {
        api: String,
        request: Request,
        pipes: Pipes,
    },
    /// Write bytes to its stdin.
    Write { handle: u32 },
    /// Close its stdin.
    End { handle: u32 },
    /// Send it a signal.
    Kill { handle: u32, signal: i32 },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum Call {
    Spawn {
        api: String,
        file: String,
        args: Vec<String>,
        cwd: Option<String>,
        env: Option<Vec<(String, String)>>,
        /// `pipe` or `ignore` for stdin, stdout and stderr.
        stdio: [String; 3],
    },
    Write {
        handle: u32,
    },
    End {
        handle: u32,
    },
    Kill {
        handle: u32,
        signal: i32,
    },
}

const APIS: [&str; 6] = [
    "child_process.spawn",
    "child_process.exec",
    "child_process.execFile",
    "child_process.fork",
    "child_process.spawnSync",
    "child_process.execSync",
];

/// Deserialize `{"op": name, ...fields}` as the variant `name` of `T`.
/// Not `#[serde(tag)]`: internally tagged enums buffer their content, which
/// fails for numbers when serde_json's `arbitrary_precision` is enabled
/// anywhere in the build.
pub(crate) fn tagged<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, String> {
    let mut fields: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(json).map_err(|e| e.to_string())?;
    let op = match fields.remove("op") {
        Some(serde_json::Value::String(op)) => op,
        _ => return Err("missing field `op`".into()),
    };
    serde_json::from_value(serde_json::json!({ op: fields })).map_err(|e| e.to_string())
}

pub(crate) fn parse(json: &str) -> Result<Op, String> {
    let call: Call = tagged(json).map_err(|e| format!("invalid child request: {e}"))?;
    Ok(match call {
        Call::Spawn {
            api,
            file,
            args,
            cwd,
            env,
            stdio,
        } => {
            if !APIS.contains(&api.as_str()) {
                return Err("unknown child_process API".into());
            }
            let strings = std::iter::once(&file)
                .chain(&args)
                .chain(cwd.iter())
                .chain(env.iter().flatten().flat_map(|(k, v)| [k, v]));
            for text in strings {
                if text.contains('\0') {
                    return Err("child_process strings must not contain null bytes".into());
                }
            }
            if file.is_empty() {
                return Err("the file to spawn must not be empty".into());
            }
            let pipe = |mode: &str| match mode {
                "pipe" => Ok(true),
                "ignore" => Ok(false),
                other => Err(format!("unsupported stdio mode {other:?}")),
            };
            let pipes = Pipes {
                stdin: pipe(&stdio[0])?,
                stdout: pipe(&stdio[1])?,
                stderr: pipe(&stdio[2])?,
            };
            let request = Request {
                file,
                args,
                cwd: cwd.map(Into::into),
                env,
                input: None,
                timeout: None,
                kill_signal: libc::SIGTERM,
                max_buffer: usize::MAX,
            };
            Op::Spawn {
                api,
                request,
                pipes,
            }
        }
        Call::Write { handle } => Op::Write { handle },
        Call::End { handle } => Op::End { handle },
        Call::Kill { handle, signal } => Op::Kill { handle, signal },
    })
}

/// A child's event for the guest: `(kind, meta, bytes)`.
pub(crate) fn event(event: Event) -> (&'static str, String, Option<Vec<u8>>) {
    match event {
        Event::Stdout(bytes) => ("stdout", "{}".into(), Some(bytes)),
        Event::Stderr(bytes) => ("stderr", "{}".into(), Some(bytes)),
        Event::Exit { status, signal } => (
            "exit",
            serde_json::json!({
                "status": status,
                "signal": signal.map(|s| bruh_core::process_run::signal_name(s).map_or_else(|| s.to_string(), str::to_owned)),
            })
            .to_string(),
            None,
        ),
    }
}
