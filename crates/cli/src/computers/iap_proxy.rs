//! `bruh compute iap-proxy`: the `ProxyCommand` of `compute.ssh_config` files.
//! Obtains the provider's own access token and execs `gcloud compute start-iap-tunnel`
//! with it, so no token is ever written to disk.
use anyhow::{Context, Result, bail};
use std::{ffi::OsString, path::PathBuf};

const USAGE: &str = "usage: bruh compute iap-proxy [--config PATH] --provider NAME --instance NAME --zone ZONE --project PROJECT";

#[derive(Debug, PartialEq)]
pub(crate) struct Args {
    pub config: PathBuf,
    pub provider: String,
    pub instance: String,
    pub zone: String,
    pub project: String,
}

pub(crate) fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Args> {
    if args.next().as_deref() != Some("iap-proxy".as_ref()) {
        bail!("{USAGE}");
    }
    let (mut config, mut provider, mut instance, mut zone, mut project) =
        (None, None, None, None, None);
    while let Some(flag) = args.next() {
        let slot = match flag.to_str() {
            Some("--config") => {
                config = Some(PathBuf::from(args.next().context(USAGE)?));
                continue;
            }
            Some("--provider") => &mut provider,
            Some("--instance") => &mut instance,
            Some("--zone") => &mut zone,
            Some("--project") => &mut project,
            _ => bail!("unexpected argument {flag:?}; {USAGE}"),
        };
        let value = args
            .next()
            .context(USAGE)?
            .into_string()
            .map_err(|_| anyhow::anyhow!("arguments must be UTF-8"))?;
        if slot.replace(value).is_some() {
            bail!("{flag:?} given twice");
        }
    }
    Ok(Args {
        config: config.unwrap_or_else(bruh_config::default_path),
        provider: provider.context(USAGE)?,
        instance: instance.context(USAGE)?,
        zone: zone.context(USAGE)?,
        project: project.context(USAGE)?,
    })
}

fn run(args: impl Iterator<Item = OsString>) -> Result<std::convert::Infallible> {
    use std::os::unix::process::CommandExt;
    let args = parse(args)?;
    let config = bruh_config::validate(
        bruh_config::load(&args.config)?,
        &bruh_config::ConfigOrigin::rooted(
            args.config.parent().unwrap_or(std::path::Path::new(".")),
        ),
    )?;
    let Some(bruh_computers::ConfiguredProvider::Gce { gce }) =
        config.computer_providers.get(&args.provider)
    else {
        bail!(
            "{} has no gce computer provider {:?}",
            args.config.display(),
            args.provider
        );
    };
    let provider = bruh_compute_gce::Gce::new(args.provider.clone(), gce.clone())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut command =
        runtime.block_on(provider.iap_proxy(&args.instance, &args.zone, &args.project))?;
    drop(runtime);
    Err(command.exec()).context("exec gcloud (is the Google Cloud CLI on PATH?)")
}

/// Never returns: execs gcloud, or exits 1 with the reason on stderr for ssh to show.
pub fn entry(args: impl Iterator<Item = OsString>) -> ! {
    let Err(error) = run(args);
    eprintln!("bruh compute iap-proxy: {error:#}");
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> impl Iterator<Item = OsString> {
        words
            .iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn parses_the_proxy_command_of_ssh_config_files() {
        let parsed = parse(args(&[
            "iap-proxy",
            "--config",
            "/c/config.yaml",
            "--provider",
            "gce-small",
            "--instance",
            "bruh-abc-x",
            "--zone",
            "europe-west1-b",
            "--project",
            "proj",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            Args {
                config: "/c/config.yaml".into(),
                provider: "gce-small".into(),
                instance: "bruh-abc-x".into(),
                zone: "europe-west1-b".into(),
                project: "proj".into(),
            }
        );
        let defaulted = parse(args(&[
            "iap-proxy",
            "--provider",
            "p",
            "--instance",
            "i",
            "--zone",
            "z",
            "--project",
            "q",
        ]))
        .unwrap();
        assert_eq!(defaulted.config, bruh_config::default_path());
        for bad in [
            &[
                "iap-proxy",
                "--provider",
                "p",
                "--instance",
                "i",
                "--zone",
                "z",
            ][..],
            &[
                "iap-proxy",
                "--provider",
                "p",
                "--provider",
                "p",
                "--instance",
                "i",
                "--zone",
                "z",
                "--project",
                "q",
            ],
            &[
                "iap-proxy",
                "--provider",
                "p",
                "--instance",
                "i",
                "--zone",
                "z",
                "--project",
            ],
            &["iap-proxy", "--bogus", "x"],
            &["tunnel", "--provider", "p"],
            &[],
        ] {
            assert!(parse(args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn refuses_a_provider_that_is_not_gce() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let docker: bruh_computers::ConfiguredProvider =
            serde_json::from_value(serde_json::json!({"docker":{"context":"remote"}})).unwrap();
        bruh_config::save_computer_provider(&path, "docker", &docker).unwrap();
        let config = path.display().to_string();
        for provider in ["docker", "missing"] {
            let error = run(args(&[
                "iap-proxy",
                "--config",
                &config,
                "--provider",
                provider,
                "--instance",
                "i",
                "--zone",
                "z",
                "--project",
                "p",
            ]))
            .unwrap_err();
            assert!(
                error.to_string().contains("has no gce computer provider"),
                "{error:#}"
            );
        }
    }
}
