//! Managed ownership of configuration sections. Engines consume handles, not watches.
use crate::ConfigHandle;
use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use bruh_core::managed::{self, Managed, Retired};
use futures_util::FutureExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio::{
    sync::{broadcast, watch},
    task::{JoinHandle, JoinSet},
};

const PREPARE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retirement {
    Drain,
    Revoke,
}

/// Construction must yield and clean up partial work when its future is dropped.
/// Use `Values` only for pure values; resource owners provide cancellation-safe
/// construction and an awaited retirement hook.
#[async_trait]
pub trait Factory<S>: Send + Sync + 'static {
    type Component: Send + Sync + 'static;
    async fn build(&self, settings: S) -> Result<Self::Component>;
    fn retirement(&self) -> Retirement;
    async fn retire(&self, component: &Self::Component) -> Result<()>;
}

/// A pure value constructor: ordinary Drop is its cleanup, after leases drain.
pub struct Values<F>(pub F);
#[async_trait]
impl<S, T, F> Factory<S> for Values<F>
where
    S: Send + 'static,
    T: Send + Sync + 'static,
    F: Fn(S) -> Result<T> + Clone + Send + Sync + 'static,
{
    type Component = T;
    async fn build(&self, settings: S) -> Result<T> {
        let build = self.0.clone();
        tokio::task::spawn_blocking(move || build(settings)).await?
    }
    fn retirement(&self) -> Retirement {
        Retirement::Drain
    }
    async fn retire(&self, _: &T) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub section: String,
    pub message: String,
}
#[derive(Clone)]
struct Desired<C> {
    revision: u64,
    value: Arc<C>,
}
#[derive(Clone)]
struct Applied {
    revision: u64,
    error: Option<String>,
}

pub struct SectionSnapshot<S> {
    pub revision: u64,
    pub value: Arc<S>,
}
pub struct Section<S>(watch::Receiver<Arc<SectionSnapshot<S>>>, Retirement);
impl<S> Clone for Section<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), self.1)
    }
}
impl<S> Section<S> {
    pub fn retirement(&self) -> Retirement {
        self.1
    }
    pub fn current(&self) -> Arc<SectionSnapshot<S>> {
        self.0.borrow().clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<Arc<SectionSnapshot<S>>> {
        self.0.clone()
    }
}

pub struct Runtime<C> {
    desired: watch::Sender<Desired<C>>,
    source: Arc<std::sync::RwLock<Option<ConfigHandle<C>>>>,
    stop: watch::Sender<bool>,
    owners: BTreeMap<String, watch::Receiver<Applied>>,
    required: BTreeSet<String>,
    diagnostics: broadcast::Sender<Diagnostic>,
    tasks: Vec<JoinHandle<()>>,
    sealed: bool,
}
impl<C: Clone + Send + Sync + 'static> Runtime<C> {
    pub fn new(initial: C, required: impl IntoIterator<Item = &'static str>) -> Self {
        Self {
            desired: watch::channel(Desired {
                revision: 0,
                value: Arc::new(initial),
            })
            .0,
            source: Arc::new(std::sync::RwLock::new(None)),
            stop: watch::channel(false).0,
            owners: BTreeMap::new(),
            required: required.into_iter().map(String::from).collect(),
            diagnostics: broadcast::channel(32).0,
            tasks: Vec::new(),
            sealed: false,
        }
    }
    pub fn diagnostics(&self) -> broadcast::Receiver<Diagnostic> {
        self.diagnostics.subscribe()
    }
    fn check_owner(&self, name: &str) -> Result<()> {
        ensure!(!self.sealed, "configuration registration is sealed");
        ensure!(
            self.required.contains(name),
            "unknown config section `{name}`"
        );
        ensure!(
            !self.owners.contains_key(name),
            "duplicate config owner `{name}`"
        );
        Ok(())
    }
    fn claim(&mut self, name: &str) -> Result<watch::Sender<Applied>> {
        self.check_owner(name)?;
        let (tx, rx) = watch::channel(Applied {
            revision: 0,
            error: None,
        });
        self.owners.insert(name.into(), rx);
        Ok(tx)
    }

    /// Selectors must be fast, total and free of I/O: publication evaluates them
    /// under the hub's acceptance lock to fence superseded candidates.
    #[allow(
        clippy::manual_async_fn,
        reason = "explicit Send bound is needed by async_trait frontend factories"
    )]
    pub fn register<S, F>(
        &mut self,
        name: &'static str,
        select: impl Fn(&C) -> S + Send + Sync + 'static,
        factory: F,
    ) -> impl std::future::Future<Output = Result<Managed<F::Component>>> + Send + '_
    where
        S: Clone + PartialEq + Send + Sync + 'static,
        F: Factory<S>,
    {
        async move {
            self.check_owner(name)?;
            let initial = select(&self.desired.borrow().value);
            let factory = Arc::new(factory);
            let value = prepare(factory.as_ref(), initial.clone()).await?;
            let applied = self.claim(name)?;
            let (handle, publisher) = managed::channel(value);
            let source = self.source.clone();
            let mut updates = self.desired.subscribe();
            let mut stop = self.stop.subscribe();
            let name = name.to_owned();
            let diagnostics = self.diagnostics.clone();
            self.tasks.push(tokio::spawn(async move {
            let mut active = initial.clone();
            let mut selected = initial;
            let mut failure = None;
            let mut retired = JoinSet::new();
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    Some(result) = retired.join_next(), if !retired.is_empty() => {
                        report_cleanup(&diagnostics, &name, result);
                    },
                    changed = updates.changed() => {
                        if changed.is_err() { break; }
                        let desired = updates.borrow_and_update().clone();
                        let next = select(&desired.value);
                        if next == selected {
                            applied.send_replace(Applied { revision: desired.revision, error: failure.clone() });
                            continue;
                        }
                        if next == active {
                            selected = next;
                            failure = None;
                            applied.send_replace(Applied { revision: desired.revision, error: None });
                            continue;
                        }
                        let build = prepare(factory.as_ref(), next.clone());
                        tokio::pin!(build);
                        let candidate = tokio::select! {
                            _ = stop.changed() => break,
                            candidate = &mut build => candidate,
                        };
                        // A new desired value may arrive while construction is suspended.
                        // Dispose a stale candidate; never publish it over newer settings.
                        let mut candidate = Some(candidate);
                        let mut publish = |latest: &C| {
                            if select(latest) != next { return None; }
                            Some(candidate.take().unwrap().map(|value| publisher.replace(value)))
                        };
                        // Hold the hub's acceptance lock through publication: a
                        // newer desired value cannot slip between check and swap.
                        let result = match source.read().unwrap().as_ref() {
                            Some(source) => source.with_current(|latest| publish(&latest.value)),
                            None => publish(&updates.borrow().value),
                        };
                        let Some(result) = result else {
                            if let Some(Ok(value)) = candidate {
                                let factory = factory.clone();
                                retired.spawn(async move { factory.retire(&value).await });
                            }
                            continue;
                        };
                        selected = next;
                        failure = match result {
                            Ok(old) => {
                                active = selected.clone();
                                if let Some(old) = old {
                                    retire(&mut retired, factory.clone(), old);
                                }
                                None
                            }
                            Err(error) => {
                                let message = bounded(format!("replacement failed: {error:#}"));
                                let _ = diagnostics.send(Diagnostic { section: name.clone(), message: message.clone() });
                                Some(message)
                            }
                        };
                        applied.send_replace(Applied { revision: desired.revision, error: failure.clone() });
                    }
                }
            }
            if let Some(old) = publisher.close() { retire(&mut retired, factory, old); }
            while let Some(result) = retired.join_next().await {
                report_cleanup(&diagnostics, &name, result);
            }
        }));
            Ok(handle)
        }
    }

    /// Explicit delegation to an existing stateful resource reconciler. The
    /// controller owns application/retirement; the framework owns typed delivery.
    pub fn reconciled<S>(
        &mut self,
        name: &str,
        select: impl Fn(&C) -> S + Send + Sync + 'static,
        retirement: Retirement,
    ) -> Result<Section<S>>
    where
        S: PartialEq + Send + Sync + 'static,
    {
        self.try_reconciled(name, move |config| Ok(select(config)), retirement)
    }

    pub fn try_reconciled<S>(
        &mut self,
        name: &str,
        select: impl Fn(&C) -> Result<S> + Send + Sync + 'static,
        retirement: Retirement,
    ) -> Result<Section<S>>
    where
        S: PartialEq + Send + Sync + 'static,
    {
        let applied = self.claim(name)?;
        let initial = match select(&self.desired.borrow().value) {
            Ok(initial) => initial,
            Err(error) => {
                self.owners.remove(name);
                return Err(error);
            }
        };
        let name = name.to_owned();
        let diagnostics = self.diagnostics.clone();
        let (values, receiver) = watch::channel(Arc::new(SectionSnapshot {
            revision: 0,
            value: Arc::new(initial),
        }));
        let mut updates = self.desired.subscribe();
        let mut stop = self.stop.subscribe();
        self.tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    changed = updates.changed() => {
                        if changed.is_err() { break; }
                        let desired = updates.borrow_and_update().clone();
                        let next = match select(&desired.value) {
                            Ok(next) => next,
                            Err(error) => {
                                let message = bounded(format!("configuration rejected: {error:#}"));
                                let _ = diagnostics.send(Diagnostic { section: name.clone(), message: message.clone() });
                                applied.send_replace(Applied { revision: desired.revision, error: Some(message) });
                                continue;
                            }
                        };
                        if values.borrow().revision == 0 || *values.borrow().value != next {
                            values.send_replace(Arc::new(SectionSnapshot { revision: desired.revision, value: Arc::new(next) }));
                        }
                        applied.send_replace(Applied { revision: desired.revision, error: None });
                    }
                }
            }
        }));
        Ok(Section(receiver, retirement))
    }

    /// Pure immutable views (for example UI palettes) use the same ownership and
    /// change detection, with no resource generation to retire.
    pub fn project<S, T>(
        &mut self,
        name: &str,
        select: impl Fn(&C) -> S + Send + Sync + 'static,
        build: impl Fn(S) -> T + Send + Sync + 'static,
    ) -> Result<watch::Receiver<T>>
    where
        S: Clone + PartialEq + Send + Sync + 'static,
        T: Clone + PartialEq + Send + Sync + 'static,
    {
        self.check_owner(name)?;
        let mut selected = select(&self.desired.borrow().value);
        let (values, receiver) = watch::channel(build(selected.clone()));
        let applied = self.claim(name)?;
        let mut updates = self.desired.subscribe();
        let mut stop = self.stop.subscribe();
        self.tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    changed = updates.changed() => {
                        if changed.is_err() { break; }
                        let desired = updates.borrow_and_update().clone();
                        let next = select(&desired.value);
                        if next != selected {
                            let value = build(next.clone());
                            if *values.borrow() != value { values.send_replace(value); }
                            selected = next;
                        }
                        applied.send_replace(Applied { revision: desired.revision, error: None });
                    }
                }
            }
        }));
        Ok(receiver)
    }

    pub fn restart_required<S>(
        &mut self,
        name: &str,
        select: impl Fn(&C) -> S + Send + Sync + 'static,
        reason: &'static str,
    ) -> Result<()>
    where
        S: Clone + PartialEq + Send + Sync + 'static,
    {
        let applied = self.claim(name)?;
        let initial = select(&self.desired.borrow().value);
        let mut selected = initial.clone();
        let mut updates = self.desired.subscribe();
        let mut stop = self.stop.subscribe();
        let diagnostics = self.diagnostics.clone();
        let name = name.to_owned();
        self.tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    changed = updates.changed() => {
                        if changed.is_err() { break; }
                        let desired = updates.borrow_and_update().clone();
                        let next = select(&desired.value);
                        if next != selected && next != initial {
                            let _ = diagnostics.send(Diagnostic { section: name.clone(), message: format!("restart required: {reason}") });
                        }
                        selected = next;
                        applied.send_replace(Applied { revision: desired.revision, error: None });
                    }
                }
            }
        }));
        Ok(())
    }

    pub fn attach(&mut self, source: ConfigHandle<C>) -> Result<()> {
        ensure!(!self.sealed, "configuration registration is sealed");
        let missing: Vec<_> = self
            .required
            .iter()
            .filter(|name| !self.owners.contains_key(*name))
            .collect();
        ensure!(missing.is_empty(), "unowned config sections: {missing:?}");
        self.sealed = true;
        *self.source.write().unwrap() = Some(source.clone());
        let mut updates = source.subscribe();
        let mut load_diagnostics = source.diagnostics();
        let diagnostics = self.diagnostics.clone();
        let current = updates.borrow_and_update().clone();
        self.desired.send_replace(Desired {
            revision: current.revision,
            value: current.value.clone(),
        });
        let desired = self.desired.clone();
        let mut stop = self.stop.subscribe();
        self.tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    changed = updates.changed() => {
                        if changed.is_err() { break; }
                        let current = updates.borrow_and_update().clone();
                        desired.send_replace(Desired { revision: current.revision, value: current.value.clone() });
                    }
                    diagnostic = load_diagnostics.recv() => {
                        match diagnostic {
                            Ok(diagnostic) => {
                                let _ = diagnostics.send(Diagnostic {
                                    section: "source".into(),
                                    message: bounded(format!("{:?}: {}", diagnostic.kind, diagnostic.summary)),
                                });
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        }));
        Ok(())
    }

    /// Wait for typed delivery/managed construction, not a delegated controller's
    /// network setup. Call that controller's own readiness barrier afterward.
    pub async fn settle(&self, source: &ConfigHandle<C>) -> Result<()> {
        ensure!(self.sealed, "configuration runtime is not attached");
        let revision = source.current().revision;
        for (name, state) in &self.owners {
            let mut state = state.clone();
            loop {
                let value = state.borrow_and_update().clone();
                if value.revision >= revision {
                    if let Some(error) = value.error {
                        bail!("{name}: {error}");
                    }
                    break;
                }
                state.changed().await?;
            }
        }
        Ok(())
    }
    pub async fn close(self) {
        let _ = self.stop.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}
fn bounded(value: String) -> String {
    value.chars().take(512).collect()
}
async fn prepare<S: Send + 'static, F: Factory<S>>(
    factory: &F,
    settings: S,
) -> Result<F::Component> {
    let future = std::panic::AssertUnwindSafe(factory.build(settings)).catch_unwind();
    match tokio::time::timeout(PREPARE_TIMEOUT, future).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => bail!("component factory panicked"),
        Err(_) => bail!("component construction timed out after 30 seconds"),
    }
}
fn report_cleanup(
    diagnostics: &broadcast::Sender<Diagnostic>,
    name: &str,
    result: std::result::Result<Result<()>, tokio::task::JoinError>,
) {
    let message = match result {
        Ok(Ok(())) => return,
        Ok(Err(error)) => format!("component cleanup failed: {error:#}"),
        Err(error) => format!("component cleanup task failed: {error}"),
    };
    let _ = diagnostics.send(Diagnostic {
        section: name.into(),
        message: bounded(message),
    });
}
fn retire<S, F: Factory<S>>(
    jobs: &mut JoinSet<Result<()>>,
    factory: Arc<F>,
    old: Retired<F::Component>,
) where
    S: 'static,
{
    jobs.spawn(async move {
        if factory.retirement() == Retirement::Drain {
            old.drained().await;
        }
        factory.retire(old.value()).await
    });
}

#[cfg(test)]
mod tests;
