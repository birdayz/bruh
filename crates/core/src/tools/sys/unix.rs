//! Shared filesystem fixtures for the supported Unix platforms.
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink as make_symlink},
    path::Path,
};

pub(super) fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

pub(super) fn symlink(target: &str, path: &Path) {
    make_symlink(target, path).unwrap();
}
