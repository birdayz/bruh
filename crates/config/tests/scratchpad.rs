use std::path::PathBuf;

use bruh_config::ScratchpadSettings;

fn settings(dir: &str) -> ScratchpadSettings {
    ScratchpadSettings {
        dir: Some(PathBuf::from(dir)),
    }
}

#[test]
fn the_default_is_unset_and_valid() {
    let default = ScratchpadSettings::default();
    assert_eq!(default.dir(), None);
    assert_eq!(default.validate(), Ok(()));
}

#[test]
fn an_absolute_or_home_relative_directory_is_accepted() {
    assert_eq!(
        settings("/mnt/data/bruh-scratch").dir(),
        Some(PathBuf::from("/mnt/data/bruh-scratch"))
    );
    assert_eq!(settings("/mnt/data/bruh-scratch").validate(), Ok(()));
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set"));
    assert_eq!(
        settings("~/big/scratch").dir(),
        Some(home.join("big/scratch"))
    );
}

#[test]
fn relative_root_and_parent_directories_are_refused() {
    for dir in [
        "scratch",
        "./scratch",
        "/",
        "/mnt/../scratch",
        "/mnt/data/..",
    ] {
        assert!(settings(dir).validate().is_err(), "{dir}");
    }
}
