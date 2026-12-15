//! Provider setup on the controller. Trust/authorization repairs belong to the
//! agent's host tools, not an implicit key installer hidden inside discovery.
use crate::{
    DockerConfig,
    docker::{Docker, command_output},
};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{path::PathBuf, process::Output};
use tokio::process::Command;

pub const PROTOCOL_LABEL: &str = "dev.bruh.compute.protocol";
/// The guest interface the image's daemon serves: `2` is `GuestService`
/// (RFC 0026) on `/run/bruh/guest.sock`; `1` was the removed
/// `bruh.compute.v1` framed protocol.
pub const PROTOCOL: &str = "2";

#[derive(Debug, Serialize)]
pub struct Check {
    pub status: &'static str,
    pub stage: &'static str,
    pub context: String,
    pub image: String,
    pub endpoint: Option<String>,
    pub detail: String,
    pub next_steps: Vec<String>,
}
impl Check {
    pub fn ready(&self) -> bool {
        self.status == "ready"
    }
    fn blocker(
        config: &DockerConfig,
        stage: &'static str,
        detail: impl ToString,
        steps: &[&str],
    ) -> Box<Self> {
        Box::new(Self::blocked(config, stage, detail, steps))
    }
    fn blocked(
        config: &DockerConfig,
        stage: &'static str,
        detail: impl ToString,
        steps: &[&str],
    ) -> Self {
        Self {
            status: "blocked",
            stage,
            context: config.context.clone(),
            image: config.image.clone(),
            endpoint: None,
            detail: detail.to_string(),
            next_steps: steps.iter().map(|s| (*s).into()).collect(),
        }
    }
}

#[derive(Debug)]
struct SshHost {
    endpoint: String,
    host: String,
    user: String,
    port: Option<u16>,
}
impl SshHost {
    fn parse(host: &str) -> Result<Self> {
        if host.chars().any(char::is_whitespace) || host.chars().any(char::is_control) {
            bail!("invalid SSH Docker host");
        }
        let uri = if host.starts_with("ssh://") {
            host.to_owned()
        } else {
            format!("ssh://{host}")
        };
        let url = url::Url::parse(&uri).context("invalid SSH Docker host")?;
        let host = url.host_str().context("SSH Docker host is missing")?;
        let user = url.username();
        if url.scheme() != "ssh"
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.path(), "" | "/")
            || host.starts_with('-')
            || user.starts_with('-')
            || !user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:[]".contains(&b))
        {
            bail!(
                "expected an SSH alias or [ssh://][user@]host[:port], without passwords, paths or options"
            );
        }
        let port = url.port();
        if port == Some(0) {
            bail!("SSH port must be positive");
        }
        let mut endpoint = "ssh://".to_owned();
        if !user.is_empty() {
            endpoint.push_str(user);
            endpoint.push('@');
        }
        endpoint.push_str(host);
        if let Some(port) = port {
            endpoint.push_str(&format!(":{port}"));
        }
        Ok(Self {
            endpoint,
            host: host.trim_matches(['[', ']']).into(),
            user: user.into(),
            port,
        })
    }
    fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oForwardAgent=no",
            "-oClearAllForwardings=yes",
            "-oConnectTimeout=10",
            "-oConnectionAttempts=1",
            "-oControlMaster=no",
            "-oControlPath=none",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        if !self.user.is_empty() {
            args.extend(["-l".into(), self.user.clone()]);
        }
        if let Some(port) = self.port {
            args.extend(["-p".into(), port.to_string()]);
        }
        // This also works with a key forced to `docker system dial-stdio`.
        // Closed stdin makes the Docker bridge exit without issuing a request.
        args.extend([
            "--".into(),
            self.host.clone(),
            "docker".into(),
            "system".into(),
            "dial-stdio".into(),
        ]);
        args
    }
}

/// Deterministic context identity makes an interrupted add retryable without
/// updating global context selection or accidentally repointing existing targets.
pub fn managed_context(provider: &str, host: &str) -> Result<String> {
    let endpoint = SshHost::parse(host)?.endpoint;
    // Docker::new owns provider-name validation too.
    Docker::new(
        provider.into(),
        serde_json::from_value(serde_json::json!({"context":"validation"}))?,
    )?;
    let hash = format!("{:x}", Sha256::digest(endpoint.as_bytes()));
    Ok(format!("bruh-compute-{provider}-{}", &hash[..16]))
}
fn marker(provider: &str) -> String {
    format!("bruh compute provider {provider}")
}
fn diagnostic(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    format!(
        "{}: {}",
        output.status,
        if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        }
    )
}

pub struct Setup {
    docker: PathBuf,
    ssh: PathBuf,
}
impl Default for Setup {
    fn default() -> Self {
        Self {
            docker: "docker".into(),
            ssh: "ssh".into(),
        }
    }
}
impl Setup {
    async fn docker(&self, args: &[&str]) -> Result<Output> {
        let mut command = Command::new(&self.docker);
        command.args(args);
        // Never open a graphical password/host-key prompt in a model tool call.
        command
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env_remove("SSH_ASKPASS")
            .env_remove("DISPLAY");
        command_output(command).await
    }
    async fn ssh(&self, host: &SshHost, config: &DockerConfig) -> Result<(), Box<Check>> {
        // Docker itself launches ssh using the operator's configuration. A safe
        // one-off probe must not hide an unsafe policy in subsequent Docker calls.
        let mut policy_args = vec!["-G".to_owned()];
        if !host.user.is_empty() {
            policy_args.extend(["-l".into(), host.user.clone()]);
        }
        if let Some(port) = host.port {
            policy_args.extend(["-p".into(), port.to_string()]);
        }
        policy_args.extend(["--".into(), host.host.clone()]);
        let mut policy = Command::new(&self.ssh);
        policy.args(policy_args);
        let output = command_output(policy).await.map_err(|error| {
            Check::blocker(
                config,
                "ssh_policy",
                format!("{error:#}"),
                &["Install or repair the controller SSH client, then retry."],
            )
        })?;
        let settings: std::collections::HashMap<_, _> = std::str::from_utf8(&output.stdout)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_once(' '))
            .collect();
        if !output.status.success()
            || settings.get("batchmode") != Some(&"yes")
            || !matches!(
                settings.get("stricthostkeychecking"),
                Some(&"yes" | &"true")
            )
            || settings.get("forwardagent") != Some(&"no")
        {
            return Err(Check::blocker(
                config,
                "ssh_policy",
                "Docker's SSH configuration must be noninteractive, verify host keys strictly, and disable agent forwarding",
                &[
                    "Use host tools to configure an SSH alias with BatchMode yes, StrictHostKeyChecking yes, ForwardAgent no, ConnectTimeout 10, and the intended IdentityFile; pass that alias as host and retry.",
                    "Do not accept a new host key without independent verification and user approval. No remote authorization was changed.",
                ],
            ));
        }
        let mut command = Command::new(&self.ssh);
        command.args(host.args());
        let result = command_output(command).await;
        let detail = match result {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => diagnostic(&output),
            Err(error) => format!("{error:#}"),
        };
        Err(Check::blocker(
            config,
            "ssh_access",
            detail,
            &[
                "Use host tools to verify the SSH host key independently and arrange noninteractive access. Never disable host-key verification or forward an agent.",
                "If authorization is needed, create a dedicated key on the controller and, with user approval, install only its public key restricted to docker system dial-stdio. Docker access is effectively root access on the Docker host.",
                "Use an SSH alias with BatchMode yes, StrictHostKeyChecking yes, ForwardAgent no, and the intended IdentityFile. Retry the same provider_add or provider_check after repairing access.",
            ],
        ))
    }
    async fn inspect_context(
        &self,
        config: &DockerConfig,
    ) -> Result<serde_json::Value, Box<Check>> {
        let result = self.docker(&["context", "inspect", &config.context]).await;
        let data = match result {
            Ok(output) if output.status.success() => {
                serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
                    .ok()
                    .filter(|v| v.len() == 1)
                    .and_then(|mut v| v.pop())
            }
            Ok(output) => {
                return Err(Check::blocker(
                    config,
                    "context",
                    diagnostic(&output),
                    &[
                        "Inspect or repair the named Docker context using host tools, then retry. No context was overwritten.",
                    ],
                ));
            }
            Err(error) => {
                return Err(Check::blocker(
                    config,
                    "docker_cli",
                    format!("{error:#}"),
                    &[
                        "Install or repair the Docker CLI on the controller, then retry. A local Docker daemon is not required for a remote provider.",
                    ],
                ));
            }
        };
        data.ok_or_else(|| {
            Check::blocker(
                config,
                "context",
                "Docker returned invalid context inventory",
                &["Inspect the Docker CLI/context using host tools, then retry."],
            )
        })
    }
    /// A host requests a managed context; None adopts an existing context unchanged.
    pub async fn add(
        &self,
        provider: &str,
        config: &DockerConfig,
        host: Option<&str>,
    ) -> Result<Check> {
        Docker::new(provider.into(), config.clone())?;
        if let Some(host) = host {
            let host = SshHost::parse(host)?;
            if config.context != managed_context(provider, &host.endpoint)? {
                bail!("managed context does not match provider/host");
            }
            if let Err(check) = self.ssh(&host, config).await {
                return Ok(*check);
            }
            let inventory = match self
                .docker(&["context", "ls", "--format", "{{json .Name}}"])
                .await
            {
                Ok(output) if output.status.success() => String::from_utf8(output.stdout)?
                    .lines()
                    .map(serde_json::from_str::<String>)
                    .collect::<std::result::Result<Vec<_>, _>>()?,
                Ok(output) => {
                    return Ok(Check::blocked(
                        config,
                        "context",
                        diagnostic(&output),
                        &["Repair Docker context access on the controller, then retry."],
                    ));
                }
                Err(error) => {
                    return Ok(Check::blocked(
                        config,
                        "docker_cli",
                        format!("{error:#}"),
                        &["Install or repair the Docker CLI on the controller, then retry."],
                    ));
                }
            };
            if !inventory.contains(&config.context) {
                let output = self
                    .docker(&[
                        "context",
                        "create",
                        &config.context,
                        "--description",
                        &marker(provider),
                        "--docker",
                        &format!("host={}", host.endpoint),
                    ])
                    .await;
                match output {
                    Ok(output) if output.status.success() => {}
                    Ok(output) => {
                        return Ok(Check::blocked(
                            config,
                            "context_create",
                            diagnostic(&output),
                            &[
                                "Retry the same provider_add. Context creation may have completed; retries inspect its ownership and endpoint before reusing it.",
                            ],
                        ));
                    }
                    Err(error) => {
                        return Ok(Check::blocked(
                            config,
                            "context_create",
                            format!("{error:#}"),
                            &[
                                "Retry the same provider_add to recover uncertain context creation; do not change the default Docker context.",
                            ],
                        ));
                    }
                }
            }
            let context = match self.inspect_context(config).await {
                Ok(context) => context,
                Err(check) => return Ok(*check),
            };
            if context["Endpoints"]["docker"]["Host"].as_str() != Some(&host.endpoint)
                || context["Metadata"]["Description"].as_str() != Some(&marker(provider))
            {
                return Ok(Check::blocked(
                    config,
                    "context_conflict",
                    "Existing context does not match the managed endpoint and ownership marker; refusing to modify it",
                    &[
                        "Inspect the conflicting context using host tools. Choose another provider name or resolve the collision explicitly.",
                    ],
                ));
            }
        }
        self.check(config).await
    }
    pub async fn check(&self, config: &DockerConfig) -> Result<Check> {
        config.validate()?;
        let context = match self.inspect_context(config).await {
            Ok(context) => context,
            Err(check) => return Ok(*check),
        };
        let endpoint = context["Endpoints"]["docker"]["Host"]
            .as_str()
            .context("Docker context has no endpoint")?;
        if endpoint.starts_with("ssh://") {
            let host = SshHost::parse(endpoint)?;
            if let Err(mut check) = self.ssh(&host, config).await {
                check.endpoint = Some(endpoint.into());
                return Ok(*check);
            }
        }
        let mut result = self.check_docker(config).await;
        result.endpoint = Some(endpoint.into());
        Ok(result)
    }
    async fn check_docker(&self, config: &DockerConfig) -> Check {
        match self
            .docker(&[
                "--context",
                &config.context,
                "version",
                "--format",
                "{{json .Server}}",
            ])
            .await
        {
            Ok(output)
                if output.status.success()
                    && serde_json::from_slice::<serde_json::Value>(&output.stdout)
                        .is_ok_and(|v| v.is_object()) => {}
            Ok(output) => {
                return Check::blocked(
                    config,
                    "docker_server",
                    diagnostic(&output),
                    &[
                        "Use host tools to check Docker availability and permissions on the target host. Obtain user approval before granting Docker access, then retry.",
                    ],
                );
            }
            Err(error) => {
                return Check::blocked(
                    config,
                    "docker_server",
                    format!("{error:#}"),
                    &["Check Docker CLI/transport availability using host tools, then retry."],
                );
            }
        }
        let image = match self
            .docker(&[
                "--context",
                &config.context,
                "image",
                "inspect",
                &config.image,
            ])
            .await
        {
            Ok(output) if output.status.success() => {
                serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
                    .ok()
                    .filter(|v| v.len() == 1)
                    .and_then(|mut v| v.pop())
            }
            Ok(output) => {
                return Check::blocked(
                    config,
                    "image",
                    diagnostic(&output),
                    &[
                        "Explicitly build or load the sandbox image on this Docker context, then retry. No image was pulled or container created.",
                    ],
                );
            }
            Err(error) => {
                return Check::blocked(
                    config,
                    "image",
                    format!("{error:#}"),
                    &["Inspect Docker/image availability using host tools, then retry."],
                );
            }
        };
        let version = PROTOCOL.to_string();
        if image
            .as_ref()
            .and_then(|v| v["Config"]["Labels"][PROTOCOL_LABEL].as_str())
            != Some(version.as_str())
        {
            return Check::blocked(
                config,
                "image_protocol",
                format!("Sandbox image must declare {PROTOCOL_LABEL}={version}"),
                &[
                    "Build or load a matching bruh-sandbox image using host tools, then retry. Do not merely relabel an incompatible image. Setup checks metadata; connect then checks that the guest answers GuestService.",
                ],
            );
        }
        if let Err(error) = config.check_runtime_image(image.as_ref().unwrap()) {
            return Check::blocked(
                config,
                "image_runtime",
                format!("{error:#}"),
                &[
                    "Explicitly build the matching ordinary/DinD image and configure its runtime flags, then retry.",
                ],
            );
        }
        Check { status: "ready", stage: "complete", context: config.context.clone(), image: config.image.clone(), endpoint: None,
            detail: "Docker server reachable and sandbox image declares a compatible protocol. No sandbox created.".into(), next_steps: vec![] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn fixture() -> (tempfile::TempDir, Setup, DockerConfig) {
        let dir = tempfile::tempdir().unwrap();
        for name in ["docker", "ssh"] {
            let path = dir.path().join(name);
            std::fs::write(&path, include_str!("../tests/fixtures/setup.py")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let setup = Setup {
            docker: dir.path().join("docker"),
            ssh: dir.path().join("ssh"),
        };
        let config = serde_json::from_value(
            serde_json::json!({"context": managed_context("workstation", "alex@fixture").unwrap()}),
        )
        .unwrap();
        (dir, setup, config)
    }
    fn calls(dir: &std::path::Path) -> Vec<(String, Vec<String>)> {
        std::fs::read_to_string(dir.join("calls"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
    #[tokio::test]
    async fn dind_setup_checks_image_runtime_without_provisioning() {
        let (_dir, setup, config) = fixture();
        let host = "alex@fixture";
        let mut config = config
            .with_runtime_options(Some(true), Some(true), None)
            .unwrap();
        let ready = setup.add("workstation", &config, Some(host)).await.unwrap();
        assert!(ready.ready(), "{ready:?}");
        config.dind = false;
        let blocked = setup.check(&config).await.unwrap();
        assert_eq!(blocked.stage, "image_runtime");
        config.image = "ordinary-image".into();
        config.dind = true;
        let blocked = setup.check(&config).await.unwrap();
        assert_eq!(blocked.stage, "image_runtime");
    }

    #[test]
    fn hosts_are_not_commands_or_credentials() {
        for bad in [
            "-host",
            "-u@host",
            "a b",
            "x\nhost",
            "user:secret@host",
            "user@host/path",
            "user@host?x=1",
            "user@host#x",
            "user%0a@host",
            "$(touch)",
            "ssh://host:0",
            "tcp://host:1234",
        ] {
            assert!(managed_context("workstation", bad).is_err(), "{bad}");
        }
        assert!(managed_context("../escape", "host").is_err());
        assert_eq!(
            managed_context("workstation", "alex@fixture").unwrap(),
            managed_context("workstation", "ssh://alex@fixture/").unwrap()
        );
        let ipv6 = SshHost::parse("ssh://alex@[::1]:2222").unwrap();
        assert_eq!(ipv6.endpoint, "ssh://alex@[::1]:2222");
        assert_eq!(ipv6.host, "::1");
        assert!(ipv6.args().windows(2).any(|a| a == ["-p", "2222"]));
        assert!(SshHost::parse("user@host;touch").is_err());
    }
    #[tokio::test]
    async fn retries_recover_contexts_and_check_is_read_only() {
        let (dir, setup, config) = fixture();
        std::fs::write(dir.path().join("lost-create"), "").unwrap();
        let lost = setup
            .add("workstation", &config, Some("alex@fixture"))
            .await
            .unwrap();
        assert_eq!(lost.stage, "context_create");
        assert!(!lost.ready());
        // Even though creation reported failure, retry discovers and reuses it.
        assert!(
            setup
                .add("workstation", &config, Some("alex@fixture"))
                .await
                .unwrap()
                .ready()
        );
        assert!(
            setup
                .add("workstation", &config, None)
                .await
                .unwrap()
                .ready()
        );
        assert!(setup.check(&config).await.unwrap().ready());
        let calls = calls(dir.path());
        assert_eq!(
            calls
                .iter()
                .filter(|(p, a)| p == "docker" && a[..2] == ["context", "create"])
                .count(),
            1
        );
        assert!(!calls.iter().any(|(p, a)| {
            p == "docker"
                && a.iter()
                    .any(|s| ["use", "rm", "pull", "run", "build"].contains(&s.as_str()))
        }));
    }
    #[tokio::test]
    async fn auth_blockers_do_not_create_contexts_or_change_trust() {
        let (dir, setup, config) = fixture();
        std::fs::write(dir.path().join("bad-policy"), "").unwrap();
        assert_eq!(
            setup
                .add("workstation", &config, Some("alex@fixture"))
                .await
                .unwrap()
                .stage,
            "ssh_policy"
        );
        assert!(!dir.path().join("contexts").exists());
        std::fs::remove_file(dir.path().join("bad-policy")).unwrap();
        std::fs::write(dir.path().join("ssh-denied"), "").unwrap();
        let check = setup
            .add("workstation", &config, Some("alex@fixture"))
            .await
            .unwrap();
        assert_eq!(check.stage, "ssh_access");
        assert!(!check.next_steps.is_empty());
        assert!(!dir.path().join("contexts").exists());
        assert!(calls(dir.path()).iter().all(|(p, _)| p == "ssh"));
    }
    #[tokio::test]
    async fn context_collision_and_server_image_failures_are_actionable() {
        let (dir, setup, config) = fixture();
        assert!(
            setup
                .add("workstation", &config, Some("alex@fixture"))
                .await
                .unwrap()
                .ready()
        );
        for (fault, stage) in [
            ("server-down", "docker_server"),
            ("image-missing", "image"),
            ("image-incompatible", "image_protocol"),
        ] {
            std::fs::write(dir.path().join(fault), "").unwrap();
            let check = setup.check(&config).await.unwrap();
            assert_eq!(check.stage, stage);
            assert!(!check.ready());
            assert!(!check.next_steps.is_empty());
            std::fs::remove_file(dir.path().join(fault)).unwrap();
        }
        let path = dir.path().join("contexts");
        let original = std::fs::read_to_string(&path).unwrap();
        for changed in [
            original.replace("bruh compute provider workstation", "operator-owned"),
            original.replace("alex@fixture", "other@elsewhere"),
        ] {
            std::fs::write(&path, &changed).unwrap();
            assert_eq!(
                setup
                    .add("workstation", &config, Some("alex@fixture"))
                    .await
                    .unwrap()
                    .stage,
                "context_conflict"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        }
    }
    #[tokio::test]
    async fn adopting_local_context_never_uses_ssh_or_modifies_context() {
        let (dir, setup, mut config) = fixture();
        config.context = "existing".into();
        let state = r#"{"existing":{"Name":"existing","Endpoints":{"docker":{"Host":"unix:///var/run/docker.sock"}}}}"#;
        std::fs::write(dir.path().join("contexts"), state).unwrap();
        assert!(
            setup
                .add("workstation", &config, None)
                .await
                .unwrap()
                .ready()
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("contexts")).unwrap(),
            state
        );
        assert!(
            calls(dir.path())
                .iter()
                .all(|(p, a)| p == "docker" && !a.iter().any(|s| s == "create"))
        );
    }
    #[tokio::test]
    async fn missing_cli_is_a_blocker_not_a_panic() {
        let (dir, mut setup, config) = fixture();
        setup.docker = dir.path().join("absent");
        assert_eq!(setup.check(&config).await.unwrap().stage, "docker_cli");
    }
    #[test]
    fn image_declares_the_current_protocol() {
        assert!(
            include_str!("../../sandbox-guestd/Dockerfile")
                .contains(&format!("LABEL {PROTOCOL_LABEL}=\"{PROTOCOL}\""))
        );
    }
}
