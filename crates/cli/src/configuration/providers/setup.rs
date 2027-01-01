//! First-run provider setup (docs/specs/setup.md): what can be set up, and
//! checking and saving one provider. The host's side; frontends only draw it.

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bruh_config::{Config, ConfigHandle, Selection};
use bruh_core::provider::{Provider, ProviderId};
use bruh_proto::pb;
use bruh_web::{SetupRequest, SetupResult};
use serde_json::Value;

use super::{LiveProviders, Pay, Registration, build_instance, instance_ids, variable_set};

/// How long a provider may take to list its models.
const LIST: Duration = Duration::from_secs(30);
/// How long a server on this machine may take to show that it is there.
const PROBE: Duration = Duration::from_millis(500);

pub(crate) struct Setup {
    live: LiveProviders,
    config: ConfigHandle<Config>,
    paths: Paths,
    /// What a save made the host's default, over the one it started with.
    selected: Mutex<Option<Selection>>,
    /// One save at a time: two would overwrite each other's choice.
    saving: tokio::sync::Mutex<()>,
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
            selected: Mutex::default(),
            saving: Default::default(),
        }
    }

    /// What new conversations run on, once a save chose it.
    pub(crate) fn selected(&self) -> Option<Selection> {
        self.selected.lock().unwrap().clone()
    }

    fn row<'a>(&self, config: &Config, kind: &'a dyn Registration, id: ProviderId) -> Row<'a> {
        let entry = self.live.kinds().entry(config, &id).unwrap_or_default();
        let set = |setting: &str| entry[setting].as_str().map(String::from);
        let setup = kind.setup();
        let key_in_config = setup.key.is_some_and(|key| set(key.setting).is_some());
        let key_found = match setup.key {
            Some(_) if key_in_config => "key in config.yaml".into(),
            Some(_) if self.live.keys().iter().any(|(stored, _)| *stored == id) => {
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

    async fn describe(&self, row: Row<'_>) -> (u8, pb::SetupProvider) {
        let Some(provider) = self.live.registry().get(&row.id) else {
            return (u8::MAX, pb::SetupProvider::default());
        };
        let problem = provider.ready().err().map(|error| format!("{error:#}"));
        // A local server needs no key, so its provider always says it is ready.
        let found = match &row.address {
            _ if problem.is_some() => None,
            Some((address, chosen)) => match probe(address).await {
                Probe::Models(1) => Some("running, 1 model".into()),
                Probe::Models(n) => Some(format!("running, {n} models")),
                Probe::Remote if *chosen => Some(address.clone()),
                Probe::Remote | Probe::Silent => None,
            },
            None if !row.key_found.is_empty() => Some(row.key_found.clone()),
            None if row.kind.has_interactive() => Some("signed in".into()),
            None => Some("ready".into()),
        };
        let setup = row.kind.setup();
        let (rank, heading) = match (&found, setup.pay) {
            (Some(_), _) => (0, "Works on this machine"),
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
            takes_key: setup.key.is_some() && !row.key_in_config,
            key_url: setup.key.map(|key| key.url).unwrap_or_default().into(),
            key_found: row.key_found,
            // The key in config.yaml would go to whatever address is set here.
            address: row
                .address
                .filter(|_| !row.key_in_config)
                .map(|(address, _)| address),
            interactive_login: row.kind.has_interactive(),
            login_notice: row.kind.login_notice().map(String::from),
            ..Default::default()
        };
        (rank, provider)
    }

    async fn check_and_save(&self, request: &SetupRequest) -> Result<SetupResult, Refused> {
        let id = &request.provider;
        let config = self.config.current().value.clone();
        let kind = self
            .live
            .kinds()
            .kind(&id.kind)
            .filter(|kind| instance_ids(kind.as_ref(), &config).contains(id))
            .with_context(|| format!("unknown provider `{id}`"))?
            .clone();
        let row = self.row(&config, kind.as_ref(), id.clone());
        let setup = kind.setup();
        let takes_key = setup.key.is_some() && !row.key_in_config;
        if request.key.is_some() && !takes_key {
            return Err(anyhow::anyhow!("setup stores no key for `{id}`").into());
        }

        let mut draft = (*config).clone();
        let mut address = None;
        if let Some(new) = &request.address {
            let server = setup
                .server
                .filter(|_| !row.key_in_config)
                .with_context(|| format!("setup saves no address for `{id}`"))?;
            let new = new.trim_end_matches('/');
            let in_use = row.address.as_ref().map(|(address, _)| address.as_str());
            if in_use.map(|address| address.trim_end_matches('/')) != Some(new) {
                check_address(new).map_err(Refused::Problem)?;
                set(&mut draft, id, server.setting, new)?;
                address = Some((server.setting, new.to_string()));
            }
        }
        // An empty key is none, and a stored one never goes to a new address.
        let key = match &request.key {
            Some(key) => Some(Some(key.as_str()).filter(|key| !key.is_empty())),
            None => address.is_some().then_some(None),
        };
        let mut keys = self.live.keys();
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
        let model = match &request.model {
            Some(model) => model.clone(),
            None if request.unchecked => provider.default_model().to_string(),
            None => match default_model(&*provider).await? {
                Ok(model) => model,
                Err(models) => {
                    return Ok(SetupResult::ChooseModel(Box::new(pb::SetupModels {
                        models,
                        ..Default::default()
                    })));
                }
            },
        };

        let selection = request.select.then(|| Selection {
            provider: id.clone(),
            model: model.clone(),
            effort: None,
        });
        let (paths, owned) = (self.paths.clone(), id.clone());
        let stored = key.map(|key| key.map(|key| zeroize::Zeroizing::new(key.to_string())));
        let saved = selection.clone();
        tokio::task::spawn_blocking(move || {
            let address = address
                .as_ref()
                .map(|(setting, value)| (*setting, value.as_str()));
            bruh_config::save_provider_setup(&paths.config, &owned, address, saved, || {
                if let Some(key) = stored {
                    let key = key.as_ref().map(|key| key.as_str());
                    bruh_config::save_key(&paths.credentials, &owned, key)?;
                }
                Ok(())
            })
        })
        .await
        .context("saving was interrupted")?
        .map_err(Refused::Problem)?;
        if let Some(key) = key {
            self.live.set_key(id, key);
        }
        if let Some(selection) = selection {
            *self.selected.lock().unwrap() = Some(selection);
        }
        // Answer once a conversation would find the instance.
        self.config.settle().await.map_err(anyhow::Error::from)?;
        self.live.settle().await;
        Ok(SetupResult::Saved(Box::new(pb::SetupSaved {
            model,
            ..Default::default()
        })))
    }
}

/// Why nothing was saved.
enum Refused {
    /// A person can correct it.
    Problem(anyhow::Error),
    /// The request makes no sense, or the host failed.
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
        let described = rows.map(|row| self.describe(row));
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

    async fn save(&self, request: SetupRequest) -> Result<SetupResult> {
        let _saving = self
            .saving
            .try_lock()
            .ok()
            .context("another provider setup is in progress")?;
        // Providers redact their own key; this holds for what they forget.
        let redact = |error: anyhow::Error| {
            let message = format!("{error:#}");
            match &request.key {
                Some(key) if !key.is_empty() => message.replace(key.as_str(), "•••"),
                _ => message,
            }
        };
        match self.check_and_save(&request).await {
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

fn set(config: &mut Config, id: &ProviderId, setting: &str, value: &str) -> Result<()> {
    let instances = config.providers.entry(id.kind.clone()).or_default();
    let entry = instances.entry(id.name.clone()).or_default();
    let mut settings = serde_json::to_value(&*entry)?;
    if settings.is_null() {
        settings = Value::Object(Default::default());
    }
    settings[setting] = value.into();
    *entry = serde_json::from_value(settings)?;
    Ok(())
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
        let list = answer.error_for_status().ok()?.json::<Value>().await.ok()?;
        Some(list["data"].as_array()?.len())
    };
    models.await.map_or(Probe::Silent, Probe::Models)
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
