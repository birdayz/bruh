use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

pub(crate) fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().mode(0o700).create(path)
}
