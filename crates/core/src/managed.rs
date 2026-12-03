//! Immutable component generations, pinned for the lifetime of an operation.
//! Configuration sources and reconstruction belong to the application runtime.
use std::ops::Deref;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;

struct Generation<T> {
    value: T,
    leases: AtomicUsize,
    drained: Notify,
}

pub struct Managed<T>(Arc<RwLock<Option<Arc<Generation<T>>>>>);
impl<T> Clone for Managed<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T> Managed<T> {
    /// Explicitly fixed configuration for tests and stateless embedders.
    pub fn fixed(value: T) -> Self {
        channel(value).0
    }

    pub fn pin(&self) -> anyhow::Result<Lease<T>> {
        let current = self.0.read().unwrap();
        let generation = current
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("component is closed"))?;
        generation.leases.fetch_add(1, Ordering::Relaxed);
        Ok(Lease(generation.clone()))
    }
}

pub struct Lease<T>(Arc<Generation<T>>);
impl<T> Deref for Lease<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0.value
    }
}
impl<T> Drop for Lease<T> {
    fn drop(&mut self) {
        if self.0.leases.fetch_sub(1, Ordering::Release) == 1 {
            self.0.drained.notify_waiters();
        }
    }
}

pub struct Publisher<T>(Managed<T>);
pub struct Retired<T>(Arc<Generation<T>>);
impl<T> Retired<T> {
    pub async fn drained(&self) {
        loop {
            let notified = self.0.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.0.leases.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
    pub fn value(&self) -> &T {
        &self.0.value
    }
}
impl<T> Publisher<T> {
    pub fn replace(&self, value: T) -> Option<Retired<T>> {
        self.0
            .0
            .write()
            .unwrap()
            .replace(generation(value))
            .map(Retired)
    }
    pub fn close(&self) -> Option<Retired<T>> {
        self.0.0.write().unwrap().take().map(Retired)
    }
}
fn generation<T>(value: T) -> Arc<Generation<T>> {
    Arc::new(Generation {
        value,
        leases: AtomicUsize::new(0),
        drained: Notify::new(),
    })
}
pub fn channel<T>(value: T) -> (Managed<T>, Publisher<T>) {
    let handle = Managed(Arc::new(RwLock::new(Some(generation(value)))));
    (handle.clone(), Publisher(handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn draining_wakes_all_waiters() {
        let (handle, publisher) = channel(1);
        let lease = handle.pin().unwrap();
        let retired = publisher.close().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(retired.drained(), retired.drained(), async {
                tokio::task::yield_now().await;
                drop(lease);
            });
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn replacement_does_not_change_leases_and_close_revokes_new_work() {
        let (handle, publisher) = channel(1);
        let old = handle.pin().unwrap();
        let retired = publisher.replace(2).unwrap();
        assert_eq!(*old, 1);
        assert_eq!(*handle.pin().unwrap(), 2);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), retired.drained())
                .await
                .is_err()
        );
        drop(old);
        retired.drained().await;
        publisher.close();
        assert!(handle.pin().is_err());
    }
}
