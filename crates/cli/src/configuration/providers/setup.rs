//! First-run provider setup (docs/specs/setup.md): what can be set up, and
//! checking and saving one provider. The host's side; frontends only draw it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bruh_config::{Config, ConfigHandle, Selection};
use bruh_core::provider::{Provider, ProviderId};
use bruh_proto::pb;
use bruh_web::{SetupRequest, SetupResult};
use serde_json::Value;

use super::{
    LiveProviders, Pay, Registration, build_instance, has_instance, instance_ids, put_setting,
    variable_set,
};

/// How long a provider may take to list its models.
const LIST: Duration = Duration::from_secs(30);
/// How long a server on this machine may take to show that it is there.
const PROBE: Duration = Duration::from_millis(500);
const RESTART: &str = "Server address changed. Restart this host to use the new settings.";

pub(crate) struct Setup {
    live: LiveProviders,
    config: ConfigHandle<Config>,
    paths: Paths,
    #[cfg(test)]
    before_replace: Option<fn(&Paths)>,
    #[cfg(test)]
    before_key: Option<Arc<tokio::sync::Barrier>>,
    /// Last usable selection, over the one the host started with.
    selected: Arc<Mutex<Option<Selection>>>,
    /// One save at a time: two would overwrite each other's choice.
    saving: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone)]
pub(crate) struct Paths {
    pub config: std::path::PathBuf,
    pub credentials: std::path::PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            config: bruh_config::default_path(),
            credentials: bruh_config::credentials_path(),
        }
    }
}

/// What an instance has now, from the configuration and the environment.
struct Row<'a> {
    id: ProviderId,
    kind: &'a dyn Registration,
    /// `config.yaml` sets the key, so setup cannot: that one would win.
    key_in_config: bool,
    key_found: String,
    /// A server's address, and whether anyone chose it.
    address: Option<(String, bool)>,
}

impl Setup {
    pub(crate) fn new(live: LiveProviders, config: ConfigHandle<Config>, paths: Paths) -> Self {
        Self {
            live,
            config,
            paths,
            #[cfg(test)]
            before_replace: None,
            #[cfg(test)]
            before_key: None,
            selected: Default::default(),
            saving: Default::default(),
        }
    }

    /// An implicit server reports ready even with nothing listening. Only a
    /// chosen endpoint or credential makes it evidence of prior setup; never
    /// probe it (or list models) just to decide whether to offer setup.
    pub(crate) fn first_run(&self, providers: &[bruh_web::ProviderChoice]) -> bool {
        let config = self.config.current();
        let configured = |config: &Config| {
            config
                .providers
                .values()
                .any(|instances| !instances.is_empty())
        };
        !providers.is_empty()
            && self.selected().is_none()
            && config.value.selection.is_none()
            && !configured(&config.value)
            && !configured(&self.live.applied().current())
            && self.live.no_stored_keys()
            && !providers.iter().any(|provider| {
                if !provider.available {
                    return false;
                }
                let Some(kind) = self.live.kinds().kind(&provider.id.kind) else {
                    return true;
                };
                let setup = kind.setup();
                setup.server.is_none_or(|server| {
                    variable_set(server.variable).is_some()
                        || setup
                            .key
                            .is_some_and(|key| variable_set(key.variable).is_some())
                })
            })
    }

    pub(crate) fn selected(&self) -> Option<Selection> {
        self.selected.lock().unwrap().clone()
    }

    /// The embedded picker's blocking worker. Serialize with selecting saves:
    /// the watcher may see their selection before the key, or even on failure.
    pub(crate) fn save_selection(&self, selection: Selection) -> Result<()> {
        let _saving = self.saving.blocking_lock();
        bruh_config::save_selection(&self.paths.config, selection.clone())?;
        let mut selected = self.selected.lock().unwrap();
        if selected.is_some() {
            *selected = Some(selection);
        }
        Ok(())
    }

    /// Every key a check of `request` may use.
    fn keys_of(&self, request: &SetupRequest) -> Vec<zeroize::Zeroizing<String>> {
        let id = &request.provider;
        let declared = self
            .live
            .kinds()
            .kind(&id.kind)
            .and_then(|kind| kind.setup().key);
        let in_use = declared.map(|key| {
            let config = self.config.current().value.clone();
            let config = self
                .live
                .kinds()
                .with_stored_keys(&config, &self.live.keys_for(&config));
            let entry = self.live.kinds().entry(&config, id).unwrap_or_default();
            let set = entry[key.setting].as_str().map(String::from);
            [set, variable_set(key.variable)]
        });
        let entered = request.key.as_ref().map(|key| key.to_string());
        let keys = in_use.into_iter().flatten().chain([entered]).flatten();
        keys.filter(|key| !key.trim().is_empty())
            .map(zeroize::Zeroizing::new)
            .collect()
    }

    fn row<'a>(&self, config: &Config, kind: &'a dyn Registration, id: ProviderId) -> Row<'a> {
        let entry = self.live.kinds().entry(config, &id).unwrap_or_default();
        let set = |setting: &str| entry[setting].as_str().map(String::from);
        let setup = kind.setup();
        let key_in_config = setup.key.is_some_and(|key| set(key.setting).is_some());
        let key_found = match setup.key {
            Some(_) if key_in_config => "key in config.yaml".into(),
            Some(_)
                if self
                    .live
                    .keys_for(config)
                    .iter()
                    .any(|(stored, _)| *stored == id) =>
            {
                "stored key".into()
            }
            Some(key) if variable_set(key.variable).is_some() => {
                format!("key in {}", key.variable)
            }
            _ => String::new(),
        };
        let address = setup.server.map(|server| {
            match set(server.setting).or_else(|| variable_set(server.variable)) {
                Some(address) => (address, true),
                None => (server.default.to_string(), false),
            }
        });
        Row {
            id,
            kind,
            key_in_config,
            key_found,
            address,
        }
    }

    async fn describe(&self, mut row: Row<'_>, pending: bool) -> (u8, pb::SetupProvider) {
        let mut problem = if pending {
            row.address = None;
            row.key_found.clear();
            Some(RESTART.into())
        } else if let Some(provider) = self.live.registry().get(&row.id) {
            provider.ready().err().map(|error| format!("{error:#}"))
        } else {
            return (u8::MAX, pb::SetupProvider::default());
        };
        if let Some((address, _)) = &mut row.address
            && let Err(error) = check_address(address)
        {
            // Neither send configured user info on a probe nor expose it in the form.
            address.clear();
            problem = Some(error.to_string());
        }
        // A local server needs no key, so its provider always says it is ready.
        let found = match &row.address {
            _ if problem.is_some() => None,
            Some((address, chosen)) => match probe(address).await {
                Probe::Models(1) => Some("running, 1 model".into()),
                Probe::Models(n) => Some(format!("running, {n} models")),
                Probe::Remote if *chosen => Some(address.clone()),
                Probe::Locked if *chosen && !row.key_found.is_empty() => Some("running".into()),
                Probe::Remote | Probe::Locked | Probe::Silent => None,
            },
            None if !row.key_found.is_empty() => Some(row.key_found.clone()),
            None if row.kind.has_interactive() => Some("signed in".into()),
            None => Some("ready".into()),
        };
        let setup = row.kind.setup();
        let (rank, heading) = match (&found, setup.pay) {
            (Some(_), _) => (0, "Ready"),
            (None, Some(Pay::Subscription)) => (1, "Coding subscription"),
            (None, Some(Pay::Key)) => (2, "API key"),
            (None, Some(Pay::Server)) => (3, "Local or custom server"),
            (None, None) => (4, "Other"),
        };
        // A name only where it tells two instances apart.
        let label = match (setup.label, row.id.is_default()) {
            ("", _) => row.id.label(),
            (label, true) => label.to_string(),
            (label, false) => format!("{label} ({})", row.id.name),
        };
        let provider = pb::SetupProvider {
            id: bruh_web::provider_identity::to_proto(&row.id).into(),
            label,
            summary: setup.summary.into(),
            heading: heading.into(),
            ready: found.is_some(),
            found: found.unwrap_or_default(),
            problem: problem.unwrap_or_default(),
            takes_key: !pending && setup.key.is_some() && !row.key_in_config,
            key_url: setup.key.map(|key| key.url).unwrap_or_default().into(),
            key_found: row.key_found,
            // The key in config.yaml would go to whatever address is set here.
            address: row
                .address
                .filter(|_| !row.key_in_config)
                .map(|(address, _)| address),
            interactive_login: !pending && row.kind.has_interactive(),
            login_notice: row.kind.login_notice().map(String::from),
            requirements: !pending && row.kind.has_requirements(),
            ..Default::default()
        };
        (rank, provider)
    }

    /// Write what was checked, and answer once a conversation would find it.
    fn commit(
        &self,
        id: ProviderId,
        checked: Value,
        key: Option<Option<zeroize::Zeroizing<String>>>,
        address: Option<(&'static str, String)>,
        selection: Option<Selection>,
        saving: tokio::sync::OwnedMutexGuard<()>,
    ) -> impl Future<Output = Result<(), Refused>> + use<> {
        let (live, config, paths) = (self.live.clone(), self.config.clone(), self.paths.clone());
        let selected = self.selected.clone();
        let requested = selection.clone();
        #[cfg(test)]
        let before_replace = self.before_replace;
        #[cfg(test)]
        let before_key = self.before_key.clone();
        async move {
            let _saving = saving;
            let writer = live.clone();
            let target = id.clone();
            let replacement = key.clone();
            let expected = tokio::task::spawn_blocking(move || {
                let address = address
                    .as_ref()
                    .map(|(setting, value)| (*setting, value.as_str()));
                let key = replacement
                    .as_ref()
                    .map(|key| key.as_deref().map(String::as_str));
                let mut changed = false;
                let mut address_saved = false;
                let result = bruh_config::save_provider_setup(
                    &paths.config,
                    &target,
                    address,
                    selection,
                    |current| {
                        ensure!(
                            writer.kinds().entry(current, &target)? == checked,
                            "settings for `{target}` changed; check again"
                        );
                        if let Some(key) = key {
                            // On a move, neither address can use the other's key.
                            let now = if address.is_some() { None } else { key };
                            changed = bruh_config::save_key(&paths.credentials, &target, now)?;
                        }
                        #[cfg(test)]
                        if let Some(inject) = before_replace {
                            inject(&paths);
                        }
                        Ok(())
                    },
                    || {
                        address_saved = true;
                        if let Some(Some(key)) = key {
                            bruh_config::save_key(&paths.credentials, &target, Some(key))?;
                        }
                        Ok(())
                    },
                );
                result.map_err(|error| {
                    if error.is::<bruh_config::Replaced>() {
                        Refused::Error(error)
                    } else if address_saved {
                        Refused::Error(
                            error.context("config.yaml saved, but the new key could not be stored"),
                        )
                    } else if changed && address.is_some() {
                        Refused::Error(error.context(
                            "old key removed, but config.yaml could not be replaced and no new key was stored",
                        ))
                    } else if changed {
                        Refused::Error(
                            error.context(
                                "credentials saved, but config.yaml could not be replaced",
                            ),
                        )
                    } else {
                        Refused::Problem(error)
                    }
                })?;
                let mut expected = checked;
                if let Some((setting, value)) = address {
                    expected[setting] = value.into();
                }
                Ok::<_, Refused>(expected)
            })
            .await
            .context("saving was interrupted")??;
            config
                .settle()
                .await
                .context("saved, but the configuration host stopped")?;
            #[cfg(test)]
            if let Some(gate) = before_key {
                gate.wait().await;
                gate.wait().await;
            }
            let intended = config.with_current(|current| -> Result<Value> {
                ensure!(
                    live.kinds().entry(&current.value, &id)? == expected,
                    "saved, but not in use: settings for `{id}` changed"
                );
                ensure!(
                    requested.is_none() || current.value.selection == requested,
                    "saved, but not in use: the host did not adopt the selection"
                );
                if let Some(key) = key {
                    live.set_key(&current.value, &id, key.as_ref().map(|key| key.as_str()));
                }
                let effective = live
                    .kinds()
                    .with_stored_keys(&current.value, &live.keys_for(&current.value));
                live.kinds().entry(&effective, &id)
            })?;
            live.settle()
                .await
                .context("saved, but not in use: this host could not build its providers")?;
            if live.kinds().entry(&live.applied().current(), &id)? != intended {
                return Err(anyhow::anyhow!(
                    "saved, but not in use: check the server address for {id} and restart"
                )
                .into());
            }
            if requested.is_some() {
                *selected.lock().unwrap() = requested;
            }
            Ok(())
        }
    }

    async fn check_and_save(
        &self,
        request: &SetupRequest,
        saving: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<SetupResult, Refused> {
        let id = &request.provider;
        let config = self.config.current().value.clone();
        let kind = self
            .live
            .kinds()
            .kind(&id.kind)
            .filter(|kind| has_instance(kind.as_ref(), &config, id))
            .with_context(|| format!("unknown provider `{id}`"))?
            .clone();
        if kind.setup().server.is_some() && self.live.effective(&config).1.contains(id) {
            return Err(anyhow::anyhow!(RESTART).into());
        }
        let row = self.row(&config, kind.as_ref(), id.clone());
        let setup = kind.setup();
        let takes_key = setup.key.is_some() && !row.key_in_config;
        if request.key.is_some() && !takes_key {
            return Err(anyhow::anyhow!("setup stores no key for `{id}`").into());
        }

        let storing_key = request.key.as_ref().is_some_and(|key| !key.is_empty());
        if setup.server.is_some() && storing_key && request.address.is_none() {
            return Err(Refused::Problem(anyhow::anyhow!(
                "confirm the server address with its key"
            )));
        }
        let checked = self.live.kinds().entry(&config, id)?;
        let mut draft = (*config).clone();
        let mut address = None;
        if let Some(new) = &request.address {
            let server = setup
                .server
                .filter(|_| !row.key_in_config)
                .with_context(|| format!("setup saves no address for `{id}`"))?;
            let new = new.trim_end_matches('/');
            let in_use = row.address.as_ref().map(|(address, _)| address.as_str());
            check_address(new).map_err(Refused::Problem)?;
            if in_use.map(|address| address.trim_end_matches('/')) != Some(new)
                || (storing_key && checked[server.setting].is_null())
            {
                put_setting(&mut draft, id, server.setting, new);
                address = Some((server.setting, new.to_string()));
            }
        }
        // An empty key is none, and a stored one never goes to a new address.
        let key = match &request.key {
            Some(key) => Some(Some(key.as_str()).filter(|key| !key.is_empty())),
            None => address.is_some().then_some(None),
        };
        let mut keys = self.live.keys_for(&config);
        if let Some(key) = key {
            keys = keys.with(id, key);
        }
        let entry = self
            .live
            .kinds()
            .entry(&self.live.kinds().with_stored_keys(&draft, &keys), id)?;
        let provider =
            build_instance(kind.as_ref(), id.clone(), entry).map_err(Refused::Problem)?;
        provider.ready().map_err(Refused::Problem)?;
        // Reading the list is the check, also where the model is already chosen.
        let model = if request.unchecked {
            let default = || provider.default_model().to_string();
            request.model.clone().unwrap_or_else(default)
        } else {
            match (&request.model, default_model(&*provider).await?) {
                (Some(model), _) => model.clone(),
                (None, Ok(model)) => model,
                (None, Err(_)) if !request.select => provider.default_model().to_string(),
                (None, Err(models)) => {
                    return Ok(SetupResult::ChooseModel(Box::new(pb::SetupModels {
                        models,
                        ..Default::default()
                    })));
                }
            }
        };

        let selection = request.select.then(|| Selection {
            provider: id.clone(),
            model: model.clone(),
            effort: None,
        });
        let key = key.map(|key| key.map(|key| zeroize::Zeroizing::new(key.to_string())));
        // From here on a caller who leaves changes nothing: the files and the
        // running host have to agree.
        let commit = self.commit(id.clone(), checked, key, address, selection, saving);
        let saved = tokio::spawn(commit).await;
        saved.context("saving was interrupted")??;
        Ok(SetupResult::Saved(Box::new(pb::SetupSaved {
            model,
            ..Default::default()
        })))
    }
}

/// Why it is not saved and in use.
enum Refused {
    /// Nothing was saved, and a person can correct it.
    Problem(anyhow::Error),
    /// The request makes no sense, or the host failed: after saving, if the
    /// message says so.
    Error(anyhow::Error),
}

impl From<anyhow::Error> for Refused {
    fn from(error: anyhow::Error) -> Self {
        Self::Error(error)
    }
}

#[async_trait]
impl bruh_web::ProviderSetup for Setup {
    async fn list(&self) -> pb::GetProviderSetupResponse {
        let config = self.config.current().value.clone();
        let kinds = self.live.kinds();
        let rows = kinds.providers.iter().flat_map(|kind| {
            let ids = instance_ids(kind.as_ref(), &config);
            let row = |id| self.row(&config, kind.as_ref(), id);
            ids.into_iter().map(row).collect::<Vec<_>>()
        });
        let (_, waiting) = self.live.effective(&config);
        let described = rows.map(|row| {
            let pending = waiting.contains(&row.id);
            self.describe(row, pending)
        });
        let mut rows = futures_util::future::join_all(described).await;
        // An instance the registry does not have (yet).
        rows.retain(|(rank, _)| *rank != u8::MAX);
        rows.sort_by_key(|(rank, _)| *rank);
        pb::GetProviderSetupResponse {
            providers: rows.into_iter().map(|(_, provider)| provider).collect(),
            credentials_path: bruh_tui::display_path(&self.paths.credentials),
            config_path: bruh_tui::display_path(&self.paths.config),
            ..Default::default()
        }
    }

    async fn prepare(&self, id: ProviderId, install: bool) -> Result<Vec<pb::SetupRequirement>> {
        let _guard = self
            .saving
            .try_lock()
            .ok()
            .context("another provider setup is in progress")?;
        let kinds = self.live.kinds();
        let kind = kinds
            .kind(&id.kind)
            .with_context(|| format!("unknown provider `{id}`"))?;
        if kind.setup().server.is_some()
            && self
                .live
                .effective(&self.config.current().value)
                .1
                .contains(&id)
        {
            bail!(RESTART);
        }
        let settings = kinds.settings(&self.live.applied().current(), &id)?;
        // The hook can see the same effective key as its provider. Never send it
        // back, even if a diagnostic includes the offending value.
        let keys = kind.setup().key.map(|key| {
            [
                settings[key.setting].as_str().map(String::from),
                variable_set(key.variable),
            ]
        });
        let redact = |text: String| {
            keys.iter()
                .flatten()
                .flatten()
                .filter(|key| !key.is_empty())
                .fold(text, |text, key| text.replace(key, "•••"))
        };
        let check = async { kind.prepare(settings, install)?.await };
        let mut lines = tokio::time::timeout(Duration::from_secs(300), check)
            .await
            .context("provider setup timed out after five minutes")?
            .map_err(|error| anyhow::anyhow!(redact(format!("{error:#}"))))?;
        for line in &mut lines {
            for field in [&mut line.text, &mut line.action, &mut line.error] {
                *field = redact(std::mem::take(field));
            }
        }
        Ok(lines)
    }

    async fn save(&self, request: SetupRequest) -> Result<SetupResult> {
        let saving = self
            .saving
            .clone()
            .try_lock_owned()
            .ok()
            .context("another provider setup is in progress")?;
        // Providers redact their own key; this holds for what they forget.
        let keys = self.keys_of(&request);
        let redact = |error: anyhow::Error| {
            keys.iter().fold(format!("{error:#}"), |message, key| {
                message.replace(key.as_str(), "•••")
            })
        };
        match self.check_and_save(&request, saving).await {
            Ok(result) => Ok(result),
            Err(Refused::Problem(error)) => Ok(SetupResult::Problem(Box::new(pb::SetupProblem {
                message: redact(error),
                ..Default::default()
            }))),
            Err(Refused::Error(error)) => bail!(redact(error)),
        }
    }
}

/// The model to start with, or those to choose from. Reading the list is what
/// checks the key and the address.
async fn default_model(
    provider: &dyn Provider,
) -> Result<std::result::Result<String, Vec<String>>, Refused> {
    let listed = tokio::time::timeout(LIST, provider.models()).await;
    let mut models = listed
        .ok()
        .with_context(|| format!("no answer within {} seconds", LIST.as_secs()))
        .map_err(Refused::Problem)?;
    if let Some(error) = provider.catalog_error() {
        return Err(Refused::Problem(anyhow::anyhow!(error)));
    }
    let default = provider.default_model();
    if models.is_empty() || models.iter().any(|model| model == default) {
        return Ok(Ok(default.to_string()));
    }
    if models.len() == 1 {
        return Ok(Ok(models.remove(0)));
    }
    Ok(Err(models))
}

fn check_address(address: &str) -> Result<()> {
    let url = reqwest::Url::parse(address)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .context("The address must start with http:// or https://")?;
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Put the key in its own field, not in the address"
    );
    Ok(())
}

enum Probe {
    /// It answered with this many models.
    Models(usize),
    /// It wants a key, which looking never sends.
    Locked,
    /// It is on this machine and did not.
    Silent,
    /// It is elsewhere, and was not asked.
    Remote,
}

/// Whether the server at `address` is there, if it is on this machine: one
/// request without a credential.
async fn probe(address: &str) -> Probe {
    let local = reqwest::Url::parse(address).is_ok_and(|url| match url.host_str() {
        Some("localhost") => true,
        Some(host) => host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    });
    if !local {
        return Probe::Remote;
    }
    let models = async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(PROBE)
            .build()
            .ok()?;
        let url = format!("{}/models", address.trim_end_matches('/'));
        let answer = client.get(url).send().await.ok()?;
        if matches!(answer.status().as_u16(), 401 | 403) {
            return Some(Probe::Locked);
        }
        let list = answer.error_for_status().ok()?.json::<Value>().await.ok()?;
        Some(Probe::Models(list["data"].as_array()?.len()))
    };
    models.await.unwrap_or(Probe::Silent)
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
