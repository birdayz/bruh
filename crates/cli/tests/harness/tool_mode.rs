//! The tool mode these tests are written against.
//!
//! Script mode is the product default, but most tests here script a model that
//! calls `bash`, `read` and the other tools directly, which only standard mode
//! exposes. They are about frontends, the daemon and durability, not the tool
//! mode, so they pin standard mode in their scratch HOME. A test about another
//! mode sets `tools.mode` itself and is left alone.
//!
//! Dependency-free so test binaries that do not use the terminal harness can
//! include it on its own: `#[path = "harness/tool_mode.rs"] mod tool_mode;`.
#![allow(dead_code)]

use std::path::Path;

/// `config` with `tools.mode: standard` added, unless it sets a mode already.
pub fn with_standard_tools(config: &str) -> String {
    if !config.lines().any(|line| line.starts_with("tools:")) {
        let separator = if config.is_empty() || config.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        format!("{config}{separator}tools:\n  mode: standard\n")
    } else if !config.contains("mode:") {
        config.replacen("tools:\n", "tools:\n  mode: standard\n", 1)
    } else {
        config.to_string()
    }
}

/// Pin standard tool mode in `home`'s `.bruh/config.yaml`, keeping whatever
/// else the file already says.
pub fn pin_standard_tools(home: &Path) {
    let path = home.join(".bruh/config.yaml");
    let config = std::fs::read_to_string(&path).unwrap_or_default();
    std::fs::create_dir_all(path.parent().unwrap()).expect("config dir");
    std::fs::write(&path, with_standard_tools(&config)).expect("write config");
}
