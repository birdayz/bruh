//! An offline provider implemented entirely outside of bruh-cli.

use std::process::ExitCode;

use anyhow::{Result, ensure};
use bruh_cli::{Extensions, ProviderKind};
use bruh_core::Item;
use bruh_core::event::{Event, EventTx};
use bruh_core::provider::{Provider, Request, Response};
use serde::Deserialize;

const KIND: &str = "example-echo";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    label: String,
    #[serde(default)]
    needs_login: bool,
}

struct Echo {
    instance: String,
    settings: Settings,
}

#[async_trait::async_trait]
impl Provider for Echo {
    fn name(&self) -> &str {
        KIND
    }

    fn default_model(&self) -> &str {
        "echo"
    }

    fn ready(&self) -> Result<()> {
        ensure!(!self.settings.needs_login, "{} is not ready", self.instance);
        Ok(())
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        let text = format!(
            "{}: {} using {}",
            self.instance, self.settings.label, req.model
        );
        let _ = tx.send(Event::TextDelta(text.clone()));
        Ok(Response {
            items: vec![Item::assistant(text)],
            usage: Default::default(),
            ttft: None,
        })
    }
}

fn main() -> ExitCode {
    let mut extensions = Extensions::default();
    extensions
        .register_provider(
            ProviderKind::new(KIND, |id, settings: Settings| {
                Ok(Echo {
                    instance: id.to_string(),
                    settings,
                })
            })
            .with_login(|id, settings| async move {
                // No network or real credentials: demonstrate dispatch only.
                println!("login for {id}: {}", settings.label);
                Ok(())
            })
            .with_logout(|id, settings| async move {
                println!("logout for {id}: {}", settings.label);
                Ok(())
            }),
        )
        .expect("a valid and unique provider kind");
    // SAFETY: We only registered factories and have not started any threads.
    unsafe { bruh_cli::run(extensions) }
}
