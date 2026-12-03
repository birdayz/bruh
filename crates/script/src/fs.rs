//! The bridge between Node's `fs` binding (realm/bindings/fs.js) and the
//! host's gated filesystem ([`bruh_core::fs_op`]). JavaScript describes an
//! operation as JSON plus, for writes, the bytes; the host's answer comes back
//! as `(ok, meta JSON, bytes)`: on success the response's fields, on failure
//! the errno, syscall and paths (or the refusal) Node builds its error from.
use bruh_core::fs_op::{Entry, Error, Request, Response, Stat, Time};
use serde::Deserialize;
use std::path::PathBuf;

/// A path as the guest names it: text, or `{"base64": ...}` for bytes that
/// are not UTF-8 (Node accepts any bytes in a Buffer path).
struct PathArg(PathBuf);

impl<'de> Deserialize<'de> for PathArg {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use base64::Engine;
        use serde::de::Error as _;
        use std::os::unix::ffi::OsStringExt;
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Bytes { base64: String },
        }
        match Raw::deserialize(deserializer)? {
            Raw::Text(text) => Ok(Self(text.into())),
            Raw::Bytes { base64 } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(base64)
                    .map_err(D::Error::custom)?;
                if bytes.contains(&0) {
                    return Err(D::Error::custom("fs paths must not contain null bytes"));
                }
                Ok(Self(std::ffi::OsString::from_vec(bytes).into()))
            }
        }
    }
}

/// A path for the guest: text when it is UTF-8, else its bytes.
fn path_value(bytes: &[u8]) -> serde_json::Value {
    use base64::Engine;
    match std::str::from_utf8(bytes) {
        Ok(text) => serde_json::json!(text),
        Err(_) => {
            serde_json::json!({"base64": base64::engine::general_purpose::STANDARD.encode(bytes)})
        }
    }
}

/// A watch request: start watching a path, or stop the watch `handle`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum WatchCall {
    Start { path: PathArg },
    Stop { handle: u32 },
}

pub(crate) enum WatchOp {
    Start { path: PathBuf },
    Stop { handle: u32 },
}

pub(crate) fn parse_watch(json: &str) -> Result<WatchOp, String> {
    if json.contains("\\u0000") {
        return Err("fs paths must not contain null bytes".into());
    }
    Ok(
        match crate::child::tagged(json).map_err(|e| format!("invalid watch request: {e}"))? {
            WatchCall::Start { path } => WatchOp::Start { path: path.0 },
            WatchCall::Stop { handle } => WatchOp::Stop { handle },
        },
    )
}

/// A watch event as FSEvent's `onchange` takes it: `rename` wins when both.
pub(crate) fn watch_event(event: &bruh_core::fs_op::WatchEvent) -> String {
    serde_json::json!({
        "event": if event.rename { "rename" } else { "change" },
        "filename": event.filename.as_deref().map(path_value),
    })
    .to_string()
}

/// The meta of a failed watch, as for any failed operation.
pub(crate) fn failure(error: Error) -> String {
    encode(Err(error)).1
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
enum Call {
    Open {
        path: PathArg,
        flags: i32,
        mode: u32,
    },
    Dup {
        fd: u64,
    },
    Close {
        fd: u64,
    },
    Read {
        fd: u64,
        length: usize,
        position: Option<f64>,
    },
    Write {
        fd: u64,
        position: Option<f64>,
    },
    Fstat {
        fd: u64,
    },
    Ftruncate {
        fd: u64,
        length: f64,
    },
    Fsync {
        fd: u64,
        #[serde(rename = "dataOnly")]
        data_only: bool,
    },
    Fchmod {
        fd: u64,
        mode: u32,
    },
    Fchown {
        fd: u64,
        uid: u32,
        gid: u32,
    },
    Futimes {
        fd: u64,
        atime: f64,
        mtime: f64,
    },
    Stat {
        path: PathArg,
    },
    Lstat {
        path: PathArg,
    },
    Statfs {
        path: PathArg,
    },
    Access {
        path: PathArg,
        mode: i32,
    },
    ReadDir {
        path: PathArg,
    },
    ReadLink {
        path: PathArg,
    },
    RealPath {
        path: PathArg,
    },
    WriteFile {
        path: PathArg,
        flags: i32,
        mode: u32,
    },
    Mkdir {
        path: PathArg,
        mode: u32,
        recursive: bool,
    },
    Mkdtemp {
        prefix: PathArg,
    },
    Rmdir {
        path: PathArg,
    },
    Unlink {
        path: PathArg,
    },
    Rm {
        path: PathArg,
        recursive: bool,
        force: bool,
    },
    Rename {
        from: PathArg,
        to: PathArg,
    },
    Link {
        from: PathArg,
        to: PathArg,
    },
    Symlink {
        target: PathArg,
        path: PathArg,
    },
    CopyFile {
        from: PathArg,
        to: PathArg,
        flags: i32,
    },
    Chmod {
        path: PathArg,
        mode: u32,
    },
    Chown {
        path: PathArg,
        uid: u32,
        gid: u32,
        follow: bool,
    },
    Utimes {
        path: PathArg,
        atime: f64,
        mtime: f64,
        follow: bool,
    },
}

/// Seconds as a JavaScript number (Node's `toUnixTimestamp`).
fn time(seconds: f64) -> Time {
    let sec = seconds.floor();
    Time {
        sec: sec as i64,
        nsec: ((seconds - sec) * 1e9).round().clamp(0.0, 999_999_999.0) as i64,
    }
}

fn position(position: Option<f64>) -> Option<u64> {
    // Node passes -1 (or null) for "the current offset".
    position.filter(|p| *p >= 0.0).map(|p| p as u64)
}

/// Node's `kIoMaxLength` (2 GiB - 1), matching libuv/Node's single-read cap.
const K_IO_MAX_LENGTH: usize = i32::MAX as usize;

/// The request `json` describes, with `data` for writes. Strings with NUL
/// bytes are refused, as Node refuses them before any system call.
pub(crate) fn parse(
    json: &str,
    data: Option<Vec<u8>>,
    heap_bytes: usize,
) -> Result<Request, String> {
    let call: Call = crate::child::tagged(json).map_err(|e| format!("invalid fs request: {e}"))?;
    if json.contains("\\u0000") {
        return Err("fs paths must not contain null bytes".into());
    }
    let path = |p: PathArg| p.0;
    let bytes = data.unwrap_or_default();
    let max_read = heap_bytes.min(K_IO_MAX_LENGTH);
    Ok(match call {
        Call::Open {
            path: p,
            flags,
            mode,
        } => Request::Open {
            path: path(p),
            flags,
            mode,
        },
        Call::Dup { fd } => Request::Dup { fd },
        Call::Close { fd } => Request::Close { fd },
        Call::Read {
            fd,
            length,
            position: at,
        } => {
            if length > max_read {
                return Err(format!(
                    "fs read length {length} exceeds limit ({max_read} bytes)"
                ));
            }
            Request::Read {
                fd,
                length,
                position: position(at),
            }
        }
        Call::Write { fd, position: at } => Request::Write {
            fd,
            data: bytes,
            position: position(at),
        },
        Call::Fstat { fd } => Request::Fstat { fd },
        Call::Ftruncate { fd, length } => Request::Ftruncate {
            fd,
            length: length.max(0.0) as u64,
        },
        Call::Fsync { fd, data_only } => Request::Fsync { fd, data_only },
        Call::Fchmod { fd, mode } => Request::Fchmod { fd, mode },
        Call::Fchown { fd, uid, gid } => Request::Fchown { fd, uid, gid },
        Call::Futimes {
            fd,
            atime: a,
            mtime: m,
        } => Request::Futimes {
            fd,
            atime: time(a),
            mtime: time(m),
        },
        Call::Stat { path: p } => Request::Stat { path: path(p) },
        Call::Lstat { path: p } => Request::Lstat { path: path(p) },
        Call::Statfs { path: p } => Request::Statfs { path: path(p) },
        Call::Access { path: p, mode } => Request::Access {
            path: path(p),
            mode,
        },
        Call::ReadDir { path: p } => Request::ReadDir { path: path(p) },
        Call::ReadLink { path: p } => Request::ReadLink { path: path(p) },
        Call::RealPath { path: p } => Request::RealPath { path: path(p) },
        Call::WriteFile {
            path: p,
            flags,
            mode,
        } => Request::WriteFile {
            path: path(p),
            data: bytes,
            flags,
            mode,
        },
        Call::Mkdir {
            path: p,
            mode,
            recursive,
        } => Request::Mkdir {
            path: path(p),
            mode,
            recursive,
        },
        Call::Mkdtemp { prefix } => Request::Mkdtemp {
            prefix: path(prefix),
        },
        Call::Rmdir { path: p } => Request::Rmdir { path: path(p) },
        Call::Unlink { path: p } => Request::Unlink { path: path(p) },
        Call::Rm {
            path: p,
            recursive,
            force,
        } => Request::Rm {
            path: path(p),
            recursive,
            force,
        },
        Call::Rename { from, to } => Request::Rename {
            from: path(from),
            to: path(to),
        },
        Call::Link { from, to } => Request::Link {
            from: path(from),
            to: path(to),
        },
        Call::Symlink { target, path: p } => Request::Symlink {
            target: path(target),
            path: path(p),
        },
        Call::CopyFile { from, to, flags } => Request::CopyFile {
            from: path(from),
            to: path(to),
            flags,
        },
        Call::Chmod { path: p, mode } => Request::Chmod {
            path: path(p),
            mode,
        },
        Call::Chown {
            path: p,
            uid,
            gid,
            follow,
        } => Request::Chown {
            path: path(p),
            uid,
            gid,
            follow,
        },
        Call::Utimes {
            path: p,
            atime: a,
            mtime: m,
            follow,
        } => Request::Utimes {
            path: path(p),
            atime: time(a),
            mtime: time(m),
            follow,
        },
    })
}

fn stat_json(stat: &Stat) -> serde_json::Value {
    let ms = |t: Time| t.sec as f64 * 1000.0 + t.nsec as f64 / 1e6;
    serde_json::json!({
        // 64-bit fields as decimal text: a JSON number would lose precision
        // past 2 ** 53, and BigInt stats must be exact.
        "dev": stat.dev.to_string(), "mode": stat.mode, "nlink": stat.nlink.to_string(), "uid": stat.uid, "gid": stat.gid,
        "rdev": stat.rdev.to_string(), "blksize": stat.blksize.to_string(), "ino": stat.ino.to_string(),
        "size": stat.size.to_string(), "blocks": stat.blocks.to_string(),
        "atime": [stat.atime.sec, stat.atime.nsec], "mtime": [stat.mtime.sec, stat.mtime.nsec],
        "ctime": [stat.ctime.sec, stat.ctime.nsec], "birthtime": [stat.birthtime.sec, stat.birthtime.nsec],
        "atimeMs": ms(stat.atime), "mtimeMs": ms(stat.mtime), "ctimeMs": ms(stat.ctime), "birthtimeMs": ms(stat.birthtime),
    })
}

fn path_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `(ok, meta, bytes)` for the guest. Bytes travel outside the JSON.
pub(crate) fn encode(result: Result<Response, Error>) -> (bool, String, Option<Vec<u8>>) {
    use serde_json::json;
    match result {
        Ok(Response::Done) => (true, "{}".into(), None),
        Ok(Response::Nothing) => (true, json!({"path": null}).to_string(), None),
        Ok(Response::Fd(fd)) => (true, json!({"fd": fd}).to_string(), None),
        Ok(Response::Count(count)) => (true, json!({"count": count}).to_string(), None),
        Ok(Response::Bytes(bytes)) => (true, json!({"bytes": bytes.len()}).to_string(), Some(bytes)),
        Ok(Response::Stat(stat)) => (true, json!({"stat": stat_json(&stat)}).to_string(), None),
        Ok(Response::Statfs(s)) => (
            true,
            json!({"statfs": {"type": s.kind, "bsize": s.bsize, "frsize": s.frsize, "blocks": s.blocks, "bfree": s.bfree,
                "bavail": s.bavail, "files": s.files, "ffree": s.ffree}})
            .to_string(),
            None,
        ),
        Ok(Response::Entries(entries)) => {
            // In the order the directory gives them: opendir keeps it,
            // readdir sorts as libuv's scandir does.
            let entries: Vec<_> = entries
                .iter()
                .map(|Entry { name, kind }| json!([path_value(name), kind]))
                .collect();
            (true, json!({"entries": entries}).to_string(), None)
        }
        Ok(Response::Path(path)) => (true, json!({"path": path_value(&path)}).to_string(), None),
        Err(Error::Denied(reason)) => (false, json!({"denied": reason}).to_string(), None),
        Err(Error::Os { errno, syscall, path, dest }) => (
            false,
            json!({
                // Negative, as libuv reports errors.
                "errno": -errno,
                "syscall": syscall,
                "path": path.as_deref().map(path_text),
                "dest": dest.as_deref().map(path_text),
            })
            .to_string(),
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse_and_responses_encode() {
        assert_eq!(
            parse(r#"{"op":"dup","fd":3}"#, None, 4096).unwrap(),
            Request::Dup { fd: 3 }
        );
        let request = parse(
            r#"{"op":"write","fd":3,"position":-1}"#,
            Some(b"x".to_vec()),
            4096,
        )
        .unwrap();
        assert_eq!(
            request,
            Request::Write {
                fd: 3,
                data: b"x".to_vec(),
                position: None
            }
        );
        let request = parse(
            r#"{"op":"utimes","path":"a","atime":1.5,"mtime":2,"follow":false}"#,
            None,
            4096,
        )
        .unwrap();
        assert_eq!(
            request,
            Request::Utimes {
                path: "a".into(),
                atime: Time {
                    sec: 1,
                    nsec: 500_000_000
                },
                mtime: Time { sec: 2, nsec: 0 },
                follow: false
            }
        );
        assert!(parse(r#"{"op":"read","fd":3,"length":4096}"#, None, 4096).is_ok());
        assert!(parse(r#"{"op":"read","fd":3,"length":4097}"#, None, 4096).is_err());
        assert!(parse(r#"{"op":"readFile","path":"a"}"#, None, 4096).is_err());
        assert!(parse(r#"{"op":"stat","path":"a\u0000b"}"#, None, 4096).is_err());
        assert!(parse(r#"{"op":"format"}"#, None, 4096).is_err());
        let (ok, meta, _) = encode(Err(Error::Os {
            errno: 2,
            syscall: "open",
            path: Some(b"x".to_vec()),
            dest: None,
        }));
        assert!(!ok);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&meta).unwrap(),
            serde_json::json!({"errno": -2, "syscall": "open", "path": "x", "dest": null})
        );
    }
}
