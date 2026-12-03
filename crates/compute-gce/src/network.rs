//! The shared sandbox network. Ensured like a PUT before a VM is created:
//! each part is used as-is when it exists and created only when absent.
//! Never modified or deleted by this provider.
use crate::{Gce, api::status_of};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::time::Instant;

const DESCRIPTION: &str = "bruh sandboxes (created by the bruh GCE provider)";

pub(crate) struct Part {
    pub(crate) kind: &'static str,
    collection: String,
    pub(crate) name: String,
    /// `Err`: must already exist; why it is never created.
    body: Result<Value, String>,
}

impl Part {
    pub(crate) fn path(&self) -> String {
        format!("{}/{}", self.collection, self.name)
    }
}

impl Gce {
    pub(crate) fn network_path(&self) -> String {
        self.global_path(&format!("networks/{}", self.config.network_name()))
    }
    pub(crate) fn subnetwork_ref(&self) -> String {
        format!(
            "regions/{}/subnetworks/{}",
            self.config.region(),
            self.config.subnetwork_name()
        )
    }
    pub(crate) fn network_parts(&self) -> Vec<Part> {
        let config = &self.config;
        let network = self.network_path();
        let subnet_body = match &config.subnetwork {
            Some(subnetwork) => Err(format!(
                "subnetwork {subnetwork} does not exist; an explicitly configured subnetwork is never created"
            )),
            None => Ok(json!({
                "name": config.subnetwork_name(),
                "description": DESCRIPTION,
                "network": network,
                "ipCidrRange": config.subnet_range,
            })),
        };
        let firewall_body = match config.ssh_ranges() {
            Some(ranges) => Ok(json!({
                "name": config.firewall_name(),
                "description": DESCRIPTION,
                "network": network,
                "direction": "INGRESS",
                "allowed": [{"IPProtocol": "tcp", "ports": ["22"]}],
                "sourceRanges": ranges,
            })),
            None => Err(format!(
                "firewall rule {} does not exist; without iap set ssh_source_ranges (e.g. the controller's egress IP/32) or create the rule yourself",
                config.firewall_name()
            )),
        };
        vec![
            Part {
                kind: "network",
                collection: self.global_path("networks"),
                name: config.network_name().into(),
                body: Ok(json!({
                    "name": config.network_name(),
                    "description": DESCRIPTION,
                    "autoCreateSubnetworks": false,
                })),
            },
            Part {
                kind: "subnetwork",
                collection: format!(
                    "projects/{}/regions/{}/subnetworks",
                    config.project,
                    config.region()
                ),
                name: config.subnetwork_name().into(),
                body: subnet_body,
            },
            Part {
                kind: "firewall",
                collection: self.global_path("firewalls"),
                name: config.firewall_name(),
                body: firewall_body,
            },
        ]
    }

    /// Creates the parts of the network that are absent, in dependency order.
    pub(crate) async fn ensure_network(&self, deadline: Instant) -> Result<()> {
        let parts = self.network_parts();
        let key = parts.iter().map(Part::path).collect::<Vec<_>>().join(" ");
        let mut ensured = self.network_ensured.lock().await;
        if ensured.as_deref() == Some(key.as_str()) {
            return Ok(());
        }
        for part in &parts {
            self.ensure_part(part, deadline)
                .await
                .with_context(|| format!("ensure the sandbox {} {}", part.kind, part.name))?;
        }
        *ensured = Some(key);
        Ok(())
    }

    async fn ensure_part(&self, part: &Part, deadline: Instant) -> Result<()> {
        let path = part.path();
        if self.get(&path).await?.is_some() {
            return Ok(());
        }
        let body = match &part.body {
            Ok(body) => body.clone(),
            Err(message) => bail!("{message}"),
        };
        let request = self.request_uuid(&["ensure", &path]);
        match self
            .insert(&part.collection, &request, body, deadline)
            .await
        {
            Ok(_) => Ok(()),
            Err(error)
                if status_of(&error) == Some(409)
                    || format!("{error:#}").contains("ALREADY_EXISTS") =>
            {
                match self.get(&path).await? {
                    Some(_) => Ok(()),
                    None => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// What `create` would do with each part; creates nothing.
    pub(crate) async fn network_report(&self) -> Result<Value> {
        let mut report = json!({});
        for part in self.network_parts() {
            let exists = self.get(&part.path()).await?.is_some();
            if let (false, Err(message)) = (exists, &part.body) {
                bail!("{message}");
            }
            report[part.kind] = json!({"name": part.name, "exists": exists, "action": if exists { "use" } else { "create" }});
        }
        Ok(report)
    }
}
