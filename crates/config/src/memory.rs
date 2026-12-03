use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::stream::{self, BoxStream};
use tokio::sync::broadcast;

use crate::{ConfigLoader, ConfigOrigin, LoadError, Loaded, LoaderEvent, SourceVersion};

struct State<C> {
    version: u64,
    value: C,
    origin: ConfigOrigin,
}

/// Deterministic pushed loader for tests, embedding, and a future GUI form.
pub struct MemoryLoader<C> {
    state: Mutex<State<C>>,
    changes: broadcast::Sender<LoaderEvent>,
}

impl<C> MemoryLoader<C> {
    pub fn new(value: C) -> Arc<Self> {
        Self::with_origin(value, ConfigOrigin::detached())
    }

    pub fn with_origin(value: C, origin: ConfigOrigin) -> Arc<Self> {
        let (changes, _) = broadcast::channel(16);
        Arc::new(Self {
            state: Mutex::new(State {
                version: 1,
                value,
                origin,
            }),
            changes,
        })
    }

    /// Replace the complete source value and announce one invalidation edge.
    pub fn publish(&self, value: C) {
        let mut state = self.state.lock().unwrap();
        state.version += 1;
        state.value = value;
        drop(state);
        let _ = self.changes.send(LoaderEvent::Invalidated);
    }

    /// Announce a duplicate/spurious edge without changing the value.
    pub fn invalidate(&self) {
        let _ = self.changes.send(LoaderEvent::Invalidated);
    }

    pub fn degrade(&self, summary: impl Into<String>) {
        let _ = self.changes.send(LoaderEvent::Degraded(summary.into()));
    }
}

#[async_trait]
impl<C> ConfigLoader<C> for MemoryLoader<C>
where
    C: Clone + Send + Sync + 'static,
{
    async fn load(&self) -> Result<Loaded<C>, LoadError> {
        let state = self.state.lock().unwrap();
        Ok(Loaded {
            source_version: SourceVersion::from(state.version),
            value: state.value.clone(),
            origin: state.origin.clone(),
        })
    }

    fn changes(&self) -> BoxStream<'static, LoaderEvent> {
        let receiver = self.changes.subscribe();
        Box::pin(stream::unfold(receiver, |mut receiver| async move {
            match receiver.recv().await {
                Ok(event) => Some((event, receiver)),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Edges are hints. One replacement invalidation is enough
                    // to make the driver read the newest complete value.
                    Some((LoaderEvent::Invalidated, receiver))
                }
                Err(broadcast::error::RecvError::Closed) => None,
            }
        }))
    }
}
