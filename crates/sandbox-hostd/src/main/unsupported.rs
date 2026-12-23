/// The host runs gVisor and Firecracker sandboxes, which need Linux.
pub(crate) fn main() -> anyhow::Result<()> {
    anyhow::bail!(
        "bruh-sandbox-hostd runs gVisor and Firecracker sandboxes, so it is Linux-only \
         (https://github.com/birdayz/bruh/issues/29); `bruh sandbox` drives a Linux host from here"
    )
}
