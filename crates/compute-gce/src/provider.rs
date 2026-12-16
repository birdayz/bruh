//! Instances: naming, ownership, create/inspect/list/delete, and the SSH bridge.
use crate::{
    Credentials, Gce,
    access::Ssh,
    api::{Method, filter, last_segment},
    config::{GIB, resource_name},
};
use anyhow::{Context, Result, bail, ensure};
use bruh_compute::{
    Instance,
    client::{GuestComputer, bridge},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

pub(crate) const PROVIDER: &str = "bruh-provider";
pub(crate) const REQUEST: &str = "bruh-request";
pub(crate) const REVISION: &str = "bruh-revision";
pub(crate) const OPERATION: &str = "bruh-operation";
pub(crate) const SOURCE: &str = "bruh-source";
const SPEC: &str = "bruh-spec";
const DISK_TYPE: &str = "bruh-disk-type";
const WORKSPACE: &str = "/workspace";
const GUEST: &str = "/usr/local/bin/bruh-sandbox-guestd";
/// Upper bound on how long `connect` waits for host keys and the guest.
const READY: Duration = Duration::from_secs(180);
pub(crate) const IAP_TOKEN_REFRESH: Duration = Duration::from_secs(20 * 60);
/// How soon a failed refresh is tried again: until one succeeds, every new
/// tunnel a bridge opens carries the old token.
pub(crate) const IAP_TOKEN_RETRY: Duration = Duration::from_secs(30);

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Gce {
    pub(crate) fn hash(&self) -> String {
        hex(&Sha256::digest(self.name.as_bytes()))[..12].to_string()
    }
    pub(crate) fn prefix(&self) -> String {
        format!("bruh-{}-", self.hash())
    }
    pub(crate) fn instance_name(&self, request: &str) -> Result<String> {
        let name = format!("{}{request}", self.prefix());
        ensure!(
            resource_name(&name),
            "request ID must be lowercase letters, digits and hyphens (at most {} characters)",
            63 - self.prefix().len()
        );
        Ok(name)
    }
    /// Refuses resources lacking this provider's and request's labels.
    pub(crate) fn owned(&self, resource: &Value, request: &str) -> Result<()> {
        let labels = &resource["labels"];
        if labels[PROVIDER].as_str() != Some(&self.hash())
            || labels[REQUEST].as_str() != Some(request)
        {
            bail!(
                "refusing to manage GCE resource {} not owned by this provider/request",
                resource["name"].as_str().unwrap_or("?")
            );
        }
        Ok(())
    }
    fn spec_hash(&self) -> Result<String> {
        Ok(hex(&Sha256::digest(serde_json::to_vec(&self.config)?))[..32].to_string())
    }
    fn instance(&self, raw: &Value, request: &str) -> Result<Instance> {
        Ok(Instance {
            id: format!(
                "{}/{}/{}@{}",
                self.config.project,
                self.config.zone,
                raw["name"]
                    .as_str()
                    .context("GCE instance without a name")?,
                raw["id"].as_str().context("GCE instance without an ID")?
            ),
            request_id: request.into(),
            state: raw["status"]
                .as_str()
                .context("GCE instance without a status")?
                .to_lowercase(),
            workspace: WORKSPACE.into(),
            filesystem: json!({
                "type": "gce",
                "disk_type": raw["labels"][DISK_TYPE].as_str().unwrap_or(&self.config.disk_type),
                "zone": self.config.zone,
            }),
        })
    }
    pub(crate) async fn raw_instance(&self, request: &str) -> Result<Option<Value>> {
        let path = self.zone_path(&format!("instances/{}", self.instance_name(request)?));
        let Some(raw) = self.get(&path).await? else {
            return Ok(None);
        };
        self.owned(&raw, request)?;
        Ok(Some(raw))
    }
    pub(crate) async fn observe(&self, request: &str) -> Result<Option<Instance>> {
        self.raw_instance(request)
            .await?
            .map(|raw| self.instance(&raw, request))
            .transpose()
    }
    pub(crate) async fn instances(&self) -> Result<Vec<Instance>> {
        let items = self
            .list_all(
                &self.zone_path("instances"),
                &filter(&[(&format!("labels.{PROVIDER}"), &self.hash())]),
            )
            .await?;
        let mut instances = Vec::new();
        for raw in items {
            let Some(request) = raw["labels"][REQUEST].as_str() else {
                continue;
            };
            if self.instance_name(request).ok().as_deref() != raw["name"].as_str()
                || self.owned(&raw, request).is_err()
            {
                continue;
            }
            instances.push(self.instance(&raw, request)?);
        }
        instances.sort_by(|a, b| a.request_id.cmp(&b.request_id));
        Ok(instances)
    }

    fn labels(&self, request: &str) -> Value {
        json!({PROVIDER: self.hash(), REQUEST: request})
    }
    fn disk_type(&self, name: &str) -> String {
        format!("zones/{}/diskTypes/{name}", self.config.zone)
    }
    pub(crate) fn instance_body(
        &self,
        request: &str,
        name: &str,
        public_key: &str,
        boot: Value,
        disk_type: &str,
    ) -> Result<Value> {
        let config = &self.config;
        let mut labels = self.labels(request);
        labels[REVISION] = "0".into();
        labels[SPEC] = self.spec_hash()?.into();
        labels[DISK_TYPE] = disk_type.into();
        let mut interface =
            json!({"network": self.network_path(), "subnetwork": self.subnetwork_ref()});
        if config.external_ip {
            interface["accessConfigs"] =
                json!([{"type": "ONE_TO_ONE_NAT", "name": "External NAT"}]);
        }
        if config.needs_gvnic() {
            interface["nicType"] = "GVNIC".into();
        }
        let mut body = json!({
            "name": name,
            "machineType": format!("zones/{}/machineTypes/{}", config.zone, config.machine_type_name()?),
            "labels": labels,
            "disks": [boot],
            "networkInterfaces": [interface],
            "metadata": {"items": [
                {"key": "ssh-keys", "value": format!("{}:{}", config.ssh_user, public_key.trim())},
                {"key": "enable-oslogin", "value": "FALSE"},
                {"key": "enable-guest-attributes", "value": "TRUE"},
            ]},
        });
        if !config.network_tags.is_empty() {
            body["tags"] = json!({"items": config.network_tags});
        }
        let action = match config.spot_termination_action {
            crate::SpotTermination::Stop => "STOP",
            crate::SpotTermination::Delete => "DELETE",
        };
        let mut scheduling = if config.spot {
            json!({
                "provisioningModel": "SPOT",
                "instanceTerminationAction": action,
                "automaticRestart": false,
                "onHostMaintenance": "TERMINATE",
            })
        } else {
            json!({})
        };
        if let Some(secs) = config.max_run_duration_secs {
            scheduling["instanceTerminationAction"] = action.into();
            scheduling["maxRunDuration"] = json!({"seconds": secs.to_string()});
        }
        if scheduling != json!({}) {
            body["scheduling"] = scheduling;
        }
        if config.nested_virtualization {
            body["advancedMachineFeatures"] = json!({"enableNestedVirtualization": true});
        }
        if let Some(account) = &config.service_account {
            body["serviceAccounts"] = json!([{
                "email": account,
                "scopes": ["https://www.googleapis.com/auth/cloud-platform"],
            }]);
        }
        Ok(body)
    }
    async fn public_key(&self) -> Result<String> {
        let path = format!("{}.pub", self.config.ssh_private_key_file.display());
        let key = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("read SSH public key {path}"))?;
        let key = key.trim();
        ensure!(
            key.starts_with("ssh-") || key.starts_with("ecdsa-"),
            "{path} is not an OpenSSH public key"
        );
        ensure!(
            !key.contains('\n'),
            "{path} must hold exactly one public key"
        );
        Ok(key.into())
    }

    pub(crate) async fn provision(&self, request: &str) -> Result<Instance> {
        self.config.validate()?;
        let name = self.instance_name(request)?;
        let deadline = self.deadline();
        let path = self.zone_path(&format!("instances/{name}"));
        if let Some(existing) = self.get(&path).await? {
            self.owned(&existing, request)?;
            if existing["labels"][SPEC].as_str() != Some(&self.spec_hash()?) {
                bail!("creation request already exists with a different specification");
            }
            if !matches!(
                existing["status"].as_str(),
                Some("PROVISIONING" | "STAGING" | "PENDING")
            ) {
                return self.instance(&existing, request);
            }
        } else {
            let public_key = self.public_key().await?;
            self.ensure_network(deadline).await?;
            let (boot, disk_type) = match &self.config.snapshot {
                Some(snapshot) => {
                    let (disk, disk_type) =
                        self.clone_disk(request, &name, snapshot, deadline).await?;
                    (
                        json!({"boot": true, "autoDelete": true, "source": disk}),
                        disk_type,
                    )
                }
                None => {
                    let mut params = json!({
                        "diskName": name,
                        "sourceImage": self.config.image,
                        "diskType": self.disk_type(&self.config.disk_type),
                        "labels": self.labels(request),
                    });
                    if let Some(bytes) = self.config.disk_bytes {
                        params["diskSizeGb"] = (bytes / GIB).to_string().into();
                    }
                    (
                        json!({"boot": true, "autoDelete": true, "initializeParams": params}),
                        self.config.disk_type.clone(),
                    )
                }
            };
            let body = self.instance_body(request, &name, &public_key, boot, &disk_type)?;
            self.insert(
                &self.zone_path("instances"),
                &self.request_uuid(&[request, "insert"]),
                body,
                deadline,
            )
            .await
            .context("create the GCE instance")?;
        }
        loop {
            let raw = self
                .get(&path)
                .await?
                .context("GCE instance vanished after creation")?;
            self.owned(&raw, request)?;
            match raw["status"].as_str() {
                Some("RUNNING") => return self.instance(&raw, request),
                Some("PROVISIONING" | "STAGING" | "PENDING") if Instant::now() < deadline => {
                    tokio::time::sleep(self.poll).await
                }
                status => bail!(
                    "GCE instance is {} after creation",
                    status.unwrap_or("unknown")
                ),
            }
        }
    }

    /// The boot disk of a clone: from the instant snapshot when it is READY in
    /// this zone (keeping its source disk's type), else from the standard
    /// snapshot once that is READY. Returns the disk path and type.
    async fn clone_disk(
        &self,
        request: &str,
        name: &str,
        snapshot: &str,
        deadline: Instant,
    ) -> Result<(String, String)> {
        let path = self.zone_path(&format!("disks/{name}"));
        let existing = self.get(&path).await?;
        if existing.is_none() {
            let source = self.clone_source(snapshot, deadline).await?;
            let disk_type = source
                .disk_type
                .unwrap_or_else(|| self.config.disk_type.clone());
            let snapshot_gb = source.size_gb;
            let size_gb = match self.config.disk_bytes {
                Some(bytes) => {
                    ensure!(
                        bytes / GIB >= snapshot_gb,
                        "disk_bytes ({} GiB) is smaller than the snapshot ({snapshot_gb} GiB); disks never shrink",
                        bytes / GIB
                    );
                    bytes / GIB
                }
                None => snapshot_gb,
            };
            let mut body = json!({
                "name": name,
                "type": self.disk_type(&disk_type),
                "sizeGb": size_gb.to_string(),
                "labels": self.labels(request),
            });
            body[source.field] = source.path.into();
            self.insert(
                &self.zone_path("disks"),
                &self.request_uuid(&[request, "disk"]),
                body,
                deadline,
            )
            .await
            .context("create the boot disk from the snapshot")?;
        }
        loop {
            let disk = self
                .get(&path)
                .await?
                .context("boot disk vanished after creation")?;
            self.owned(&disk, request)?;
            match disk["status"].as_str() {
                Some("READY") => {
                    let disk_type = disk["type"]
                        .as_str()
                        .map(last_segment)
                        .context("boot disk without a type")?;
                    return Ok((path, disk_type.into()));
                }
                Some("CREATING" | "RESTORING") if Instant::now() < deadline => {
                    tokio::time::sleep(self.poll).await
                }
                status => bail!("boot disk is {}", status.unwrap_or("unknown")),
            }
        }
    }

    pub(crate) async fn destroy(&self, request: &str) -> Result<()> {
        let name = self.instance_name(request)?;
        let path = self.zone_path(&format!("instances/{name}"));
        let disk_path = self.zone_path(&format!("disks/{name}"));
        let instance = self.get(&path).await?;
        if let Some(instance) = &instance {
            self.owned(instance, request)?;
        }
        if let Some(disk) = self.get(&disk_path).await? {
            self.owned(&disk, request)?;
        }
        self.promote_before_delete(request).await?;
        let deadline = self.deadline();
        if instance.is_some() {
            self.delete_resource(&path, &self.request_uuid(&[request, "delete"]), deadline)
                .await?;
        }
        if let Some(disk) = self.get(&disk_path).await? {
            self.owned(&disk, request)?;
            self.delete_resource(
                &disk_path,
                &self.request_uuid(&[request, "delete-disk"]),
                deadline,
            )
            .await?;
        }
        for file in [self.known_hosts(&name), self.ssh_config_file(&name)] {
            match std::fs::remove_file(file) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn known_hosts(&self, name: &str) -> PathBuf {
        self.state_dir
            .join(self.hash())
            .join("known_hosts")
            .join(name)
    }

    /// Host keys published by google-guest-agent, read through the
    /// authenticated API, never trusted on first use over the network.
    async fn host_keys(&self, name: &str, deadline: Instant) -> Result<String> {
        let path = self.zone_path(&format!("instances/{name}/getGuestAttributes"));
        loop {
            let found = match self
                .call(
                    Method::Get,
                    &path,
                    &[("queryPath", "hostkeys/".into())],
                    None,
                )
                .await
            {
                Ok(value) => known_hosts_lines(name, &value),
                Err(error) if crate::api::status_of(&error) == Some(404) => String::new(),
                Err(error) => return Err(error.context("read SSH host keys from guest attributes")),
            };
            if !found.is_empty() {
                return Ok(found);
            }
            if Instant::now() >= deadline {
                bail!(
                    "the guest published no SSH host keys (guest attributes hostkeys/); is google-guest-agent running?"
                );
            }
            tokio::time::sleep(self.poll.max(Duration::from_millis(10))).await;
        }
    }

    /// The options of every SSH connection to a VM, as `(keyword, value)`
    /// pairs, the identity file excepted: `connect`, mounts, forwards and
    /// [`Gce::ssh_config`]. `proxy` is the IAP `ProxyCommand`.
    fn ssh_settings(
        &self,
        name: &str,
        known_hosts: &std::path::Path,
        proxy: Option<String>,
    ) -> Vec<(&'static str, String)> {
        let mut settings = vec![
            ("IdentitiesOnly", "yes".to_string()),
            ("BatchMode", "yes".into()),
            ("StrictHostKeyChecking", "yes".into()),
            ("UserKnownHostsFile", known_hosts.display().to_string()),
            ("HostKeyAlias", name.into()),
            ("ServerAliveInterval", "10".into()),
            ("ConnectTimeout", "20".into()),
        ];
        if self.config.iap {
            settings.push((
                "ProxyCommand",
                proxy.unwrap_or_else(|| self.iap_tunnel(name).join(" ")),
            ));
        }
        settings
    }

    /// The options of every SSH connection to a VM: `connect`, mounts and forwards.
    pub(crate) fn ssh_options(&self, name: &str, known_hosts: &std::path::Path) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "-i".into(),
            self.config.ssh_private_key_file.display().to_string(),
        ];
        for (keyword, value) in self.ssh_settings(name, known_hosts, None) {
            args.extend(["-o".into(), format!("{keyword}={value}")]);
        }
        args
    }

    fn iap_tunnel(&self, name: &str) -> Vec<String> {
        iap_tunnel(name, &self.config.zone, &self.config.project)
    }

    pub(crate) fn ready(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs).min(READY)
    }

    /// The SSH endpoint of a RUNNING VM with its host keys pinned. Never starts it.
    pub(crate) async fn ssh(&self, request: &str, deadline: Instant) -> Result<Ssh> {
        let name = self.instance_name(request)?;
        let raw = self
            .raw_instance(request)
            .await?
            .context("sandbox is missing; connect never provisions")?;
        let status = raw["status"].as_str().unwrap_or("unknown");
        if status != "RUNNING" {
            bail!(
                "sandbox is {}; connect does not start it",
                status.to_lowercase()
            );
        }
        let host = if self.config.iap {
            name.clone()
        } else {
            let ip = raw["networkInterfaces"][0]["accessConfigs"][0]["natIP"]
                .as_str()
                .context("the VM has no external IP; configure iap")?;
            ip.parse::<std::net::IpAddr>()
                .context("invalid external IP")?
                .to_string()
        };
        let keys = self.host_keys(&name, deadline).await?;
        let file = self.known_hosts(&name);
        write_private(&file, keys.as_bytes())?;
        Ok(Ssh {
            options: self.ssh_options(&name, &file),
            target: format!("{}@{host}", self.config.ssh_user),
            host,
            token: self.iap_token().await?,
        })
    }

    pub(crate) fn ssh_config_file(&self, name: &str) -> PathBuf {
        self.state_dir
            .join(self.hash())
            .join("ssh_config")
            .join(name)
    }

    /// Writes an OpenSSH config with one `Host <alias>` carrying the options
    /// of `connect`, for controller tools that speak SSH themselves (git,
    /// rsync, scp). The VM must be RUNNING; its host keys are pinned first.
    /// Nothing secret is written: with IAP (and credentials other than gcloud)
    /// the `ProxyCommand` is `proxy` followed by `--instance N --zone Z
    /// --project P`, a program that obtains the token itself ([`Gce::iap_proxy`]).
    pub async fn ssh_config(
        &self,
        request: &str,
        alias: &str,
        proxy: &[String],
    ) -> Result<SshAccess> {
        ensure!(
            !alias.is_empty()
                && alias
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "SSH host alias must be letters, digits, '.', '_' or '-'"
        );
        let name = self.instance_name(request)?;
        let ssh = self.ssh(request, Instant::now() + self.ready()).await?;
        let proxy =
            (self.config.iap && self.config.credentials != Credentials::Gcloud).then(|| {
                let mut command = proxy.to_vec();
                command.extend(
                    [
                        "--instance",
                        &name,
                        "--zone",
                        &self.config.zone,
                        "--project",
                        &self.config.project,
                    ]
                    .map(String::from),
                );
                command
                    .iter()
                    .map(|word| shell_quote(word))
                    .collect::<Vec<_>>()
                    .join(" ")
                    .replace('%', "%%")
            });
        let mut text = format!(
            "Host {alias}\n  HostName {}\n  User {}\n  IdentityFile {}\n",
            ssh.host,
            config_value(&self.config.ssh_user)?,
            config_value(&self.config.ssh_private_key_file.display().to_string())?
        );
        for (keyword, value) in self.ssh_settings(&name, &self.known_hosts(&name), proxy) {
            let value = if keyword == "ProxyCommand" {
                ensure!(!value.contains('\n'), "ProxyCommand must be one line");
                value
            } else {
                config_value(&value)?
            };
            text.push_str(&format!("  {keyword} {value}\n"));
        }
        let file = self.ssh_config_file(&name);
        write_private(&file, text.as_bytes())?;
        let ssh = format!("ssh -F {}", shell_quote(&file.display().to_string()));
        Ok(SshAccess {
            host: alias.into(),
            config_file: file,
            ssh: format!("{ssh} {alias}"),
            git_ssh_command: ssh.clone(),
            rsync_rsh: ssh,
        })
    }

    /// `gcloud compute start-iap-tunnel <instance> 22 --listen-on-stdin`,
    /// authenticated like the provider's own tunnels: the provider's access
    /// token in `CLOUDSDK_AUTH_ACCESS_TOKEN` unless `credentials: gcloud`.
    pub async fn iap_proxy(
        &self,
        instance: &str,
        zone: &str,
        project: &str,
    ) -> Result<std::process::Command> {
        for (what, value) in [("instance", instance), ("zone", zone), ("project", project)] {
            ensure!(
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "invalid {what} {value:?}"
            );
        }
        let argv = iap_tunnel(instance, zone, project);
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        if self.config.credentials != Credentials::Gcloud {
            command.env(
                "CLOUDSDK_AUTH_ACCESS_TOKEN",
                self.api
                    .token()
                    .await
                    .context("access token for the IAP tunnel")?,
            );
        }
        Ok(command)
    }

    pub(crate) async fn guest(&self, request: &str) -> Result<GuestComputer> {
        let deadline = Instant::now() + self.ready();
        let ssh = self.ssh(request, deadline).await?;
        let args = ssh.args(&[], &[GUEST, "connect", bruh_sandbox_api::GUEST_SOCKET]);
        let channel = bridge(move || {
            let mut command = ssh.command(&["ssh".into()], &args);
            command.stderr(std::process::Stdio::null()).process_group(0);
            command
        });
        let computer = GuestComputer::new(channel.guest_service());
        loop {
            match tokio::time::timeout_at(deadline, computer.check()).await {
                Ok(Ok(_)) => return Ok(computer),
                Ok(Err(error)) if Instant::now() >= deadline => {
                    return Err(error.context("connect to the sandbox guest over SSH"));
                }
                Err(_) => bail!(
                    "connect to the sandbox guest: no answer within {} s",
                    self.ready().as_secs()
                ),
                Ok(Err(_)) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    }

    /// The IAP tunnel's gcloud authenticates with the provider's own token, so
    /// it works whatever gcloud's login state. Refreshed while a bridge lives.
    pub(crate) async fn iap_token(&self) -> Result<Option<Arc<Mutex<String>>>> {
        if !self.config.iap || self.config.credentials == Credentials::Gcloud {
            return Ok(None);
        }
        let token = Arc::new(Mutex::new(
            self.api
                .token()
                .await
                .context("access token for the IAP tunnel")?,
        ));
        let (weak, api) = (Arc::downgrade(&token), self.api.clone());
        tokio::spawn(async move {
            let mut wait = IAP_TOKEN_REFRESH;
            loop {
                tokio::time::sleep(wait).await;
                let Some(token) = weak.upgrade() else { return };
                wait = match api.token().await {
                    Ok(fresh) => {
                        *token.lock().unwrap() = fresh;
                        IAP_TOKEN_REFRESH
                    }
                    Err(_) => IAP_TOKEN_RETRY,
                };
            }
        });
        Ok(Some(token))
    }

    pub(crate) async fn check_access(&self) -> Result<Value> {
        let zone = self
            .get(&format!(
                "projects/{}/zones/{}",
                self.config.project, self.config.zone
            ))
            .await
            .context("GCE credentials/project")?
            .with_context(|| {
                format!(
                    "zone {} not found in project {}",
                    self.config.zone, self.config.project
                )
            })?;
        ensure!(
            zone["status"] == "UP",
            "zone {} is {}",
            self.config.zone,
            zone["status"]
        );
        let machine_type = self.config.machine_type_name()?;
        self.get(&self.zone_path(&format!("machineTypes/{machine_type}")))
            .await?
            .with_context(|| {
                format!(
                    "machine type {machine_type} is not available in {}",
                    self.config.zone
                )
            })?;
        let image = image_path(&self.config.project, &self.config.image);
        let image = self
            .get(&image)
            .await?
            .with_context(|| format!("image {} not found", self.config.image))?;
        let public_key = self.public_key().await?;
        ensure!(
            self.config.ssh_private_key_file.is_file(),
            "SSH private key {} is missing",
            self.config.ssh_private_key_file.display()
        );
        if let Some(snapshot) = &self.config.snapshot {
            self.clone_source(snapshot, Instant::now()).await?;
        }
        let network = self.network_report().await?;
        Ok(json!({
            "project": self.config.project,
            "zone": self.config.zone,
            "region": zone["region"].as_str().map(last_segment),
            "machine_type": machine_type,
            "image": image["selfLink"],
            "ssh_public_key": public_key.split_whitespace().next(),
            "connection": if self.config.iap { "iap" } else { "external_ip" },
            "network": network,
        }))
    }
}

/// A native SSH route to one VM, written by [`Gce::ssh_config`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct SshAccess {
    pub host: String,
    pub config_file: PathBuf,
    pub ssh: String,
    pub git_ssh_command: String,
    pub rsync_rsh: String,
}

fn iap_tunnel(name: &str, zone: &str, project: &str) -> Vec<String> {
    [
        "gcloud",
        "compute",
        "start-iap-tunnel",
        name,
        "22",
        "--listen-on-stdin",
        "--zone",
        zone,
        "--project",
        project,
        "--verbosity=warning",
    ]
    .map(String::from)
    .to_vec()
}

pub(crate) fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%_+=:,./-".contains(&b))
    {
        word.into()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// One OpenSSH config value: quoted when it has whitespace, `%` escaped.
fn config_value(value: &str) -> Result<String> {
    ensure!(
        !value.is_empty() && !value.contains(['"', '\n', '\r']),
        "unsupported character in SSH config value {value:?}"
    );
    let value = value.replace('%', "%%");
    Ok(if value.contains(char::is_whitespace) {
        format!("\"{value}\"")
    } else {
        value
    })
}

fn image_path(project: &str, image: &str) -> String {
    let image = [
        "https://compute.googleapis.com/compute/v1/",
        "https://www.googleapis.com/compute/v1/",
    ]
    .iter()
    .find_map(|base| image.strip_prefix(base))
    .unwrap_or(image);
    if image.starts_with("projects/") {
        image.into()
    } else if image.starts_with("global/") {
        format!("projects/{project}/{image}")
    } else {
        format!("projects/{project}/global/images/{image}")
    }
}

pub(crate) fn known_hosts_lines(name: &str, attributes: &Value) -> String {
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=-@.".contains(&b))
    };
    let mut lines = String::new();
    for item in attributes["queryValue"]["items"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if item["namespace"] != "hostkeys" {
            continue;
        }
        let (Some(kind), Some(value)) = (item["key"].as_str(), item["value"].as_str()) else {
            continue;
        };
        let mut fields = value.split_whitespace();
        let blob = match (fields.next(), fields.next()) {
            (Some(first), Some(second)) if first == kind => second,
            (Some(only), None) => only,
            _ => continue,
        };
        if valid(kind) && valid(blob) {
            lines.push_str(&format!("{name} {kind} {blob}\n"));
        }
    }
    lines
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let dir = path.parent().context("known_hosts path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temp, path)?;
    Ok(())
}
