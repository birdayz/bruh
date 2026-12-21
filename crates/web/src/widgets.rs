//! Immutable, account-wide frontend widget builds. Nothing here evaluates HTML
//! or runs npm: agents build with ordinary tools, then publish the resulting file.
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use bruh_core::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(crate) const MAX_HTML: usize = 4 * 1024 * 1024;
const MAX_INPUT: usize = 256 * 1024;
const MAX_DEFINITIONS: usize = 256;
const MAX_DISK: u64 = 256 * 1024 * 1024;
const MAX_INSTANCES: usize = 4096;
const MAX_INSTANCE_DISK: u64 = 64 * 1024 * 1024;
const MAX_PREVIEWS: usize = 32;
const MAX_PREVIEW_DISK: u64 = 128 * 1024 * 1024;
// JSON escaping can expand each byte of the HTML by up to six bytes.
const MAX_STORED: usize = MAX_HTML * 6 + 4096;

/// A response-local policy, never applied to the application shell. Both the
/// response and the iframe enforce an opaque origin, even on direct navigation.
pub(crate) const FRAME_CSP: &str = "default-src 'none'; script-src 'unsafe-inline' blob: data:; style-src 'unsafe-inline'; img-src blob: data:; font-src blob: data:; media-src blob: data:; connect-src 'none'; frame-src 'none'; worker-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox allow-scripts";
const BOOTSTRAP: &str = include_str!("widget-bootstrap.js");
const LOCAL_PREVIEW: &str = include_str!("widget-local-preview.js");

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Definition {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing)]
    pub html: String,
}

/// A filesystem store shared by all fresh session registries. The file lock
/// serializes quota checks and publication across sessions and server processes.
#[derive(Clone)]
pub struct Widgets {
    root: PathBuf,
    preview_origin: Option<String>,
}

impl Widgets {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            preview_origin: None,
        }
    }

    /// The host's own listening origin, never a tool-supplied redirect target.
    pub fn with_preview_origin(mut self, origin: String) -> Self {
        self.preview_origin = Some(origin.trim_end_matches('/').to_owned());
        self
    }

    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "widgets".into(),
            description: "Publish, list, preview or display reusable frontend-only widgets in the web conversation. Build ordinary npm/Vite projects to self-contained HTML first (e.g. vite-plugin-singlefile); publish copies that file, never executes a build. publish requires path and title and returns an immutable ID. render requires id and a JSON object data and posts an inline widget, including when called inside script without returning its result. list discovers saved widgets. preview requires a saved instance ID and returns a local_preview_url for the ordinary browser tool without web sign-in, plus the web preview link. Use browser.navigate with fresh_profile:true for credential-free inspection and iteration. render also returns the web preview link. Inside the widget use await window.bruhWidget.ready to receive data. No host tools, API access, CDN imports or external assets are available to widget code.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["publish", "list", "render", "preview"]},
                    "path": {"type": "string", "description": "publish: self-contained UTF-8 HTML build, absolute or relative to the working directory; at most 4 MiB."},
                    "title": {"type": "string", "description": "publish: short widget title (1–120 characters)."},
                    "id": {"type": "string", "description": "render: immutable widget ID returned by publish or list."},
                    "instance": {"type": "string", "description": "preview: saved input instance ID returned by render."},
                    "data": {"type": "object", "additionalProperties": true, "description": "render: JSON input object, at most 256 KiB; stored with this instance."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
            doc: None,
        }
    }

    pub(crate) fn get(&self, id: &str) -> Result<Definition> {
        valid_id(id)?;
        let bytes = read_bounded(&self.root.join(format!("{id}.json")), MAX_STORED)
            .context("Widget is unavailable; publish it or choose a saved ID with widgets list")?;
        let definition: Definition = serde_json::from_slice(&bytes)?;
        ensure!(
            definition.id == id,
            "Widget identity does not match its file"
        );
        ensure!(
            definition.html.len() <= MAX_HTML,
            "Widget HTML is too large"
        );
        valid_title(&definition.title)?;
        Ok(definition)
    }

    fn list(&self) -> Result<Value> {
        if !self.root.exists() {
            return Ok(json!({"widgets": []}));
        }
        let mut definitions = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            let Some(id) = path.file_stem().and_then(|id| id.to_str()) else {
                continue;
            };
            if path.extension().is_some_and(|ext| ext == "json") && valid_id(id).is_ok() {
                ensure!(
                    definitions.len() < MAX_DEFINITIONS,
                    "Widget store has too many definitions"
                );
                let definition = self.get(id)?;
                definitions.push(json!({"id": definition.id, "title": definition.title}));
            }
        }
        definitions.sort_by(|a, b| {
            a["title"]
                .as_str()
                .cmp(&b["title"].as_str())
                .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
        });
        Ok(json!({"widgets": definitions}))
    }

    pub(crate) fn publish(&self, path: &Path, title: String) -> Result<Definition> {
        valid_title(&title)?;
        let html = String::from_utf8(read_bounded(path, MAX_HTML)?)
            .context("Widget HTML must be UTF-8")?;
        ensure!(!html.trim().is_empty(), "Widget HTML is empty");
        let definition = Definition {
            id: Uuid::new_v4().to_string(),
            title,
            html,
        };
        // The stored representation includes the build; metadata responses never do.
        let bytes = serde_json::to_vec(&json!({
            "id": definition.id, "title": definition.title, "html": definition.html
        }))?;
        save_snapshot(
            &self.root,
            &definition.id,
            &bytes,
            MAX_DEFINITIONS,
            MAX_DISK,
            "json",
        )?;
        Ok(definition)
    }

    pub(crate) fn instance(&self, id: &str) -> Result<Value> {
        valid_id(id)?;
        let bytes = read_bounded(
            &self.root.join("instances").join(format!("{id}.json")),
            MAX_INPUT + 4096,
        )
        .context("Widget instance is unavailable")?;
        let value: Value = serde_json::from_slice(&bytes)?;
        ensure!(
            value["kind"] == "widget" && value["data"].is_object(),
            "Invalid widget instance"
        );
        valid_id(value["id"].as_str().context("Missing widget ID")?)?;
        Ok(value)
    }

    fn add_preview_link(&self, value: &mut Value, instance: &str) {
        let path = format!("/widgets/instances/{instance}");
        if let Some(origin) = &self.preview_origin {
            value["preview_url"] = Value::String(format!("{origin}{path}"));
        }
        value["preview_path"] = Value::String(path);
    }

    fn preview(&self, instance: &str) -> Result<Value> {
        let input = self.instance(instance)?;
        let definition = self.get(input["id"].as_str().context("Missing widget ID")?)?;
        let html = local_preview(&definition, &input["data"])?;
        let id = Uuid::new_v4().to_string();
        let root = self.root.join("previews");
        save_snapshot(
            &root,
            &id,
            html.as_bytes(),
            MAX_PREVIEWS,
            MAX_PREVIEW_DISK,
            "html",
        )?;
        let path = root.join(format!("{id}.html")).canonicalize()?;
        let encoded: String = path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || b"/-._~".contains(byte) {
                    char::from(*byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect();
        let mut value = json!({"id": definition.id, "title": definition.title, "instance": instance, "local_preview_url": format!("file://{encoded}")});
        self.add_preview_link(&mut value, instance);
        Ok(value)
    }

    fn execute(&self, args: Args, cwd: &Path) -> Result<Value> {
        match args {
            Args::List {} => self.list(),
            Args::Preview { instance } => self.preview(&instance),
            Args::Publish { path, title } => {
                let path = Path::new(&path);
                Ok(serde_json::to_value(self.publish(&cwd.join(path), title)?)?)
            }
            Args::Render { id, data } => {
                ensure!(data.is_object(), "Widget data must be a JSON object");
                ensure!(
                    serde_json::to_vec(&data)?.len() <= MAX_INPUT,
                    "Widget data exceeds 256 KiB"
                );
                let definition = self.get(&id)?;
                let instance = Uuid::new_v4().to_string();
                let bytes = serde_json::to_vec(
                    &json!({"kind": "widget", "id": id, "title": definition.title, "data": data}),
                )?;
                save_snapshot(
                    &self.root.join("instances"),
                    &instance,
                    &bytes,
                    MAX_INSTANCES,
                    MAX_INSTANCE_DISK,
                    "json",
                )?;
                let mut reference = json!({"kind": "widget", "id": id, "title": definition.title, "instance": instance});
                self.add_preview_link(&mut reference, &instance);
                Ok(reference)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Args {
    Publish { path: String, title: String },
    List {},
    Render { id: String, data: Value },
    Preview { instance: String },
}

#[async_trait]
impl Tool for Widgets {
    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOut {
        let args = match serde_json::from_value(args) {
            Ok(args) => args,
            Err(error) => return ToolOut::err(format!("Invalid widget arguments: {error}")),
        };
        let store = self.clone();
        let cwd = ctx.cwd.clone();
        match tokio::task::spawn_blocking(move || store.execute(args, &cwd)).await {
            Ok(Ok(value)) => ToolOut::Done(Done::json(value)),
            Ok(Err(error)) => ToolOut::err(format!("{error:#}")),
            Err(error) => ToolOut::err(format!("Widget operation failed: {error}")),
        }
    }
}

fn valid_id(id: &str) -> Result<()> {
    ensure!(
        Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id),
        "Invalid widget ID"
    );
    Ok(())
}

fn valid_title(title: &str) -> Result<()> {
    ensure!(
        !title.trim().is_empty()
            && title.chars().count() <= 120
            && !title.chars().any(char::is_control),
        "Widget title must contain 1–120 characters and no control characters"
    );
    Ok(())
}

fn save_snapshot(
    root: &Path,
    id: &str,
    bytes: &[u8],
    max_count: usize,
    max_disk: u64,
    extension: &str,
) -> Result<()> {
    fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    }
    let lock = private_options()
        .create(true)
        .truncate(false)
        .open(root.join(".lock"))?;
    lock.lock()?;
    let (mut count, mut used) = (0usize, 0u64);
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.path().extension().is_some_and(|ext| ext == extension) {
            count += 1;
            used = used.saturating_add(entry.metadata()?.len());
        }
    }
    ensure!(
        count < max_count && used.saturating_add(bytes.len() as u64) <= max_disk,
        "Widget storage is full; ask the host to remove unused definitions or instances"
    );
    let temporary = root.join(format!(".{id}.tmp"));
    let result = (|| -> Result<()> {
        let mut file = private_options().create_new(true).open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, root.join(format!("{id}.{extension}")))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "Widget path must be a regular file"
    );
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "Widget file exceeds its {} byte limit",
        limit
    );
    Ok(bytes)
}

pub(crate) fn frame(definition: &Definition) -> String {
    // No instance JSON is interpolated into executable HTML. It crosses the
    // iframe boundary via structured clone only, after the bridge is listening.
    format!(
        "<!doctype html><script>{BOOTSTRAP}</script>\n{}",
        definition.html
    )
}

fn local_preview(definition: &Definition, data: &Value) -> Result<String> {
    // Meta CSP cannot enforce sandbox/frame-ancestors; the iframe attribute
    // enforces the opaque sandbox and the parent itself contains no authority.
    let resources = FRAME_CSP.split("; frame-ancestors").next().unwrap();
    let child = format!(
        "<!doctype html><meta http-equiv=\"Content-Security-Policy\" content=\"{resources}\">{}",
        frame(definition)
    );
    // A JSON data block is not executable. Escape '<' even inside widget HTML
    // so no input or saved build can terminate the block with </script>.
    let payload =
        serde_json::to_string(&json!({"title": definition.title, "frame": child, "data": data}))?
            .replace('<', "\\u003c");
    Ok(format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline' blob: data:; style-src 'unsafe-inline'; frame-src data:; img-src data: blob:; font-src data: blob:; connect-src 'none'; worker-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"><title>Widget preview</title><style>body{{margin:16px;font:14px system-ui;background:#fff;color:#222}}header{{display:flex;gap:16px;align-items:center;margin-bottom:12px}}h1{{font-size:16px;margin:0}}iframe{{width:100%;height:240px;border:0;display:block}}button{{font:inherit}}[hidden]{{display:none}}</style></head><body><header><h1 id="title">Widget preview</h1><button id="reload" type="button">Reload widget</button></header><p id="status" role="status">Loading widget…</p><iframe title="Widget preview" sandbox="allow-scripts" referrerpolicy="no-referrer"></iframe><script id="widget-input" type="application/json">{payload}</script><script>{LOCAL_PREVIEW}</script></body></html>"#
    ))
}

#[cfg(test)]
mod preview_tests;
#[cfg(test)]
mod tests;
