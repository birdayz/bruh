//! Logical connections do not retain idle sessions: checkpoint admission needs
//! every session closed. Each operation gets its own WebSocket session and
//! HTTP/2 connection, closed when it ends; no operation is ever replayed.
use super::{Config, Gateway, Sessions, channel};
use anyhow::Result;
use bruh_compute::client::GuestComputer;
use bruh_core::computer::{Computer, ExecOutput, ExecRequest};
use std::{path::Path, sync::Arc};

struct Scoped(Arc<dyn Sessions>);
impl Scoped {
    fn computer(&self) -> GuestComputer {
        GuestComputer::new(channel(self.0.clone()).guest_service())
    }
}
#[cfg(test)]
#[path = "scoped_tests.rs"]
mod tests;
pub(crate) async fn connect(config: &Config, actor: &str, uid: &str) -> Result<Arc<dyn Computer>> {
    let scoped = Scoped(Arc::new(Gateway {
        config: config.clone(),
        actor: actor.into(),
        uid: Some(uid.into()),
    }));
    // Authenticate and check the guest now, even if the caller never submits work.
    scoped.computer().check().await?;
    Ok(Arc::new(scoped))
}
#[async_trait::async_trait]
impl Computer for Scoped {
    async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        self.computer().read(path).await
    }
    async fn entry_exists(&self, path: &Path) -> Result<bool> {
        self.computer().entry_exists(path).await
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.computer().write(path, bytes).await
    }
    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.computer().create_dir_all(path).await
    }
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        self.computer().exec(request).await
    }
}
