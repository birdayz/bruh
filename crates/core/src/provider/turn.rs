//! Per-drive provider scratch state. Core creates one `Turn` per agent drive
//! and attaches it around each model leaf request, so a provider can keep
//! state across the leaf requests (and retry/fallback attempts) of one turn
//! without any of it outliving the turn.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

tokio::task_local! {
    static CURRENT: Turn;
}

#[derive(Clone, Default)]
pub struct Turn {
    states: Arc<Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>>,
}

impl Turn {
    /// Run `future` with this turn current. Nested scopes shadow, then restore.
    pub fn scope<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        CURRENT.scope(self.clone(), future)
    }

    /// The turn attached to the running task, if any. Auxiliary requests and
    /// code outside a model leaf see `None`.
    pub fn with_current<R>(f: impl FnOnce(&Turn) -> R) -> Option<R> {
        CURRENT.try_with(f).ok()
    }

    /// This turn's value of type `T`, created with `Default` on first use.
    /// Every call within the turn returns the same `Arc`.
    pub fn state<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        let mut states = self.states.lock().unwrap();
        let state = states
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(T::default()));
        Arc::clone(state)
            .downcast::<T>()
            .expect("state is keyed by its type")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Counter(Mutex<u32>);
    #[derive(Default)]
    struct Other;

    #[tokio::test]
    async fn state_is_shared_within_a_turn_and_keyed_by_type() {
        let turn = Turn::default();
        let a = turn.state::<Counter>();
        *a.0.lock().unwrap() += 1;
        assert!(Arc::ptr_eq(&a, &turn.clone().state::<Counter>()));
        assert_eq!(*turn.state::<Counter>().0.lock().unwrap(), 1);
        let _ = turn.state::<Other>();
    }

    #[tokio::test]
    async fn turns_do_not_share_state() {
        let (a, b) = (Turn::default(), Turn::default());
        assert!(!Arc::ptr_eq(&a.state::<Counter>(), &b.state::<Counter>()));
    }

    #[tokio::test]
    async fn current_is_scoped_nested_and_absent_outside() {
        assert!(Turn::with_current(|_| ()).is_none());
        let outer = Turn::default();
        let inner = Turn::default();
        let outer_state = outer.state::<Counter>();
        let inner_state = inner.state::<Counter>();
        outer
            .scope(async {
                let seen = Turn::with_current(|t| t.state::<Counter>()).unwrap();
                assert!(Arc::ptr_eq(&seen, &outer_state));
                inner
                    .scope(async {
                        let seen = Turn::with_current(|t| t.state::<Counter>()).unwrap();
                        assert!(Arc::ptr_eq(&seen, &inner_state));
                    })
                    .await;
                let seen = Turn::with_current(|t| t.state::<Counter>()).unwrap();
                assert!(Arc::ptr_eq(&seen, &outer_state));
            })
            .await;
        assert!(Turn::with_current(|_| ()).is_none());
    }
}
