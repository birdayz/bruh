use super::*;
use bruh_core::action::Settings;
use bruh_core::provider::Provider;

pub(super) struct Loaded {
    generation: u64,
    settings: Settings,
    window: Option<u64>,
    options: EffortOptions,
}

pub(super) struct Load {
    pub rx: tokio::sync::mpsc::UnboundedReceiver<Loaded>,
    task: Option<tokio::task::JoinHandle<()>>,
    loaded: Option<Loaded>,
}

impl Default for Load {
    fn default() -> Self {
        Self {
            rx: tokio::sync::mpsc::unbounded_channel().1,
            task: None,
            loaded: None,
        }
    }
}

impl Load {
    pub fn start(provider: Arc<dyn Provider>, generation: u64, settings: Settings) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let options = provider.effort_options(&settings.model).await;
            let window = provider.context_window(&settings.model).await;
            let _ = tx.send(Loaded {
                generation,
                settings,
                window,
                options,
            });
        });
        Self {
            rx,
            task: Some(task),
            loaded: None,
        }
    }

    pub fn cancel(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    pub fn default_effort(&self, snapshot: &bruh_core::action::Snapshot) -> Option<&str> {
        let loaded = self.loaded.as_ref()?;
        let settings = snapshot.settings.as_ref()?;
        (loaded.generation == snapshot.generation
            && loaded.settings.provider == settings.provider
            && loaded.settings.model == settings.model)
            .then_some(loaded.options.default.as_deref())
            .flatten()
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Ui {
    pub(super) fn fold_metadata(&mut self, loaded: Loaded) {
        let snapshot = self.inbox.snapshot();
        let Some(settings) = snapshot.settings.as_ref() else {
            return;
        };
        if loaded.generation != snapshot.generation
            || loaded.settings.provider != settings.provider
            || loaded.settings.model != settings.model
        {
            return;
        }
        self.inbox.observe_effort_options(
            &settings.provider,
            &settings.model,
            loaded.options.clone(),
        );
        self.status.window = loaded.window;
        self.status.effort = settings
            .effort
            .clone()
            .or_else(|| loaded.options.default.clone())
            .unwrap_or_else(|| "default".into());
        self.metadata.loaded = Some(loaded);
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(generation: u64, settings: Settings) -> Loaded {
        Loaded {
            generation,
            settings,
            window: Some(123_000),
            options: EffortOptions {
                levels: vec!["low".into(), "high".into()],
                default: Some("low".into()),
            },
        }
    }

    fn fixture() -> (Agent, Ui, Settings) {
        let provider = bruh_core::mock::Mock::new(serde_json::from_str(r#"{"steps":[]}"#).unwrap());
        let agent = Agent::new(
            Arc::new(provider),
            bruh_core::Registry::new(),
            bruh_core::ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let mut ui = crate::tests::ui(false);
        ui.inbox = Arc::new(agent.inbox());
        ui.status = Status::new(agent.provider_id(), agent.model());
        let settings = ui.inbox.snapshot().settings.unwrap();
        (agent, ui, settings)
    }

    #[test]
    fn metadata_fills_the_status_without_saving_a_selection() {
        let (_agent, mut ui, settings) = fixture();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        assert_eq!(ui.status.window, Some(123_000));
        assert_eq!(ui.status.effort, "low");
        assert!(ui.selection_saves.rx.try_recv().is_err());
    }

    #[test]
    fn a_later_effort_selection_wins_over_initial_metadata() {
        let (mut agent, mut ui, settings) = fixture();
        agent.set_effort(Some("high".into())).unwrap();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        assert_eq!(ui.status.effort, "high");
    }

    #[test]
    fn saved_effort_fallback_updates_the_status_without_saving_it() {
        let (mut agent, mut ui, settings) = fixture();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        agent.set_effort(None).unwrap();
        ui.status.effort = "removed".into();
        ui.fold(
            Event::Notice {
                source: "startup".into(),
                message: "saved effort is unavailable".into(),
            },
            80,
        )
        .unwrap();
        assert_eq!(ui.status.effort, "low");
        assert!(ui.selection_saves.rx.try_recv().is_err());
    }

    #[test]
    fn stale_generation_or_model_metadata_is_ignored() {
        let (mut agent, mut ui, settings) = fixture();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation + 1, settings.clone()));
        assert_eq!(ui.status.window, None);
        agent.switch_model("another-model").unwrap();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        assert_eq!(ui.status.window, None);
    }

    #[test]
    fn metadata_for_another_instance_of_the_same_kind_is_ignored() {
        let (_agent, mut ui, mut settings) = fixture();
        settings.provider.name = "other-account".into();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        assert_eq!(ui.status.window, None);
        assert!(ui.metadata.loaded.is_none());
    }

    #[tokio::test]
    async fn dropping_the_loader_cancels_its_provider_future() {
        let provider = Arc::new(bruh_core::mock::Mock::new(
            serde_json::from_str(r#"{"steps":[],"metadata_delay_ms":10000}"#).unwrap(),
        ));
        let settings = Settings {
            provider: provider.id(),
            model: provider.default_model().into(),
            effort: None,
        };
        let load = Load::start(provider, 0, settings);
        let aborted = load.task.as_ref().unwrap().abort_handle();
        drop(load);
        tokio::task::yield_now().await;
        assert!(aborted.is_finished());
    }
}
