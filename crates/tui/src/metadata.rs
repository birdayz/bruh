use super::*;
use bruh_core::action::Settings;
use bruh_proto::pb;

pub(super) struct Loaded {
    generation: u64,
    settings: Settings,
    /// What `GetModelInfo` said of the model: its context window and effort
    /// levels. Empty when it could not be asked.
    info: pb::GetModelInfoResponse,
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
    pub fn start(providers: Arc<dyn link::Providers>, generation: u64, settings: Settings) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let info = providers
                .model_info(&settings.provider, &settings.model)
                .await
                .unwrap_or_default();
            let _ = tx.send(Loaded {
                generation,
                settings,
                info,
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

    pub fn default_effort(&self, snapshot: &bruh_proto::pb::InboxSnapshot) -> Option<&str> {
        let loaded = self.loaded.as_ref()?;
        current(loaded, snapshot)?;
        loaded.info.default_effort.as_deref()
    }
}

/// The queue's settings, when `loaded` describes them: the same session
/// generation, provider and model.
fn current<'a>(
    loaded: &Loaded,
    snapshot: &'a bruh_proto::pb::InboxSnapshot,
) -> Option<&'a bruh_proto::pb::SettingsInfo> {
    let settings = snapshot.settings.as_option()?;
    let id = settings.provider.as_option()?;
    (loaded.generation == snapshot.generation
        && loaded.settings.provider == bruh_core::provider::ProviderId::new(&id.r#type, &id.name)
        && loaded.settings.model == settings.model)
        .then_some(settings)
}

impl Drop for Load {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Ui {
    pub(super) fn fold_metadata(&mut self, loaded: Loaded) {
        let snapshot = self.inbox.snapshot();
        let Some(settings) = current(&loaded, &snapshot) else {
            return;
        };
        self.inbox
            .observe_effort_options(pb::ObservedEffortOptions {
                provider: settings.provider.clone(),
                model: settings.model.clone(),
                levels: loaded.info.efforts.clone(),
                default_effort: loaded.info.default_effort.clone(),
                ..Default::default()
            });
        self.status.window = loaded.info.context_window;
        self.status.effort = settings
            .effort
            .clone()
            .or_else(|| loaded.info.default_effort.clone())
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
            info: pb::GetModelInfoResponse {
                context_window: Some(123_000),
                efforts: vec!["low".into(), "high".into()],
                default_effort: Some("low".into()),
                ..Default::default()
            },
        }
    }

    fn fixture() -> (Arc<crate::tests::fake::Queue>, Ui, Settings) {
        let settings = Settings {
            provider: bruh_core::provider::ProviderId::default_instance("mock"),
            model: "mock-1".into(),
            effort: None,
        };
        let queue = Arc::new(crate::tests::fake::Queue::with(
            None,
            Some(bruh_web::proto_conv::settings_to_proto(&settings)),
        ));
        let mut ui = crate::tests::ui(false);
        ui.inbox = queue.clone();
        ui.status = view::Status::new(settings.provider.clone(), &settings.model);
        (queue, ui, settings)
    }

    /// The queue's settings change as the host's would once it applied a
    /// selection.
    fn apply(queue: &crate::tests::fake::Queue, change: impl FnOnce(&mut pb::SettingsInfo)) {
        let mut inbox = queue.inbox.lock().unwrap();
        let mut settings = inbox.settings.as_option().cloned().unwrap();
        change(&mut settings);
        inbox.settings = settings.into();
    }

    #[test]
    fn metadata_fills_the_status_without_saving_a_selection() {
        let (_queue, mut ui, settings) = fixture();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        assert_eq!(ui.status.window, Some(123_000));
        assert_eq!(ui.status.effort, "low");
        assert!(ui.selection_saves.rx.try_recv().is_err());
    }

    #[test]
    fn a_later_effort_selection_wins_over_initial_metadata() {
        let (queue, mut ui, settings) = fixture();
        apply(&queue, |settings| settings.effort = Some("high".into()));
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        assert_eq!(ui.status.effort, "high");
    }

    #[test]
    fn saved_effort_fallback_updates_the_status_without_saving_it() {
        let (queue, mut ui, settings) = fixture();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        apply(&queue, |settings| settings.effort = None);
        ui.status.effort = "removed".into();
        ui.fold_event(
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
        let (queue, mut ui, settings) = fixture();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation + 1, settings.clone()));
        assert_eq!(ui.status.window, None);
        apply(&queue, |settings| settings.model = "another-model".into());
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        assert_eq!(ui.status.window, None);
    }

    #[test]
    fn metadata_for_another_instance_of_the_same_kind_is_ignored() {
        let (_queue, mut ui, mut settings) = fixture();
        settings.provider.name = "other-account".into();
        ui.fold_metadata(loaded(ui.inbox.snapshot().generation, settings));
        assert_eq!(ui.status.window, None);
        assert!(ui.metadata.loaded.is_none());
    }

    #[tokio::test]
    async fn dropping_the_loader_cancels_its_provider_future() {
        use bruh_core::provider::Provider as _;
        let provider = Arc::new(bruh_core::mock::Mock::new(
            serde_json::from_str(r#"{"steps":[],"metadata_delay_ms":10000}"#).unwrap(),
        ));
        let settings = Settings {
            provider: provider.id(),
            model: provider.default_model().into(),
            effort: None,
        };
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(provider);
        let load = Load::start(
            Arc::new(crate::tests::LocalProviders(providers)),
            0,
            settings,
        );
        let aborted = load.task.as_ref().unwrap().abort_handle();
        drop(load);
        tokio::task::yield_now().await;
        assert!(aborted.is_finished());
    }
}
