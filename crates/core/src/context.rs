//! Project instructions loaded before the first model turn.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

const LOCAL_NAMES: [&str; 3] = ["AGENTS.override.md", "AGENTS.md", "CLAUDE.md"];

#[derive(Clone, Debug, Default)]
pub struct ContextFiles {
    files: Vec<ContextFile>,
}

#[derive(Clone, Debug)]
struct ContextFile {
    path: PathBuf,
    contents: String,
}

impl ContextFiles {
    /// Load global instructions, then instructions from the filesystem root down
    /// to `cwd`. One file wins in each directory.
    pub fn load(cwd: &Path, home: Option<&Path>) -> Result<Self> {
        let global = home.map(|home| home.join(".bruh/AGENTS.md"));
        let mut dirs: Vec<&Path> = cwd.ancestors().collect();
        dirs.reverse();
        Self::load_from(global.as_deref(), dirs)
    }

    /// Load controller-global instructions without interpreting an execution
    /// target's working directory as a controller-side project path.
    pub fn load_global(home: Option<&Path>) -> Result<Self> {
        let global = home.map(|home| home.join(".bruh/AGENTS.md"));
        Self::load_from(global.as_deref(), std::iter::empty())
    }

    pub(crate) fn load_from<'a>(
        global: Option<&Path>,
        dirs: impl IntoIterator<Item = &'a Path>,
    ) -> Result<Self> {
        let mut files = Vec::new();
        let mut loaded = HashSet::new();

        if let Some(path) = global
            && present(path)?
        {
            push(path, &mut files, &mut loaded)?;
        }

        for dir in dirs {
            for name in LOCAL_NAMES {
                let path = dir.join(name);
                if present(&path)? {
                    push(&path, &mut files, &mut loaded)?;
                    break;
                }
            }
        }

        Ok(Self { files })
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|file| file.path.as_path())
    }

    /// Append the loaded files to the base system prompt, broadest first.
    pub fn system_prompt(&self, base: &str) -> String {
        let mut prompt = base.to_string();
        for file in &self.files {
            prompt.push_str("\n\n## Instructions from `");
            prompt.push_str(&file.path.display().to_string());
            prompt.push_str("`\n\n");
            prompt.push_str(&file.contents);
        }
        prompt
    }
}

fn present(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("inspect context file {}", path.display())),
    }
}

fn push(path: &Path, files: &mut Vec<ContextFile>, loaded: &mut HashSet<PathBuf>) -> Result<()> {
    let identity = fs::canonicalize(path)
        .with_context(|| format!("resolve context file {}", path.display()))?;
    if !loaded.insert(identity) {
        return Ok(());
    }
    let contents = fs::read_to_string(path)
        .with_context(|| format!("read context file {}", path.display()))?;
    files.push(ContextFile {
        path: path.to_path_buf(),
        contents,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_global_and_each_directory_broadest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("home/.bruh/AGENTS.md");
        let root = tmp.path().join("project");
        let child = root.join("crate/src");
        fs::create_dir_all(global.parent().unwrap()).unwrap();
        fs::create_dir_all(&child).unwrap();
        fs::write(&global, "global").unwrap();
        fs::write(root.join("AGENTS.md"), "root").unwrap();
        fs::write(root.join("crate/AGENTS.md"), "crate").unwrap();
        fs::write(child.join("AGENTS.md"), "src").unwrap();

        let crate_dir = root.join("crate");
        let dirs = [root.as_path(), crate_dir.as_path(), child.as_path()];
        let found = ContextFiles::load_from(Some(&global), dirs).unwrap();
        let prompt = found.system_prompt("base");

        assert!(prompt.find("global").unwrap() < prompt.find("root").unwrap());
        assert!(prompt.find("root").unwrap() < prompt.find("crate").unwrap());
        assert!(prompt.find("crate").unwrap() < prompt.find("src").unwrap());
        assert_eq!(found.paths().count(), 4);
    }

    #[test]
    fn override_then_agents_then_claude_wins_per_directory() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("CLAUDE.md"), "CLAUDE_BODY").unwrap();

        let found = ContextFiles::load_from(None, [tmp.path()]).unwrap();
        assert!(found.system_prompt("").contains("CLAUDE_BODY"));

        fs::write(tmp.path().join("AGENTS.md"), "AGENTS_BODY").unwrap();
        let found = ContextFiles::load_from(None, [tmp.path()]).unwrap();
        let prompt = found.system_prompt("");
        assert!(prompt.contains("AGENTS_BODY"));
        assert!(!prompt.contains("CLAUDE_BODY"));

        fs::write(tmp.path().join("AGENTS.override.md"), "OVERRIDE_BODY").unwrap();
        let found = ContextFiles::load_from(None, [tmp.path()]).unwrap();
        let prompt = found.system_prompt("");
        assert!(prompt.contains("OVERRIDE_BODY"));
        assert!(!prompt.contains("AGENTS_BODY"));
        assert!(!prompt.contains("CLAUDE_BODY"));
    }

    #[test]
    fn an_override_replaces_only_its_own_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let child = tmp.path().join("child");
        fs::create_dir(&child).unwrap();
        fs::write(tmp.path().join("AGENTS.md"), "PARENT_BODY").unwrap();
        fs::write(child.join("AGENTS.md"), "SHADOWED_BODY").unwrap();
        fs::write(child.join("AGENTS.override.md"), "CHILD_BODY").unwrap();

        let found = ContextFiles::load_from(None, [tmp.path(), child.as_path()]).unwrap();
        let prompt = found.system_prompt("");
        assert!(prompt.contains("PARENT_BODY"));
        assert!(prompt.contains("CHILD_BODY"));
        assert!(!prompt.contains("SHADOWED_BODY"));
        assert!(prompt.find("PARENT_BODY").unwrap() < prompt.find("CHILD_BODY").unwrap());
    }

    #[test]
    fn no_files_leave_the_system_prompt_byte_identical() {
        let tmp = tempfile::tempdir().unwrap();
        let found = ContextFiles::load_from(None, [tmp.path()]).unwrap();

        assert_eq!(found.paths().count(), 0);
        assert_eq!(
            found.system_prompt("base\nwithout final newline"),
            "base\nwithout final newline"
        );
    }

    #[test]
    fn prompt_boundaries_paths_and_file_bytes_are_exact() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("AGENTS.md");
        fs::write(&path, "first\n\nlast").unwrap();
        let found = ContextFiles::load_from(None, [tmp.path()]).unwrap();

        assert_eq!(
            found.system_prompt("base"),
            format!(
                "base\n\n## Instructions from `{}`\n\nfirst\n\nlast",
                path.display()
            )
        );
    }

    #[test]
    fn public_discovery_walks_real_ancestors_and_loads_global_first() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        let cwd = project.join("crate/src");
        fs::create_dir_all(home.join(".bruh")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(home.join(".bruh/AGENTS.md"), "GLOBAL_BODY").unwrap();
        fs::write(project.join("AGENTS.md"), "PROJECT_BODY").unwrap();
        fs::write(project.join("crate/AGENTS.md"), "CRATE_BODY").unwrap();

        let found = ContextFiles::load(&cwd, Some(&home)).unwrap();
        let prompt = found.system_prompt("base");
        assert!(prompt.find("GLOBAL_BODY").unwrap() < prompt.find("PROJECT_BODY").unwrap());
        assert!(prompt.find("PROJECT_BODY").unwrap() < prompt.find("CRATE_BODY").unwrap());
    }

    #[test]
    fn does_not_load_the_same_global_file_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join(".bruh/AGENTS.md");
        fs::create_dir_all(global.parent().unwrap()).unwrap();
        fs::write(&global, "once").unwrap();

        let found =
            ContextFiles::load_from(Some(&global), [tmp.path(), global.parent().unwrap()]).unwrap();
        assert_eq!(found.paths().count(), 1);
        assert_eq!(found.system_prompt("").matches("once").count(), 1);
    }

    #[test]
    fn a_context_path_that_is_not_a_file_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("AGENTS.md");
        fs::create_dir(&path).unwrap();

        let err = ContextFiles::load_from(None, [tmp.path()]).unwrap_err();
        assert!(
            err.to_string().contains(&path.display().to_string()),
            "{err:#}"
        );
    }

    #[test]
    fn invalid_utf8_names_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("AGENTS.md");
        fs::write(&path, [0xff]).unwrap();

        let err = ContextFiles::load_from(None, [tmp.path()]).unwrap_err();
        assert!(
            err.to_string().contains(&path.display().to_string()),
            "{err:#}"
        );
    }
}
