//! Three-level provider/model/effort picker.
//!
//! A pure state machine: keys in, an outcome out. No terminal, no ratatui, no
//! agent. Everything about how it behaves is testable without a pty, which is
//! the lesson from two render bugs that shipped because the code could only be
//! reached through a real terminal.

use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use crossterm::event::KeyCode;

/// What a keypress did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Consumed. Keep the picker open.
    Stay,
    /// Dismissed without choosing.
    Close,
    Pick {
        provider: ProviderId,
        model: String,
        /// `None` selects the provider/model default.
        effort: Option<String>,
    },
    /// The selected provider needs a frontend-owned browser login.
    Login { provider: ProviderId },
}

#[derive(Clone)]
enum Catalog {
    Loading,
    Ready(Vec<Model>),
    Login(Option<String>),
    Authenticating,
    Unavailable(String),
}

/// One selectable catalog entry: a model id and what `GetModelInfo` said
/// about it. Labels never replace the id being chosen.
#[derive(Clone)]
pub struct ModelChoice {
    pub id: String,
    pub info: pb::GetModelInfoResponse,
}

impl ModelChoice {
    fn named(&self) -> Option<&str> {
        self.info
            .display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty() && *name != self.id)
    }

    fn label(&self) -> String {
        match self.named() {
            Some(name) => format!("{name} [{}]", self.id),
            None => self.id.clone(),
        }
    }
}

#[derive(Clone)]
struct Model {
    choice: ModelChoice,
    /// Why the provider's catalog lists it but this account cannot use it:
    /// drawn greyed out, never picked.
    unavailable: Option<String>,
}

#[derive(Clone, Copy)]
enum Inside {
    Models(usize),
    Efforts { provider: usize, model: usize },
}

pub struct Picker {
    /// Every provider, and what it offers once that is known.
    ///
    /// `Loading` means the catalog has not arrived. The provider list itself
    /// is local, so the picker opens instantly and fills in underneath.
    providers: Vec<(ProviderId, Catalog)>,
    /// Which lower level is open. `None` is the provider list.
    inside: Option<Inside>,
    cursor: usize,
}

impl Picker {
    /// Open on the current provider, with the cursor already on it.
    ///
    /// Landing on what is in use beats landing on the first entry: the common
    /// case is moving one step from where you are, and the common case should
    /// not start by hunting.
    pub fn new(names: Vec<ProviderId>, current_provider: &ProviderId) -> Self {
        let cursor = names
            .iter()
            .position(|name| name == current_provider)
            .unwrap_or(0);
        Picker {
            providers: names.into_iter().map(|n| (n, Catalog::Loading)).collect(),
            inside: None,
            cursor,
        }
    }

    /// The registry changed under the open picker (a configuration edit):
    /// keep what is known about providers that remain, add new ones as
    /// loading, drop removed ones. The cursor stays on its provider.
    pub fn sync(&mut self, names: Vec<ProviderId>) {
        let index = match self.inside {
            None => self.cursor,
            Some(Inside::Models(provider) | Inside::Efforts { provider, .. }) => provider,
        };
        let focused = self.providers.get(index).map(|(name, _)| name.clone());
        let mut known: Vec<_> = std::mem::take(&mut self.providers);
        self.providers = names
            .into_iter()
            .map(|name| match known.iter().position(|(n, _)| *n == name) {
                Some(at) => known.swap_remove(at),
                None => (name, Catalog::Loading),
            })
            .collect();
        let moved = focused.and_then(|name| self.providers.iter().position(|(n, _)| *n == name));
        match (self.inside, moved) {
            (None, at) => self.cursor = at.unwrap_or(0),
            (Some(Inside::Models(_)), Some(at)) => self.inside = Some(Inside::Models(at)),
            (Some(Inside::Efforts { model, .. }), Some(at)) => {
                self.inside = Some(Inside::Efforts {
                    provider: at,
                    model,
                })
            }
            // The provider being browsed was removed: back to the list.
            (Some(_), None) => {
                self.inside = None;
                self.cursor = 0;
            }
        }
    }

    /// A catalog arrived. Ignored if the provider disappeared. Unavailable
    /// models follow the selectable ones.
    pub fn set_catalog(
        &mut self,
        provider: &ProviderId,
        models: Vec<ModelChoice>,
        unavailable: Vec<pb::UnavailableModel>,
    ) {
        if let Some((_, slot)) = self.providers.iter_mut().find(|(n, _)| n == provider) {
            *slot = Catalog::Ready(
                models
                    .into_iter()
                    .map(|choice| Model {
                        choice,
                        unavailable: None,
                    })
                    .chain(unavailable.into_iter().map(|model| Model {
                        choice: ModelChoice {
                            id: model.name,
                            info: pb::GetModelInfoResponse::default(),
                        },
                        unavailable: Some(model.reason),
                    }))
                    .collect(),
            );
        }
    }

    pub fn set_login(&mut self, provider: &ProviderId, error: Option<String>) {
        if let Some((_, slot)) = self.providers.iter_mut().find(|(name, _)| name == provider) {
            *slot = Catalog::Login(error);
        }
    }

    pub fn set_authenticating(&mut self, provider: &ProviderId) {
        if let Some((_, slot)) = self.providers.iter_mut().find(|(name, _)| name == provider) {
            *slot = Catalog::Authenticating;
        }
    }

    pub fn set_loading(&mut self, provider: &ProviderId) {
        if let Some((_, slot)) = self.providers.iter_mut().find(|(name, _)| name == provider) {
            *slot = Catalog::Loading;
        }
    }

    pub fn set_unavailable(&mut self, provider: &ProviderId, error: String) {
        if let Some((_, slot)) = self.providers.iter_mut().find(|(name, _)| name == provider) {
            *slot = Catalog::Unavailable(error);
        }
    }

    /// Model-only catalogs used by providers with no selectable effort and by
    /// the picker's focused tests.
    #[cfg(test)]
    pub fn set_models(&mut self, provider: &ProviderId, models: Vec<String>) {
        self.set_catalog(
            provider,
            models
                .into_iter()
                .map(|id| ModelChoice {
                    id,
                    info: pb::GetModelInfoResponse::default(),
                })
                .collect(),
            Vec::new(),
        );
    }

    /// Whether the list being shown is still waiting on a catalog.
    pub fn is_loading(&self) -> bool {
        matches!(self.inside, Some(Inside::Models(i)) if matches!(self.providers[i].1, Catalog::Loading))
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Rows to draw, and which one is selected.
    pub fn rows(&self) -> Vec<String> {
        match self.inside {
            None => self
                .providers
                .iter()
                .map(|(id, _)| {
                    if id.is_default() {
                        id.kind.clone()
                    } else {
                        format!("{} / {}", id.kind, id.name)
                    }
                })
                .collect(),
            Some(Inside::Models(i)) => match &self.providers[i].1 {
                Catalog::Ready(models) => models
                    .iter()
                    .map(|model| match &model.unavailable {
                        Some(reason) => format!("{} · {reason}", model.choice.id),
                        None => model.choice.label(),
                    })
                    .collect(),
                // Something has to occupy the row, or the list collapses to
                // nothing and reads as a failure rather than a wait.
                Catalog::Loading => vec!["loading…".to_string()],
                Catalog::Login(None) => vec!["login required · ↵ sign in".to_string()],
                Catalog::Login(Some(error)) => vec![format!("login failed: {error} · ↵ retry")],
                Catalog::Authenticating => vec!["waiting for browser… · esc cancel".to_string()],
                Catalog::Unavailable(error) => vec![format!("unavailable: {error}")],
            },
            Some(Inside::Efforts { provider, model }) => match &self.providers[provider].1 {
                Catalog::Ready(models) => models
                    .get(model)
                    .map(|model| effort_rows(&model.choice))
                    .unwrap_or_default(),
                _ => Vec::new(),
            },
        }
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Quota context is read-only; labels never imply model membership.
    pub(crate) fn quota_focus(&self) -> Option<(ProviderId, Option<String>)> {
        let (provider, model) = match self.inside {
            None => (self.cursor, None),
            Some(Inside::Models(provider)) => (provider, Some(self.cursor)),
            Some(Inside::Efforts { provider, model }) => (provider, Some(model)),
        };
        let (name, catalog) = self.providers.get(provider)?;
        let id = match (model, catalog) {
            (Some(index), Catalog::Ready(models)) => {
                models.get(index).map(|model| model.choice.id.clone())
            }
            _ => None,
        };
        Some((name.clone(), id))
    }

    /// Whether `row` of the current list is a model that cannot be chosen.
    pub fn is_unavailable(&self, row: usize) -> bool {
        let Some(Inside::Models(provider)) = self.inside else {
            return false;
        };
        matches!(&self.providers[provider].1,
            Catalog::Ready(models) if models.get(row).is_some_and(|m| m.unavailable.is_some()))
    }

    /// Semantic label/id parts for styling a named model row, without parsing
    /// brackets from arbitrary catalog text. Unavailable rows have no pick id.
    pub fn model_label(&self, row: usize) -> Option<(&str, &str)> {
        let Some(Inside::Models(provider)) = self.inside else {
            return None;
        };
        let Catalog::Ready(models) = &self.providers[provider].1 else {
            return None;
        };
        let model = models.get(row)?;
        if model.unavailable.is_some() {
            return None;
        }
        model
            .choice
            .named()
            .map(|name| (name, model.choice.id.as_str()))
    }

    /// The friendly effort-heading prefix and exact id to draw separately.
    pub fn heading_label(&self) -> Option<(String, &str)> {
        let Some(Inside::Efforts { provider, model }) = self.inside else {
            return None;
        };
        let Catalog::Ready(models) = &self.providers[provider].1 else {
            return None;
        };
        let choice = &models.get(model)?.choice;
        Some((
            format!(
                "effort · {}/{}",
                self.providers[provider].0.label(),
                choice.named()?
            ),
            choice.id.as_str(),
        ))
    }

    pub fn title(&self) -> String {
        match self.inside {
            None => "provider".into(),
            Some(Inside::Models(i)) => {
                let name = self.providers[i].0.label();
                if self.is_loading() {
                    format!("model · {name} · loading…")
                } else {
                    format!("model · {name}")
                }
            }
            Some(Inside::Efforts { provider, model }) => {
                let provider_name = self.providers[provider].0.label();
                let model_name = match &self.providers[provider].1 {
                    Catalog::Ready(models) => models[model].choice.label(),
                    _ => String::new(),
                };
                format!("effort · {provider_name}/{model_name}")
            }
        }
    }

    /// Rows the picker draws: a title, the list, and a hint.
    #[cfg(test)]
    pub fn height(&self) -> u16 {
        self.rows().len() as u16 + 2
    }

    pub fn key(&mut self, code: KeyCode) -> Outcome {
        let len = self.rows().len();
        match code {
            KeyCode::Char('q') => Outcome::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                // Clamp rather than wrap. A list this short wraps into
                // disorientation more often than it saves a keypress.
                self.cursor = self.cursor.saturating_sub(1);
                Outcome::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if len > 0 {
                    self.cursor = (self.cursor + 1).min(len - 1);
                }
                Outcome::Stay
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => self.descend(),
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => self.ascend(),
            _ => Outcome::Stay,
        }
    }

    fn descend(&mut self) -> Outcome {
        match self.inside {
            None => {
                let Some((_, models)) = self.providers.get(self.cursor) else {
                    return Outcome::Close;
                };
                // Descending before the catalog lands is fine — the level shows
                // that it is waiting. A catalog that arrived empty is not:
                // there is nothing to descend into.
                if matches!(models, Catalog::Ready(entries) if entries.is_empty()) {
                    return Outcome::Stay;
                }
                let login = matches!(models, Catalog::Login(_));
                let provider = self.cursor;
                self.inside = Some(Inside::Models(provider));
                self.cursor = 0;
                if login {
                    Outcome::Login {
                        provider: self.providers[provider].0.clone(),
                    }
                } else {
                    Outcome::Stay
                }
            }
            Some(Inside::Models(provider)) => {
                // Nothing to choose while the row says "loading…".
                let models = match &self.providers[provider].1 {
                    Catalog::Ready(models) => models,
                    Catalog::Login(_) => {
                        return Outcome::Login {
                            provider: self.providers[provider].0.clone(),
                        };
                    }
                    Catalog::Loading | Catalog::Authenticating | Catalog::Unavailable(_) => {
                        return Outcome::Stay;
                    }
                };
                if models
                    .get(self.cursor)
                    .is_none_or(|model| model.unavailable.is_some())
                {
                    return Outcome::Stay;
                }
                self.inside = Some(Inside::Efforts {
                    provider,
                    model: self.cursor,
                });
                self.cursor = 0;
                Outcome::Stay
            }
            Some(Inside::Efforts { provider, model }) => {
                let Some(choice) = (match &self.providers[provider].1 {
                    Catalog::Ready(models) => models.get(model),
                    _ => None,
                }) else {
                    return Outcome::Stay;
                };
                let effort = if self.cursor == 0 {
                    None
                } else {
                    choice.choice.info.efforts.get(self.cursor - 1).cloned()
                };
                if self.cursor > 0 && effort.is_none() {
                    return Outcome::Stay;
                }
                Outcome::Pick {
                    provider: self.providers[provider].0.clone(),
                    model: choice.choice.id.clone(),
                    effort,
                }
            }
        }
    }

    fn ascend(&mut self) -> Outcome {
        match self.inside.take() {
            Some(Inside::Efforts { provider, model }) => {
                self.inside = Some(Inside::Models(provider));
                self.cursor = model;
                Outcome::Stay
            }
            // Back to the provider list, cursor where it was.
            Some(Inside::Models(provider)) => {
                self.cursor = provider;
                Outcome::Stay
            }
            None => Outcome::Close,
        }
    }
}

fn effort_rows(model: &ModelChoice) -> Vec<String> {
    let default = model.info.default_effort.as_deref().map_or_else(
        || "default".to_string(),
        |level| format!("default ({level})"),
    );
    std::iter::once(default)
        .chain(model.info.efforts.iter().cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(kind: &str) -> ProviderId {
        ProviderId::default_instance(kind)
    }

    fn names() -> Vec<ProviderId> {
        vec![id("anthropic"), id("openai-compat")]
    }

    #[test]
    fn sync_adds_configured_providers_and_keeps_known_catalogs_and_focus() {
        let mut p = Picker::new(names(), &id("openai-compat"));
        p.set_models(&id("openai-compat"), vec!["gpt-a".into()]);
        let before = p.rows();
        let mut next = names();
        next.push(id("zz-added"));
        p.sync(next);
        assert_eq!(p.providers.len(), names().len() + 1);
        assert!(matches!(p.providers.last().unwrap().1, Catalog::Loading));
        assert_eq!(p.providers[p.cursor].0, id("openai-compat"));
        assert!(p.rows().len() > before.len());
        p.sync(vec![id("zz-added")]);
        assert_eq!(p.providers.len(), 1);
        assert_eq!(p.cursor, 0);
    }

    /// A picker whose catalogs have already arrived.
    fn picker() -> Picker {
        let mut p = Picker::new(names(), &id("openai-compat"));
        p.set_models(&id("anthropic"), vec!["claude-sonnet-4-6".into()]);
        p.set_models(
            &id("openai-compat"),
            vec!["gpt-5.6-sol".into(), "gpt-5.6-terra".into()],
        );
        p
    }

    #[test]
    fn arrows_and_vim_keys_match_at_every_level_and_q_closes_directly() {
        for (up, down, back, select) in [
            (KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right),
            (
                KeyCode::Char('k'),
                KeyCode::Char('j'),
                KeyCode::Char('h'),
                KeyCode::Char('l'),
            ),
            (KeyCode::Up, KeyCode::Down, KeyCode::Esc, KeyCode::Enter),
        ] {
            let mut p = picker();
            p.key(up);
            assert_eq!(p.cursor(), 0);
            p.key(down);
            assert_eq!(p.cursor(), 1);
            assert_eq!(p.key(select), Outcome::Stay);
            p.key(down);
            assert_eq!(p.cursor(), 1);
            p.key(up);
            assert_eq!(p.cursor(), 0);
            p.key(select);
            assert!(p.title().starts_with("effort"));
            p.key(back);
            assert!(p.title().starts_with("model"));
            p.key(back);
            assert_eq!(p.title(), "provider");
            assert_eq!(p.key(back), Outcome::Close);

            for depth in 0..3 {
                let mut p = picker();
                for _ in 0..depth {
                    p.key(select);
                }
                assert_eq!(p.key(KeyCode::Char('q')), Outcome::Close);
            }
            let mut p = picker();
            p.key(select);
            p.key(select);
            assert!(matches!(p.key(select), Outcome::Pick { .. }));
        }
    }

    #[test]
    fn quota_focus_is_read_only_and_tracks_exact_model_not_effort_cursor() {
        let mut p = picker();
        assert_eq!(p.quota_focus(), Some((id("openai-compat"), None)));
        p.key(KeyCode::Enter);
        p.key(KeyCode::Down);
        let before = p.rows();
        assert_eq!(
            p.quota_focus(),
            Some((id("openai-compat"), Some("gpt-5.6-terra".into())))
        );
        assert_eq!(p.rows(), before);
        p.key(KeyCode::Enter);
        assert_eq!(
            p.quota_focus(),
            Some((id("openai-compat"), Some("gpt-5.6-terra".into())))
        );
        assert!(matches!(p.key(KeyCode::Enter), Outcome::Pick { .. }));
    }

    #[test]
    fn opens_on_the_provider_in_use() {
        // Not on the first entry: the common move is one step from where you
        // already are.
        let p = picker();
        assert_eq!(p.rows(), ["anthropic", "openai-compat"]);
        assert_eq!(p.cursor(), 1);
        assert_eq!(p.title(), "provider");
    }

    #[test]
    fn same_kind_instances_keep_catalogs_login_and_selection_separate() {
        let personal = ProviderId::new("openai-compat", "personal");
        let work = ProviderId::new("openai-compat", "work");
        let mut p = Picker::new(vec![personal.clone(), work.clone()], &work);
        assert_eq!(
            p.rows(),
            ["openai-compat / personal", "openai-compat / work"]
        );
        assert_eq!(p.cursor(), 1);
        assert_eq!(p.quota_focus(), Some((work.clone(), None)));
        p.set_models(&personal, vec!["personal-model".into()]);
        p.set_login(&work, None);
        assert_eq!(
            p.key(KeyCode::Enter),
            Outcome::Login {
                provider: work.clone(),
            }
        );
        assert_eq!(p.title(), "model · openai-compat/work");
        p.set_models(&personal, vec!["updated-personal-model".into()]);
        assert_eq!(p.rows(), ["login required · ↵ sign in"]);
        p.set_models(&work, vec!["work-model".into()]);
        p.key(KeyCode::Enter);
        assert_eq!(
            p.key(KeyCode::Enter),
            Outcome::Pick {
                provider: work,
                model: "work-model".into(),
                effort: None,
            }
        );
        p.key(KeyCode::Esc);
        p.key(KeyCode::Esc);
        p.key(KeyCode::Up);
        assert_eq!(p.quota_focus(), Some((personal.clone(), None)));
        p.key(KeyCode::Enter);
        assert_eq!(p.rows(), ["updated-personal-model"]);
        p.key(KeyCode::Enter);
        assert_eq!(
            p.key(KeyCode::Enter),
            Outcome::Pick {
                provider: personal,
                model: "updated-personal-model".into(),
                effort: None,
            }
        );
    }

    #[test]
    fn an_unknown_current_provider_falls_back_to_the_top() {
        let p = Picker::new(names(), &id("gone"));
        assert_eq!(p.cursor(), 0);
    }

    #[test]
    fn moving_clamps_at_both_ends() {
        let mut p = picker();
        assert_eq!(p.key(KeyCode::Down), Outcome::Stay);
        assert_eq!(p.cursor(), 1, "ran off the bottom");

        p.key(KeyCode::Up);
        p.key(KeyCode::Up);
        assert_eq!(p.cursor(), 0, "ran off the top");
    }

    #[test]
    fn enter_descends_into_the_models_of_the_selected_provider() {
        let mut p = picker();
        assert_eq!(p.key(KeyCode::Enter), Outcome::Stay);

        assert_eq!(p.rows(), ["gpt-5.6-sol", "gpt-5.6-terra"]);
        assert_eq!(p.title(), "model · openai-compat");
        // A fresh level starts at the top, not at whatever index we came from.
        assert_eq!(p.cursor(), 0);
    }

    #[test]
    fn descending_reads_the_provider_under_the_cursor_not_the_current_one() {
        let mut p = picker();
        p.key(KeyCode::Up);
        p.key(KeyCode::Enter);

        assert_eq!(p.rows(), ["claude-sonnet-4-6"]);
        assert_eq!(p.title(), "model · anthropic");
    }

    #[test]
    fn unavailable_models_are_listed_greyed_with_their_reason_and_never_picked() {
        let mut p = Picker::new(vec![id("kimi-code")], &id("kimi-code"));
        p.set_catalog(
            &id("kimi-code"),
            vec![ModelChoice {
                id: "gemini-3.8-flash-tiered".into(),
                info: pb::GetModelInfoResponse {
                    display_name: None,
                    ..Default::default()
                },
            }],
            vec![pb::UnavailableModel {
                name: "Gemini 4 Argon".into(),
                reason: "Gemini 4 Argon is currently available to Ultra plan subscribers.".into(),
                ..Default::default()
            }],
        );
        p.key(KeyCode::Enter);
        assert_eq!(
            p.rows(),
            [
                "gemini-3.8-flash-tiered",
                "Gemini 4 Argon · Gemini 4 Argon is currently available to Ultra plan subscribers.",
            ]
        );
        assert!(!p.is_unavailable(0));
        assert!(p.is_unavailable(1));

        // The cursor may rest on it, but nothing descends or picks.
        p.key(KeyCode::Down);
        assert_eq!(p.cursor(), 1);
        for key in [KeyCode::Enter, KeyCode::Right, KeyCode::Tab] {
            assert_eq!(p.key(key), Outcome::Stay);
            assert_eq!(p.title(), "model · kimi-code");
        }
        p.key(KeyCode::Up);
        assert_eq!(p.key(KeyCode::Enter), Outcome::Stay);
        assert_eq!(p.title(), "effort · kimi-code/gemini-3.8-flash-tiered");
        assert!(!p.is_unavailable(0), "effort rows are never unavailable");
    }

    #[test]
    fn display_names_do_not_change_the_model_id_or_effort_being_picked() {
        let mut p = Picker::new(vec![id("kimi-code")], &id("kimi-code"));
        p.set_catalog(
            &id("kimi-code"),
            vec![ModelChoice {
                id: "gemini-4-argon-medium".into(),
                info: pb::GetModelInfoResponse {
                    display_name: Some("Gemini 4 Argon".into()),
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                    default_effort: Some("medium".into()),
                    ..Default::default()
                },
            }],
            Vec::new(),
        );
        p.key(KeyCode::Enter);
        assert_eq!(p.rows(), ["Gemini 4 Argon [gemini-4-argon-medium]"]);
        assert_eq!(
            p.model_label(0),
            Some(("Gemini 4 Argon", "gemini-4-argon-medium"))
        );
        p.key(KeyCode::Enter);
        assert_eq!(
            p.title(),
            "effort · kimi-code/Gemini 4 Argon [gemini-4-argon-medium]"
        );
        assert_eq!(p.rows(), ["default (medium)", "low", "medium", "high"]);
        assert!(
            p.model_label(0).is_none(),
            "an effort row is not a model id"
        );
        for _ in 0..3 {
            p.key(KeyCode::Down);
        }
        assert_eq!(
            p.key(KeyCode::Enter),
            Outcome::Pick {
                provider: id("kimi-code"),
                model: "gemini-4-argon-medium".into(),
                effort: Some("high".into()),
            }
        );
    }

    #[test]
    fn missing_blank_and_identical_display_names_fall_back_to_the_id() {
        for name in [None, Some(""), Some(" \t"), Some("opaque-id")] {
            let mut p = Picker::new(vec![id("provider")], &id("provider"));
            p.set_catalog(
                &id("provider"),
                vec![ModelChoice {
                    id: "opaque-id".into(),
                    info: pb::GetModelInfoResponse {
                        display_name: name.map(String::from),
                        ..Default::default()
                    },
                }],
                Vec::new(),
            );
            p.key(KeyCode::Enter);
            assert_eq!(p.rows(), ["opaque-id"]);
            assert!(p.model_label(0).is_none());
            p.key(KeyCode::Enter);
            assert_eq!(p.title(), "effort · provider/opaque-id");
            assert!(p.heading_label().is_none());
        }
    }

    #[test]
    fn model_then_effort_completes_the_pick() {
        let mut p = picker();
        p.key(KeyCode::Enter);
        p.key(KeyCode::Down);

        assert_eq!(p.key(KeyCode::Enter), Outcome::Stay);
        assert_eq!(p.title(), "effort · openai-compat/gpt-5.6-terra");
        assert_eq!(p.rows(), ["default"]);
        assert_eq!(
            p.key(KeyCode::Enter),
            Outcome::Pick {
                provider: id("openai-compat"),
                model: "gpt-5.6-terra".into(),
                effort: None,
            }
        );
    }

    #[test]
    fn effort_level_shows_the_live_options_and_named_default() {
        let mut p = Picker::new(vec![id("openai-compat")], &id("openai-compat"));
        p.set_catalog(
            &id("openai-compat"),
            vec![ModelChoice {
                id: "gpt-5.6-sol".into(),
                info: pb::GetModelInfoResponse {
                    display_name: None,
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                    default_effort: Some("medium".into()),
                    ..Default::default()
                },
            }],
            Vec::new(),
        );
        p.key(KeyCode::Enter);
        p.key(KeyCode::Enter);

        assert_eq!(p.rows(), ["default (medium)", "low", "medium", "high"]);
        p.key(KeyCode::Down);
        p.key(KeyCode::Down);
        assert_eq!(
            p.key(KeyCode::Enter),
            Outcome::Pick {
                provider: id("openai-compat"),
                model: "gpt-5.6-sol".into(),
                effort: Some("medium".into()),
            }
        );
    }

    #[test]
    fn escape_goes_up_a_level_before_it_closes() {
        let mut p = picker();
        p.key(KeyCode::Enter);

        assert_eq!(
            p.key(KeyCode::Esc),
            Outcome::Stay,
            "closed from the model level"
        );
        assert_eq!(p.title(), "provider");
        // And back where we were, not reset to the top.
        assert_eq!(p.cursor(), 1);

        assert_eq!(p.key(KeyCode::Esc), Outcome::Close);
    }

    #[test]
    fn left_right_h_and_l_work_like_escape_and_enter() {
        for (forward, back) in [
            (KeyCode::Right, KeyCode::Left),
            (KeyCode::Char('l'), KeyCode::Char('h')),
        ] {
            let mut p = picker();
            p.key(forward);
            assert_eq!(p.title(), "model · openai-compat");
            p.key(back);
            assert_eq!(p.title(), "provider");
        }
    }

    #[test]
    fn a_provider_offering_nothing_cannot_be_entered() {
        // Descending into an empty list strands the user with no way to choose
        // and no indication why.
        let mut p = {
            let mut p = Picker::new(vec![id("bare")], &id("bare"));
            p.set_models(&id("bare"), vec![]);
            p
        };
        assert_eq!(p.key(KeyCode::Enter), Outcome::Stay);
        assert_eq!(p.title(), "provider", "descended into an empty list");
    }

    #[test]
    fn login_row_requests_frontend_authentication_and_can_then_load() {
        let mut p = Picker::new(vec![id("kimi-code")], &id("kimi-code"));
        p.set_login(&id("kimi-code"), None);
        assert_eq!(
            p.key(KeyCode::Enter),
            Outcome::Login {
                provider: id("kimi-code")
            }
        );
        assert_eq!(p.rows(), ["login required · ↵ sign in"]);

        p.set_loading(&id("kimi-code"));
        assert_eq!(p.rows(), ["loading…"]);
        p.set_models(&id("kimi-code"), vec!["gemini".into()]);
        assert_eq!(p.rows(), ["gemini"]);
    }

    #[test]
    fn an_unavailable_provider_explains_itself_but_cannot_be_selected() {
        let mut p = Picker::new(vec![id("external")], &id("external"));
        p.set_unavailable(&id("external"), "missing token".into());
        p.key(KeyCode::Enter);
        assert_eq!(p.rows(), ["unavailable: missing token"]);
        assert_eq!(p.key(KeyCode::Enter), Outcome::Stay);
    }

    #[test]
    fn a_picker_opens_before_any_catalog_arrives() {
        // The provider list is local, so the keystroke opens the window; the
        // catalogs fill in underneath.
        let p = Picker::new(names(), &id("openai-compat"));
        assert_eq!(p.rows(), ["anthropic", "openai-compat"]);
        assert!(!p.is_loading(), "the provider list never waits on anything");
    }

    #[test]
    fn descending_before_the_catalog_lands_says_it_is_waiting() {
        let mut p = Picker::new(names(), &id("openai-compat"));
        p.key(KeyCode::Enter);

        assert!(p.is_loading());
        assert_eq!(p.rows(), ["loading…"], "an empty list reads as failure");
        assert!(p.title().contains("loading"), "{}", p.title());
        // And there is nothing to choose yet.
        assert_eq!(p.key(KeyCode::Enter), Outcome::Stay);
    }

    #[test]
    fn a_catalog_arriving_replaces_the_loading_row_in_place() {
        let mut p = Picker::new(names(), &id("openai-compat"));
        p.key(KeyCode::Enter);
        p.set_models(&id("openai-compat"), vec!["gpt-5.6-sol".into()]);

        assert!(!p.is_loading());
        assert_eq!(p.rows(), ["gpt-5.6-sol"]);
        // Still inside the same provider, so the wait cost the user nothing.
        assert_eq!(p.key(KeyCode::Enter), Outcome::Stay);
        assert_eq!(p.rows(), ["default"]);
        assert_eq!(
            p.key(KeyCode::Enter),
            Outcome::Pick {
                provider: id("openai-compat"),
                model: "gpt-5.6-sol".into(),
                effort: None,
            }
        );
    }

    #[test]
    fn a_catalog_for_a_provider_we_left_is_ignored() {
        let mut p = Picker::new(names(), &id("openai-compat"));
        p.set_models(&id("gone"), vec!["x".into()]);
        assert_eq!(p.rows(), ["anthropic", "openai-compat"]);
    }

    #[test]
    fn an_empty_registry_closes_rather_than_panicking() {
        let mut p = Picker::new(vec![], &id("none"));
        assert!(p.is_empty());
        assert_eq!(p.key(KeyCode::Enter), Outcome::Close);
        assert_eq!(p.key(KeyCode::Down), Outcome::Stay);
    }

    #[test]
    fn height_covers_the_list_plus_its_chrome() {
        let mut p = picker();
        assert_eq!(p.height(), 4, "two providers, a title and a hint");

        p.key(KeyCode::Enter);
        assert_eq!(p.height(), 4, "two models, a title and a hint");
    }

    #[test]
    fn unhandled_keys_are_swallowed_rather_than_closing() {
        // Typing into a picker should not dismiss it and drop the character
        // into the prompt behind it.
        let mut p = picker();
        assert_eq!(p.key(KeyCode::Char('x')), Outcome::Stay);
        assert_eq!(p.key(KeyCode::Backspace), Outcome::Stay);
    }
}
