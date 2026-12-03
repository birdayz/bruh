//! Docker image snapshots. No volume copy masquerading as a CoW snapshot.
use crate::{
    Filesystem, Instance, Provider, Snapshot,
    docker::{Docker, FILESYSTEM, OWNER, REQUEST},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};

const FORMAT: &str = "dev.bruh.compute.snapshot.version";
const NAME: &str = "dev.bruh.compute.snapshot.name";
const SOURCE: &str = "dev.bruh.compute.snapshot.source";

/// Only immutable Docker image IDs, never mutable tags or arbitrary argv.
pub(crate) fn validate_id(id: &str) -> Result<()> {
    ensure!(
        id.strip_prefix("sha256:").is_some_and(|hash| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }),
        "snapshot must be an immutable ID returned by snapshot/list_snapshots"
    );
    Ok(())
}

fn tag(provider: &str, name: &str) -> Result<String> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "snapshot name must be 1–64 letters/digits/hyphens/underscores, starting with a letter or digit"
    );
    let provider = format!("{:x}", Sha256::digest(provider.as_bytes()));
    Ok(format!("bruh-snapshot-{provider}:{name}"))
}

impl Docker {
    fn snapshot_info(&self, image: &Value) -> Result<Snapshot> {
        let labels = &image["Config"]["Labels"];
        ensure!(
            labels[OWNER].as_str() == Some(&self.name) && labels[FORMAT] == "1",
            "refusing to manage an image not owned as a snapshot by this provider"
        );
        let id = image["Id"].as_str().context("snapshot missing image ID")?;
        validate_id(id)?;
        let name = labels[NAME].as_str().context("snapshot missing name")?;
        tag(&self.name, name)?;
        ensure!(
            labels[FILESYSTEM].as_str().is_some_and(|value| {
                serde_json::from_str::<Filesystem>(value).ok() == Some(Filesystem::Image)
            }),
            "snapshot has incompatible workspace storage"
        );
        ensure!(
            image["Config"]["Volumes"].is_null()
                || image["Config"]["Volumes"]
                    .as_object()
                    .is_some_and(|v| v.is_empty()),
            "snapshot declares volumes; Docker commit cannot capture mounted storage"
        );
        ensure!(
            labels[SOURCE].as_str().is_some_and(|v| !v.is_empty()),
            "snapshot missing source container"
        );
        Ok(Snapshot {
            id: id.into(),
            name: name.into(),
            source_request_id: labels[REQUEST]
                .as_str()
                .context("snapshot missing source request")?
                .into(),
            created_at: image["Created"]
                .as_str()
                .context("snapshot missing creation timestamp")?
                .into(),
        })
    }

    pub(crate) async fn check_image_workspace(&self, image: &str) -> Result<()> {
        let value = self
            .raw_inspect("image", image)
            .await?
            .context("image is missing; no implicit pull")?;
        ensure!(
            value["Config"]["Volumes"].is_null()
                || value["Config"]["Volumes"]
                    .as_object()
                    .is_some_and(|v| v.is_empty()),
            "image-backed storage requires an image without declared volumes"
        );
        Ok(())
    }

    pub(crate) async fn capture_snapshot(&self, request: &str, name: &str) -> Result<Snapshot> {
        ensure!(
            self.config.filesystem == Filesystem::Image,
            "Docker snapshot requires filesystem type image; volume/bind/tmpfs data is not captured by commit"
        );
        let target = tag(&self.name, name)?;
        let instance = self
            .inspect(request)
            .await?
            .context("snapshot source sandbox is missing")?;
        ensure!(
            instance.filesystem == serde_json::to_value(Filesystem::Image)?,
            "source workspace is not image-backed"
        );
        let source = self
            .raw_inspect("container", &instance.id)
            .await?
            .context("snapshot source disappeared")?;
        self.owned(&source["Config"]["Labels"], request)?;
        // The one mount allowed is DinD's own Docker data, which a snapshot
        // deliberately leaves out. Anything else would be silently lost.
        let allowed: Vec<(String, String, String)> = if self.config.dind {
            vec![(
                "volume".into(),
                crate::dind::data_volume(request)?,
                "/var/lib/docker".into(),
            )]
        } else {
            Vec::new()
        };
        let mounts: Option<Vec<(String, String, String)>> =
            source["Mounts"].as_array().map(|mounts| {
                mounts
                    .iter()
                    .map(|m| {
                        let field = |k: &str| m[k].as_str().unwrap_or_default().to_string();
                        (field("Type"), field("Name"), field("Destination"))
                    })
                    .collect()
            });
        ensure!(
            mounts.as_ref() == Some(&allowed),
            "snapshot refused: container has additional mounts which Docker commit would omit"
        );
        ensure!(
            matches!(
                source["State"]["Status"].as_str(),
                Some("running" | "exited")
            ),
            "snapshot source must be running or stopped"
        );
        if let Some(existing) = self.raw_inspect("image", &target).await? {
            let snapshot = self.snapshot_info(&existing)?;
            ensure!(
                snapshot.name == name
                    && snapshot.source_request_id == request
                    && existing["Config"]["Labels"][SOURCE].as_str() == Some(&instance.id),
                "snapshot name already belongs to a different source; choose a new name"
            );
            return Ok(snapshot);
        }
        // Docker owns the pause/resume even if the controller loses the result.
        // All metadata is applied by commit, so an uncertain result is discoverable.
        let mut args = vec!["container".into(), "commit".into(), "--pause=true".into()];
        for (key, value) in [
            (OWNER, self.name.as_str()),
            (FORMAT, "1"),
            (NAME, name),
            (SOURCE, instance.id.as_str()),
            (REQUEST, request),
        ] {
            args.extend(["--change".into(), format!("LABEL {key}={value}")]);
        }
        args.extend([instance.id.clone(), target]);
        let bytes = self
            .run(args)
            .await
            .context("snapshot outcome may be uncertain; list snapshots before retrying")?;
        // Docker 29 emits a --pause deprecation notice on stdout before the ID.
        // Validate the final line; never interpret warning text as an image name.
        let id = std::str::from_utf8(&bytes)?
            .trim()
            .lines()
            .last()
            .context("Docker commit returned no image ID")?;
        validate_id(id)
            .with_context(|| format!("Docker commit returned unexpected image ID: {id:?}"))?;
        let image = self
            .raw_inspect("image", id)
            .await?
            .context("committed snapshot disappeared")?;
        let snapshot = self.snapshot_info(&image)?;
        ensure!(
            snapshot.name == name
                && snapshot.source_request_id == request
                && image["Config"]["Labels"][SOURCE].as_str() == Some(&instance.id),
            "committed snapshot identity mismatch"
        );
        Ok(snapshot)
    }

    pub(crate) async fn snapshots(&self) -> Result<Vec<Snapshot>> {
        let bytes = self
            .run(vec![
                "image".into(),
                "ls".into(),
                "--quiet".into(),
                "--no-trunc".into(),
                "--filter".into(),
                format!("label={OWNER}={}", self.name),
                "--filter".into(),
                format!("label={FORMAT}=1"),
            ])
            .await?;
        let text = std::str::from_utf8(&bytes)?;
        let ids: std::collections::BTreeSet<_> = text.lines().collect();
        let mut snapshots = Vec::new();
        for id in ids {
            validate_id(id)?;
            if let Some(image) = self.raw_inspect("image", id).await? {
                snapshots.push(self.snapshot_info(&image)?);
            }
        }
        snapshots.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        Ok(snapshots)
    }

    pub(crate) async fn check_snapshot(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        let image = self
            .raw_inspect("image", id)
            .await?
            .context("snapshot is missing; no implicit pull")?;
        let snapshot = self.snapshot_info(&image)?;
        ensure!(snapshot.id == id, "snapshot ID mismatch");
        Ok(())
    }

    pub(crate) async fn clone_snapshot(&self, request: &str, id: &str) -> Result<Instance> {
        self.clone()
            .with_create_options(None, Some(id.into()))?
            .create(request)
            .await
    }

    pub(crate) async fn remove_snapshot(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        if let Some(image) = self.raw_inspect("image", id).await? {
            let snapshot = self.snapshot_info(&image)?;
            ensure!(snapshot.id == id, "snapshot ID mismatch");
            // No --force: Docker must retain images referenced by containers/tags.
            self.run(vec!["image".into(), "rm".into(), id.into()])
                .await?;
        }
        Ok(())
    }
}
