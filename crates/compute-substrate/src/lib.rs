//! Substrate network compute provider. See README.md for the upstream API pin,
//! snapshot/recovery semantics, ownership boundary and deployment contract.
mod config;
mod connection;
mod egress;
mod resources;
mod rpc;
mod wire;
use anyhow::{Context, Result, bail, ensure};
use bruh_compute::{Capabilities, Instance, Provider, Snapshot};
use bruh_core::computer::Computer;
pub use config::{Config, Sizing};
use prost::Message;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, sync::Arc};
use wire::*;

#[derive(Clone)]
pub struct Substrate {
    pub config: Config,
    prefix: String,
    rpc: Arc<dyn rpc::Rpc>,
    quiescence: Arc<dyn connection::Quiescence>,
}
impl Substrate {
    pub fn new(name: String, config: Config) -> Result<Self> {
        config.validate()?;
        ensure!(
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "provider name must be 1..64 ASCII letters, digits, hyphens or underscores"
        );
        let hash = format!("{:x}", Sha256::digest(name.as_bytes()));
        let this = Self {
            prefix: format!("bruh-{}-", &hash[..12]),
            rpc: rpc::Remote::new(config.clone()),
            quiescence: Arc::new(connection::Checkpoints),
            config,
        };
        if let Some(id) = &this.config.snapshot {
            this.parse_snapshot(id)?;
        }
        Ok(this)
    }
    pub fn with_snapshot(mut self, snapshot: Option<String>) -> Result<Self> {
        if let Some(id) = snapshot {
            self.parse_snapshot(&id)?;
            self.config.snapshot = Some(id);
        }
        Ok(self)
    }
    pub async fn check(&self) -> Result<serde_json::Value> {
        let template = self.template().await?;
        let api = config::token(&self.config.api_token_file).await?;
        let sandbox = config::token(&self.config.sandbox_token_file).await?;
        ensure!(
            sandbox.len() >= 32 && sandbox != api,
            "sandbox credential must be distinct from API credential and at least 32 characters"
        );
        Ok(
            serde_json::json!({"status":"ready","atespace":self.config.atespace,"template":self.config.template,
            "template_uid":template.metadata.context("template missing metadata")?.uid,
            "execution_gateway":"checked on connect; no actor created", "snapshot_content":"memory, root filesystem and durable directories"}),
        )
    }
    fn object(&self, name: &str) -> ObjectRef {
        ObjectRef {
            atespace: self.config.atespace.clone(),
            name: name.into(),
        }
    }
    fn request(&self, name: &str) -> RefRequest {
        RefRequest {
            object: Some(self.object(name)),
        }
    }
    fn actor_name(&self, request: &str) -> Result<String> {
        config::dns_name(request)?;
        let name = format!("{}{request}", self.prefix);
        config::dns_name(&name)?;
        Ok(name)
    }
    fn request_id<'a>(&self, name: &'a str) -> Result<&'a str> {
        let request = name
            .strip_prefix(&self.prefix)
            .context("resource is not owned by this provider")?;
        ensure!(
            self.actor_name(request)? == name,
            "invalid owned resource name"
        );
        Ok(request)
    }
    async fn call<Q: Message, R: Message + Default>(
        &self,
        method: &'static str,
        request: Q,
    ) -> Result<R> {
        let bytes = self.rpc.call(method, request.encode_to_vec()).await?;
        R::decode(bytes.as_slice()).context("invalid Substrate response")
    }
    async fn get_actor(&self, name: &str) -> Result<Option<Actor>> {
        match self.call("GetActor", self.request(name)).await {
            Ok(actor) => Ok(Some(actor)),
            Err(e) if rpc::is_code(&e, tonic::Code::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }
    async fn get_tag(&self, name: &str) -> Result<Option<Tag>> {
        match self.call("GetTag", self.request(name)).await {
            Ok(tag) => Ok(Some(tag)),
            Err(e) if rpc::is_code(&e, tonic::Code::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }
    async fn template(&self) -> Result<Template> {
        let template: Template = self
            .call("GetActorTemplate", self.request(&self.config.template))
            .await?;
        let meta = template
            .metadata
            .as_ref()
            .context("template missing metadata")?;
        ensure!(
            meta.name == self.config.template
                && meta.atespace == self.config.atespace
                && !meta.uid.is_empty(),
            "template identity mismatch"
        );
        Ok(template)
    }
    fn owned_actor<'a>(&self, actor: &'a Actor, name: &str) -> Result<&'a Metadata> {
        self.request_id(name)?;
        let meta = actor.metadata.as_ref().context("actor missing metadata")?;
        ensure!(
            meta.name == name
                && meta.atespace == self.config.atespace
                && !meta.uid.is_empty()
                && meta.version > 0,
            "actor identity mismatch"
        );
        ensure!(
            actor.actor_template == Some(self.object(&self.config.template)),
            "actor belongs to a different template; refusing to adopt it"
        );
        Ok(meta)
    }
    fn instance(&self, actor: &Actor) -> Result<Instance> {
        let name = &actor
            .metadata
            .as_ref()
            .context("actor missing metadata")?
            .name;
        let meta = self.owned_actor(actor, name)?;
        let state = match actor.status.as_ref().context("actor missing status")?.state {
            1 => "resuming",
            RUNNING => "running",
            3 => "suspending",
            SUSPENDED => "suspended",
            5 => "pausing",
            PAUSED => "paused",
            7 => "crashed",
            8 => "deleting",
            9 => "reverting",
            _ => bail!("unknown Substrate actor state"),
        };
        Ok(Instance {
            id: format!("{}/{}@{}", meta.atespace, name, meta.uid),
            request_id: self.request_id(name)?.into(),
            state: state.into(),
            workspace: "/workspace".into(),
            filesystem: serde_json::json!({"type":"substrate","atespace":self.config.atespace,"template":self.config.template,"sizing":self.config.sizing}),
        })
    }
    fn parse_snapshot<'a>(&self, id: &'a str) -> Result<(&'a str, &'a str)> {
        let parts: Vec<_> = id.split(':').collect();
        ensure!(
            parts.len() == 4 && parts[0] == "substrate" && parts[1] == self.config.atespace,
            "snapshot must be an immutable ID returned by this provider"
        );
        self.request_id(parts[2])?;
        ensure!(
            !parts[3].is_empty()
                && parts[3].len() <= 64
                && parts[3].bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
            "invalid snapshot UID"
        );
        Ok((parts[2], parts[3]))
    }
    fn snapshot_info(&self, tag: &Tag) -> Result<Snapshot> {
        let meta = tag.metadata.as_ref().context("tag missing metadata")?;
        ensure!(
            meta.atespace == self.config.atespace && !meta.uid.is_empty() && meta.version > 0,
            "tag identity mismatch"
        );
        let name = self.request_id(&meta.name)?;
        let source = tag
            .source_actor
            .as_ref()
            .context("tag missing source actor")?;
        ensure!(
            source.atespace == self.config.atespace && tag.scope == 1,
            "foreign or published tag"
        );
        let source_request = self.request_id(&source.name)?;
        let state = tag
            .status
            .as_ref()
            .context("tag is incomplete; inspect upstream before retrying")?;
        let snapshot = state
            .snapshot
            .as_ref()
            .context("tag copy is incomplete; inspect upstream before retrying")?;
        ensure!(
            snapshot.scope == 1 && !snapshot.uri.is_empty() && !state.template_uid.is_empty(),
            "snapshot is not a complete full-state checkpoint"
        );
        let id = format!("substrate:{}:{}:{}", meta.atespace, meta.name, meta.uid);
        self.parse_snapshot(&id)?;
        Ok(Snapshot {
            id,
            name: name.into(),
            source_request_id: source_request.into(),
            created_at: meta
                .create_time
                .as_ref()
                .context("tag missing creation timestamp")?
                .to_string(),
        })
    }
    async fn checked_tag(&self, id: &str) -> Result<Tag> {
        let (name, uid) = self.parse_snapshot(id)?;
        let tag = self
            .get_tag(name)
            .await?
            .context("snapshot no longer exists")?;
        self.snapshot_info(&tag)?;
        ensure!(
            tag.metadata.as_ref().unwrap().name == name
                && tag.metadata.as_ref().unwrap().uid == uid,
            "snapshot name was reused; immutable identity mismatch"
        );
        Ok(tag)
    }
    async fn actors(&self) -> Result<Vec<Actor>> {
        let mut all = Vec::new();
        let mut token = String::new();
        let mut seen = HashSet::new();
        loop {
            let page: Actors = self
                .call(
                    "ListActors",
                    ListRequest {
                        atespace: self.config.atespace.clone(),
                        page_size: 100,
                        page_token: token,
                    },
                )
                .await?;
            all.extend(page.actors);
            ensure!(all.len() <= 100_000, "actor inventory exceeds safety limit");
            if page.next.is_empty() {
                break;
            }
            ensure!(
                seen.insert(page.next.clone()) && seen.len() <= 1000,
                "invalid actor pagination"
            );
            token = page.next;
        }
        Ok(all)
    }
    async fn resume(&self, name: &str) -> Result<Actor> {
        let response: ActorEnvelope = self.call("ResumeActor", self.request(name)).await?;
        let actor = response.actor.context("resume missing actor")?;
        self.owned_actor(&actor, name)?;
        ensure!(
            actor.status.as_ref().is_some_and(|s| s.state == RUNNING),
            "actor did not become running"
        );
        Ok(actor)
    }
}
#[async_trait::async_trait]
impl Provider for Substrate {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            snapshot: true,
            snapshot_connected: self.config.connected_snapshots,
            list_snapshots: true,
            create_from_snapshot: true,
            delete_snapshot: true,
        }
    }
    async fn inspect(&self, request: &str) -> Result<Option<Instance>> {
        let name = self.actor_name(request)?;
        self.get_actor(&name)
            .await?
            .map(|a| {
                self.owned_actor(&a, &name)?;
                self.instance(&a)
            })
            .transpose()
    }
    async fn list(&self) -> Result<Vec<Instance>> {
        self.actors()
            .await?
            .iter()
            .filter(|a| {
                a.metadata
                    .as_ref()
                    .is_some_and(|m| m.name.starts_with(&self.prefix))
            })
            .map(|a| self.instance(a))
            .collect()
    }
    async fn create(&self, request: &str) -> Result<Instance> {
        let name = self.actor_name(request)?;
        let template = self.template().await?;
        let source_tag = if let Some(id) = &self.config.snapshot {
            let tag = self.checked_tag(id).await?;
            ensure!(
                tag.status.as_ref().unwrap().template_uid
                    == template.metadata.as_ref().unwrap().uid,
                "snapshot template generation differs from configured template"
            );
            Some(self.object(&tag.metadata.unwrap().name))
        } else {
            None
        };
        let actor = match self.get_actor(&name).await? {
            Some(actor) => actor,
            None => {
                let actor = Actor {
                    metadata: Some(Metadata {
                        atespace: self.config.atespace.clone(),
                        name: name.clone(),
                        ..Default::default()
                    }),
                    actor_template: Some(self.object(&self.config.template)),
                    source_tag: source_tag.clone(),
                    status: None,
                };
                match self
                    .call("CreateActor", ActorEnvelope { actor: Some(actor) })
                    .await
                {
                    Ok(actor) => actor,
                    Err(e) if rpc::is_code(&e, tonic::Code::AlreadyExists) => self
                        .get_actor(&name)
                        .await?
                        .context("actor disappeared after create collision")?,
                    Err(e) => {
                        return Err(e.context(
                            "create outcome may be uncertain; inspect/retry the saved request",
                        ));
                    }
                }
            }
        };
        self.owned_actor(&actor, &name)?;
        ensure!(
            actor.source_tag == source_tag,
            "saved creation origin conflicts with existing actor"
        );
        let actor = match actor.status.as_ref().context("actor missing status")?.state {
            RUNNING => actor,
            SUSPENDED | PAUSED => self.resume(&name).await?,
            _ => bail!(
                "actor is transitioning or crashed; inspect/recover it explicitly, not by destructive recreation"
            ),
        };
        self.ensure_web_egress(&name).await?;
        self.instance(&actor)
    }
    async fn delete(&self, request: &str) -> Result<()> {
        let name = self.actor_name(request)?;
        if let Some(actor) = self.get_actor(&name).await? {
            let meta = self.owned_actor(&actor, &name)?;
            let result: Result<Actor> = self
                .call(
                    "DeleteActor",
                    DeleteActor {
                        actor: Some(self.object(&name)),
                        any_state: true,
                        options: Some(DeleteOptions {
                            uid: meta.uid.clone(),
                            version: meta.version,
                        }),
                    },
                )
                .await;
            if let Err(e) = result
                && !rpc::is_code(&e, tonic::Code::NotFound)
            {
                return Err(e);
            }
        }
        Ok(())
    }
    async fn connect(&self, request: &str) -> Result<Arc<dyn Computer>> {
        let name = self.actor_name(request)?;
        let actor = self
            .get_actor(&name)
            .await?
            .context("actor is missing; create explicitly")?;
        self.owned_actor(&actor, &name)?;
        ensure!(
            actor.status.as_ref().is_some_and(|s| s.state == RUNNING),
            "actor is not running; retry create to resume it explicitly"
        );
        if self.config.connected_snapshots {
            return connection::connect_scoped(
                &self.config,
                &name,
                &actor.metadata.as_ref().unwrap().uid,
            )
            .await;
        }
        Ok(Arc::new(connection::connect(&self.config, &name).await?))
    }
    async fn snapshot(&self, request: &str, name: &str) -> Result<Snapshot> {
        let actor_name = self.actor_name(request)?;
        let tag_name = self.actor_name(name)?;
        if let Some(tag) = self.get_tag(&tag_name).await? {
            let info = self.snapshot_info(&tag)?;
            ensure!(
                tag.metadata.as_ref().unwrap().name == tag_name
                    && info.source_request_id == request,
                "snapshot name belongs to another source"
            );
            return Ok(info);
        }
        let template = self.template().await?;
        ensure!(
            template
                .snapshot_config
                .as_ref()
                .is_some_and(|c| matches!(c.on_commit, 0 | 1)),
            "snapshot requires FULL commit scope; DATA omits the root filesystem"
        );
        ensure!(
            template.volumes.iter().all(|v| v.external.is_none()),
            "external volumes are not captured; snapshot refused"
        );
        let actor = self
            .get_actor(&actor_name)
            .await?
            .context("snapshot source is missing")?;
        self.owned_actor(&actor, &actor_name)?;
        let state = actor.status.as_ref().context("actor missing status")?.state;
        ensure!(
            matches!(state, RUNNING | SUSPENDED),
            "snapshot source must be running or suspended"
        );
        let nonce = (state == RUNNING && self.config.connected_snapshots)
            .then(|| uuid::Uuid::new_v4().to_string());
        let uid = &actor.metadata.as_ref().unwrap().uid;
        let outcome: Result<Snapshot> = async {
        if state == RUNNING {
            if let Some(nonce) = &nonce {
                self.quiescence.acquire(&self.config, &actor_name, uid, nonce).await?;
            } else {
                self.quiescence.ensure_idle(&self.config, &actor_name).await?;
            }
            let suspended: ActorEnvelope = self
                .call("SuspendActor", self.request(&actor_name))
                .await
                .context("suspend outcome uncertain; inspect source before retrying")?;
            let actor = suspended.actor.context("suspend missing actor")?;
            self.owned_actor(&actor, &actor_name)?;
            ensure!(
                actor.status.as_ref().is_some_and(|s| s.state == SUSPENDED),
                "source did not suspend"
            );
        }
        let capture: Result<Snapshot> = async {
            let tag: Tag = self
                .call(
                    "CreateTag",
                    TagEnvelope {
                        tag: Some(Tag {
                            metadata: Some(Metadata {
                                atespace: self.config.atespace.clone(),
                                name: tag_name.clone(),
                                ..Default::default()
                            }),
                            source_actor: Some(self.object(&actor_name)),
                            scope: 1,
                            status: None,
                        }),
                    },
                )
                .await?;
            let info = self.snapshot_info(&tag)?;
            ensure!(
                tag.metadata.as_ref().unwrap().name == tag_name
                    && info.source_request_id == request,
                "captured tag identity mismatch"
            );
            Ok(info)
        }
        .await;
        if state == RUNNING {
            self.resume(&actor_name).await.context("snapshot may exist but source resume failed; inspect snapshots and retry create on the saved source")?;
            if let Some(nonce) = &nonce {
                self.quiescence.release(&self.config, &actor_name, uid, nonce).await?;
            }
        }
        capture.context("snapshot outcome may be uncertain; list snapshots before retrying; incomplete tags need explicit operator recovery")
        }.await;
        match nonce {
            Some(nonce) => outcome.with_context(|| format!("checkpoint {nonce}: on an uncertain outcome, inspect the source and admission fence before recovery; do not release while capture is in flight")),
            None => outcome,
        }
    }
    async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        let mut snapshots = Vec::new();
        let mut token = String::new();
        let mut seen = HashSet::new();
        loop {
            let page: Tags = self
                .call(
                    "ListTags",
                    ListRequest {
                        atespace: self.config.atespace.clone(),
                        page_size: 100,
                        page_token: token,
                    },
                )
                .await?;
            for tag in page.tags {
                if tag
                    .metadata
                    .as_ref()
                    .is_some_and(|m| m.name.starts_with(&self.prefix))
                {
                    snapshots.push(self.snapshot_info(&tag)?);
                }
            }
            ensure!(
                snapshots.len() <= 100_000,
                "snapshot inventory exceeds safety limit"
            );
            if page.next.is_empty() {
                break;
            }
            ensure!(
                seen.insert(page.next.clone()) && seen.len() <= 1000,
                "invalid snapshot pagination"
            );
            token = page.next;
        }
        snapshots.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(snapshots)
    }
    async fn create_from_snapshot(&self, request: &str, snapshot: &str) -> Result<Instance> {
        self.clone()
            .with_snapshot(Some(snapshot.into()))?
            .create(request)
            .await
    }
    async fn delete_snapshot(&self, id: &str) -> Result<()> {
        let (name, _) = self.parse_snapshot(id)?;
        if self.get_tag(name).await?.is_none() {
            return Ok(());
        }
        let tag = self.checked_tag(id).await?;
        let reference = self.object(name);
        // Upstream does not protect borrowed tags. Check ALL actors in the
        // atespace, not just ours. Other controllers must serialize mutations.
        ensure!(
            self.actors()
                .await?
                .iter()
                .all(|a| a.source_tag.as_ref() != Some(&reference)),
            "snapshot is referenced by an actor; delete dependent actors first"
        );
        let meta = tag.metadata.context("tag missing metadata")?;
        let _: Tag = self
            .call(
                "DeleteTag",
                DeleteTag {
                    tag: Some(reference),
                    options: Some(DeleteOptions {
                        uid: meta.uid,
                        version: meta.version,
                    }),
                },
            )
            .await?;
        Ok(())
    }
}
#[cfg(test)]
mod tests;
