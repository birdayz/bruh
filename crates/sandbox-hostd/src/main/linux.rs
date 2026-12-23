use anyhow::{Context, Result, bail};

const USAGE: &str = "usage: bruh-sandbox-hostd [--config /etc/bruh/sandbox-hostd.json]";
const CONFIG: &str = "/etc/bruh/sandbox-hostd.json";

pub(crate) fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = match args.as_slice() {
        [] => CONFIG,
        [flag, path] if flag == "--config" => path.as_str(),
        _ => bail!(USAGE),
    };
    let bytes = std::fs::read(path).with_context(|| format!("read {path}"))?;
    let config: bruh_sandbox_hostd::host::HostConfig =
        serde_json::from_slice(&bytes).context("parse host service configuration")?;
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?
        .block_on(bruh_sandbox_hostd::service::serve(config))
}
