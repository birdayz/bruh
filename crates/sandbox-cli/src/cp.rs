//! `cp`: one file between here and a sandbox, streamed in 64 KiB chunks.
//!
//! `SB:/path` names a file in a sandbox (`:/path` with `--guest`), `-` is
//! stdin or stdout, anything else a local path. A sandbox destination is
//! replaced atomically by the guest when the upload completes; a failed local
//! read cancels the upload, so the old file stays. A local destination is
//! written to a temporary file beside it and renamed into place when the
//! download completes.

use crate::{Io, Target, show};
use anyhow::{Context, Result, bail};
use bruh_sandbox_api::pb;
use pb::__buffa::oneof::write_file_request::Part;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const CHUNK: usize = 64 * 1024;

#[derive(Debug, PartialEq)]
pub enum Location {
    Stdio,
    Local(PathBuf),
    Remote { sandbox: String, path: String },
}

/// `-`, `SB:/abs/path`, `:/abs/path`, or a local path. A colon makes a
/// sandbox path only when no `/` precedes it and an absolute path follows,
/// so `./a:b` and `/tmp/a:b` stay local.
pub fn location(arg: &str) -> Location {
    if arg == "-" {
        return Location::Stdio;
    }
    if let Some((sandbox, path)) = arg.split_once(':')
        && !sandbox.contains('/')
        && path.starts_with('/')
    {
        return Location::Remote {
            sandbox: sandbox.into(),
            path: path.into(),
        };
    }
    Location::Local(arg.into())
}

fn file_name(path: &str) -> Option<&str> {
    path.rsplit('/').next().filter(|name| !name.is_empty())
}

pub async fn cp(
    target: &Target,
    io: &mut Io,
    json: bool,
    source: &str,
    destination: &str,
    parents: bool,
) -> Result<()> {
    match (location(source), location(destination)) {
        (Location::Remote { .. }, Location::Remote { .. }) => {
            bail!("copying between sandbox paths is not supported; go through a local file or -")
        }
        (from, Location::Remote { sandbox, path }) => {
            let client = target.guest(Some(&sandbox))?;
            let (reader, mode, name): (
                Box<dyn AsyncRead + Send + Unpin + '_>,
                u32,
                Option<String>,
            ) = match &from {
                Location::Local(local) => {
                    let file = tokio::fs::File::open(local)
                        .await
                        .with_context(|| format!("open {}", local.display()))?;
                    let metadata = file.metadata().await?;
                    if !metadata.is_file() {
                        bail!("{} is not a regular file; cp copies files", local.display());
                    }
                    use std::os::unix::fs::PermissionsExt;
                    let name = local
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned());
                    (Box::new(file), metadata.permissions().mode() & 0o777, name)
                }
                _ => (Box::new(&mut io.stdin), 0, None),
            };
            let path = if path.ends_with('/') {
                let Some(name) = name else {
                    bail!("{destination} is a directory; name the file to write");
                };
                format!("{path}{name}")
            } else {
                path
            };
            let header = pb::WriteFileHeader {
                path,
                mode,
                create_parents: parents,
                ..Default::default()
            };
            let response = upload(&client, header, reader).await?;
            show(io, json, &response, |_| String::new()).await
        }
        (Location::Remote { sandbox, path }, to) => {
            let client = target.guest(Some(&sandbox))?;
            let mut stream = client
                .read_file(pb::ReadFileRequest {
                    path: path.clone(),
                    ..Default::default()
                })
                .await?;
            match to {
                Location::Local(local) => {
                    let local = match tokio::fs::metadata(&local).await {
                        Ok(metadata) if metadata.is_dir() => {
                            let Some(name) = file_name(&path) else {
                                bail!("{source} names no file");
                            };
                            local.join(name)
                        }
                        _ => local,
                    };
                    let mut file = Replacement::create(&local).await?;
                    while let Some(chunk) = stream.message().await? {
                        let data = chunk.view().data;
                        file.file.write_all(data).await?;
                    }
                    file.commit().await
                }
                _ => {
                    while let Some(chunk) = stream.message().await? {
                        io.stdout.write_all(chunk.view().data).await?;
                    }
                    io.stdout.flush().await?;
                    Ok(())
                }
            }
        }
        _ => bail!("one side of cp must be a sandbox path: SB:/path"),
    }
}

/// Stream `reader` into a `WriteFile` call. A local read error cancels the
/// call instead of completing it, so the destination is not replaced with a
/// partial file.
async fn upload(
    client: &bruh_sandbox_api::service::GuestServiceClient<bruh_sandbox_api::client::Transport>,
    header: pb::WriteFileHeader,
    mut reader: Box<dyn AsyncRead + Send + Unpin + '_>,
) -> Result<pb::WriteFileResponse> {
    let (tx, rx) = tokio::sync::mpsc::channel::<pb::WriteFileRequest>(4);
    // The request stream ends (and the guest commits) only once the whole
    // source was read. A sender dropped for any other reason leaves the
    // stream pending, so the only way out is cancelling the call: closing
    // the channel would race the cancellation and could end the stream
    // cleanly, committing a partial file.
    let complete = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let requests =
        futures_util::stream::unfold((rx, complete.clone()), |(mut rx, complete)| async move {
            match rx.recv().await {
                Some(message) => Some((message, (rx, complete))),
                None if complete.load(std::sync::atomic::Ordering::SeqCst) => None,
                None => std::future::pending().await,
            }
        });
    tx.send(pb::WriteFileRequest {
        part: Some(Part::Header(Box::new(header))),
        ..Default::default()
    })
    .await
    .ok();
    let call = client.write_file(requests);
    let feed = async move {
        let mut buffer = vec![0u8; CHUNK];
        loop {
            let n = reader.read(&mut buffer).await.context("read the source")?;
            if n == 0 {
                // Dropping the sender now ends the request stream: commit.
                complete.store(true, std::sync::atomic::Ordering::SeqCst);
                return Ok::<_, anyhow::Error>(());
            }
            let message = pb::WriteFileRequest {
                part: Some(Part::Data(buffer[..n].to_vec())),
                ..Default::default()
            };
            if tx.send(message).await.is_err() {
                // The call ended early; it reports why.
                return Ok(());
            }
        }
    };
    tokio::pin!(call, feed);
    let mut feeding = true;
    loop {
        tokio::select! {
            result = &mut call => return Ok(result?.into_owned()),
            result = &mut feed, if feeding => {
                // On error, returning drops `call` with its request stream
                // unfinished: the upload is cancelled.
                result?;
                feeding = false;
            }
        }
    }
}

/// A temporary file beside the destination, renamed over it on commit and
/// removed if dropped first.
struct Replacement {
    file: tokio::fs::File,
    temporary: PathBuf,
    destination: PathBuf,
    committed: bool,
}

impl Replacement {
    async fn create(destination: &Path) -> Result<Self> {
        let directory = match destination.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let name = destination
            .file_name()
            .with_context(|| format!("{} names no file", destination.display()))?;
        let temporary = directory.join(format!(
            ".{}.bruh-sandbox-{}",
            name.to_string_lossy(),
            uuid::Uuid::new_v4().simple()
        ));
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await
            .with_context(|| format!("create {}", temporary.display()))?;
        Ok(Self {
            file,
            temporary,
            destination: destination.to_path_buf(),
            committed: false,
        })
    }

    async fn commit(mut self) -> Result<()> {
        self.file.flush().await?;
        self.file.sync_all().await?;
        // An existing destination keeps its permissions.
        if let Ok(metadata) = tokio::fs::metadata(&self.destination).await {
            tokio::fs::set_permissions(&self.temporary, metadata.permissions()).await?;
        }
        tokio::fs::rename(&self.temporary, &self.destination)
            .await
            .with_context(|| format!("replace {}", self.destination.display()))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.temporary);
        }
    }
}
