//! Privileged nested Docker policy stays inside the Docker provider.
use crate::{
    DockerConfig,
    docker::{Docker, OWNER, REQUEST, token},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;

pub const IMAGE_LABEL: &str = "dev.bruh.compute.dind";
pub const DEFAULT_IMAGE: &str = "bruh-sandbox-dind:dev";
const STORAGE: &str = "dev.bruh.compute.storage";

pub(crate) fn data_volume(request: &str) -> Result<String> {
    token(request)?;
    Ok(format!("bruh-{request}-docker-data"))
}

impl DockerConfig {
    pub fn with_runtime_options(
        mut self,
        privileged: Option<bool>,
        dind: Option<bool>,
        image: Option<String>,
    ) -> Result<Self> {
        if let Some(privileged) = privileged {
            self.privileged = privileged;
        }
        if let Some(dind) = dind {
            self.dind = dind;
        }
        if let Some(image) = image {
            self.image = image;
        } else if self.dind && self.image == crate::default_image() {
            self.image = DEFAULT_IMAGE.into();
        }
        self.validate()?;
        Ok(self)
    }
    pub(crate) fn validate_runtime(&self) -> Result<()> {
        ensure!(
            !self.dind || self.privileged,
            "DinD requires explicit privileged: true; use only for trusted workloads"
        );
        Ok(())
    }
    pub(crate) fn check_runtime_image(&self, image: &Value) -> Result<()> {
        let label = &image["Config"]["Labels"][IMAGE_LABEL];
        ensure!(
            if self.dind {
                label == "1"
            } else {
                label.is_null()
            },
            "image/runtime mismatch: DinD requires dind: true, privileged: true and an image declaring {IMAGE_LABEL}=1; ordinary sandboxes must not use a DinD image"
        );
        if self.dind {
            ensure!(
                image["Config"]["Volumes"].is_null()
                    || image["Config"]["Volumes"]
                        .as_object()
                        .is_some_and(|v| v.is_empty()),
                "DinD image must not declare anonymous volumes; the provider owns its storage"
            );
        }
        Ok(())
    }
}

impl Docker {
    pub(crate) async fn ensure_dind_storage(&self, request: &str) -> Result<String> {
        let name = data_volume(request)?;
        if let Some(value) = self.raw_inspect("volume", &name).await? {
            self.owned(&value["Labels"], request)?;
            ensure!(
                value["Labels"][STORAGE] == "docker-data",
                "Docker data volume has incompatible ownership role"
            );
        } else {
            self.run(vec![
                "volume".into(),
                "create".into(),
                "--label".into(),
                format!("{OWNER}={}", self.name),
                "--label".into(),
                format!("{REQUEST}={request}"),
                "--label".into(),
                format!("{STORAGE}=docker-data"),
                name.clone(),
            ])
            .await?;
        }
        Ok(name)
    }
    pub(crate) async fn remove_dind_storage(&self, request: &str) -> Result<()> {
        let name = data_volume(request)?;
        if let Some(value) = self.raw_inspect("volume", &name).await? {
            self.owned(&value["Labels"], request)?;
            ensure!(
                value["Labels"][STORAGE] == "docker-data",
                "refusing to remove a volume without the Docker-data ownership role"
            );
            self.run(vec!["volume".into(), "rm".into(), name]).await?;
        }
        Ok(())
    }
    pub(crate) async fn wait_for_dind(&self, container: &str) -> Result<()> {
        self.run(vec![
            "exec".into(),
            "--user".into(),
            "1000:1000".into(),
            container.into(),
            "/usr/local/bin/bruh-dind".into(),
            "wait".into(),
        ])
        .await
        .context(
            "DinD startup failed; creation record/container retained for inspection or retry",
        )?;
        Ok(())
    }
}
