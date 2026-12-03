use super::*;
use crate::fs_op::{Error, FileSystem, Files, Request, Response};

struct RemoteFiles;

#[async_trait]
impl Tool for RemoteFiles {
    fn files(&self) -> Option<&dyn FileSystem> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        ToolOut::err("remote fixture only supports its filesystem interface")
    }
}

#[async_trait]
impl FileSystem for RemoteFiles {
    async fn run(&self, _: Request, _: &ToolCtx, _: &Files) -> Result<Response, Error> {
        Err(Error::Denied(
            "filesystem operations are unsupported on the selected remote computer".into(),
        ))
    }
}

#[tokio::test]
async fn remote_fs_refusal_never_opens_controller_snapshot_backend() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("same-name-on-both-computers");
    std::fs::write(
        &path,
        "controller secret: never snapshot for a remote operation",
    )
    .unwrap();
    let registry = Registry::new();
    let remote = Arc::new(RemoteFiles);
    assert!(!remote.uses_local_paths());
    registry.register(remote, definition("write")).unwrap();
    let mut invocation = invocation(&registry);
    invocation.cwd = dir.path().into();
    let host = host(invocation);
    let error = host
        .fs(Request::WriteFile {
            path: "same-name-on-both-computers".into(),
            data: b"remote write".to_vec(),
            flags: libc::O_WRONLY | libc::O_TRUNC,
            mode: 0o644,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("remote computer"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "controller secret: never snapshot for a remote operation"
    );
    // If the local snapshot backend had opened this same-named controller file
    // before the remote refusal, its saved secret would now appear as a removal
    // diff. There must be no snapshot entry at all, not merely no local write.
    std::fs::remove_file(&path).unwrap();
    assert!(
        host.changes.lock().unwrap().diffs(dir.path()).is_empty(),
        "remote fs admission opened the controller-side snapshot backend"
    );
    assert!(
        crate::fs_op::Local.uses_local_paths(),
        "local diff behavior is retained"
    );
}
