//! The built-in tools.
//!
//! Four of them — read, write, edit, bash — are deliberately the same four pi
//! ships with, and they are sufficient: search is `bash` running rg, and
//! everything else the model can build for itself. `tasks` is how the model
//! gets back to one that runs in the background.
//!
//! `sleep` lives here but is not a built-in: it is the test fixture for the
//! background path, offered only beside a mock script (see [`crate::mock`]).

pub(crate) mod bash;
mod bash_source;
pub mod commit;
mod edit;
mod read;
pub(crate) mod sleep;
pub mod spill;
mod tasks;
#[cfg(test)]
#[path = "sys/unix.rs"]
mod test_fs;
pub mod test_report;
mod write;

pub use bash::{Bash, Elevation, detect_user_path};
pub(crate) use edit::append_line_diff;
pub use edit::{Edit, EditStrategy};
pub use read::{DEFAULT_MAX_BYTES as DEFAULT_READ_MAX_BYTES, Read};
pub use tasks::TasksTool;
pub use write::{Write, WriteExisting};

use crate::tool::{Registry, ToolCtx};
use std::path::PathBuf;
use std::sync::Arc;

/// Registry with the built-ins installed.
///
/// `tasks` is not here: it needs the agent's task table, so `Agent::new`
/// installs it once it has one.
pub fn builtin() -> Registry {
    builtin_with_elevation(None)
}

/// Registry with elevation advertised only when the frontend supplied a native
/// backend that is ready to authenticate.
pub fn builtin_with_elevation(elevation: Option<Elevation>) -> Registry {
    builtin_with_bash(elevation.map_or_else(Bash::default, Bash::with_elevation))
}

/// Registry with a Bash tool configured by the frontend.
pub fn builtin_with_bash(bash: Bash) -> Registry {
    let r = Registry::new();
    // Names are distinct by construction, so a duplicate here is a programming
    // error rather than a configuration one.
    let read = Arc::new(Read::default());
    r.register(read.clone(), read.definition())
        .expect("built-in tool names collide");
    let write = Arc::new(Write::default());
    r.register(write.clone(), write.definition())
        .expect("built-in tool names collide");
    let edit = Arc::new(Edit::default());
    r.register(edit.clone(), edit.definition())
        .expect("built-in tool names collide");
    let bash = Arc::new(bash);
    r.register(bash.clone(), bash.definition())
        .expect("built-in tool names collide");
    r
}

/// Resolve a tool-supplied path against the session's working directory.
fn resolve(ctx: &ToolCtx, path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() { p } else { ctx.cwd.join(p) }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::tool::{Done, Tool, ToolOut};
    use tempfile::TempDir;

    /// A scratch directory and a `ToolCtx` pointing at it.
    ///
    /// The `TempDir` is returned rather than leaked because dropping it is what
    /// removes the directory; a test that discards it deletes the files it is
    /// about to assert on.
    pub fn fixture() -> (TempDir, ToolCtx) {
        let dir = TempDir::new().expect("tempdir");
        // Resolve symlinks: on macOS /tmp is one, and a tool reporting the real
        // path would then not match the path the test handed it.
        let cwd = dir.path().canonicalize().expect("canonicalize");
        (dir, ToolCtx { cwd })
    }

    pub fn write(ctx: &ToolCtx, name: &str, body: &str) {
        std::fs::write(ctx.cwd.join(name), body).expect("write fixture");
    }

    pub fn read(ctx: &ToolCtx, name: &str) -> String {
        std::fs::read_to_string(ctx.cwd.join(name)).expect("read fixture")
    }

    /// Run a tool and settle what it returned.
    ///
    /// Returns `Done` so a test asserts on `.text` and `.is_error` without
    /// caring which shape the tool chose. A test that wants the deferred path
    /// calls `Tool::run` directly.
    pub async fn run(tool: &dyn Tool, ctx: &ToolCtx, args: serde_json::Value) -> Done {
        match tool.run(args, ctx).await {
            ToolOut::Done(d) => d,
            ToolOut::Deferred(f) => f.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    /// Recovery reruns a call only when its tool is safe to repeat (RFC 0035),
    /// so a tool's class is a decision to make on purpose, not by accident.
    /// `bash` is classified by its own supervisor work and is not pinned here.
    #[test]
    fn core_tools_declare_how_safe_they_are_to_rerun() {
        use crate::tool::Effect::{Effectful, Idempotent, ReadOnly};
        let registry = builtin();
        crate::mock::register_tools(&registry).unwrap();
        let tasks = Arc::new(TasksTool(crate::task::Tasks::new()));
        registry
            .register(tasks.clone(), tasks.definition())
            .unwrap();
        let catalog = registry.snapshot();
        for (name, expected) in [
            ("read", ReadOnly),
            ("sleep", ReadOnly),
            ("write", Idempotent),
            // A search/replace applied twice may replace twice.
            ("edit", Effectful),
            // `collect` consumes a result and `cancel` stops work.
            ("tasks", Effectful),
            // Unknown tools are effectful.
            ("no_such_tool", Effectful),
        ] {
            assert_eq!(catalog.effect(name), expected, "{name}");
        }
    }

    #[test]
    fn resolve_joins_relative_and_respects_absolute() {
        let (_dir, ctx) = fixture();
        assert_eq!(resolve(&ctx, "a/b.rs"), ctx.cwd.join("a/b.rs"));
        assert_eq!(
            resolve(&ctx, "/etc/hosts"),
            std::path::PathBuf::from("/etc/hosts")
        );
    }

    #[test]
    fn builtin_registers_the_expected_tools() {
        let r = builtin();
        let names: Vec<String> = r.specs().into_iter().map(|s| s.name).collect();
        // `tasks` is absent on purpose: it needs an agent's table, so `Agent`
        // installs it. `sleep` is a mock fixture, not something to offer.
        assert_eq!(names, vec!["bash", "edit", "read", "write"]);
    }

    /// Everything that touches a file blocks, because the next call has to see
    /// the result. Getting this wrong is a race with no winner.
    #[test]
    fn no_file_tool_may_run_in_the_background() {
        use crate::tool::Async;
        let r = builtin();
        for name in ["read", "write", "edit"] {
            assert_eq!(
                r.asyncness(name),
                Some(Async::Never),
                "{name} may be deferred, and must not be"
            );
        }
        assert_eq!(r.asyncness("bash"), Some(Async::Sometimes));
        assert_eq!(r.asyncness("sleep"), None);
        assert_eq!(
            crate::mock::tools().asyncness("sleep"),
            Some(Async::Sometimes)
        );
    }

    #[test]
    fn every_builtin_advertises_an_object_schema() {
        for spec in builtin().specs() {
            assert_eq!(
                spec.parameters["type"], "object",
                "{} schema is not an object",
                spec.name
            );
            assert!(
                spec.parameters["properties"].is_object(),
                "{} has no properties",
                spec.name
            );
            assert!(
                !spec.description.is_empty(),
                "{} has no description",
                spec.name
            );
        }
    }
}
