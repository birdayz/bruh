//! Embeds Node's vendored JavaScript library (`node/lib`, see `just
//! vendor-node`) as a sorted table of module ids and sources.
use std::path::{Path, PathBuf};

fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            walk(&path, root, out);
        } else if path.extension().is_some_and(|ext| ext == "js") {
            let id = path
                .strip_prefix(root)
                .unwrap()
                .with_extension("")
                .to_string_lossy()
                .replace('\\', "/");
            out.push((id, path));
        }
    }
}

fn main() {
    // Read when the script runs, not baked in when it is compiled: a build
    // script compiled in another checkout sharing this target directory must
    // still read this one.
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    let root = Path::new(&manifest).join("node/lib");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut modules = Vec::new();
    walk(&root, &root, &mut modules);
    modules.sort();
    let mut table = String::from("pub(crate) static BUILTINS: &[(&str, &str)] = &[\n");
    for (id, path) in &modules {
        table.push_str(&format!(
            "    ({id:?}, include_str!({:?})),\n",
            path.display().to_string()
        ));
    }
    table.push_str("];\n");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("node_lib.rs");
    std::fs::write(out, table).unwrap();
}
