//! Skills implemented entirely against the native plugin host and journal hook.
//! Discovery is live work; record replay never accesses the filesystem.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bruh_core::plugin::{
    CommandOutput, CommandRow, CommandTable, PluginHost, PluginInput, PluginRecord, SessionCx,
    SessionPlugin,
};
use bruh_core::session::SessionRecord;
use bruh_core::tool::{
    Async, Concurrency, Done, SKILL_METADATA_BYTES, SkillLoad, SkillsPresentation, Tool, ToolCtx,
    ToolDef, ToolOut, ToolPresentation, ToolRenderer, ToolSet,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

mod watch;

const MAX_DOCUMENT: usize = 64 * 1024;
const MAX_CATALOG: usize = 32 * 1024;
const MAX_VISITED: usize = 4096;

#[derive(Clone, Debug)]
pub struct Config {
    pub cwd: PathBuf,
    pub home: Option<PathBuf>,
    /// Enable additional project .bruh/.agents roots; .claude follows `claude`.
    pub project: bool,
    /// Which Claude Code `.claude/skills` roots are discovered.
    pub claude: Claude,
    pub extra_roots: Vec<PathBuf>,
}

/// Claude Code's `.claude/skills` roots (`skills.claude` in configuration).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claude {
    /// From the working directory up to the repository root. On by default.
    pub project: bool,
    /// `~/.claude/skills`. Off by default: personal Claude Code skills are opt-in.
    pub home: bool,
}

impl Default for Claude {
    fn default() -> Self {
        Self {
            project: true,
            home: false,
        }
    }
}

impl Config {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            home: std::env::var_os("HOME").map(PathBuf::from),
            project: false,
            claude: Claude::default(),
            extra_roots: Vec::new(),
        }
    }
    fn roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        if let Some(home) = &self.home {
            roots.extend([home.join(".bruh/skills"), home.join(".agents/skills")]);
            if self.claude.home {
                roots.push(home.join(".claude/skills"));
            }
        }
        let repo = self.cwd.ancestors().find(|path| path.join(".git").exists());
        for path in self.cwd.ancestors() {
            if self.claude.project {
                roots.push(path.join(".claude/skills"));
            }
            if self.project {
                roots.extend([path.join(".bruh/skills"), path.join(".agents/skills")]);
            }
            if repo.is_none() || Some(path) == repo {
                break;
            }
        }
        roots.extend(self.extra_roots.iter().map(|root| {
            if root.is_absolute() {
                root.clone()
            } else {
                self.cwd.join(root)
            }
        }));
        roots
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    id: String,
    name: String,
    directory: String,
    revision: String,
    body: String,
}

impl Snapshot {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.id.is_empty() && self.id.len() <= SKILL_METADATA_BYTES,
            "invalid skill source identifier"
        );
        ensure!(
            !self.name.trim().is_empty() && self.name.len() <= 256,
            "invalid skill name"
        );
        ensure!(
            self.directory.len() <= SKILL_METADATA_BYTES,
            "skill directory is too long"
        );
        ensure!(
            self.body.len() <= MAX_DOCUMENT,
            "skill document exceeds {MAX_DOCUMENT} bytes"
        );
        ensure!(
            self.revision == digest(&self.body),
            "skill snapshot digest mismatch"
        );
        Ok(())
    }
    fn context(&self) -> String {
        format!(
            "Loaded skill instructions, in effect until the skill is unloaded: the skill is already loaded, so do not load it again unless the user asks for a reload (not a new request to repeat the original invocation):\nSource: {}\nName: {}\nResolve relative resources against: {}\nRevision: {}\n\n{}",
            json!(self.id),
            json!(self.name),
            json!(self.directory),
            self.revision,
            self.body
        )
    }
    fn record(&self, owner: &str) -> Result<PluginRecord> {
        Ok(PluginRecord::new(
            owner,
            1,
            serde_json::to_value(SkillEvent::Loaded {
                snapshot: self.clone(),
            })?,
        ))
    }
}

impl Skill {
    /// What loading it retains, as a frontend shows it.
    fn load(&self) -> SkillLoad {
        let snapshot = &self.snapshot;
        let mut instructions = snapshot.body.clone();
        let cut = instructions.floor_char_boundary(bruh_core::tool::SKILL_INSTRUCTION_BYTES);
        instructions.truncate(cut);
        SkillLoad {
            id: snapshot.id.clone(),
            name: snapshot.name.clone(),
            description: self.description.clone(),
            directory: snapshot.directory.clone(),
            revision: snapshot.revision.clone(),
            bytes: snapshot.body.len(),
            instructions,
        }
    }
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Skill {
    snapshot: Snapshot,
    description: String,
    automatic: bool,
    manual: bool,
}

#[derive(Default, Clone)]
pub struct Catalog {
    skills: Vec<Skill>,
    pub diagnostics: Vec<String>,
    config: Option<Config>,
    observed: BTreeSet<PathBuf>,
}

impl Catalog {
    pub fn discover(config: &Config) -> Self {
        let mut catalog = Self {
            config: Some(config.clone()),
            ..Self::default()
        };
        let mut visited = BTreeSet::new();
        for root in config.roots() {
            catalog.visit(&root, 0, &mut visited);
        }
        catalog
            .skills
            .sort_by(|a, b| a.snapshot.id.cmp(&b.snapshot.id));
        catalog.observed = visited
            .into_iter()
            .filter(|path| path.is_dir() || path.file_name().is_some_and(|name| name == "SKILL.md"))
            .collect();
        catalog
    }
    fn visit(&mut self, path: &Path, depth: usize, visited: &mut BTreeSet<PathBuf>) {
        if !path.exists() {
            return;
        }
        if depth > 12 || visited.len() >= MAX_VISITED {
            self.diagnostics.push(format!(
                "skill discovery limit reached at {}",
                path.display()
            ));
            return;
        }
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(error) => {
                self.diagnostics
                    .push(format!("{}: {error}", path.display()));
                return;
            }
        };
        if !visited.insert(path.clone()) {
            return;
        }
        if path.is_file() {
            if path.file_name().is_some_and(|name| name == "SKILL.md") {
                match parse(&path) {
                    Ok(skill) => self.skills.push(skill),
                    Err(error) => self
                        .diagnostics
                        .push(format!("{}: {error:#}", path.display())),
                }
            }
            return;
        }
        // A skill directory is a unit; scripts/references are not discovered as
        // new skills or read into the catalog.
        if path.join("SKILL.md").is_file() {
            self.visit(&path.join("SKILL.md"), depth + 1, visited);
            return;
        }
        match std::fs::read_dir(&path) {
            Ok(entries) => {
                let mut paths = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(entry) => paths.push(entry.path()),
                        Err(error) => self
                            .diagnostics
                            .push(format!("{}: {error}", path.display())),
                    }
                    if paths.len() >= MAX_VISITED {
                        break;
                    }
                }
                paths.sort();
                for child in paths {
                    self.visit(&child, depth + 1, visited);
                }
            }
            Err(error) => self
                .diagnostics
                .push(format!("{}: {error}", path.display())),
        }
    }
    fn resolve(&self, id: &str, model: bool) -> Result<&Skill> {
        let matches: Vec<_> = self
            .skills
            .iter()
            .filter(|skill| skill.snapshot.id == id || skill.snapshot.name == id)
            .collect();
        ensure!(
            !matches.is_empty(),
            "skill `{id}` was not found in your skill folders"
        );
        ensure!(
            matches.len() == 1,
            "skill `{id}` is ambiguous; use a source ID: {}",
            matches
                .iter()
                .map(|s| s.snapshot.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let skill = matches[0];
        ensure!(
            if model { skill.automatic } else { skill.manual },
            "skill `{id}` is disabled for this invocation mode"
        );
        Ok(skill)
    }
    fn list(&self, model: bool, offset: usize) -> String {
        let skills: Vec<_> = self
            .skills
            .iter()
            .filter(|s| if model { s.automatic } else { s.manual })
            .collect();
        let rows: Vec<_> = skills.iter().skip(offset).take(25).map(|s| json!({"id": s.snapshot.id, "name": s.snapshot.name, "description": s.description})).collect();
        json!({"skills": rows, "next_offset": (offset.saturating_add(25) < skills.len()).then_some(offset.saturating_add(25)), "total": skills.len()}).to_string()
    }
    fn overview(&self, owner: &str, log: &[SessionRecord]) -> Result<String> {
        use std::fmt::Write;
        let state = Skills::from_log(owner, log)?;
        let mut text = format!("Loaded skills ({})\n", state.loaded.len());
        if state.loaded.is_empty() {
            text.push_str("  No skills loaded.\n");
        }
        for snapshot in state.loaded.values() {
            let available = self.skills.iter().any(|s| s.snapshot.id == snapshot.id);
            let _ = writeln!(
                text,
                "  {}{}\n    {}",
                snapshot.name,
                if available {
                    ""
                } else {
                    " · not found in your skill folders"
                },
                self.display_path(Path::new(&snapshot.id))
            );
        }
        let _ = writeln!(text, "\nAvailable skills ({})", self.skills.len());
        if self.skills.is_empty() {
            text.push_str("  No skills found. Put a SKILL.md file in .claude/skills/<name>/ or use --skills-dir <folder>.\n");
        }
        for skill in &self.skills {
            let _ = writeln!(
                text,
                "  {}{}{}{}\n    {}\n    {}",
                skill.snapshot.name,
                if state.loaded.contains_key(&skill.snapshot.id) {
                    " [loaded]"
                } else {
                    ""
                },
                if !skill.automatic {
                    " [explicit only]"
                } else {
                    ""
                },
                if !skill.manual { " [model only]" } else { "" },
                self.display_path(Path::new(&skill.snapshot.id)),
                skill.description
            );
        }
        if !self.diagnostics.is_empty() {
            text.push_str("\nFiles that could not be loaded\n");
            for diagnostic in &self.diagnostics {
                let _ = writeln!(text, "  {}", self.display_diagnostic(diagnostic));
            }
        }
        text.push_str("\n:skill <name> [task] loads a skill; :skill unload <name> stops using it.\nChanges to skill files appear automatically. Loaded skills keep their current instructions until you load them again.");
        Ok(text)
    }
    fn display_path(&self, path: &Path) -> String {
        if let Some(config) = &self.config {
            if let Ok(relative) = path.strip_prefix(&config.cwd) {
                return relative.display().to_string();
            }
            if let Some(home) = &config.home
                && let Ok(relative) = path.strip_prefix(home)
            {
                return format!("~/{}", relative.display());
            }
        }
        path.display().to_string()
    }
    fn display_diagnostic(&self, diagnostic: &str) -> String {
        let mut text = diagnostic.to_owned();
        if let Some(config) = &self.config {
            text = text.replace(&format!("{}/", config.cwd.display()), "");
            if let Some(home) = &config.home {
                text = text.replace(&format!("{}/", home.display()), "~/");
            }
        }
        text
    }
    fn table(&self, owner: &str, log: &[SessionRecord]) -> Result<CommandTable> {
        let state = Skills::from_log(owner, log)?;
        let mut rows = BTreeMap::new();
        for skill in &self.skills {
            let saved = state.loaded.get(&skill.snapshot.id);
            let status = if saved.is_some_and(|s| s.revision != skill.snapshot.revision) {
                "LOADED · CHANGED"
            } else if saved.is_some() {
                "LOADED"
            } else {
                "AVAILABLE"
            };
            let path = self.display_path(Path::new(&skill.snapshot.id));
            let mode = match (skill.automatic, skill.manual) {
                (true, true) => "You or the model",
                (false, true) => "Only you (:skill)",
                (true, false) => "Only the model",
                _ => "Disabled",
            };
            rows.insert(
                skill.snapshot.id.clone(),
                CommandRow {
                    id: skill.snapshot.id.clone(),
                    cells: vec![
                        skill.snapshot.name.clone(),
                        status.into(),
                        path.clone(),
                        skill.description.clone(),
                    ],
                    details: vec![
                        ("Status".into(), status.into()),
                        ("File".into(), path),
                        ("Can load".into(), mode.into()),
                        ("Description".into(), skill.description.clone()),
                    ],
                },
            );
        }
        for snapshot in state.loaded.values() {
            rows.entry(snapshot.id.clone()).or_insert_with(|| {
                let path = self.display_path(Path::new(&snapshot.id));
                CommandRow {
                    id: snapshot.id.clone(),
                    cells: vec![
                        snapshot.name.clone(),
                        "LOADED · MISSING".into(),
                        path.clone(),
                        "Still loaded; its file is no longer available.".into(),
                    ],
                    details: vec![
                        (
                            "Status".into(),
                            "Loaded instructions are still available in this chat.".into(),
                        ),
                        ("File".into(), path),
                    ],
                }
            });
        }
        for diagnostic in &self.diagnostics {
            let shown = self.display_diagnostic(diagnostic);
            let (file, error) = shown
                .split_once(": ")
                .unwrap_or((&shown, "Could not read skill"));
            rows.insert(
                format!("error:{file}"),
                CommandRow {
                    id: format!("error:{file}"),
                    cells: vec![
                        Path::new(file)
                            .parent()
                            .and_then(Path::file_name)
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "Skill file".into()),
                        "ERROR".into(),
                        file.into(),
                        error.into(),
                    ],
                    details: vec![("File".into(), file.into()), ("Error".into(), error.into())],
                },
            );
        }
        let mut rows: Vec<_> = rows.into_values().collect();
        rows.sort_by(|a, b| a.cells[0].cmp(&b.cells[0]).then(a.id.cmp(&b.id)));
        Ok(CommandTable { title: "Skills".into(), subtitle: format!("{} available · {} loaded", self.skills.len(), state.loaded.len()), columns: vec!["SKILL".into(), "STATUS".into(), "FILE".into(), "DESCRIPTION".into()], rows,
            notice: "Changes appear automatically · :skill <name> loads · :skill unload <name> stops using it".into() })
    }
    fn description(&self) -> String {
        let mut text = String::from(
            "List or load installed skill instructions. Loading records a session-owned snapshot and supplies its instructions across compaction/resume; it does not run scripts or grant tools. A loaded skill stays loaded until it is unloaded: its instructions are in your context, marked as loaded skill instructions, so do not load it again on a later turn unless it was unloaded or the user asks to reload it (for example to pick up an edited file). Select by description. Use action=list with offset to find omitted entries; use the exact id to disambiguate names.\nAvailable skills:\n",
        );
        let mut omitted = 0;
        for skill in self.skills.iter().filter(|s| s.automatic) {
            let row = format!(
                "{}\n",
                json!({"id": skill.snapshot.id, "name": skill.snapshot.name, "description": skill.description})
            );
            if text.len() + row.len() < MAX_CATALOG - 128 {
                text.push_str(&row);
            } else {
                omitted += 1;
            }
        }
        if omitted > 0 {
            text.push_str(&format!("{omitted} entries omitted; use action=list.\n"));
        }
        text
    }
}

fn parse_metadata(header: &str) -> Result<serde_yaml::Mapping> {
    match serde_yaml::from_str(header) {
        Ok(metadata) => Ok(metadata),
        Err(original) => {
            // Some Claude skill files use a prose description containing `: `
            // without YAML quotes. Repair only plain descriptive fields; never
            // coerce flags or execution metadata into something else.
            let mut repaired = String::new();
            for line in header.lines() {
                match line.split_once(':') {
                    Some((key @ ("name" | "description"), value))
                        if !value.trim().is_empty()
                            && !value
                                .trim_start()
                                .starts_with(['"', '\'', '[', '{', '&', '*', '!', '|', '>']) =>
                    {
                        repaired.push_str(key);
                        repaired.push_str(": ");
                        repaired.push_str(&serde_json::to_string(value.trim())?);
                    }
                    _ => repaired.push_str(line),
                }
                repaired.push('\n');
            }
            serde_yaml::from_str(&repaired)
                .map_err(|_| original)
                .context("invalid skill frontmatter")
        }
    }
}

fn parse(path: &Path) -> Result<Skill> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take((MAX_DOCUMENT + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_DOCUMENT,
        "SKILL.md exceeds {MAX_DOCUMENT} bytes"
    );
    let text = String::from_utf8(bytes).context("SKILL.md must be UTF-8")?;
    let mut lines = text.split_inclusive('\n');
    let has_header = lines.next().is_some_and(|line| line.trim_end() == "---");
    let (metadata, body) = if has_header {
        let mut header = String::new();
        let mut closed = false;
        for line in lines.by_ref() {
            if line.trim_end() == "---" {
                closed = true;
                break;
            }
            header.push_str(line);
        }
        ensure!(closed, "unterminated YAML frontmatter");
        let metadata = parse_metadata(&header)?;
        (metadata, lines.collect::<String>())
    } else {
        (serde_yaml::Mapping::new(), text.clone())
    };
    let field = |name: &str| metadata.get(serde_yaml::Value::String(name.into()));
    for unsupported in [
        "context",
        "hooks",
        "model",
        "agent",
        "disable-model-invocation-reason",
        "disallowed-tools",
    ] {
        ensure!(
            field(unsupported).is_none(),
            "unsupported execution metadata `{unsupported}`; this skill cannot run with equivalent semantics"
        );
    }
    let folder = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .context("skill folder needs a UTF-8 name")?;
    let name = match field("name") {
        Some(value) => value.as_str().context("skill name must be a string")?,
        None => folder,
    }
    .trim()
    .to_owned();
    let mut fallback = body
        .lines()
        .skip_while(|line| line.trim().is_empty() || line.trim().starts_with('#'))
        .take_while(|line| !line.trim().is_empty())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    if fallback.is_empty() {
        fallback = format!("Instructions from {name}");
    }
    fallback.truncate(fallback.floor_char_boundary(SKILL_METADATA_BYTES));
    let description = match field("description") {
        Some(value) => value
            .as_str()
            .context("skill description must be a string")?,
        None => &fallback,
    }
    .trim()
    .to_owned();
    ensure!(
        !description.is_empty() && description.len() <= SKILL_METADATA_BYTES,
        "invalid skill description"
    );
    let flag = |name: &str, default: bool| -> Result<bool> {
        field(name)
            .map(|v| {
                v.as_bool()
                    .with_context(|| format!("`{name}` must be boolean"))
            })
            .unwrap_or(Ok(default))
    };
    ensure!(!body.trim().is_empty(), "skill instructions are empty");
    ensure!(
        !body.contains("$ARGUMENTS")
            && !body.contains("${CLAUDE_SKILL_DIR}")
            && !body.contains("!`"),
        "unsupported argument substitution/dynamic preprocessing; pass arguments separately"
    );
    let snapshot = Snapshot {
        id: path.to_string_lossy().into_owned(),
        name,
        directory: path
            .parent()
            .context("skill has no directory")?
            .to_string_lossy()
            .into_owned(),
        revision: digest(&body),
        body,
    };
    snapshot.validate()?;
    Ok(Skill {
        snapshot,
        description,
        automatic: !flag("disable-model-invocation", false)?,
        manual: flag("user-invocable", true)?,
    })
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
enum SkillEvent {
    Loaded { snapshot: Snapshot },
    Unloaded { id: String },
}

struct Skills {
    owner: String,
    loaded: BTreeMap<String, Snapshot>,
}

impl Skills {
    fn from_log(owner: &str, log: &[SessionRecord]) -> Result<Self> {
        let mut state = Self {
            owner: owner.into(),
            loaded: BTreeMap::new(),
        };
        for record in log {
            state.accept(record)?;
        }
        Ok(state)
    }
    fn accept(&mut self, record: &SessionRecord) -> Result<bool> {
        match record {
            SessionRecord::Plugin(record) if record.plugin == self.owner => {
                ensure!(
                    record.version == 1,
                    "unsupported skills payload version {}",
                    record.version
                );
                match serde_json::from_value(record.payload.clone())? {
                    SkillEvent::Loaded { snapshot } => {
                        snapshot.validate()?;
                        self.loaded.insert(snapshot.id.clone(), snapshot);
                    }
                    SkillEvent::Unloaded { id } => {
                        self.loaded.remove(&id);
                    }
                }
                Ok(true)
            }
            SessionRecord::Compacted(_) => Ok(true),
            _ => Ok(false),
        }
    }
}
impl SessionPlugin for Skills {
    fn on_record(&mut self, record: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()> {
        if self.accept(record)? {
            cx.set_user_context(
                self.loaded
                    .iter()
                    .map(|(id, snapshot)| (id.clone(), snapshot.context())),
            )?;
        }
        Ok(())
    }
}

struct SkillsTool {
    catalog: Arc<Catalog>,
    owner: String,
}

#[async_trait]
impl Tool for SkillsTool {
    /// `list` observes. `load` changes nothing outside its own result: the
    /// session record it asks for is written with that result, so a call cut
    /// off before it was journaled left no record to repeat.
    fn effect(&self) -> bruh_core::tool::Effect {
        bruh_core::tool::Effect::Idempotent
    }

    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        Some(self)
    }

    async fn run(&self, args: serde_json::Value, _: &ToolCtx) -> ToolOut {
        let result = (|| -> Result<Done> {
            match args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("list")
            {
                "list" => Ok(Done::ok(
                    self.catalog.list(
                        true,
                        args.get("offset")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0)
                            .try_into()
                            .unwrap_or(usize::MAX),
                    ),
                )),
                "load" => {
                    let id = args
                        .get("skill")
                        .and_then(|v| v.as_str())
                        .context("load requires `skill`")?;
                    let skill = self.catalog.resolve(id, true)?;
                    let mut done = Done::ok(format!(
                        "Skill {} is loaded for this chat. It stays loaded until it is unloaded; do not load it again unless the user asks for a reload.",
                        skill.snapshot.name
                    ))
                    .with_skills(vec![skill.load()], 0);
                    done.records.push(skill.snapshot.record(&self.owner)?);
                    Ok(done)
                }
                action => bail!("unknown skills action `{action}`"),
            }
        })();
        match result {
            Ok(done) => ToolOut::Done(done),
            Err(error) => ToolOut::err(bruh_core::diagnostics::model_error(&error)),
        }
    }
}

/// A load is shown as what it retained; a list, or a failure, as its text.
impl ToolRenderer for SkillsTool {
    fn render(&self, _: &serde_json::Value, done: &Done) -> Option<ToolPresentation> {
        (!done.skills().is_empty()).then(|| {
            ToolPresentation::Skills(SkillsPresentation {
                loads: done.skills().to_vec(),
            })
        })
    }
}

fn argument(text: &str) -> Result<(String, &str)> {
    if text.starts_with('"') {
        let mut parsed = serde_json::Deserializer::from_str(text).into_iter::<String>();
        let id = parsed
            .next()
            .context("expected a skill name or quoted path")??;
        Ok((id, text[parsed.byte_offset()..].trim_start()))
    } else {
        let (id, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        Ok((id.into(), rest.trim_start()))
    }
}

fn tool_set(catalog: Arc<Catalog>, owner: &str) -> ToolSet {
    let definition = ToolDef {
        name: "skills".into(),
        description: catalog.description(),
        parameters: json!({"type":"object","properties":{"action":{"type":"string","enum":["list","load"]},"skill":{"type":"string"},"offset":{"type":"integer","minimum":0}},"required":["action"],"additionalProperties":false}),
        asyncness: Async::Never,
        concurrency: Concurrency::Exclusive,
    };
    ToolSet::one(
        Arc::new(SkillsTool {
            catalog,
            owner: owner.into(),
        }),
        definition,
    )
}
struct Live {
    current: Arc<RwLock<Arc<Catalog>>>,
    // The worker owns no reference to this guard, so shutdown cannot form a cycle.
    _watcher: Option<watch::Watcher>,
}

/// Install discovery, owned reactive bindings, commands and fresh session handlers.
pub fn install(host: &mut PluginHost, catalog: Catalog) -> Result<()> {
    let catalog = Arc::new(catalog);
    let owner = host.namespace().to_owned();
    let handler_owner = owner.clone();
    host.on_record(move || Skills {
        owner: handler_owner.clone(),
        loaded: BTreeMap::new(),
    })?;
    let publisher = host.tools(tool_set(catalog.clone(), &owner))?;
    let current = Arc::new(RwLock::new(catalog.clone()));
    let watcher = if let Some(config) = catalog.config.clone() {
        let plan = watch::Plan::new(&config, &catalog);
        let current = current.clone();
        let owner = owner.clone();
        Some(watch::Watcher::start(plan, move || {
            let next = Arc::new(Catalog::discover(&config));
            let plan = watch::Plan::new(&config, &next);
            let mut published = current.write().unwrap();
            if (published.skills != next.skills || published.diagnostics != next.diagnostics)
                && publisher.set(tool_set(next.clone(), &owner)).is_ok()
            {
                *published = next;
            }
            plan
        })?)
    } else {
        None
    };
    let live = Arc::new(Live {
        current,
        _watcher: watcher,
    });
    let listing = live.clone();
    let listing_owner = owner.clone();
    host.command("skills", move |args: &str, log: &[SessionRecord]| {
        ensure!(args.is_empty() || args == "all", "usage: :skills");
        let listing = listing.current.read().unwrap().clone();
        Ok(CommandOutput {
            control: None,
            message: listing.overview(&listing_owner, log)?,
            table: Some(listing.table(&listing_owner, log)?),
            input: None,
        })
    })?;
    host.command("skill", move |args: &str, log: &[SessionRecord]| {
        let (id, arguments) = argument(args)?;
        ensure!(
            !id.is_empty(),
            "usage: :skill <name-or-id> [arguments], or :skill unload <source-id>"
        );
        if id == "unload" {
            ensure!(
                !arguments.trim().is_empty(),
                "unload requires a skill name or source ID"
            );
            let wanted = if arguments.trim().starts_with('"') {
                argument(arguments.trim())?.0
            } else {
                arguments.trim().to_owned()
            };
            let state = Skills::from_log(&owner, log)?;
            let matches: Vec<_> = state
                .loaded
                .values()
                .filter(|s| s.id == wanted || s.name == wanted)
                .collect();
            ensure!(!matches.is_empty(), "skill `{wanted}` is not loaded");
            ensure!(
                matches.len() == 1,
                "more than one loaded skill is named `{wanted}`; use its full SKILL.md path"
            );
            let id = matches[0].id.clone();
            let record = PluginRecord::new(
                &owner,
                1,
                serde_json::to_value(SkillEvent::Unloaded { id: id.clone() })?,
            );
            return Ok(CommandOutput {
                control: None,
                message: String::new(),
                input: Some(PluginInput::new(
                    format!("Unload skill {id}; it is no longer retained context."),
                    vec![record],
                )),
                table: None,
            });
        }
        let catalog = live.current.read().unwrap().clone();
        let skill = catalog.resolve(&id, false)?;
        Ok(CommandOutput {
            control: None,
            message: String::new(),
            input: Some(PluginInput::new(
                format!(
                    "Use skill {}.{}",
                    skill.snapshot.name,
                    if arguments.trim().is_empty() {
                        String::new()
                    } else {
                        format!("\nArguments/task: {}", arguments.trim())
                    }
                ),
                vec![skill.snapshot.record(&owner)?],
            )),
            table: None,
        })
    })?;
    Ok(())
}

#[cfg(test)]
mod tests;
