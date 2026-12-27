//! Serialize preference writes off the UI executor, without delaying command input.

use std::sync::Arc;

use bruh_core::action::Settings;
use tokio::sync::mpsc;

/// Ordered persistence of the terminal's provider, model and effort choices.
pub struct Saves {
    tx: mpsc::UnboundedSender<Settings>,
    pub rx: mpsc::UnboundedReceiver<Result<(), String>>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl Saves {
    pub fn new(save: Option<Arc<crate::SaveSelection>>) -> Self {
        let (tx, mut requests) = mpsc::unbounded_channel::<Settings>();
        let (results, rx) = mpsc::unbounded_channel();
        let worker = save.map(|save| {
            tokio::spawn(async move {
                while let Some(settings) = requests.recv().await {
                    let save = save.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        save(
                            &settings.provider,
                            &settings.model,
                            settings.effort.as_deref(),
                        )
                        .map_err(|error| format!("{error:#}"))
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    let _ = results.send(result);
                }
            })
        });
        Self { tx, rx, worker }
    }

    pub fn push(&self, settings: Settings) {
        let _ = self.tx.send(settings);
    }

    pub async fn finish(mut self) -> Vec<String> {
        drop(self.tx);
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
        let mut errors = Vec::new();
        while let Ok(result) = self.rx.try_recv() {
            if let Err(error) = result {
                errors.push(error);
            }
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    #[tokio::test]
    async fn preference_writes_preserve_the_provider_pair() {
        use bruh_core::provider::ProviderId;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let saves = Saves::new(Some(Arc::new({
            let seen = seen.clone();
            move |provider, _, _| {
                seen.lock().unwrap().push(provider.clone());
                Ok(())
            }
        })));
        let providers = [
            ProviderId::new("openai-compat", "personal"),
            ProviderId::new("openai-compat", "work"),
            ProviderId::new("other", "work"),
        ];
        for provider in &providers {
            saves.push(Settings {
                provider: provider.clone(),
                model: "model".into(),
                effort: None,
            });
        }
        assert!(saves.finish().await.is_empty());
        assert_eq!(*seen.lock().unwrap(), providers);
    }

    #[tokio::test]
    async fn slow_saves_are_off_executor_ordered_and_failures_do_not_drop_later_writes() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(tokio::sync::Notify::new());
        let (release, gate) = std::sync::mpsc::channel();
        let gate = Mutex::new(Some(gate));
        let saves = Saves::new(Some(Arc::new({
            let seen = seen.clone();
            let started = started.clone();
            move |_, _, effort| {
                if let Some(gate) = gate.lock().unwrap().take() {
                    started.notify_one();
                    gate.recv_timeout(Duration::from_secs(3))
                        .expect("UI could not release the save");
                }
                seen.lock().unwrap().push(effort.unwrap().to_owned());
                if effort == Some("high") {
                    anyhow::bail!("disk full")
                }
                Ok(())
            }
        })));
        let selection = |effort: &str| Settings {
            provider: bruh_core::provider::ProviderId::default_instance("test"),
            model: "model".into(),
            effort: Some(effort.into()),
        };
        saves.push(selection("low"));
        tokio::time::timeout(Duration::from_secs(1), started.notified())
            .await
            .unwrap();
        saves.push(selection("high"));
        saves.push(selection("medium"));
        assert!(seen.lock().unwrap().is_empty());
        release.send(()).unwrap();
        assert_eq!(saves.finish().await, ["disk full"]);
        assert_eq!(*seen.lock().unwrap(), ["low", "high", "medium"]);
    }
}
