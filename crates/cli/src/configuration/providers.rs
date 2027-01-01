//! Startup composition of independently configured provider instances.

use std::collections::BTreeSet;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use bruh_config::{Config, StoredKeys};
use bruh_core::provider::{Instance, Provider, ProviderId, ProviderLogin, Providers};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

pub(super) mod builtins;
mod live;
mod login;
mod setup;

pub(crate) use live::{AppliedConfig, LiveProviders};

use login::ConfiguredLogins;
pub use login::LoginFlow;
#[cfg(test)]
pub(crate) use setup::Paths;
pub(crate) use setup::Setup;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(crate) struct ProviderKinds {
    providers: Vec<Arc<dyn Registration>>,
}

impl ProviderKinds {
    /// Register a new provider kind. Built-in registrations cannot be replaced.
    /// An invalid or duplicate name returns an error and leaves this set unchanged.
    pub fn register_provider<S: DeserializeOwned + 'static>(
        &mut self,
        kind: ProviderKind<S>,
    ) -> Result<()> {
        ProviderId::default_instance(&kind.name).validate()?;
        ensure!(
            self.kind(&kind.name).is_none(),
            "provider type `{}` is already registered",
            kind.name
        );
        kind.validate_actions()?;
        self.providers.push(Arc::new(kind));
        Ok(())
    }

    fn kind(&self, name: &str) -> Option<&Arc<dyn Registration>> {
        self.providers.iter().find(|kind| kind.name() == name)
    }

    pub(crate) fn instances(&self, config: &Config) -> Result<Providers> {
        let mut providers = Providers::new();
        for provider in self.build(config, |_, _| None)? {
            providers.register(provider);
        }
        Ok(providers)
    }

    /// Construct every instance `config` names, asking `reuse` first for an
    /// existing instance with exactly these settings. All or nothing.
    fn build(
        &self,
        config: &Config,
        reuse: impl Fn(&ProviderId, &Value) -> Option<Arc<dyn Provider>>,
    ) -> Result<Vec<Arc<dyn Provider>>> {
        for kind in config.providers.keys() {
            ensure!(
                self.kind(kind).is_some(),
                "unknown provider type `{kind}` (have: {})",
                self.providers
                    .iter()
                    .map(|kind| kind.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let mut providers = Vec::new();
        for kind in &self.providers {
            let name = kind.name();
            let mut add = |id: ProviderId, settings: Value| -> Result<()> {
                let provider = match reuse(&id, &settings) {
                    Some(provider) => provider,
                    None => build_instance(kind.as_ref(), id, settings)?,
                };
                providers.push(provider);
                Ok(())
            };
            match config.providers.get(name) {
                Some(instances) => {
                    for (instance, settings) in instances {
                        let id = ProviderId::new(name, instance);
                        id.validate()?;
                        let settings = serde_json::to_value(settings)
                            .with_context(|| settings_context(&id))?;
                        add(id, settings)?;
                    }
                }
                None if kind.has_default() => add(ProviderId::default_instance(name), Value::Null)?,
                None => {}
            }
        }
        Ok(providers)
    }

    /// The instances for `next`, keeping every instance of `current` whose
    /// settings are the same in `previous` (its quota cache, sign-in state and
    /// clients survive), and constructing only added or changed ones.
    pub(crate) fn rebuild(
        &self,
        previous: &Config,
        next: &Config,
        current: &Providers,
    ) -> Result<Vec<Arc<dyn Provider>>> {
        self.build(next, |id, settings| {
            let unchanged = self
                .entry(previous, id)
                .is_ok_and(|before| before == *settings);
            unchanged.then(|| current.get(id)).flatten()
        })
    }

    /// `config` with each stored key as the setting its kind declared, where
    /// the file does not set that itself. Everything that reads settings reads
    /// this one, so a stored key is an ordinary one to providers and plugins.
    pub(crate) fn with_stored_keys(&self, config: &Config, keys: &StoredKeys) -> Config {
        let mut config = config.clone();
        for (id, key) in keys.iter() {
            // Every kind refuses a blank key, which would stop bruh from starting.
            if key.trim().is_empty() {
                continue;
            }
            let Some(kind) = self.kind(&id.kind) else {
                continue;
            };
            let Some(setting) = kind.setup().key.map(|key| key.setting) else {
                continue;
            };
            if !has_instance(kind.as_ref(), &config, id) {
                continue;
            }
            let set = self.entry(&config, id).unwrap_or_default();
            if set[setting].is_null() {
                put_setting(&mut config, id, setting, key);
            }
        }
        config
    }

    /// Whether setup can store a key for `kind` that only `logout` removes.
    pub(crate) fn logout_removes_key(&self, kind: &str) -> bool {
        self.kind(kind)
            .is_some_and(|kind| kind.setup().key.is_some() && !kind.has_logout())
    }

    /// How to choose a provider without a terminal: every instance a variable
    /// can hold the key of, those that are set first.
    pub(crate) fn key_help(&self, config: &Config) -> String {
        let mut rows = Vec::new();
        for kind in &self.providers {
            let Some(KeySetup {
                variable, setting, ..
            }) = kind.setup().key
            else {
                continue;
            };
            let set = variable_set(variable).is_some();
            let mut ids = instance_ids(kind.as_ref(), config);
            // Its own key wins over the variable.
            ids.retain(|id| {
                self.entry(config, id)
                    .is_ok_and(|entry| entry[setting].is_null())
            });
            rows.extend(ids.into_iter().map(|id| (!set, variable, id)));
        }
        rows.sort_by_key(|(unset, ..)| *unset);
        let mut help = String::from(
            "Run `bruh --setup` in a terminal to set up a provider, or set a key and choose it:",
        );
        for (unset, variable, id) in rows {
            let set = if unset { "" } else { " (set)" };
            help.push_str(&format!("\n  {variable}{set}   --provider {id}"));
        }
        help
    }

    /// Resolve settings for an exact, registered instance; never pick an
    /// account by order or use an omitted default when that kind has a map.
    pub(super) fn settings(&self, config: &Config, id: &ProviderId) -> Result<Value> {
        let (_, settings) = self
            .entry(config, id)
            .and_then(|entry| SharedSettings::split(entry).with_context(|| settings_context(id)))?;
        Ok(settings)
    }

    /// The instance's settings as configured, the shared ones included.
    fn entry(&self, config: &Config, id: &ProviderId) -> Result<Value> {
        id.validate()?;
        let kind = self
            .kind(&id.kind)
            .with_context(|| format!("unknown provider type `{}`", id.kind))?;
        match config.providers.get(&id.kind) {
            Some(instances) => {
                let value = instances
                    .get(&id.name)
                    .with_context(|| format!("provider `{id}` is not configured"))?;
                serde_json::to_value(value).with_context(|| settings_context(id))
            }
            None if id.is_default() && kind.has_default() => Ok(Value::Null),
            None => bail!("provider `{id}` is not configured"),
        }
    }

    #[cfg(test)]
    pub(crate) fn interactive_logins(
        &self,
        config: &Config,
        providers: &Providers,
    ) -> Result<Option<Arc<dyn ProviderLogin>>> {
        let logins = ConfiguredLogins::default();
        logins.replace(self.login_bindings(config, providers)?);
        Ok(self.shared_logins(logins))
    }

    /// A login handle whenever this binary can sign in to some kind, so an
    /// instance configured later is offered sign-in without a restart.
    fn shared_logins(&self, logins: ConfiguredLogins) -> Option<Arc<dyn ProviderLogin>> {
        (self.providers.iter().any(|kind| kind.has_interactive()) || !logins.is_empty())
            .then(|| Arc::new(logins) as Arc<dyn ProviderLogin>)
    }

    fn login_bindings(&self, config: &Config, providers: &Providers) -> Result<login::Bindings> {
        let mut bindings = login::Bindings::new();
        for id in providers.names() {
            if let Some(kind) = self.kind(&id.kind).filter(|kind| kind.has_interactive()) {
                // The deterministic mock overlay is not a configured account.
                if has_instance(kind.as_ref(), config, &id) {
                    let settings = self.settings(config, &id)?;
                    bindings.insert(id, (kind.clone(), settings));
                }
            }
        }
        Ok(bindings)
    }

    pub(crate) async fn action(
        &self,
        config: &Config,
        id: &ProviderId,
        action: &str,
    ) -> Result<()> {
        let unsupported = || format!("provider `{id}` does not support {action}");
        let kind = self.kind(&id.kind).with_context(unsupported)?;
        let settings = self.settings(config, id)?;
        if action == "help" {
            println!("Actions for {id}:");
            println!("  help  List available actions");
            for (name, help) in kind.actions() {
                println!("  {name}  {help}");
            }
            return Ok(());
        }
        if let Some(result) = kind.action(id, settings.clone(), action)? {
            return result.await;
        }
        if action == "login" && kind.has_interactive() {
            let configured = ConfiguredLogins::default();
            configured.replace([(id.clone(), (kind.clone(), settings))].into());
            login::terminal(&configured, id).await?;
            eprintln!("Signed in to {id}.");
            return Ok(());
        }
        bail!("{}", unsupported());
    }
}

fn has_instance(kind: &dyn Registration, config: &Config, id: &ProviderId) -> bool {
    config.providers.get(&id.kind).map_or_else(
        || id.is_default() && kind.has_default(),
        |instances| instances.contains_key(&id.name),
    )
}

/// The instances of `kind` that exist, its implicit default included.
fn instance_ids(kind: &dyn Registration, config: &Config) -> Vec<ProviderId> {
    let id = |name: &str| ProviderId::new(kind.name(), name);
    match config.providers.get(kind.name()) {
        Some(instances) => instances.keys().map(|name| id(name)).collect(),
        None if kind.has_default() => vec![ProviderId::default_instance(kind.name())],
        None => vec![],
    }
}

/// `setting` of the instance `id` as `value`. An entry that is no object is
/// left for the decoder to refuse.
fn put_setting(config: &mut Config, id: &ProviderId, setting: &str, value: &str) {
    let instances = config.providers.entry(id.kind.clone()).or_default();
    let entry = instances.entry(id.name.clone()).or_default();
    let mut settings = match serde_json::to_value(&*entry) {
        Ok(Value::Object(settings)) => settings,
        Ok(Value::Null) => Map::new(),
        _ => return,
    };
    settings.insert(setting.into(), value.into());
    if let Ok(with_setting) = serde_json::from_value(Value::Object(settings)) {
        *entry = with_setting;
    }
}

/// A variable that is set to something, as the providers read theirs.
fn variable_set(variable: &str) -> Option<String> {
    std::env::var(variable)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

pub use bruh_proto::pb::SetupRequirement;
type RequirementsFuture = Pin<Box<dyn Future<Output = Result<Vec<SetupRequirement>>> + Send>>;
type RequirementsHandler<S> = Box<dyn Fn(S, bool) -> RequirementsFuture + Send + Sync>;
type AuthFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
type Factory<S> = Box<dyn Fn(&ProviderId, S) -> Result<Arc<dyn Provider>> + Send + Sync>;
type AuthHandler<S> = Box<dyn Fn(ProviderId, S) -> AuthFuture + Send + Sync>;
type InteractiveHandler<S> = Box<dyn Fn(ProviderId, S, LoginFlow) -> AuthFuture + Send + Sync>;

struct Action<S> {
    name: String,
    help: String,
    handler: AuthHandler<S>,
}

/// What first-run setup needs to know about a kind (docs/specs/setup.md).
/// Public text, never a value.
#[derive(Default)]
pub struct ProviderSetup {
    label: &'static str,
    summary: &'static str,
    pay: Option<Pay>,
    key: Option<KeySetup>,
    server: Option<ServerSetup>,
}

/// How a person pays for a provider: the heading setup lists it under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pay {
    /// A plan paid by the month, also where the service hands out a key for it.
    Subscription,
    /// By use.
    Key,
    /// A server of one's own, or whatever a gateway asks.
    Server,
}

#[derive(Clone, Copy)]
pub(crate) struct KeySetup {
    /// The setting that holds the key.
    setting: &'static str,
    /// The environment variable the provider reads without it.
    variable: &'static str,
    /// Where a person makes one.
    url: &'static str,
}

#[derive(Clone, Copy)]
pub(crate) struct ServerSetup {
    setting: &'static str,
    variable: &'static str,
    /// What the provider uses without either.
    default: &'static str,
}

impl ProviderSetup {
    /// What to call the kind, one line about it, and how it is paid for.
    pub fn new(label: &'static str, summary: &'static str, pay: Pay) -> Self {
        Self {
            label,
            summary,
            pay: Some(pay),
            ..Self::default()
        }
    }

    /// The kind takes a key in `setting`, or from the environment `variable`;
    /// people make one at `url`, which may be empty. A key stored by setup
    /// reaches the kind as that setting.
    pub fn key(mut self, setting: &'static str, variable: &'static str, url: &'static str) -> Self {
        self.key = Some(KeySetup {
            setting,
            variable,
            url,
        });
        self
    }

    /// The kind talks to a server whose address is in `setting`, or in the
    /// environment `variable`, or is `default`. Setup looks whether one on
    /// this machine answers `GET <address>/models`.
    pub fn server(
        mut self,
        setting: &'static str,
        variable: &'static str,
        default: &'static str,
    ) -> Self {
        self.server = Some(ServerSetup {
            setting,
            variable,
            default,
        });
        self
    }
}

/// Registers how one provider kind is configured, constructed and authenticated.
/// The CLI decodes a Serde settings type independently for each instance.
/// Null settings and implicit defaults are decoded as an empty object.
pub struct ProviderKind<S> {
    name: String,
    has_default: bool,
    build: Factory<S>,
    login: Option<AuthHandler<S>>,
    logout: Option<AuthHandler<S>>,
    interactive: Option<InteractiveHandler<S>>,
    requirements: Option<RequirementsHandler<S>>,
    login_notice: Option<String>,
    setup: ProviderSetup,
    actions: Vec<Action<S>>,
}

impl<S: DeserializeOwned + 'static> ProviderKind<S> {
    /// Define a provider that is instantiated only for explicitly configured names.
    /// The factory should validate settings and construct an independent provider
    /// without network I/O. The provider's `kind()` must match `name`.
    pub fn new<P: Provider + 'static>(
        name: impl Into<String>,
        build: impl Fn(&ProviderId, S) -> Result<P> + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            has_default: false,
            build: Box::new(move |id, settings| Ok(Arc::new(build(id, settings)?))),
            login: None,
            logout: None,
            interactive: None,
            requirements: None,
            login_notice: None,
            setup: ProviderSetup::default(),
            actions: Vec::new(),
        }
    }

    /// Instantiate `kind/default` from empty settings when this kind has no
    /// map in configuration. A present map (even empty) still wins.
    pub fn with_default_instance(mut self) -> Self {
        self.has_default = true;
        self
    }

    /// Handle `bruh providers <kind>/<name> login` for an exact instance.
    /// The handler owns its interaction and credential persistence.
    pub fn with_login<F>(
        mut self,
        login: impl Fn(ProviderId, S) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        self.login = Some(Box::new(move |id, settings| Box::pin(login(id, settings))));
        self
    }

    /// Handle `bruh providers <kind>/<name> logout` for an exact instance.
    pub fn with_logout<F>(
        mut self,
        logout: impl Fn(ProviderId, S) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        self.logout = Some(Box::new(move |id, settings| Box::pin(logout(id, settings))));
        self
    }

    /// Run browser sign-in from the model picker, web UI or terminal CLI.
    /// A separate [`Self::with_login`] handler takes precedence only on the CLI.
    pub fn with_interactive_login<F>(
        mut self,
        login: impl Fn(ProviderId, S, LoginFlow) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        self.interactive = Some(Box::new(move |id, settings, flow| {
            Box::pin(login(id, settings, flow))
        }));
        self
    }

    /// Public guidance rendered before interactive authorization, never a secret.
    pub fn with_login_notice(mut self, notice: impl Into<String>) -> Self {
        self.login_notice = Some(notice.into());
        self
    }

    /// Declare what first-run setup shows and asks for.
    pub fn with_setup(mut self, setup: ProviderSetup) -> Self {
        self.setup = setup;
        self
    }

    /// Check local requirements when this kind is chosen. Only `install = true`
    /// authorizes installing the first missing one. Report the checklist including
    /// any failure, never print, and stop any subprocess when the future is dropped.
    pub fn with_requirements<F>(
        mut self,
        prepare: impl Fn(S, bool) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<Vec<SetupRequirement>>> + Send + 'static,
    {
        self.requirements = Some(Box::new(move |settings, install| {
            Box::pin(prepare(settings, install))
        }));
        self
    }

    /// Expose a named action under `bruh providers <kind>/<name>`.
    /// Its one-line help is shown by `help`. The names `login`, `logout` and
    /// `help` are reserved; invalid or repeated names fail at registration.
    pub fn with_action<F>(
        mut self,
        name: impl Into<String>,
        help: impl Into<String>,
        action: impl Fn(ProviderId, S) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        self.actions.push(Action {
            name: name.into(),
            help: help.into(),
            handler: Box::new(move |id, settings| Box::pin(action(id, settings))),
        });
        self
    }

    fn validate_actions(&self) -> Result<()> {
        let mut names = BTreeSet::new();
        for action in &self.actions {
            let name = action.name.as_str();
            ensure!(
                name.as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && name.len() <= 64
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
                "invalid provider action name `{name}`"
            );
            ensure!(
                !matches!(name, "help" | "login" | "logout"),
                "reserved provider action `{name}`"
            );
            ensure!(names.insert(name), "duplicate provider action `{name}`");
            ensure!(
                !action.help.trim().is_empty()
                    && action.help.len() <= 256
                    && !action.help.chars().any(char::is_control),
                "provider action `{name}` help must be a nonempty line of at most 256 bytes"
            );
        }
        if let Some(notice) = &self.login_notice {
            ensure!(
                notice.len() <= 4096
                    && !notice
                        .chars()
                        .any(|c| c.is_control() && c != '\n' && c != '\t'),
                "invalid provider login notice"
            );
        }
        Ok(())
    }
}

trait Registration: Send + Sync {
    fn name(&self) -> &str;
    fn has_default(&self) -> bool;
    fn build(&self, id: &ProviderId, settings: Value) -> Result<Arc<dyn Provider>>;
    fn actions(&self) -> Vec<(&str, &str)>;
    fn action(&self, id: &ProviderId, settings: Value, action: &str) -> Result<Option<AuthFuture>>;
    fn has_interactive(&self) -> bool;
    fn login_notice(&self) -> Option<&str>;
    fn setup(&self) -> &ProviderSetup;
    fn has_requirements(&self) -> bool;
    fn prepare(&self, settings: Value, install: bool) -> Result<RequirementsFuture>;
    fn has_logout(&self) -> bool;
    fn interactive(&self, id: &ProviderId, settings: Value, flow: LoginFlow) -> Result<AuthFuture>;
}

impl<S: DeserializeOwned + 'static> Registration for ProviderKind<S> {
    fn name(&self) -> &str {
        &self.name
    }

    fn has_default(&self) -> bool {
        self.has_default
    }

    fn build(&self, id: &ProviderId, settings: Value) -> Result<Arc<dyn Provider>> {
        (self.build)(id, decode_settings(settings)?)
    }

    fn actions(&self) -> Vec<(&str, &str)> {
        let mut actions = Vec::new();
        if self.login.is_some() || self.interactive.is_some() {
            actions.push(("login", "Sign in to this provider instance"));
        }
        if self.logout.is_some() {
            actions.push(("logout", "Sign out of this provider instance"));
        } else if self.setup.key.is_some() {
            actions.push(("logout", "Remove the stored key of this provider instance"));
        }
        actions.extend(
            self.actions
                .iter()
                .map(|action| (action.name.as_str(), action.help.as_str())),
        );
        actions
    }

    fn action(&self, id: &ProviderId, settings: Value, action: &str) -> Result<Option<AuthFuture>> {
        let handler = match action {
            "login" => self.login.as_ref(),
            "logout" => self.logout.as_ref(),
            name => self
                .actions
                .iter()
                .find(|entry| entry.name == name)
                .map(|entry| &entry.handler),
        };
        let Some(handler) = handler else {
            return Ok(None);
        };
        let settings = decode_settings(settings).with_context(|| settings_context(id))?;
        Ok(Some(handler(id.clone(), settings)))
    }

    fn has_interactive(&self) -> bool {
        self.interactive.is_some()
    }

    fn login_notice(&self) -> Option<&str> {
        self.login_notice.as_deref()
    }

    fn setup(&self) -> &ProviderSetup {
        &self.setup
    }

    fn has_requirements(&self) -> bool {
        self.requirements.is_some()
    }

    fn prepare(&self, settings: Value, install: bool) -> Result<RequirementsFuture> {
        let prepare = self
            .requirements
            .as_ref()
            .context("this provider has no requirements")?;
        Ok(prepare(decode_settings(settings)?, install))
    }

    fn has_logout(&self) -> bool {
        self.logout.is_some()
    }

    fn interactive(&self, id: &ProviderId, settings: Value, flow: LoginFlow) -> Result<AuthFuture> {
        let handler = self
            .interactive
            .as_ref()
            .with_context(|| format!("provider `{id}` does not support interactive login"))?;
        let settings = decode_settings(settings).with_context(|| settings_context(id))?;
        Ok(handler(id.clone(), settings, flow))
    }
}

/// Settings every provider kind takes, written beside the kind's own keys.
/// Split off before the kind decodes the rest: serde cannot combine `flatten`
/// with `deny_unknown_fields`, and both halves reject unknown keys.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SharedSettings {
    max_request_bytes: Option<NonZeroU64>,
}

impl SharedSettings {
    const KEYS: [&str; 1] = ["max_request_bytes"];

    fn split(mut settings: Value) -> Result<(Self, Value)> {
        let mut shared = Map::new();
        if let Value::Object(own) = &mut settings {
            for key in Self::KEYS {
                if let Some(value) = own.remove(key) {
                    shared.insert(key.into(), value);
                }
            }
        }
        let shared = serde_json::from_value(Value::Object(shared))
            .with_context(|| format!("invalid {}", Self::KEYS.join(" or ")))?;
        Ok((shared, settings))
    }
}

pub(super) fn decode_settings<S: DeserializeOwned>(settings: Value) -> Result<S> {
    let settings = if settings.is_null() {
        Value::Object(Default::default())
    } else {
        settings
    };
    Ok(serde_json::from_value(settings)?)
}

fn settings_context(id: &ProviderId) -> String {
    format!("invalid providers.{}.{} settings", id.kind, id.name)
}

fn build_instance(
    kind: &dyn Registration,
    id: ProviderId,
    settings: Value,
) -> Result<Arc<dyn Provider>> {
    let (shared, settings) =
        SharedSettings::split(settings).with_context(|| settings_context(&id))?;
    let provider = kind
        .build(&id, settings)
        .with_context(|| settings_context(&id))?;
    ensure!(
        provider.kind() == id.kind,
        "provider `{id}` factory returned kind `{}`",
        provider.kind()
    );
    let instance =
        Instance::new(id.name, provider).with_max_request_bytes(shared.max_request_bytes);
    Ok(Arc::new(if kind.has_interactive() {
        instance.with_readiness_guard()
    } else {
        instance
    }))
}
