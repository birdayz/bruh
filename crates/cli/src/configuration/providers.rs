//! Startup composition of independently configured provider instances.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use bruh_config::Config;
use bruh_core::provider::{Instance, Provider, ProviderId, Providers};
use serde::de::DeserializeOwned;
use serde_json::Value;

mod builtins;

#[cfg(test)]
mod tests;

/// The statically linked components available to a bruh process.
///
/// Start with [`Extensions::default`] (the stock components), register additional
/// kinds, then pass it to [`crate::run`]. No extensions are loaded at runtime.
pub struct Extensions {
    providers: Vec<Box<dyn Registration>>,
}

impl Default for Extensions {
    fn default() -> Self {
        let mut extensions = Self {
            providers: Vec::new(),
        };
        builtins::register(&mut extensions).expect("valid built-in provider registrations");
        extensions
    }
}

impl Extensions {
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
        self.providers.push(Box::new(kind));
        Ok(())
    }

    fn kind(&self, name: &str) -> Option<&dyn Registration> {
        self.providers
            .iter()
            .map(Box::as_ref)
            .find(|kind| kind.name() == name)
    }

    pub(crate) fn instances(&self, config: &Config) -> Result<Providers> {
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
        let mut providers = Providers::new();
        for kind in &self.providers {
            let name = kind.name();
            match config.providers.get(name) {
                Some(instances) => {
                    for (instance, settings) in instances {
                        let id = ProviderId::new(name, instance);
                        id.validate()?;
                        let settings = serde_json::to_value(settings)
                            .with_context(|| settings_context(&id))?;
                        providers.register(build_instance(kind.as_ref(), id, settings)?);
                    }
                }
                None if kind.has_default() => {
                    providers.register(build_instance(
                        kind.as_ref(),
                        ProviderId::default_instance(name),
                        Value::Null,
                    )?);
                }
                None => {}
            }
        }
        Ok(providers)
    }

    /// Resolve settings for an exact, registered instance; never pick an
    /// account by order or use an omitted default when that kind has a map.
    pub(super) fn settings(&self, config: &Config, id: &ProviderId) -> Result<Value> {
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

    pub(crate) async fn auth(
        &self,
        config: &Config,
        id: &ProviderId,
        action: AuthAction,
    ) -> Result<()> {
        let kind = self
            .kind(&id.kind)
            .with_context(|| unsupported_auth(id, action))?;
        kind.auth(id, self.settings(config, id)?, action)?.await
    }
}

type AuthFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
type Factory<S> = Box<dyn Fn(&ProviderId, S) -> Result<Arc<dyn Provider>> + Send + Sync>;
type AuthHandler<S> = Box<dyn Fn(ProviderId, S) -> AuthFuture + Send + Sync>;

/// Registers how one provider kind is configured, constructed and authenticated.
/// The CLI decodes a Serde settings type independently for each instance.
/// Null settings and implicit defaults are decoded as an empty object.
pub struct ProviderKind<S> {
    name: String,
    has_default: bool,
    build: Factory<S>,
    login: Option<AuthHandler<S>>,
    logout: Option<AuthHandler<S>>,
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
}

#[derive(Clone, Copy)]
pub(crate) enum AuthAction {
    Login,
    Logout,
}

impl AuthAction {
    fn name(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Logout => "logout",
        }
    }
}

trait Registration: Send + Sync {
    fn name(&self) -> &str;
    fn has_default(&self) -> bool;
    fn build(&self, id: &ProviderId, settings: Value) -> Result<Arc<dyn Provider>>;
    fn auth(&self, id: &ProviderId, settings: Value, action: AuthAction) -> Result<AuthFuture>;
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

    fn auth(&self, id: &ProviderId, settings: Value, action: AuthAction) -> Result<AuthFuture> {
        let handler = match action {
            AuthAction::Login => self.login.as_ref(),
            AuthAction::Logout => self.logout.as_ref(),
        }
        .with_context(|| unsupported_auth(id, action))?;
        let settings = decode_settings(settings).with_context(|| settings_context(id))?;
        Ok(handler(id.clone(), settings))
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

fn unsupported_auth(id: &ProviderId, action: AuthAction) -> String {
    format!("provider `{id}` does not support {}", action.name())
}

fn settings_context(id: &ProviderId) -> String {
    format!("invalid providers.{}.{} settings", id.kind, id.name)
}

fn build_instance(
    kind: &dyn Registration,
    id: ProviderId,
    settings: Value,
) -> Result<Arc<dyn Provider>> {
    let provider = kind
        .build(&id, settings)
        .with_context(|| settings_context(&id))?;
    ensure!(
        provider.kind() == id.kind,
        "provider `{id}` factory returned kind `{}`",
        provider.kind()
    );
    Ok(Arc::new(Instance::new(id.name, provider)))
}
