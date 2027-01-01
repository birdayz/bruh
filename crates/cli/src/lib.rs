//! bruh — a coding agent.
//!
//! This crate is the command-line composition layer, not the agent core. It parses a handful of flags,
//! wires a provider to a tool registry, and pumps events to stdout. Everything
//! that decides anything lives in `bruh-core`.

mod agents;
mod atif;
mod attach;
mod automatic_names;
mod classifier;
mod computers;
mod configuration;
mod daemon;
mod interrupted;
mod lifecycle;
mod render;
mod review_cmd;
mod secrets;
#[cfg(target_os = "linux")]
mod service;
#[cfg(not(target_os = "linux"))]
#[path = "service_unsupported.rs"]
mod service;
mod session;
mod speech_tool;
mod switching;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use bruh_config::TuiRenderer;
use bruh_core::event;
use bruh_core::provider::{ProviderId, Providers};
use bruh_core::session::Meta;
use bruh_core::session_store::SessionStore;
use bruh_core::tool::ToolCtx;
use bruh_core::{Agent, tools};
use is_terminal::IsTerminal;
use tokio::io::{AsyncBufReadExt, BufReader};

use configuration::plugins::ProcessPlugins;
pub use configuration::plugins::session::SessionPluginContext;
pub use configuration::plugins::{Extensions, NativePlugin, ProcessPluginHost};
pub use configuration::providers::{LoginFlow, Pay, ProviderKind, ProviderSetup, SetupRequirement};

/// `bruh --version`: the crate version, and the commit a release build was
/// made from (`BRUH_BUILD_COMMIT`, set by the release workflow).
fn version_line() -> String {
    match option_env!("BRUH_BUILD_COMMIT").filter(|c| !c.is_empty()) {
        Some(commit) => format!(
            "bruh {} ({})",
            env!("CARGO_PKG_VERSION"),
            &commit[..commit.len().min(12)]
        ),
        None => format!("bruh {}", env!("CARGO_PKG_VERSION")),
    }
}

const USAGE: &str = "\
bruh — a coding agent

Usage:
  bruh [options]                   # interactive terminal UI
  bruh -p [options] <prompt...>    # one-shot: run the prompt, print, exit
  bruh -p [options] -- <prompt...> # everything after -- is the prompt, even `- item` or `--think`
  bruh web [options]               # embedded browser UI, and the daemon socket
  bruh daemon [options]            # own conversations for attached terminals
  bruh --attach [options]          # the terminal on a daemon conversation
  bruh service install [options]   # run the daemon (browser UI + socket) as a systemd unit
  bruh licenses                    # embedded license and third-party notices
  bruh speech status               # dictation: configured server, a live check (JSON)
  bruh sandbox <command> [options]  # sandbox host, exec, mount/umount, snapshots
  bruh providers <type/name> <action>            # use help to list available actions
  bruh storage migrate [path ...]   # experimental; backs up historical journals
  bruh session list [--json]        # saved sessions and live message owners
  bruh session send <id-or-name> <message> [--request|--wait] [--json]
  bruh session wait <request-id> [--json]
  bruh session atif <journal> [--out <path>]  # the journal as an ATIF trajectory
  bruh review [target] [--post]    # code review: report.md on stdout; exit 0 ACK, 4 NAK,
                                   # 3 the PR moved on (nothing posted), 1 error

With -p or --prompt-stdin, runs the prompt and drains delegated agent replies.
Without, reads turns from stdin; EOF also drains accepted agent work. Words
that are not a command are an error, never a prompt: a prompt needs -p.

MCP HTTP transport: legacy SSE supported

Options:
  -p, --print             One-shot: the remaining words are the prompt, never a command
      --provider <type/name>  Provider instance (default: anthropic/default)
  -m, --model <name>      Model (default: the provider's)
      --effort <level>    Reasoning effort (available levels depend on the model)
      --session <path>    Session file to write (default: ~/.bruh/sessions/<id>.jsonl)
      --resume <path>     Load a session file and continue it, including a turn that
                          was running when bruh stopped
      --storage <backend>  sqlite-jsonl (default; experimental catalog + names) | jsonl
      --no-session        Do not write a session file
      --think             Show reasoning summaries
      --plain             Stream to stdout instead of the terminal UI
      --setup             Set up a provider before starting a conversation
                          (interactive only; in a conversation use :setup)
      --inline            Use native terminal scrollback
      --fullscreen        Use the alternate screen (default; TERM=dumb stays inline)
      --prompt-stdin      Read one UTF-8 prompt from stdin through EOF, not argv
      --goal              With a prompt: once it is answered, check it as the
                          session goal (see :goal) and keep working until
                          every requirement is shown met, or 5 more rounds
      --only <tools>      Offer only these tools, comma-separated. For measuring
                          one tool's contribution, or for an agent that must not
                          be able to do something
      --no-context-files  Do not load AGENTS.md or CLAUDE.md instructions
      --project-skills   Enable .bruh/skills and .agents/skills in this project
      --skills-dir <dir> Add a trusted skill directory (repeatable)
      --no-skills        Do not install the skills plugin
      --no-secrets       Do not offer password-manager secrets integration
      --classifier-model-url <url>
                          Gate tool calls through this OpenAI-compatible server
      --classifier-model <name>
                          Classifier model name (default: granite-guardian)
  -V, --version           Print the version and exit
  -h, --help              This

Daemon (RFC 0028; `daemon`, `web` and `--attach`):
      --attach                    Run the terminal on a conversation the daemon owns: a new
                                  one here, or --resume's. Quitting stops its turn and
                                  detaches; a closed terminal only detaches
      --socket <path>             The daemon's socket (default: $XDG_RUNTIME_DIR/bruh/daemon.sock)
      --web, --http               Serve the embedded browser UI (default on 127.0.0.1:7777;
                                  implied by `bruh web` or `--listen`)
      --no-resume                 Do not continue turns a previous daemon left running
                                  (opening such a conversation still does)

Web UI (`web`, or `daemon` with `--web`/`--http`/`--listen`):
      --listen <IP:port>          Loopback, LAN or Tailscale address (default: 127.0.0.1:7777)
      --cwd <path>                Host working directory (default: startup directory)
      --allow-host <host:port>    Additional HTTP Host, e.g. workstation:7777 (repeatable)
  Uses BRUH_WEB_TOKEN or an owner-only token file at ~/.bruh/web-token.

Browser (the `browser` tool, when a Firefox is found):
      --browser <path>            Which binary to drive, e.g. firefox-nightly
      --browser-profile <path>    Base profile to clone (default: ~/.bruh/browser/firefox/default)
      --browser-viewport <WxH>    Coordinate space and screenshot size (default: 1280x800)
      --browser-headless          Run it without a window (the default)
      --no-browser                Do not offer the browser tool at all

Desktop (the `desktop` tool — windows, screenshots, clicking, typing):
      --no-desktop                Do not offer it, even on a supported session

Phone (the `phone` tool — an Android phone over adb, when adb is installed):
      --no-phone                  Do not offer it

  Each also reads an environment variable — BRUH_FIREFOX, BRUH_FIREFOX_PROFILE,
  BRUH_BROWSER_VIEWPORT, BRUH_BROWSER_HEADLESS — and the flag wins over it.
  bruh never opens the profile you browse with: a Firefox profile is
  single-writer, and a second Firefox on it refuses to start. `:browser-profile`
  lets you choose a source once, authorizing fresh snapshots of its cookies,
  logins and localStorage on every browser launch, including future changes.
  Each browser gets a private copy; changes are discarded on close and never
  written back. Selecting or unlinking leaves open browsers unchanged.

Computers (experimental):
  ~/.bruh/config.yaml holds providers only, under `computer_providers.<name>`:
  `ssh` (one computer named <name>), `docker`, `substrate` or `sandbox_host`.
  Inside script, compute.create({...}) saves a sandbox, and compute.attach({computer})
  runs all of that agent's machine tools on it until compute.detach({}).
  SSH uses the SSH agent or standard key files and requires an already trusted host key.

Keys (interactive):
  enter                 send
  shift-enter           newline (alt-enter or ctrl-j where the terminal
                        cannot report shift-enter)
  enter, mid-turn       queue the message behind the one running
  ctrl-p                provider/model/effort picker
  :setup                set up a provider or change its credentials
  ctrl-f                fork the current session and open the fork
  ctrl-o                a script's whole trace: source, every call with its
                        arguments and result, logs, returned value (:scripts)
  ctrl-k                show available and loaded skills
  ctrl-s                switch to another saved session (:sessions)
  ctrl-m                manage MCP servers, connections and authorization
                        (`:mcp` where the terminal cannot distinguish Ctrl-M from Enter)
  shift-tab             cycle reasoning effort for the current model
  tab, after :          complete and cycle command names
  :effort [level]       show available efforts, or select one
  :goal [text]          inspect or set a checked session goal (clear/resume)
  :compact              compact old context now
  :fork                 fork the current session; the source keeps running
  :name [text|-]        name the session; without text the model names it,
                        `-` clears it
  :browser-profile [p]  choose a Firefox credential source (plain mode lists
                        exact selection commands); a name or path selects directly.
                        Authorizes fresh credential snapshots on every launch.
  :browser-profile --unlink
                        stop future source access; retain the original static
                        import and leave already-open browsers unchanged.
  :q, :quit             quit
  esc                   cancel an in-flight turn or compaction
  ctrl-c                clear the prompt, or quit if it is empty
  ctrl-d                quit
";

#[derive(Clone)]
enum Command {
    Licenses,
    /// `bruh speech status`: the speech server as configured, checked live.
    SpeechStatus,
    Web,
    /// `bruh daemon`: the web server's conversations, its native socket, and
    /// the browser only when asked to listen.
    Daemon,
    StorageMigrate {
        paths: Vec<PathBuf>,
    },
    Providers {
        provider: ProviderId,
        action: String,
    },
    Review(review_cmd::ReviewArgs),
    /// Internal, for reviewers: validate a result file.
    ReviewValidate {
        file: PathBuf,
    },
}

#[derive(Clone, Copy)]
enum Storage {
    Jsonl,
    SqliteJsonl,
}

impl Storage {
    fn name(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::SqliteJsonl => "sqlite-jsonl",
        }
    }

    /// `scratch` holds the sessions' scratchpads, `<root>/scratch` when `None`.
    fn open(self, root: &Path, scratch: Option<&Path>) -> Result<Arc<dyn SessionStore>> {
        match self {
            Self::Jsonl => Ok(Arc::new(bruh_session_store::JsonlStore::with_scratch(
                root, scratch,
            )?)),
            Self::SqliteJsonl => Ok(Arc::new(bruh_session_store::LocalStore::with_scratch(
                root, scratch,
            )?)),
        }
    }

    fn migrate(
        self,
        root: &Path,
        paths: &[PathBuf],
    ) -> Result<bruh_session_store::migration::Report> {
        match self {
            Self::Jsonl => bruh_session_store::migration::migrate_jsonl(
                &bruh_session_store::JsonlStore::new(root)?,
                paths,
            ),
            Self::SqliteJsonl => bruh_session_store::migration::migrate(
                &bruh_session_store::LocalStore::new(root)?,
                paths,
            ),
        }
    }
}

#[derive(Clone)]
struct Opts {
    attach: bool,
    setup: bool,
    socket: Option<PathBuf>,
    http: bool,
    listen: Option<std::net::SocketAddr>,
    server_cwd: Option<PathBuf>,
    allow_hosts: Vec<String>,
    provider: ProviderId,
    provider_explicit: bool,
    model: Option<String>,
    model_explicit: bool,
    effort: Option<String>,
    effort_explicit: bool,
    session: Option<PathBuf>,
    resume: Option<PathBuf>,
    no_session: bool,
    storage: Storage,
    /// Captured before opening the store; switches and children must not
    /// pick up a newer directory from the live configuration hub.
    scratch_dir: PathBuf,
    think: bool,
    plain: bool,
    renderer: Option<TuiRenderer>,
    browser: Option<PathBuf>,
    browser_profile: Option<PathBuf>,
    browser_viewport: Option<String>,
    browser_headless: bool,
    no_browser: bool,
    no_desktop: bool,
    no_phone: bool,
    no_secrets: bool,
    /// `daemon`/`web`: do not adopt journals a previous host left running.
    no_resume: bool,
    only: Option<String>,
    goal: bool,
    no_context_files: bool,
    project_skills: bool,
    skills_dirs: Vec<PathBuf>,
    no_skills: bool,
    classifier_model_url: Option<String>,
    classifier_model: String,
    /// `bruh review --post`.
    post: bool,
    command: Option<Command>,
    prompt: Option<String>,
}

fn parse() -> Result<Opts> {
    let (mut opts, prompt_stdin) = parse_args(std::env::args().skip(1))?;
    if prompt_stdin {
        // Do not open a session or start resources while waiting for the input.
        let prompt = std::io::read_to_string(std::io::stdin().lock())
            .context("read --prompt-stdin as UTF-8")?;
        anyhow::ensure!(!prompt.is_empty(), "--prompt-stdin input is empty");
        opts.prompt = Some(prompt);
    }
    Ok(opts)
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<(Opts, bool)> {
    let mut o = Opts {
        attach: false,
        setup: false,
        socket: None,
        http: false,
        listen: None,
        server_cwd: None,
        allow_hosts: vec![],
        provider: ProviderId::default_instance("anthropic"),
        provider_explicit: false,
        model: None,
        model_explicit: false,
        effort: None,
        effort_explicit: false,
        session: None,
        resume: None,
        no_session: false,
        storage: Storage::SqliteJsonl,
        scratch_dir: default_scratch_dir(),
        think: false,
        plain: false,
        renderer: None,
        browser: None,
        browser_profile: None,
        browser_viewport: None,
        browser_headless: false,
        no_browser: false,
        no_desktop: false,
        no_phone: false,
        no_secrets: false,
        no_resume: false,
        only: None,
        goal: false,
        no_context_files: false,
        project_skills: false,
        skills_dirs: Vec::new(),
        no_skills: false,
        classifier_model_url: None,
        classifier_model: "granite-guardian".into(),
        post: false,
        command: None,
        prompt: None,
    };
    let mut prompt_stdin = false;
    let mut print = false;
    let mut rest: Vec<String> = Vec::new();
    // Set when a `--` reached by this scan comes before any positional: the
    // words after it are never a command word. With `-p` they are the prompt;
    // without it they are refused, since only `-p` makes a prompt.
    let mut literal = false;
    // `-p type/name`: the provider flag `-p` was until it became one-shot.
    // Installed service units still pass it; see below.
    let mut legacy_provider: Option<String> = None;
    let mut args = args.into_iter().peekable();
    while let Some(a) = args.next() {
        let legacy = a == "-p" && args.peek().is_some_and(|word| looks_like_provider(word));
        let mut next = |flag: &str| -> Result<String> {
            args.next()
                .ok_or_else(|| anyhow::anyhow!("{flag} needs a value"))
        };
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("{}", version_line());
                std::process::exit(0);
            }
            "-p" if legacy => legacy_provider = Some(next("-p")?),
            "-p" | "--print" => print = true,
            "--provider" => {
                o.provider = next("--provider")?
                    .parse()
                    .context("--provider needs type/name")?;
                o.provider_explicit = true;
            }
            "-m" | "--model" => {
                o.model = Some(next("--model")?);
                o.model_explicit = true;
            }
            // Validated after provider and model selection, against that model's
            // live catalog rather than a global vocabulary.
            "--effort" => {
                o.effort = Some(next("--effort")?);
                o.effort_explicit = true;
            }
            "--listen" => {
                o.listen = Some(
                    next("--listen")?
                        .parse()
                        .context("--listen needs an IP:port")?,
                );
            }
            "--cwd" => o.server_cwd = Some(next("--cwd")?.into()),
            "--attach" => o.attach = true,
            "--setup" => o.setup = true,
            "--socket" => o.socket = Some(next("--socket")?.into()),
            "--web" | "--http" => o.http = true,
            "--allow-host" => o.allow_hosts.push(next("--allow-host")?),
            "--storage" => {
                o.storage = match next("--storage")?.as_str() {
                    "jsonl" => Storage::Jsonl,
                    "sqlite-jsonl" => Storage::SqliteJsonl,
                    value => {
                        bail!("unknown storage backend `{value}`; choose jsonl or sqlite-jsonl")
                    }
                }
            }
            "--session" => o.session = Some(next("--session")?.into()),
            "--resume" => o.resume = Some(next("--resume")?.into()),
            "--no-session" => o.no_session = true,
            "--browser" => o.browser = Some(next("--browser")?.into()),
            "--browser-profile" => o.browser_profile = Some(next("--browser-profile")?.into()),
            "--browser-viewport" => o.browser_viewport = Some(next("--browser-viewport")?),
            "--browser-headless" => o.browser_headless = true,
            "--no-browser" => o.no_browser = true,
            "--no-desktop" => o.no_desktop = true,
            "--no-phone" => o.no_phone = true,
            "--no-secrets" => o.no_secrets = true,
            "--no-resume" => o.no_resume = true,
            "--only" => o.only = Some(next("--only")?),
            "--goal" => o.goal = true,
            "--no-context-files" => o.no_context_files = true,
            "--project-skills" => o.project_skills = true,
            "--skills-dir" => o.skills_dirs.push(next("--skills-dir")?.into()),
            "--no-skills" => o.no_skills = true,
            "--classifier-model-url" => {
                o.classifier_model_url = Some(next("--classifier-model-url")?)
            }
            "--classifier-model" => o.classifier_model = next("--classifier-model")?,
            "--think" => o.think = true,
            "--post" => o.post = true,
            "--plain" => o.plain = true,
            "--inline" => o.renderer = Some(TuiRenderer::Inline),
            "--fullscreen" => o.renderer = Some(TuiRenderer::Fullscreen),
            "--prompt-stdin" => prompt_stdin = true,
            "--" => {
                // Ends the options. When no positional came before it, the
                // words after it are never a command word: the prompt with
                // `-p`, refused without it. After a command word, `--` just
                // ends options as usual (`bruh review -- validate f`), and in
                // `bruh acp stdio --` the words were not marked as a prompt.
                // It escapes command-line dispatch only: a prompt starting
                // with `:goal` is still that session command. Commands that
                // own their arguments (`sandbox`, `service`) are dispatched
                // before this scan from the raw first argument.
                literal = rest.is_empty();
                rest.extend(args.by_ref());
                break;
            }
            // No option contains whitespace, so a dash-led argument that does is
            // a prompt ("- Summarise this list"), not a misspelled flag.
            s if s.starts_with('-') && s.len() > 1 && !s.contains(char::is_whitespace) => {
                bail!("unknown option `{s}`")
            }
            s => rest.push(s.to_string()),
        }
    }
    // A daemon or web server takes no prompt, so there `-p type/name` can only
    // mean the old provider flag (see below). Anywhere else it would be a paid
    // turn whose prompt is a provider name, likely sent to another provider.
    if let Some(provider) = &legacy_provider
        && !matches!(rest.first().map(String::as_str), Some("daemon" | "web"))
    {
        bail!(
            "`-p {provider}` looks like a provider, but -p now runs a one-shot prompt: \
             use `--provider {provider}` (and `bruh -p -- {provider} ...` if it is the prompt)"
        );
    }
    if prompt_stdin && (o.attach || !rest.is_empty()) {
        bail!("--prompt-stdin cannot be combined with a -p prompt, a subcommand, or --attach");
    }
    if print {
        // With -p the words are the prompt: never a command, whatever the first.
        if rest.is_empty() && !prompt_stdin {
            bail!("-p needs a prompt: bruh -p <prompt...> (or --prompt-stdin)");
        }
        if !rest.is_empty() {
            o.prompt = Some(rest.join(" "));
        }
    } else if literal {
        if !rest.is_empty() {
            bail!("a prompt needs -p: bruh -p -- <prompt...>");
        }
    } else {
        // An editor still configured for the removed ACP frontend must not start a
        // one-shot turn whose prompt is "acp stdio".
        if rest.first().is_some_and(|arg| arg == "acp") {
            bail!("ACP support was removed; use `bruh web` or `bruh --attach`");
        }
        if rest.first().is_some_and(|arg| arg == "licenses") {
            if rest.len() != 1 {
                bail!("usage: bruh licenses");
            }
            o.command = Some(Command::Licenses);
        } else if rest.first().is_some_and(|arg| arg == "speech") {
            if rest.get(1).map(String::as_str) != Some("status") || rest.len() != 2 {
                bail!("usage: bruh speech status");
            }
            o.command = Some(Command::SpeechStatus);
        } else if rest.first().is_some_and(|arg| arg == "web") {
            if rest.len() != 1 {
                bail!("usage: bruh web [options]");
            }
            if o.session.is_some() || o.resume.is_some() || o.no_session {
                bail!("web manages session persistence");
            }
            o.command = Some(Command::Web);
        } else if rest.first().is_some_and(|arg| arg == "daemon") {
            if rest.len() != 1 {
                bail!(
                    "usage: bruh daemon [--web|--http] [--listen IP:port] [--cwd path] [--socket path]"
                );
            }
            if o.session.is_some() || o.resume.is_some() || o.no_session || o.attach {
                bail!("the daemon manages session persistence");
            }
            o.command = Some(Command::Daemon);
        } else if rest.first().is_some_and(|arg| arg == "providers") {
            if rest.len() != 3 {
                bail!("usage: bruh providers <type/name> <action> (use help to list actions)");
            }
            o.command = Some(Command::Providers {
                provider: rest[1]
                    .parse()
                    .context("provider command needs type/name")?,
                action: rest[2].clone(),
            });
        } else if rest.first().is_some_and(|arg| arg == "storage") {
            if rest.get(1).is_none_or(|arg| arg != "migrate") {
                bail!("usage: bruh storage migrate [path ...]");
            }
            o.command = Some(Command::StorageMigrate {
                paths: rest[2..].iter().map(PathBuf::from).collect(),
            });
        } else if rest.first().is_some_and(|arg| arg == "review") {
            o.command = Some(if rest.get(1).is_some_and(|arg| arg == "validate") {
                if rest.len() != 3 || o.post {
                    bail!("usage: bruh review validate <file>");
                }
                Command::ReviewValidate {
                    file: rest[2].clone().into(),
                }
            } else {
                Command::Review(review_cmd::parse(&rest[1..], o.post)?)
            });
        } else if rest.first().is_some_and(|arg| arg == "login") {
            bail!("commands are resource-first; use `bruh providers <provider> login`");
        } else if let Some(word) = rest.first() {
            // A misspelled or missing command must not start a paid turn.
            bail!(
                "unknown command `{word}`; to run a prompt use `bruh -p <prompt...>` (see --help)"
            );
        }
    }
    if !matches!(o.command, Some(Command::Web | Command::Daemon))
        && (o.http || o.listen.is_some() || o.server_cwd.is_some() || !o.allow_hosts.is_empty())
    {
        bail!("--web, --http, --listen, --cwd and --allow-host require `daemon` or `web`");
    }
    if o.no_resume && !matches!(o.command, Some(Command::Web | Command::Daemon)) {
        bail!("--no-resume requires `daemon` or `web`");
    }
    if o.setup && (o.command.is_some() || o.prompt.is_some() || prompt_stdin || o.plain) {
        bail!("--setup runs the terminal UI, with no command or prompt");
    }
    if o.setup && o.resume.is_some() {
        bail!(
            "run --setup separately, then use --resume; keep the same --attach and --socket options"
        );
    }
    if o.attach && (o.command.is_some() || o.prompt.is_some() || o.plain) {
        bail!("--attach runs the terminal UI, with no command or prompt");
    }
    if o.post && !matches!(o.command, Some(Command::Review(_))) {
        bail!("--post requires `review`");
    }
    if let Some(provider) = legacy_provider {
        // Only a server reaches here: units installed before `-p` became
        // one-shot keep starting, with a warning.
        if o.provider_explicit {
            bail!("both `-p {provider}` (the old provider flag) and --provider given");
        }
        eprintln!(
            "bruh: `-p {provider}` is the old provider flag; use `--provider {provider}` \
             (reinstall a service with `bruh service install --provider {provider} ...`)"
        );
        o.provider = provider.parse().context("-p needs type/name")?;
        o.provider_explicit = true;
    }
    Ok((o, prompt_stdin))
}

/// `anthropic/default`, `openai-compat/work`: a word that names a provider
/// instance, as `-p` took before it ran prompts. Not a path (no dot) and one
/// word, so `bruh -p fix/typo in the parser` is still refused, not misread.
fn looks_like_provider(word: &str) -> bool {
    let Some((kind, name)) = word.split_once('/') else {
        return false;
    };
    let part = |s: &str| {
        !s.is_empty()
            && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    part(kind) && part(name)
}

fn auto_attach_args(args: impl IntoIterator<Item = String>) -> bool {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" | "--resume" | "--provider" | "--model" | "-m" | "--effort"
            | "--browser-profile" => {
                if args.next().is_none() {
                    return false;
                }
            }
            "--think" | "--no-context-files" | "--no-skills" | "--project-skills"
            | "--no-browser" | "--no-desktop" | "--inline" | "--fullscreen" | "--setup" => {}
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod auto_attach_tests {
    use super::auto_attach_args;

    #[test]
    fn only_daemon_compatible_options_auto_attach() {
        let args = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(auto_attach_args(args(&[])));
        assert!(auto_attach_args(args(&["--inline"])));
        assert!(auto_attach_args(args(&["--setup", "--socket", "d.sock"])));
        assert!(auto_attach_args(args(&[
            "--fullscreen",
            "--resume",
            "session"
        ])));
        assert!(auto_attach_args(args(&[
            "--resume", "session", "--model", "model"
        ])));
        assert!(!auto_attach_args(args(&[
            "providers",
            "antigravity/default",
            "login"
        ])));
        assert!(!auto_attach_args(args(&["--no-session"])));
        // A one-shot prompt never attaches the terminal UI.
        assert!(!auto_attach_args(args(&["-p", "hello"])));
        assert!(!auto_attach_args(args(&["--plain"])));
        assert!(!auto_attach_args(args(&["--socket"])));
    }
}

/// The keys setup stored. A file that cannot be read is reported and not used:
/// the instances that need it are not ready, and say so.
fn stored_keys(
    config: &bruh_config::Config,
    notice: impl Fn(String),
) -> Option<bruh_config::StoredKeys> {
    bruh_config::load_startup_keys(&bruh_config::default_path(), config)
        .inspect_err(|error| notice(format!("stored provider keys are not used: {error:#}")))
        .ok()
}

/// `config` with the keys setup stored, for what does not follow changes.
fn with_stored_keys(process: &ProcessPlugins, config: &bruh_config::Config) -> bruh_config::Config {
    let keys = stored_keys(config, |message| eprintln!("{message}"));
    process
        .providers
        .with_stored_keys(config, &keys.unwrap_or_default())
}

/// A run that cannot ask needs a ready provider; say how to choose one.
fn ensure_ready(
    process: &ProcessPlugins,
    config: &bruh_config::Config,
    provider: &dyn bruh_core::Provider,
) -> Result<()> {
    provider
        .ready()
        .map_err(|error| with_key_help(process, config, error))
}

fn with_key_help(
    process: &ProcessPlugins,
    config: &bruh_config::Config,
    error: anyhow::Error,
) -> anyhow::Error {
    anyhow::anyhow!("{error:#}\n\n{}", process.providers.key_help(config))
}

/// The same for a terminal whose provider could not start.
fn with_setup_help(process: &ProcessPlugins, error: anyhow::Error) -> anyhow::Error {
    if !error.is::<attach::NotReady>() {
        return error;
    }
    let config = bruh_config::load(&bruh_config::default_path()).unwrap_or_default();
    with_key_help(process, &config, error)
}

/// Construct each startup instance from the settings owned by its provider.
fn providers(process: &ProcessPlugins, config: &bruh_config::Config) -> Result<Providers> {
    let mut r = process.providers.instances(config)?;
    for extra in provider_extras()? {
        r.register(extra);
    }
    Ok(r)
}

/// Instances not from configuration, kept across every provider reload.
fn provider_extras() -> Result<Vec<Arc<dyn bruh_core::Provider>>> {
    // Only when a script names it. Registered here rather than behind a build
    // flag because a frontend tested in a binary that was compiled differently
    // is a frontend nobody tested — see `bruh_core::mock`.
    Ok(bruh_core::mock::Mock::from_env()?
        .map(|mock| Arc::new(mock) as Arc<dyn bruh_core::Provider>)
        .into_iter()
        .collect())
}

/// The live registry following `providers` (docs/specs/configuration.md).
fn live_providers(
    process: &Arc<ProcessPlugins>,
    config: &bruh_config::Config,
    notice: impl Fn(String),
) -> Result<configuration::providers::LiveProviders> {
    configuration::providers::LiveProviders::start(
        process.clone(),
        config,
        provider_extras()?,
        stored_keys(config, notice),
    )
}

/// Resume is more specific than the global picker choice. Explicit provider
/// selection intentionally starts from that provider's defaults instead.
fn restore_resume_startup(opts: &mut Opts, meta: &Meta) {
    if !opts.provider_explicit {
        opts.provider = meta.provider.clone();
        if !opts.model_explicit {
            opts.model = Some(meta.model.clone());
        }
        if !opts.effort_explicit {
            opts.effort = None;
        }
    }
}

/// Fork-local defaults outrank the global picker selection, but explicit CLI
/// selection still wins. A different provider/model also selects its own defaults.
pub(crate) fn restore_fork_startup(opts: &mut Opts, metadata: &bruh_session_store::ForkMetadata) {
    if !opts.provider_explicit {
        opts.provider = metadata.meta.provider.clone();
        if !opts.model_explicit {
            opts.model = Some(metadata.meta.model.clone());
            if !opts.effort_explicit {
                opts.effort = metadata.provenance.effort.clone();
            }
        }
    }
}

/// A stale saved choice must not prevent startup and access to the picker.
/// Explicit flags still fail rather than silently changing what was requested.
/// Either way the reason is the catalog's, including a catalog that could not
/// be loaded at all.
async fn startup_effort(
    agent: &bruh_core::Agent,
    effort: &str,
    explicit: bool,
    notice: impl FnOnce(String),
) -> Result<Option<String>> {
    let options = agent.effort_options().await;
    if options.levels.iter().any(|level| level == effort) {
        return Ok(Some(effort.to_string()));
    }
    let refusal = agent.effort_refusal(&options).await;
    refused_startup_effort(
        effort,
        explicit,
        &agent.provider_id(),
        agent.model(),
        &refusal,
        notice,
    )
}

fn refused_startup_effort(
    effort: &str,
    explicit: bool,
    provider: &ProviderId,
    model: &str,
    refusal: &bruh_core::provider::EffortRefusal,
    notice: impl FnOnce(String),
) -> Result<Option<String>> {
    let subject = if explicit {
        format!("effort `{effort}`")
    } else {
        format!("saved effort `{effort}`")
    };
    let message = refusal.message(&subject, provider, model);
    if explicit {
        bail!("{message}");
    }
    notice(format!("warning: {message}; using the model default"));
    Ok(None)
}

/// Where the conversation went, and the line that picks it up again.
///
/// Printed on the way out because that is when it is wanted — the point of
/// leaving is often that you will come back — and because a path announced at
/// startup has scrolled out of reach by then.
///
/// On stderr, like the line that announced the file in the first place: stdout
/// may be a pipe carrying the answer, and a command to resume is not part of
/// that answer.
fn resume_hint(
    path: &Path,
    provider: &ProviderId,
    model: &str,
    effort: Option<&str>,
    steps: u32,
    storage: Storage,
) {
    // A session that never asked anything has nothing in it but a header.
    // Offering to resume that is worse than saying nothing.
    if steps == 0 {
        return;
    }
    // Whatever the user typed to get here, so the line works when pasted back:
    // a development build is not on `PATH` and `bruh --resume` would not find it.
    let me = std::env::args().next().unwrap_or_else(|| "bruh".into());
    // The provider and model too, and not because they are hard to retype.
    // History carries provider-specific blobs — reasoning, thought signatures,
    // response ids — and a blob belongs to the provider *and model* that made
    // it. Resume under a different one and every one of them is dropped as
    // foreign: the session continues, quietly stupider. A resume line that
    // does not say which model it was is a trap.
    let effort = effort.map_or_else(String::new, |e| format!(" --effort {e}"));
    eprintln!(
        "{me} --provider {provider} -m {model}{effort} --storage {} --resume {}",
        storage.name(),
        // The whole path, not a `~` abbreviation of it. Tilde expansion only
        // happens to a literal unquoted word, so the short form works when a
        // person pastes it and fails everywhere else — in a script, in a
        // variable, inside quotes. Ten characters are not worth that.
        path.display()
    );
}

/// GUI-native elevation, but only when its static prerequisites are present.
/// `--disable-internal-agent` is important: if no desktop agent is running,
/// pkexec fails rather than trying to read a password from bruh's raw terminal.
/// Do not probe processes or run pkexec here: elevation is rarely used and those
/// checks put its cost on every startup.
#[cfg(target_os = "linux")]
fn elevation() -> Option<bruh_core::tools::Elevation> {
    use std::os::unix::fs::PermissionsExt;

    fn executable(path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    fn set(name: &str) -> bool {
        std::env::var_os(name).is_some_and(|value| !value.is_empty())
    }
    let graphical = set("WAYLAND_DISPLAY") || set("DISPLAY");
    let session_bus = set("DBUS_SESSION_BUS_ADDRESS");
    let system_bus =
        set("DBUS_SYSTEM_BUS_ADDRESS") || Path::new("/run/dbus/system_bus_socket").exists();
    let program = PathBuf::from("/usr/bin/pkexec");
    let shell = PathBuf::from("/bin/bash");

    // No `--keep-cwd`: it only exists in polkit 0.118 and later, and an older
    // pkexec reads it as the program name and fails every elevated command.
    // The shell is given an explicit `cd` instead, which every version honours.
    (graphical && session_bus && system_bus && executable(&program) && executable(&shell)).then(
        || bruh_core::tools::Elevation {
            program,
            args: vec!["--disable-internal-agent".into()],
            shell,
        },
    )
}

#[cfg(not(target_os = "linux"))]
fn elevation() -> Option<bruh_core::tools::Elevation> {
    None
}

/// Human-owned credential source selection. Discovery never imports anything.
struct BrowserProfiles {
    home: Option<PathBuf>,
    base: PathBuf,
}

impl BrowserProfiles {
    fn new(base: Option<&Path>) -> Self {
        Self {
            home: std::env::var_os("HOME").map(PathBuf::from),
            base: base
                .map(Path::to_path_buf)
                .unwrap_or_else(bruh_browser::profiles::agent_profile),
        }
    }

    fn home(&self) -> Result<&Path> {
        self.home
            .as_deref()
            .context("no HOME, so no profile to find")
    }
}

impl bruh_tui::BrowserProfile for BrowserProfiles {
    fn list(&self) -> Result<Vec<bruh_proto::pb::BrowserProfile>> {
        Ok(bruh_web::browser_profiles::list(self.home()?)?
            .into_iter()
            .map(bruh_web::browser_profiles::Profile::to_proto)
            .collect())
    }

    fn select(&self, name_or_path: &str) -> Result<String> {
        bruh_web::browser_profiles::select(self.home()?, &self.base, name_or_path)
    }

    fn unlink(&self) -> Result<String> {
        bruh_web::browser_profiles::unlink(&self.base)
    }
}

fn plain_browser_profile(
    control: &dyn bruh_tui::BrowserProfile,
    selection: Option<&str>,
) -> Result<String> {
    match selection {
        Some("--unlink") => control.unlink(),
        Some(source) => control.select(source),
        None => {
            let entries = control.list()?;
            let mut text = String::from(
                "Choose a Firefox profile with one of the exact commands below.\nSelecting authorizes fresh snapshots of cookies, logins and localStorage on every browser launch, including future changes.\nNothing has been selected or imported.\n",
            );
            if entries.is_empty() {
                text.push_str(
                    "No profiles found. Use :browser-profile <absolute-path> to select one.\n",
                );
            }
            for entry in entries {
                text.push_str(&format!(
                    "\n{} ({})\n:browser-profile {}\n",
                    entry.name,
                    if entry.in_use { "in use" } else { "not in use" },
                    entry.path
                ));
            }
            text.push_str("\n:browser-profile --unlink revokes future source access; the original static import and open browsers are unchanged.");
            Ok(text)
        }
    }
}

/// The browser tool, configured, or nothing.
///
/// `None` when there is no Firefox to drive or the user said not to: a tool the
/// model can call and never succeed with costs it a round trip to discover
/// that. Flags win over the environment, because a flag is this run and the
/// environment is every run.
fn browser(opts: &Opts) -> Result<Option<bruh_browser::Browser>> {
    if opts.no_browser {
        return Ok(None);
    }
    let mut browser = match &opts.browser {
        // Named explicitly, so a missing binary is an error rather than a
        // silently absent tool — asking for `--browser firefox-nightly` and
        // getting no browser tool would be a mystery.
        Some(path) => Some(bruh_browser::Browser::named(path.clone())?),
        None => bruh_browser::Browser::detect(),
    };
    if let Some(browser) = browser.take() {
        let mut browser = browser;
        if let Some(profile) = &opts.browser_profile {
            browser = browser.with_profile(profile.clone());
        }
        if let Some(spec) = &opts.browser_viewport {
            let (w, h) = bruh_browser::viewport(spec)
                .ok_or_else(|| anyhow::anyhow!("--browser-viewport wants WxH, e.g. 1280x800"))?;
            anyhow::ensure!(
                bruh_browser::viewport_in_range((w, h)),
                "--browser-viewport {w}x{h} is out of range: each side must be 320 to 2000 \
                 CSS pixels, so the screenshot stays the coordinate space"
            );
            browser = browser.with_viewport(w, h);
        }
        if opts.browser_headless {
            browser = browser.with_headless(true);
        }
        return Ok(Some(browser));
    }
    Ok(None)
}

fn pretty_json(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn mcp_runtime_view(
    snapshot: &bruh_mcp::RuntimeSnapshot,
    config: &bruh_config::Config,
    path: &Path,
) -> Arc<[bruh_proto::pb::McpServer]> {
    use bruh_proto::pb;
    use pb::McpServerState as S;
    snapshot
        .servers
        .iter()
        .map(|server| {
            let (state, detail) = match &server.state {
                bruh_mcp::ApplyState::Applying => (S::MCP_SERVER_STATE_APPLYING, String::new()),
                bruh_mcp::ApplyState::Ready { .. } => (S::MCP_SERVER_STATE_READY, String::new()),
                bruh_mcp::ApplyState::AuthorizationRequired { summary } => {
                    (S::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED, summary.clone())
                }
                bruh_mcp::ApplyState::Authorizing { url } => (
                    S::MCP_SERVER_STATE_AUTHORIZING,
                    url.clone().unwrap_or_default(),
                ),
                bruh_mcp::ApplyState::Disabled => (S::MCP_SERVER_STATE_DISABLED, String::new()),
                bruh_mcp::ApplyState::Degraded { summary } => {
                    (S::MCP_SERVER_STATE_DEGRADED, summary.clone())
                }
                bruh_mcp::ApplyState::Closed => (S::MCP_SERVER_STATE_DEGRADED, "closed".into()),
            };
            pb::McpServer {
                id: server.id.clone(),
                generation: server.generation,
                tools: match server.state {
                    bruh_mcp::ApplyState::Ready { tools, .. } => {
                        u32::try_from(tools).unwrap_or(u32::MAX)
                    }
                    _ => 0,
                },
                catalog: match &server.state {
                    bruh_mcp::ApplyState::Ready { catalog, .. } => {
                        let prefix = format!("{}.", server.id);
                        catalog
                            .iter()
                            .map(|tool| pb::McpTool {
                                name: tool
                                    .name
                                    .strip_prefix(&prefix)
                                    .unwrap_or(&tool.name)
                                    .to_string(),
                                description: tool.description.clone(),
                                input_schema: pretty_json(&tool.input_schema),
                                output_schema: tool.output_schema.as_ref().map(pretty_json),
                                ..Default::default()
                            })
                            .collect()
                    }
                    _ => Vec::new(),
                },
                authenticated: matches!(
                    server.state,
                    bruh_mcp::ApplyState::Ready {
                        authenticated: true,
                        ..
                    }
                ),
                transport: config
                    .mcp
                    .servers
                    .get(&server.id)
                    .and_then(|s| s.http.as_ref())
                    .map_or("stdio", |h| match h.transport {
                        bruh_config::HttpMcpTransport::Sse => "HTTP+SSE",
                        _ => "HTTP",
                    })
                    .into(),
                endpoint: config
                    .mcp
                    .servers
                    .get(&server.id)
                    .and_then(|s| s.http.as_ref())
                    .map(|h| h.url.clone()),
                config_location: path.display().to_string(),
                state: state.into(),
                detail,
                ..Default::default()
            }
        })
        .collect::<Vec<_>>()
        .into()
}

struct McpManagement {
    runtime: bruh_mcp::RuntimeHandle,
    path: PathBuf,
}
impl McpManagement {
    /// Run `action` on server `id` as it was at `generation`.
    fn action(
        &self,
        id: String,
        generation: u64,
        action: bruh_proto::pb::McpAction,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
        use bruh_proto::pb::McpAction;
        let runtime = self.runtime.clone();
        let path = self.path.clone();
        Box::pin(async move {
            let snapshot = runtime.current();
            if !snapshot
                .servers
                .iter()
                .any(|s| s.id == id && s.generation == generation)
            {
                bail!("MCP selection changed; select it again");
            }
            let action = match action {
                McpAction::MCP_ACTION_ENABLE | McpAction::MCP_ACTION_DISABLE => {
                    tokio::task::spawn_blocking(move || {
                        bruh_config::save_mcp_enabled(
                            &path,
                            &id,
                            action == McpAction::MCP_ACTION_ENABLE,
                        )
                    })
                    .await??;
                    return Ok(());
                }
                McpAction::MCP_ACTION_AUTHENTICATE => bruh_mcp::Action::Authenticate,
                McpAction::MCP_ACTION_RECONNECT => bruh_mcp::Action::Reconnect,
                McpAction::MCP_ACTION_CANCEL_AUTHORIZATION => bruh_mcp::Action::CancelAuthorization,
                McpAction::MCP_ACTION_UNSPECIFIED => bail!("unknown MCP action"),
            };
            runtime.request(&id, generation, action)?;
            Ok(())
        })
    }
}

/// The full-screen terminal's colours as configured: `tui.theme`,
/// `tui.colors`, and the colours `palette` sets for what it draws (code,
/// syntax, agents), which it draws as written.
fn fullscreen_colours(config: &bruh_config::Config) -> bruh_tui_fullscreen_tachyonfx::Colours {
    use bruh_config::{TuiColors, TuiTheme};
    use bruh_tui_fullscreen_tachyonfx::{Depth, Theme};
    // Every `#rrggbb` in the parts it draws (not the inline status bar's),
    // so an entry added to one of them later is kept without being listed.
    fn walk(value: &serde_json::Value, kept: &mut Vec<[u8; 3]>) {
        match value {
            serde_json::Value::String(s) => {
                if let Ok(rgb) = serde_json::from_value::<bruh_config::Rgb>(s.as_str().into()) {
                    kept.push(rgb.components());
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, kept)),
            serde_json::Value::Object(map) => map.values().for_each(|v| walk(v, kept)),
            _ => {}
        }
    }
    let mut kept = Vec::new();
    let palette = &config.palette;
    for value in [
        serde_json::to_value(&palette.markdown),
        serde_json::to_value(&palette.syntax),
        serde_json::to_value(&palette.agents),
    ]
    .into_iter()
    .flatten()
    {
        walk(&value, &mut kept);
    }
    // A colour the built-in scheme also uses turns with the scheme's cells:
    // cells do not record where their colour came from.
    let scheme = palette
        .syntax
        .colorscheme
        .as_deref()
        .unwrap_or(bruh_tui::DEFAULT_COLORSCHEME);
    let built_in = bruh_tui::SyntaxPalette::colorscheme(scheme)
        .unwrap_or_default()
        .colours();
    kept.retain(|c| !built_in.contains(c));
    kept.sort_unstable();
    kept.dedup();
    bruh_tui_fullscreen_tachyonfx::Colours {
        theme: match config.tui.theme {
            TuiTheme::Auto => None,
            TuiTheme::Dark => Some(Theme::Dark),
            TuiTheme::Light => Some(Theme::Light),
        },
        depth: match config.tui.colors {
            TuiColors::Auto => None,
            TuiColors::TrueColor => Some(Depth::TrueColor),
            TuiColors::Ansi256 => Some(Depth::Ansi256),
            TuiColors::Ansi16 => Some(Depth::Ansi16),
            TuiColors::None => Some(Depth::None),
        },
        kept,
    }
}

fn palette(config: &bruh_config::Palette) -> bruh_tui::Palette {
    let mut palette = bruh_tui::Palette::default();
    let configured = &config.status;
    if let Some(colour) = configured.background {
        palette.status.background = colour.components();
    }
    if let Some(colour) = configured.foreground {
        palette.status.foreground = colour.components();
    }
    if let Some(colour) = configured.model_background {
        palette.status.model_background = colour.components();
    }
    if let Some(colour) = configured.effort_background {
        palette.status.effort_background = colour.components();
    }
    if let Some(colour) = configured.segment_foreground {
        palette.status.segment_foreground = colour.components();
    }
    let configured = &config.state;
    if let Some(colour) = configured.waiting.background {
        palette.state.waiting.background = colour.components();
    }
    if let Some(colour) = configured.waiting.foreground {
        palette.state.waiting.foreground = colour.components();
    }
    if let Some(colour) = configured.provider.background {
        palette.state.provider.background = colour.components();
    }
    if let Some(colour) = configured.provider.foreground {
        palette.state.provider.foreground = colour.components();
    }
    if let Some(colour) = configured.tool_call.background {
        palette.state.tool_call.background = colour.components();
    }
    if let Some(colour) = configured.tool_call.foreground {
        palette.state.tool_call.foreground = colour.components();
    }
    if let Some(colour) = config.markdown.code {
        palette.markdown.code = Some(colour.components());
    }
    if let Some(pool) = &config.turns.user {
        palette.turns.user = pool.iter().map(|colour| colour.components()).collect();
    }
    if let Some(pool) = &config.turns.bruh {
        palette.turns.bruh = pool.iter().map(|colour| colour.components()).collect();
    }
    palette.markdown.syntax = std::sync::Arc::new(syntax(&config.syntax));
    // Agents take the scheme's accents, overrides included, unless set here.
    palette.agents = bruh_tui::AgentPalette::scheme(&palette.markdown.syntax);
    if let Some(colour) = config.agents.root {
        palette.agents.set_root(colour.components());
    }
    if let Some(pool) = &config.agents.pool {
        palette
            .agents
            .set_pool(pool.iter().map(|colour| colour.components()));
    }
    palette
}

/// `:colorscheme`, then `nvim_set_hl` for each configured group. Config has
/// already refused a scheme name the TUI does not know.
fn syntax(config: &bruh_config::SyntaxPalette) -> bruh_tui::SyntaxPalette {
    let name = config
        .colorscheme
        .as_deref()
        .unwrap_or(bruh_tui::DEFAULT_COLORSCHEME);
    let mut syntax = bruh_tui::SyntaxPalette::colorscheme(name).unwrap_or_default();
    for (group, highlight) in &config.highlights {
        syntax.set(
            group.clone(),
            bruh_tui::Highlight {
                fg: highlight.fg.map(bruh_config::Rgb::components),
                bg: highlight.bg.map(bruh_config::Rgb::components),
                bold: highlight.bold,
                italic: highlight.italic,
                underline: highlight.underline,
            },
        );
    }
    syntax
}

fn configured_mcp_name(config: &bruh_config::Config, name: &str) -> bool {
    config.mcp.servers.keys().any(|id| {
        name.strip_prefix(id)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|remote| !remote.is_empty())
    })
}

fn default_sessions_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".bruh").join("sessions")
}

/// Where session scratchpads live: `scratchpad.dir`, else `~/.bruh/scratch`.
fn default_scratch_dir() -> PathBuf {
    default_sessions_dir()
        .parent()
        .expect("sessions has a parent")
        .join("scratch")
}

fn default_session_path() -> PathBuf {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    default_sessions_dir().join(format!("{secs}-{}.jsonl", std::process::id()))
}

#[cfg(test)]
mod open_browser_tests;

fn open_browser(url: &str) -> Result<()> {
    let command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    } else if cfg!(target_os = "windows") {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    } else {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    open_browser_command(command)
}

fn open_browser_command(mut command: std::process::Command) -> Result<()> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("could not open the URL in a browser")?;
    // Some openers (such as xdg-open's generic fallback) stay in the
    // foreground until the browser exits; reap on a detached thread so the
    // TUI is never stalled.
    let _ = std::thread::Builder::new()
        .name("open-browser".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Run bruh with these extensions and the current process arguments.
///
/// Call once from the binary entry point, outside a Tokio runtime.
///
/// # Safety
///
/// Call while the process is still single-threaded, before anything starts
/// other threads (including extension initialization). Startup mutates the
/// process environment to prevent child processes inheriting credentials.
pub unsafe fn run(extensions: Extensions) -> std::process::ExitCode {
    // SAFETY: The caller guarantees single-threaded startup.
    unsafe { secrets::strip_startup_env() };
    // Resource commands own their arguments, help and exit codes. Dispatch before
    // agent parsing/configuration, preserving non-UTF-8 paths and remote argv.
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("sandbox")) {
        bruh_sandbox_cli::entry(args);
    }
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("compute"))
        && std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("iap-proxy"))
    {
        computers::iap_proxy::entry(args);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return lifecycle::exit_code(Err(error.into())),
    };
    let result = runtime.block_on(app(extensions));
    // Whatever is still in the runtime is dropped here, and its guards kill
    // what it owned; a blocking job that never returns cannot hold the exit.
    runtime.shutdown_timeout(lifecycle::RUNTIME_SHUTDOWN);
    // Normally there is nothing left by now. Anything that is, is not
    // outliving bruh.
    bruh_core::process::kill_all();
    lifecycle::exit_code(result)
}

/// How machine tools reach the attached computer; every agent's system prompt carries it.
const MACHINES_PROMPT: &str = "Machine tools run on this agent's attached computer: local until you call await compute.attach({computer}) inside script, then everything runs there, never locally, until compute.detach({}). compute.list({}) shows computers, capabilities and working directories. Local startup instructions and skills describe the controller, not necessarily the selected remote project. Read remote project instructions explicitly. Never reinterpret a path from one computer as a path on another.";

/// The system prompt a session's agents start from, in the terminal, the
/// daemon and one-shot `-p` alike: the default prompt with what the `prompt`
/// settings add to it, then how machine tools work.
pub(crate) fn agent_system_prompt(prompt: &bruh_config::PromptSettings) -> String {
    format!(
        "{}\n\n{MACHINES_PROMPT}",
        bruh_core::system_prompt(prompt.integrity)
    )
}

#[cfg(test)]
mod agent_system_prompt_tests {
    use super::*;

    #[test]
    fn the_integrity_paragraph_is_in_the_agent_prompt_exactly_when_on() {
        for integrity in [false, true] {
            let prompt = agent_system_prompt(&bruh_config::PromptSettings { integrity });
            assert!(prompt.starts_with(bruh_core::SYSTEM_PROMPT));
            assert!(prompt.ends_with(MACHINES_PROMPT));
            assert_eq!(prompt.contains(bruh_core::INTEGRITY_PROMPT), integrity);
        }
    }
}

async fn app(extensions: Extensions) -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("session")) {
        return session::run(args).await;
    }
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("service")) {
        return service::run(args).await;
    }
    let mut opts = parse()?;
    let process = Arc::new(extensions.initialize()?);
    if let Some(command) = &opts.command {
        match command {
            Command::SpeechStatus => {
                let config = bruh_config::load(&bruh_config::default_path())?;
                let settings = crate::configuration::speech(&config.speech);
                let engine =
                    bruh_speech::Engine::new(std::sync::Arc::new(move || settings.clone()));
                let status = engine.status(true).await;
                println!("{}", serde_json::to_string_pretty(&status)?);
                if !status.check.as_ref().is_some_and(|check| check.ok) {
                    std::process::exit(1);
                }
                return Ok(());
            }
            Command::Licenses => {
                let mut out = std::io::stdout().lock();
                for text in [
                    include_str!("../../../LICENSE"),
                    "\n",
                    include_str!("../../../THIRD_PARTY_NOTICES.md"),
                ] {
                    std::io::Write::write_all(&mut out, text.as_bytes())?;
                }
                return Ok(());
            }
            Command::Web | Command::Daemon => return daemon::run(opts, &process).await,
            Command::Review(args) => {
                let args = args.clone();
                return review_cmd::run(opts, args, &process).await;
            }
            Command::ReviewValidate { file } => return review_cmd::validate(file),
            Command::StorageMigrate { paths } => {
                let root = default_sessions_dir()
                    .parent()
                    .expect("sessions has a parent")
                    .to_path_buf();
                let paths = paths.clone();
                let storage = opts.storage;
                let report =
                    tokio::task::spawn_blocking(move || storage.migrate(&root, &paths)).await??;
                for (path, outcome) in &report.completed {
                    match outcome {
                        bruh_session_store::migration::Outcome::Current => {
                            println!("already current: {}", path.display())
                        }
                        bruh_session_store::migration::Outcome::Migrated {
                            backup,
                            omitted_tail,
                        } => {
                            println!(
                                "migrated: {} (backup: {})",
                                path.display(),
                                backup.display()
                            );
                            if *omitted_tail {
                                eprintln!(
                                    "{}: omitted incomplete final record; original bytes are in the backup",
                                    path.display()
                                );
                            }
                        }
                    }
                }
                for (path, error) in &report.failed {
                    eprintln!("{}: {error}", path.display());
                }
                if !report.failed.is_empty() {
                    bail!("{} journal(s) could not be migrated", report.failed.len());
                }
                return Ok(());
            }
            Command::Providers { provider, action } => {
                // Without building anything: a key can be removed whatever
                // config.yaml says about its instance, and whatever it holds.
                if action == "logout" && process.providers.logout_removes_key(&provider.kind) {
                    let path = bruh_config::credentials_path();
                    if bruh_config::save_key(&path, provider, None)? {
                        eprintln!("Removed the stored key of {provider}.");
                    } else {
                        eprintln!("No key is stored for {provider}.");
                    }
                    return Ok(());
                }
                let config = bruh_config::load(&bruh_config::default_path())?;
                let config = with_stored_keys(&process, &config);
                let registry = providers(&process, &config)?;
                anyhow::ensure!(
                    registry.get(provider).is_some(),
                    "unknown provider `{provider}`"
                );
                return process.providers.action(&config, provider, action).await;
            }
        }
    }
    let interactive = opts.prompt.is_none()
        && !opts.plain
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    anyhow::ensure!(!opts.setup || interactive, "--setup needs a terminal");
    let socket = opts
        .socket
        .clone()
        .unwrap_or_else(bruh_web::socket::default_socket_path);
    let auto_attach = interactive
        && !opts.no_session
        && auto_attach_args(std::env::args().skip(1))
        && attach::daemon_available(&socket).await;
    if opts.attach || auto_attach {
        anyhow::ensure!(
            std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            "--attach needs a terminal"
        );
        let socket = opts
            .socket
            .clone()
            .unwrap_or_else(bruh_web::socket::discover_socket_path);
        // A signal, a hangup included, detaches: the daemon owns the work.
        let mut signals = lifecycle::Signals::install()?;
        return tokio::select! {
            result = attach::run(&opts, &socket) => result,
            signal = signals.recv() => {
                lifecycle::record(signal);
                Ok(())
            }
        };
    }
    if interactive {
        bruh_tui::prewarm_highlighting();
    }
    let (notice_tx, notices) = tokio::sync::mpsc::unbounded_channel();
    let notice = move |message| {
        if interactive {
            let _ = notice_tx.send(message);
        } else {
            eprintln!("{message}");
        }
    };
    // Without a daemon, the interactive terminal hosts its conversation in
    // this process behind `BruhService` (RFC 0037). Only the line reader and
    // a one-shot prompt drive core directly, below.
    // Its HTTP clients read the system's TLS roots, which takes long enough to
    // be worth doing while the session loads rather than before MCP starts.
    // An embedded host's conversations make their own.
    let mcp_notice = notice.clone();
    let connector = (!interactive).then(|| {
        tokio::task::spawn_blocking(move || {
            bruh_mcp::HttpConnector::new(bruh_mcp::HttpConnector::default_auth_directory()).map(
                |connector| {
                    connector.with_diagnostics(move |message| {
                        mcp_notice(render::diagnostic_text(&message));
                    })
                },
            )
        })
    });
    let config_path = bruh_config::default_path();
    let config = bruh_config::load(&config_path)?;
    if let Some(dir) = config.scratchpad.dir() {
        opts.scratch_dir = dir;
    }
    if let Some(selection) = &config.selection
        && !opts.provider_explicit
    {
        opts.provider = selection.provider.clone();
        if !opts.model_explicit {
            opts.model = Some(selection.model.clone());
            if !opts.effort_explicit {
                opts.effort = selection.effort.clone();
            }
        }
    }

    let mut session_store: Option<Arc<dyn SessionStore>> = if opts.no_session {
        None
    } else {
        let root = default_sessions_dir()
            .parent()
            .expect("sessions has a parent")
            .to_path_buf();
        let storage = opts.storage;
        let scratch = opts.scratch_dir.clone();
        let store = tokio::task::spawn_blocking(move || -> Result<_> {
            let store = storage.open(&root, Some(&scratch))?;
            let notes = store.reconcile()?;
            Ok((store, notes))
        })
        .await??;
        for note in store.1 {
            notice(format!("session catalog: {note}"));
        }
        Some(store.0)
    };
    // A turn an earlier bruh left running is continued by a daemon, or by the
    // human. Say so when there is nobody else to. Before this process takes
    // any lease of its own, so a scan never makes the session it is about to
    // resume look held.
    let daemon_socket = opts.socket.clone().unwrap_or_else(|| {
        if interactive {
            bruh_web::socket::discover_socket_path()
        } else {
            bruh_web::socket::default_socket_path()
        }
    });
    if interactive
        && opts.prompt.is_none()
        && let Some(store) = session_store.clone()
    {
        let skip = opts.resume.clone();
        let (found, daemon) = tokio::join!(
            tokio::task::spawn_blocking(move || interrupted::find(store.as_ref(), skip.as_deref())),
            attach::daemon_available(&daemon_socket),
        );
        if !daemon && let Some(line) = found.ok().as_deref().and_then(interrupted::notice) {
            notice(line);
        }
    }
    if interactive {
        return daemon::embedded::run(
            opts,
            &process,
            daemon::embedded::Start {
                config,
                store: session_store,
                notice: Arc::new(notice),
                notices,
                daemon_socket,
            },
        )
        .await
        .map_err(|error| with_setup_help(&process, error));
    }
    let continue_resume = !opts.no_session
        && opts.resume.as_ref().is_some_and(|resume| {
            opts.session
                .as_ref()
                .is_none_or(|path| path.canonicalize().ok() == resume.canonicalize().ok())
        });
    // Selection and replay share this authoritative load. Keep a continued
    // writer's lease before checking readiness or constructing session resources.
    let (mut resumed_writer, mut resumed) = match &opts.resume {
        Some(path) if continue_resume => {
            let store = session_store.as_ref().expect("session store").clone();
            let path = path.clone();
            let (writer, loaded) =
                tokio::task::spawn_blocking(move || store.open_and_load(&path)).await??;
            (Some(writer), Some(loaded))
        }
        Some(path) => {
            let path = path.clone();
            let store = session_store.clone();
            let loaded = tokio::task::spawn_blocking(move || match store {
                Some(store) => store.load(&path),
                None => bruh_session_store::load(&path),
            })
            .await??;
            (None, Some(loaded))
        }
        None => (None, None),
    };
    if let Some(loaded) = &resumed {
        restore_resume_startup(&mut opts, &loaded.meta);
    }
    // Fork-local effort and provenance still outrank the global picker default.
    let resumed_fork = if let Some(path) = opts.resume.clone() {
        tokio::task::spawn_blocking(move || bruh_session_store::fork_metadata(&path)).await??
    } else {
        None
    };
    if let Some(metadata) = &resumed_fork {
        let loaded = resumed.as_ref().expect("resumed fork journal");
        anyhow::ensure!(
            metadata.meta.provider == loaded.meta.provider
                && metadata.meta.model == loaded.meta.model
                && metadata.meta.cwd == loaded.meta.cwd,
            "fork metadata does not match the saved session"
        );
        restore_fork_startup(&mut opts, metadata);
    }

    // Fail before the first request rather than after it.
    let live_providers = live_providers(&process, &config, &notice)?;
    let registry = live_providers.registry();
    let session_plugins = configuration::plugins::session::SessionPlugins::new(
        process.clone(),
        live_providers.applied(),
        opts.only.as_deref(),
    );
    let Some(provider) = registry.get(&opts.provider) else {
        bail!(
            "unknown provider `{}` (have: {})",
            opts.provider,
            registry
                .names()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    };
    // Fail before constructing session resources or sending.
    ensure_ready(&process, &config, &*provider)?;

    let cwd = if let Some(metadata) = &resumed_fork {
        let cwd = PathBuf::from(&metadata.meta.cwd);
        anyhow::ensure!(
            cwd.is_dir(),
            "fork working directory is unavailable: {}",
            cwd.display()
        );
        cwd
    } else {
        std::env::current_dir()?
    };
    let vault_hub = secrets::build_vault_hub(&config.secrets, opts.no_secrets);
    let vault_settings = Arc::new(std::sync::Mutex::new(config.secrets.clone()));
    let secrets_broker = (!opts.no_secrets && config.secrets.enabled && !vault_hub.is_empty())
        .then(|| {
            Arc::new(bruh_secrets::SecretBroker::with_default_ttl(
                vault_hub.clone(),
                std::time::Duration::from_secs(config.secrets.default_ttl_secs),
            ))
        });

    let bash = elevation()
        .map_or_else(tools::Bash::default, tools::Bash::with_elevation)
        .with_lazy_user_path();
    let toolbox = secrets::builtin_registry(bash, secrets_broker.as_ref());
    if bruh_core::mock::active() {
        bruh_core::mock::register_tools(&toolbox)?;
    }
    if let Some(mut browser) = browser(&opts)? {
        if let Some(broker) = &secrets_broker {
            browser = browser.with_secrets(broker.clone());
        }
        let browser = Arc::new(browser);
        toolbox.register(browser.clone(), browser.definition())?;
    }
    if !opts.no_phone {
        secrets::register_phone(&toolbox, secrets_broker.as_ref())?;
    }
    // Only on a session it can actually see. Detection runs the compositor's
    // IPC, so a machine with no desktop simply never offers the tool.
    if !opts.no_desktop
        && let Some(desktop) = bruh_desktop::Desktop::detect().await
    {
        let desktop = Arc::new(desktop);
        toolbox.register(desktop.clone(), desktop.definition())?;
    }
    let routed_tools = bruh_core::Registry::new();
    let computer_catalog =
        bruh_computers::Catalog::new(&toolbox, &routed_tools, cwd.clone(), true)?;
    let compute = Arc::new(computers::ComputeTool {
        catalog: computer_catalog.clone(),
        path: config_path.clone(),
        mounts: Default::default(),
        ports: Default::default(),
    });
    compute.register(&routed_tools)?;
    let toolbox = routed_tools;
    let mut components = configuration::Components::new(config.clone()).await?;
    toolbox.set_exposure_policy(components.tool_exposure.clone());
    let mut script =
        bruh_script::TypeScriptTool::with_managed_limits(components.script_limits.clone());
    if let Some(broker) = &secrets_broker {
        let b = broker.clone();
        script = script.with_secret_guard(Arc::new(move |s: &str| b.contains_active_handle_str(s)));
    }
    let script = Arc::new(script);
    toolbox.register(script.clone(), script.definition())?;
    let speech_engine = crate::configuration::speech_engine(components.speech.clone());
    {
        let speech = Arc::new(speech_tool::SpeechTool::new(speech_engine.clone()));
        // Reached from script (`speech.status()`), not a provider tool.
        toolbox
            .register(speech.clone(), speech.definition())?
            .set_exposure(bruh_core::tool::Exposure::Nested)?;
    }
    let runtime_tools = toolbox.clone();
    let system = agent_system_prompt(&components.prompt);
    let home_dir = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    // Built before the root, whose own `agents` tool it provides. The skills
    // catalog is discovered below and handed over then.
    let skills_catalog = Arc::new(std::sync::OnceLock::new());
    let session_agents = agents::agents(
        agents::Factory {
            providers: registry.clone(),
            session_plugins: session_plugins.clone(),
            system: system.clone(),
            retry: components.retry.clone(),
            compactor: components.compactor.clone(),
            context: (!opts.no_context_files).then(|| home_dir.clone()),
            skills: skills_catalog.clone(),
            computers: Some(computer_catalog.clone()),
            scratch: Some(opts.scratch_dir.clone()),
        },
        &toolbox,
        components.agent_limits.clone(),
    );
    let elicitation_router = Arc::new(bruh_mcp::ElicitationRouter::new(secrets_broker.clone()));
    if let Some(broker) = &secrets_broker {
        session_agents.add_agent_tools(Arc::new(bruh_secrets::SecretTools::new(broker.clone())));
        session_agents.add_agent_tools(Arc::new(bruh_mcp::ElicitationTools::new(
            elicitation_router.clone(),
        )));
    }
    // Its `agents` tool, and the nested operations a script awaits agents with.
    session_agents.register_tools(&toolbox, bruh_agents::ROOT)?;
    let mut agent = Agent::new(provider.clone(), toolbox, ToolCtx { cwd: cwd.clone() })
        .with_automatic_names(automatic_names::enabled())
        .with_managed_retry(components.retry.clone())?
        .with_system(system.clone())
        .with_tool_guidance()
        .with_plugin("compaction", |host| {
            host.managed_compactor(components.compactor.clone())
        })?;
    if !opts.no_context_files {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        agent = agent.with_context_discovery(home.map(PathBuf::from))?;
    }
    if let Some(url) = &opts.classifier_model_url {
        agent = agent.with_plugin("classifier", |host| {
            host.tool_gate(classifier::ChatClassifier::new(
                url,
                opts.classifier_model.clone(),
            )?);
            Ok(())
        })?;
    }
    if !opts.no_skills {
        let mut skills = bruh_skills::Config::new(cwd.clone());
        skills.project = opts.project_skills;
        skills.claude = configuration::claude_skills(&components.skills);
        skills.extra_roots = opts.skills_dirs.clone();
        let catalog = bruh_skills::Catalog::discover(&skills);
        for diagnostic in &catalog.diagnostics {
            notice(format!("skills: {diagnostic}"));
        }
        let _ = skills_catalog.set(catalog);
    }
    agent = session_plugins.install(
        agent,
        &registry,
        true,
        true,
        skills_catalog.get(),
        Some(computer_catalog.local_tool_router(bruh_agents::ROOT, None)),
    )?;
    // Apply the process allow-list after native plugins are installed.
    if let Some(only) = &opts.only {
        let keep: Vec<String> = only
            .split(',')
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        if keep.is_empty() {
            bail!("--only needs at least one tool name");
        }
        let unknown = runtime_tools.retain(&keep);
        let unknown: Vec<_> = unknown
            .into_iter()
            .filter(|name| !configured_mcp_name(&config, name))
            .collect();
        if !unknown.is_empty() {
            bail!("--only names no such tool: {}", unknown.join(", "));
        }
    }

    // `-m` names a model, not a provider setting: the machine owns the current
    // model so that a switch mid-session is a transition rather than a rebuild.
    if let Some(model) = &opts.model {
        agent.switch_model(model)?;
    }
    if let Some(effort) = &opts.effort {
        let effort = startup_effort(&agent, effort, opts.effort_explicit, &notice).await?;
        agent.set_effort(effort)?;
    }

    // Kept so the way out can name it; the session itself is handed to the
    // agent and is not ours to ask afterwards.
    let base_session_store = session_store.clone();
    let mut session_path: Option<PathBuf> = None;

    if !opts.no_session {
        let path = opts
            .session
            .clone()
            .or_else(|| opts.resume.clone())
            .unwrap_or_else(default_session_path);
        let meta = Meta {
            provider: agent.provider_id(),
            model: agent.model().to_string(),
            cwd: cwd.display().to_string(),
        };
        let mut session: Box<dyn bruh_core::session::SessionWriter> = if continue_resume {
            resumed_writer
                .take()
                .expect("continued journal is already locked")
        } else if opts.session.is_none() && resumed.is_none() {
            // A fresh default session is saved from its first conversation
            // item. An explicit `--session` path or a fork is created now, so
            // a path that already exists is refused before anything runs.
            // Frontends see it through the returned store, so naming it
            // before anything is said creates it rather than failing.
            let store = session_store.as_ref().expect("session store").clone();
            let (writer, store) = bruh_core::session_store::deferred(store, path.clone(), meta);
            session_store = Some(store);
            Box::new(writer)
        } else {
            let store = session_store.as_ref().expect("session store").clone();
            let path = path.clone();
            tokio::task::spawn_blocking(move || store.create(&path, &meta)).await??
        };
        // A fork preserves the complete source log, including plugin facts and
        // superseded conversation, not just today's visible history.
        if !continue_resume && let Some(back) = &mut resumed {
            back.records
                .extend(bruh_core::durable::Durable::copy_boundary(&back.records));
            session.append_records(&back.records)?;
        }
        eprintln!("session {}", bruh_tui::display_path(session.path()));
        session_path = Some(session.path().to_path_buf());
        // A one-shot does not add a marker for its new turn. Replay still
        // preserves any inherited marker needed for work the journal owes.
        if opts.prompt.is_some() {
            agent.set_working_index(false);
        }
        agent = agent.with_session(session);
    }
    if let Some(back) = resumed {
        eprintln!("resumed {} items", back.items.len());
        if let Some(metadata) = &resumed_fork {
            anyhow::ensure!(
                metadata.provenance.record_count <= back.records.len(),
                "fork cutoff exceeds the saved session history"
            );
        }
        let inherited_context = resumed_fork.as_ref().is_some_and(|metadata| {
            !back
                .records
                .iter()
                .skip(metadata.provenance.record_count)
                .any(|record| matches!(record, bruh_core::session::SessionRecord::Usage(_)))
        });
        // An interactive frontend that continues a journal is the executor
        // of the turn it was running (RFC 0035): that turn goes on once the
        // frontend is up. A fork copies the journal, so it never continues the
        // source's turn, and a one-shot run ends it: it was given a new task.
        let repairs = if continue_resume && opts.prompt.is_none() {
            let recovery = agent.recover(back.records)?;
            if recovery.resumed() {
                notice(format!(
                    "continuing the turn that was running when bruh stopped (attempt {} of {})",
                    recovery.attempt,
                    bruh_core::durable::MAX_ATTEMPTS
                ));
            }
            if let Some(reason) = &recovery.gave_up {
                notice(format!("a cut-off turn was ended: {reason}"));
            }
            recovery.repairs
        } else {
            agent.resume(back.records)?
        };
        if inherited_context {
            agent.invalidate_context_measurement();
        }
        if !repairs.is_empty() {
            notice(format!(
                "repaired {} unanswered tool call(s) from an interrupted run",
                repairs.len()
            ));
        }
    }

    agent.set_session_store(session_store.clone());
    let mut messaging = if opts.prompt.is_none() {
        match session::Owner::start(agent.inbox(), Arc::new(notice.clone())).await {
            Ok(owner) => owner,
            Err(error) => {
                notice(format!("session messaging unavailable: {error:#}"));
                None
            }
        }
    } else {
        None
    };
    let mut script_host =
        bruh_script::HarnessHost::new(registry.clone(), agent.inbox(), session_store.clone());
    if let Some(owner) = &messaging {
        script_host = script_host.with_messenger(owner.messenger());
    }
    if opts.prompt.is_none()
        && let Some(store) = &base_session_store
    {
        script_host = script_host.with_switcher(switching::local_switcher(
            registry.clone(),
            store.clone(),
            agent.tasks().scope().clone(),
            Some(session_agents.clone()),
        ));
    }
    agent = agent.with_execution_host(Arc::new(script_host));

    // The root's agents live beside its journal; bring back the ones it had.
    session_agents.attach_root(agent.inbox(), agent.session_path());
    let (restored, failed) = session_agents.restore().await;
    if !restored.is_empty() {
        eprintln!("agents: restored {}", restored.join(", "));
    }
    for failure in failed {
        notice(format!("agents: could not restore {failure}"));
    }

    // One live desired-state owner for every frontend. Starting this before the
    // first turn means one-shot, plain, and TUI requests all pin the same MCP
    // catalog. Shutdown below always revokes and reaps it before returning.
    let config_loader = bruh_config::FileLoader::yaml(config_path.clone());
    let config_hub =
        match bruh_config::ConfigHub::start_validated(config_loader.clone(), bruh_config::validate)
            .await
        {
            Ok(hub) => hub,
            Err(error) => {
                config_loader.close().await;
                return Err(error.into());
            }
        };
    let config_handle = config_hub.handle();
    let computers_config = components.computer_providers.clone();
    let mcp_config = components.runtime.reconciled(
        "mcp",
        |c| c.mcp.clone(),
        bruh_config::runtime::Retirement::Revoke,
    )?;
    let provider_notice = notice.clone();
    let _following_providers = live_providers.follow(config_handle.clone(), move |message| {
        provider_notice(message)
    });
    let config_diagnostics = configuration::diagnostics(&components.runtime, notice);
    components.runtime.attach(config_handle.clone())?;
    components.runtime.settle(&config_handle).await?;
    let background_wait = config_handle
        .current()
        .value
        .tools
        .one_shot
        .background_wait_secs;
    let connector = Arc::new(
        connector
            .expect("an in-process session starts its connector")
            .await??
            .with_elicitation(elicitation_router.clone()),
    );
    let mut computer_runtime =
        computers::Runtime::start_section(computer_catalog.clone(), computers_config);
    let secrets_reconciler = secrets::spawn_config_reconciler(
        vault_hub.clone(),
        vault_settings.clone(),
        secrets_broker.clone(),
        components.secrets,
        opts.no_secrets,
    );
    let mcp = bruh_mcp::Reconciler::start_section_with_elicitation(
        mcp_config,
        runtime_tools,
        connector,
        components.mcp_exposure.clone(),
        secrets_broker.clone(),
        elicitation_router,
    )
    .await;
    // A command-line prompt has no UI in which to show `applying`, so wait for
    // its bounded initial catalog. The line reader starts immediately;
    // initialization continues in the reconciler while the user can type.
    if opts.prompt.is_some() {
        mcp.settle().await;
        computer_runtime.settle().await;
    }
    let mut runtime = mcp.runtime().subscribe();
    let switch_config = config_handle.clone();
    let runtime_projection = tokio::spawn(async move {
        let mut opened = std::collections::BTreeMap::new();
        while runtime.changed().await.is_ok() {
            let snapshot = runtime.borrow_and_update().clone();
            opened.retain(|id, _| snapshot.servers.iter().any(|server| &server.id == id));
            for server in &snapshot.servers {
                if let bruh_mcp::ApplyState::Authorizing { url: Some(url) } = &server.state
                    && opened.get(&server.id) != Some(&server.generation)
                {
                    opened.insert(server.id.clone(), server.generation);
                    let url = url.clone();
                    // A requested login may outlive the panel. Opening the system
                    // browser is frontend work, never a connector side effect.
                    tokio::task::spawn_blocking(move || {
                        let _ = open_browser(&url);
                    });
                }
            }
        }
    });
    let switcher = Arc::new(switching::Switcher::new(
        opts.clone(),
        registry.clone(),
        session_plugins,
        switch_config,
        base_session_store.clone(),
        vault_hub,
        vault_settings,
    ));

    // From here on, a signal ends the session through the same teardown as
    // quitting does, rather than killing bruh where it stands.
    let mut signals = lifecycle::Signals::install()?;
    let prompt = opts.prompt.take();
    let non_interactive_denier = secrets_broker.as_ref().map(|broker| {
        secrets::spawn_non_interactive_denier(
            broker.clone(),
            "cannot request secret approval in non-interactive mode",
        )
    });
    let mut switched_resources: Option<switching::Resources> = None;
    let mut session_agents = session_agents;
    let one_shot = prompt.is_some();
    let frontend = async {
        match prompt {
            Some(p) => match prompt_turn(&mut agent, &p, opts.goal, opts.think).await {
                Ok(()) => {
                    finish_agent_work(&mut agent, &session_agents, opts.think, background_wait)
                        .await?;
                    agent
                        .tasks()
                        .interrupt_and_shutdown(bruh_core::process::GRACE)
                        .await;
                    Ok(())
                }
                Err(error) => Err(error),
            },
            None => {
                repl(
                    &mut agent,
                    &mut session_agents,
                    &mut switched_resources,
                    opts.think,
                    session_store.clone(),
                    opts.browser_profile.as_deref(),
                    Some(switcher),
                )
                .await
            }
        }
    };
    let mut signalled = None;
    let ran = {
        tokio::pin!(frontend);
        let ran = tokio::select! {
            ran = &mut frontend => ran,
            signal = signals.recv() => {
                lifecycle::record(signal);
                signalled = Some(signal);
                // The frontend, and with it the running turn, is dropped here,
                // before anything is killed under it, as the driver's
                // `Stopper` and the TUI do. A hangup or `SIGTERM` suspends
                // the turn; anything else stops it. Polling the turn while its
                // processes are signalled would let a killed tool return and
                // the turn take another model step after the human asked to
                // stop, and end `Done` instead of `Stopped`. The calls it
                // leaves without results are answered by `Agent::interrupt`
                // below; the processes are reaped by the teardown.
                Ok(())
            }
        };
        lifecycle::watchdog(lifecycle::EXIT_LIMIT);
        ran
    };
    signals.arm_terminal_hard_exit();
    // The frontend is gone, and with it the turn it was driving. Say how that
    // ends in the journal (RFC 0035): suspended for the next executor if the
    // human did not ask to stop, stopped otherwise. A one-shot run has no next
    // executor, so a signal always stops it.
    match signalled {
        Some(signal) if !one_shot && lifecycle::suspends(signal) => agent.suspend(),
        Some(_) if agent.is_working() => {
            if let Err(error) = agent.interrupt("interrupted by a signal") {
                eprintln!("could not record the interruption: {error:#}");
            }
        }
        _ => {}
    }
    drop(messaging.take());
    let ran = if agent.phase() == bruh_core::state::Phase::Idle && !agent.is_suspended() {
        ran.and(automatic_names::settle(&mut agent))
    } else {
        ran
    };

    let grace = bruh_core::process::GRACE;
    let teardown = async {
        if let Some(denier) = non_interactive_denier {
            denier.abort();
        }
        secrets_reconciler.abort();
        if let Some(broker) = &secrets_broker {
            broker.revoke_by_ref(None);
        }
        // A root suspended for the next executor leaves its agents' turns
        // and owed replies in their journals too (RFC 0035).
        let suspended = agent.is_suspended();
        // The agents and the root's operations end first, so no call is
        // still using an MCP server when it closes. MCP (a switched session's
        // too) then closes before the root scope's shutdown: its servers'
        // groups are in the root scope, and its own close (the reconciler
        // first, so nothing reconnects, then each group's terminate while its
        // leader is reaped) must not find them signalled by the root already.
        tokio::join!(
            async {
                if suspended {
                    session_agents.suspend(grace).await;
                } else {
                    session_agents.shutdown(grace).await;
                }
            },
            agent.tasks().shutdown(grace),
        );
        if let Some(res) = switched_resources.take() {
            res.shutdown().await;
        }
        mcp.close().await;
        // Whatever else the root scope still owns.
        bruh_core::process::shutdown(grace).await;
        compute.ports.close().await;
        for error in compute.mounts.close().await {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "compute mount cleanup: {error}");
        }
        computer_runtime.close().await;
        let _ = runtime_projection.await;
        components.runtime.close().await;
        let _ = config_diagnostics.await;
        config_hub.close().await;
        config_loader.close().await;
    };
    if tokio::time::timeout(lifecycle::TEARDOWN, teardown)
        .await
        .is_err()
    {
        bruh_core::process::kill_all();
    }

    if !lifecycle::hung_up()
        && let Some(path) = agent.session_path().or(session_path.as_deref())
    {
        resume_hint(
            path,
            &agent.provider_id(),
            agent.model(),
            agent.effort(),
            agent.cost().steps,
            opts.storage,
        );
    }
    ran
}

/// The goal `--goal` sets once the prompt is answered. The prompt stays the
/// task, in the conversation; the goal makes the stop decision check it.
const PROMPT_GOAL: &str = "Complete the task in the first user message of this session exactly as \
stated: every requirement and constraint it lists holds in the final state, shown by observed \
results (commands run and their output checked), not by claims.";

/// The one-shot prompt, then, with `goal`, the same task as a checked goal.
async fn prompt_turn(agent: &mut Agent, prompt: &str, goal: bool, think: bool) -> Result<()> {
    turn(agent, prompt, think).await?;
    if goal {
        turn(agent, &format!(":goal set {PROMPT_GOAL}"), think).await?;
    }
    Ok(())
}

/// One user turn: fresh channel, renderer drains it, join before returning so
/// the prompt never races the output.
async fn turn(agent: &mut Agent, prompt: &str, think: bool) -> Result<()> {
    let prepared = match agent.commands().prepare(prompt) {
        Ok(prepared) => prepared,
        Err(e) => {
            eprintln!(
                "\x1b[31m{}\x1b[0m",
                render::diagnostic_text(&bruh_core::diagnostics::diagnostic_error(&e))
            );
            return Err(e);
        }
    };
    if let Some(output) = prepared {
        if !output.message.is_empty() {
            println!("{}", render::diagnostic_text(&output.message));
        }
        if let Some(control) = output.control {
            agent.inbox().push_control(control);
            pending_turn(agent, think).await?;
        }
        if let Some(input) = output.input {
            agent.inbox().push_plugin(input);
            pending_turn(agent, think).await?;
        }
        return Ok(());
    }
    render_turn(agent, Some(prompt), think).await.map(|_| ())
}

async fn pending_turn(agent: &mut Agent, think: bool) -> Result<bool> {
    render_turn(agent, None, think).await
}

async fn render_turn(agent: &mut Agent, prompt: Option<&str>, think: bool) -> Result<bool> {
    let (tx, rx) = event::channel();
    let (turn_end, ended) = tokio::sync::oneshot::channel();
    let render = tokio::spawn(async move {
        let mut r = render::Renderer::new(think);
        r.drain_turn(rx, ended).await;
        r.cost
    });

    let result = match prompt {
        Some(prompt) => agent.run(prompt, &tx).await.map(|()| true),
        None => agent.run_pending(&tx).await,
    };
    drop(tx);
    let _ = turn_end.send(());
    let cost = render.await.unwrap_or_default();

    match result {
        Ok(ran) => {
            // Only when there is something to add up — a one-step turn already
            // printed these exact numbers as its step line.
            if cost.steps > 1 {
                eprintln!("\x1b[2m{}\x1b[0m", render::summary(&cost));
            }
            Ok(ran)
        }
        Err(e) => {
            eprintln!(
                "\x1b[31m{}\x1b[0m",
                render::diagnostic_text(&bruh_core::diagnostics::diagnostic_error(&e))
            );
            Err(e)
        }
    }
}

/// The plain line reader's `:name`: shows, sets or (`-`) clears the session's
/// name in its store, without a model call.
async fn name_session(
    store: Option<Arc<dyn SessionStore>>,
    path: Option<PathBuf>,
    name: Option<String>,
) -> String {
    let result = tokio::task::spawn_blocking(move || -> Result<String> {
        let path = path.ok_or_else(|| anyhow::anyhow!("no session to name"))?;
        let store = store.ok_or_else(|| anyhow::anyhow!("session storage is disabled"))?;
        let current = store.metadata(&path)?;
        let Some(name) = name else {
            return Ok(current.name.map_or_else(
                || "session is unnamed".into(),
                |n| format!("session name: {n}"),
            ));
        };
        let name = if name == "-" {
            None
        } else {
            Some(bruh_core::session_store::validate_name(&name)?)
        };
        let saved = store.rename(&path, current.revision, name)?;
        Ok(saved.name.map_or_else(
            || "session name cleared".into(),
            |n| format!("session named: {n}"),
        ))
    })
    .await;
    match result {
        Ok(Ok(message)) => message,
        Ok(Err(error)) => format!("{error:#}"),
        Err(error) => format!("session name operation failed: {error}"),
    }
}

async fn compact(agent: &mut Agent, think: bool) -> Result<()> {
    let (tx, rx) = event::channel();
    let render = tokio::spawn(async move {
        let mut renderer = render::Renderer::new(think);
        renderer.drain(rx).await;
    });
    let result = agent.compact(&tx).await;
    drop(tx);
    let _ = render.await;

    match result {
        Ok(bruh_core::CompactionOutcome::Compacted {
            before,
            after,
            introduced,
        }) => {
            render::Renderer::new(think).print_items(&introduced);
            eprintln!("\x1b[2mcompacted history: {before} items -> {after}\x1b[0m");
            Ok(())
        }
        Ok(bruh_core::CompactionOutcome::NothingToCompact) => {
            eprintln!("\x1b[2mnothing old enough to compact\x1b[0m");
            Ok(())
        }
        Err(error) => {
            eprintln!(
                "\x1b[31m{}\x1b[0m",
                bruh_core::diagnostics::diagnostic_error(&error)
            );
            Err(error)
        }
    }
}

/// Run what is left for the model before an ending: queued input, replies
/// from child agents, and completion notices of its own background tasks
/// (`docs/specs/lifecycle.md`). If configured, the background wait window
/// restarts after each turn; once it expires the caller stops what is still running.
async fn finish_agent_work(
    agent: &mut Agent,
    agents: &bruh_agents::Agents,
    think: bool,
    background_wait_secs: Option<u64>,
) -> Result<()> {
    let inbox = agent.inbox();
    let tasks = agent.tasks().clone();
    let mut activity = agents.subscribe();
    let mut task_changes = tasks.subscribe_changes();
    let new_deadline = || {
        background_wait_secs
            .map(|secs| tokio::time::Instant::now() + std::time::Duration::from_secs(secs))
    };
    let mut deadline = new_deadline();
    let mut announced = false;
    loop {
        if !inbox.is_empty() {
            if pending_turn(agent, think).await? {
                deadline = new_deadline();
                announced = false;
            }
            continue;
        }
        let awaited = if deadline.is_some_and(|at| tokio::time::Instant::now() >= at) {
            0
        } else {
            tasks.awaited()
        };
        if !agents.has_pending_turns() && awaited == 0 {
            // Child completion publishes its reply before clearing activity.
            // Recheck after observing idle to close the completion race.
            if inbox.is_empty() {
                return Ok(());
            }
            continue;
        }
        if awaited > 0 && !announced {
            announced = true;
            let bound = deadline.map_or_else(String::new, |at| {
                let left = at.saturating_duration_since(tokio::time::Instant::now());
                format!(" (up to {})", bruh_core::fmt::duration(left))
            });
            eprintln!(
                "\x1b[2mwaiting for {awaited} background task{}{bound}\x1b[0m",
                if awaited == 1 { "" } else { "s" },
            );
        }
        tokio::select! {
            _ = inbox.notified() => {},
            changed = activity.changed() => {
                if changed.is_err() && awaited == 0 {
                    return Ok(());
                }
            }
            _ = task_changes.changed(), if awaited > 0 => {},
            () = wait_for_background_deadline(deadline), if awaited > 0 => {},
        }
    }
}

async fn wait_for_background_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod one_shot_wait_tests {
    use super::*;
    use bruh_core::mock::Mock;
    use bruh_core::session::{Meta, SessionRecord, SessionWriter};
    use std::time::Duration;

    struct NoChildren;

    #[async_trait::async_trait]
    impl bruh_agents::Factory for NoChildren {
        async fn build(&self, _: bruh_agents::Build) -> Result<Agent> {
            unreachable!("no child agents")
        }

        fn create_journal(&self, _: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
            unreachable!("no child agents")
        }

        fn open_journal(&self, _: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
            unreachable!("no child agents")
        }
    }

    #[tokio::test]
    async fn one_shot_exits_without_waiting_for_a_service_and_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({
            "command": "touch ready; exec sleep 60",
            "background": true,
            "service": true,
        });
        let script = serde_json::from_value(serde_json::json!({"steps": [
            {"calls": [{"id": "server", "name": "bash", "args": args.to_string()}]},
            {"text": "started"},
        ]}))
        .unwrap();
        let tools = bruh_core::mock::tools();
        let agents = bruh_agents::Agents::new(
            Arc::new(NoChildren),
            tools.clone(),
            vec![],
            bruh_agents::Limits::default(),
        );
        let mut agent = Agent::new(
            Arc::new(Mock::new(script)),
            tools,
            ToolCtx {
                cwd: dir.path().into(),
            },
        );
        agent.set_local_scratchpad_enabled(false);
        prompt_turn(&mut agent, "Start a service", false, false)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !dir.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the service did not start");
        assert!(agent.inbox().is_empty(), "service activity woke the agent");
        tokio::time::timeout(
            Duration::from_secs(2),
            finish_agent_work(&mut agent, &agents, false, None),
        )
        .await
        .expect("the service blocked one-shot exit")
        .unwrap();
        assert_eq!(agent.tasks().running(), 1);
        assert_eq!(agent.tasks().entries()[0]["args"], args);
        assert_eq!(agent.tasks().active_process_count(), 1);

        agent
            .tasks()
            .interrupt_and_shutdown(bruh_core::process::GRACE)
            .await;
        assert_eq!(agent.tasks().running(), 0);
        assert_eq!(agent.tasks().active_process_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn settlement_only_wakeups_do_not_extend_the_background_wait() {
        let dir = tempfile::tempdir().unwrap();
        let script = serde_json::from_str(r#"{"steps":[{"text":"started"}]}"#).unwrap();
        let tools = bruh_core::mock::tools();
        let agents = bruh_agents::Agents::new(
            Arc::new(NoChildren),
            tools.clone(),
            vec![],
            bruh_agents::Limits::default(),
        );
        let mut agent = Agent::new(
            Arc::new(Mock::new(script)),
            tools,
            ToolCtx {
                cwd: dir.path().into(),
            },
        );
        agent.set_local_scratchpad_enabled(false);
        prompt_turn(&mut agent, "Build it", false, false)
            .await
            .unwrap();
        agent.tasks().spawn("build", "{}", std::future::pending());

        let inbox = agent.inbox();
        let start = tokio::time::Instant::now();
        let producer = tokio::spawn(async move {
            for secs in [3, 6] {
                tokio::time::sleep_until(start + Duration::from_secs(secs)).await;
                // Like a nested Bash start acknowledgement, this control wakes
                // the idle driver to settle facts without asking the model.
                inbox.push_control(bruh_core::plugin::PluginControl::new(vec![], false, ""));
                assert!(!inbox.is_empty(), "the control did not queue");
            }
        });
        tokio::time::timeout(
            Duration::from_secs(9),
            finish_agent_work(&mut agent, &agents, false, Some(8)),
        )
        .await
        .expect("settlement-only wakeups extended the one-shot wait")
        .unwrap();
        producer.await.unwrap();
        assert!(agent.inbox().is_empty(), "the controls were not drained");
        assert!(start.elapsed() >= Duration::from_secs(8));
        assert_eq!(agent.tasks().awaited(), 1, "the job is still unfinished");
    }

    #[tokio::test(start_paused = true)]
    async fn default_background_wait_outlasts_the_old_limit() {
        for config in [
            "{}",
            r#"{"tools":{"one_shot":{"background_wait_secs":null}}}"#,
        ] {
            let config: bruh_config::Config = serde_json::from_str(config).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let script =
                serde_json::from_str(r#"{"steps":[{"text":"started"},{"text":"build finished"}]}"#)
                    .unwrap();
            let tools = bruh_core::mock::tools();
            let agents = bruh_agents::Agents::new(
                Arc::new(NoChildren),
                tools.clone(),
                vec![],
                bruh_agents::Limits::default(),
            );
            let mut agent = Agent::new(
                Arc::new(Mock::new(script)),
                tools,
                ToolCtx {
                    cwd: dir.path().into(),
                },
            );
            agent.set_local_scratchpad_enabled(false);
            prompt_turn(&mut agent, "Build it", false, false)
                .await
                .unwrap();
            agent.tasks().spawn("build", "{}", async {
                tokio::time::sleep(Duration::from_secs(601)).await;
                bruh_core::tool::Done::ok("built")
            });

            tokio::time::timeout(
                Duration::from_secs(620),
                finish_agent_work(
                    &mut agent,
                    &agents,
                    false,
                    config.tools.one_shot.background_wait_secs,
                ),
            )
            .await
            .expect("one-shot did not end after completion")
            .unwrap();
            assert_eq!(agent.tasks().awaited(), 0, "exited with work still pending");
            assert!(
                agent.items().iter().any(|item| matches!(
                    item,
                    bruh_core::item::Item::Message { text, .. } if text == "build finished"
                )),
                "completion did not reach a follow-up turn"
            );
        }
    }
}

async fn apply_plain_switch(
    agent: &mut Agent,
    agents: &mut bruh_agents::Agents,
    switched_resources: &mut Option<switching::Resources>,
    factory: &Option<Arc<switching::Switcher>>,
    think: bool,
) -> Result<bool> {
    let Some(req) = agent.inbox().take_and_seal_switch() else {
        return Ok(false);
    };
    let Some(factory) = factory else {
        agent.inbox().unseal_switch();
        return Ok(false);
    };
    let target_label = req.target.label();
    let source_path = agent.session_path().map(Path::to_path_buf);
    let source_id = source_path
        .as_deref()
        .map(bruh_core::switching::session_handle);
    let source_label = source_path
        .as_deref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "previous session".into());
    // Phase 1: open destination before tearing down source.
    let next = match (**factory)
        .clone()
        .open_saved(req.target.path.clone())
        .await
    {
        Ok(next) => next,
        Err(error) => {
            eprintln!("switch to {target_label} failed: {error:#}");
            agent.inbox().unseal_switch();
            return Ok(false);
        }
    };
    // Phase 2: 10 s observed teardown of outgoing session.
    let (_kill_tx, kill_rx) = tokio::sync::watch::channel(false);
    let started = std::time::Instant::now();
    let mut printed_wait = false;
    let root_scope = agent.tasks().scope().clone();
    agents
        .shutdown_observed(
            bruh_core::switching::TEARDOWN_TIMEOUT,
            kill_rx,
            Some(root_scope),
            |processes, active_agents, remaining| {
                if !printed_wait
                    && processes + active_agents > 0
                    && started.elapsed() >= bruh_core::switching::COUNTDOWN_DELAY
                {
                    printed_wait = true;
                    let secs = remaining.as_millis().div_ceil(1000);
                    eprintln!(
                        "switching to {target_label} — waiting for {} background job(s) (up to {secs}s)…",
                        processes + active_agents,
                    );
                }
            },
        )
        .await;
    agent
        .tasks()
        .finish_shutdown(bruh_core::process::GRACE)
        .await;
    if let Some(prev_res) = switched_resources.take() {
        prev_res.shutdown().await;
    }
    // Phase 3: activate destination & deliver optional handoff.
    let switching::Switched {
        agent: next_agent,
        agents: next_agents,
        resources,
    } = next;
    *agent = next_agent;
    if let Some(next_agents) = next_agents {
        *agents = next_agents;
    }
    *switched_resources = Some(resources);
    eprintln!("switched to {target_label}");
    if let Some(handoff) = req.handoff.as_deref() {
        let wrapped =
            bruh_core::switching::format_handoff(&source_label, source_id.as_deref(), handoff);
        agent
            .inbox()
            .push_plugin(bruh_core::plugin::PluginInput::handoff(wrapped));
        let _ = pending_turn(agent, think).await;
    }
    Ok(true)
}

async fn repl(
    agent: &mut Agent,
    agents: &mut bruh_agents::Agents,
    switched_resources: &mut Option<switching::Resources>,
    think: bool,
    session_store: Option<Arc<dyn SessionStore>>,
    browser_profile: Option<&Path>,
    switcher: Option<Arc<switching::Switcher>>,
) -> Result<()> {
    // Bare `:name` saves the model's name through the agent, like the TUI.
    agent.set_session_store(session_store.clone());
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut inbox = agent.inbox();
    let mut prompt_visible = false;
    let mut naming_due = true;
    enum Idle {
        Input,
        Line(std::io::Result<Option<String>>),
        Named(Result<()>),
    }

    loop {
        if !prompt_visible {
            eprint!("\x1b[36m>\x1b[0m ");
            std::io::Write::flush(&mut std::io::stderr())?;
            prompt_visible = true;
        }

        // The block drops the naming future before any branch borrows the
        // agent again. Human/runtime input always wins over idle maintenance.
        let idle = {
            let naming = automatic_names::maintain(agent);
            tokio::pin!(naming);
            tokio::select! {
                biased;
                _ = inbox.notified() => Idle::Input,
                line = lines.next_line() => Idle::Line(line),
                result = &mut naming, if naming_due => Idle::Named(result),
            }
        };
        automatic_names::settle(agent)?;
        let line = match idle {
            Idle::Input => {
                // A stale notification permit is not a turn.
                if !inbox.is_empty() {
                    eprintln!();
                    prompt_visible = false;
                    let _ = pending_turn(agent, think).await;
                    if apply_plain_switch(agent, agents, switched_resources, &switcher, think)
                        .await?
                    {
                        inbox = agent.inbox();
                    }
                    naming_due = true;
                }
                continue;
            }
            Idle::Named(result) => {
                naming_due = false;
                result?;
                continue;
            }
            Idle::Line(line) => {
                naming_due = false;
                let Some(line) = line? else {
                    return finish_agent_work(agent, agents, think, Some(0)).await;
                };
                prompt_visible = false;
                line
            }
        };

        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if matches!(line, ":q" | ":quit" | ":exit") {
            return Ok(());
        }
        if line == ":name"
            || line
                .strip_prefix(":name")
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        {
            let name = line[5..].trim();
            if name.is_empty() {
                let (tx, rx) = event::channel();
                let render = tokio::spawn(async move {
                    render::Renderer::new(think).drain(rx).await;
                });
                let result = agent.generate_name(&tx).await;
                drop(tx);
                let _ = render.await;
                match result {
                    Ok(name) => println!("session named: {name}"),
                    Err(error) => println!("{}", bruh_core::diagnostics::diagnostic_error(&error)),
                }
                continue;
            }
            println!(
                "{}",
                name_session(
                    session_store.clone(),
                    agent.session_path().map(Path::to_path_buf),
                    (!name.is_empty()).then(|| name.to_owned())
                )
                .await
            );
            continue;
        }
        if line == ":compact" {
            let _ = compact(agent, think).await;
            continue;
        }
        if let Some(rest) = line.strip_prefix(":browser-profile")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let name = rest.trim();
            match plain_browser_profile(
                &BrowserProfiles::new(browser_profile),
                (!name.is_empty()).then_some(name),
            ) {
                Ok(said) => println!("{said}"),
                Err(e) => println!("{e:#}"),
            }
            continue;
        }
        // A failed turn is not a failed session: report it and take the next
        // prompt.
        let _ = turn(agent, line, think).await;
        if apply_plain_switch(agent, agents, switched_resources, &switcher, think).await? {
            inbox = agent.inbox();
        }
        naming_due = true;
    }
}

#[cfg(test)]
mod prompt_args_tests {
    use super::{Opts, parse_args};

    fn parse(args: &[&str]) -> anyhow::Result<Opts> {
        parse_args(args.iter().map(|a| a.to_string())).map(|(opts, _)| opts)
    }

    #[test]
    fn the_last_renderer_flag_overrides_configuration() {
        use bruh_config::TuiRenderer::{Fullscreen, Inline};
        assert_eq!(parse(&[]).unwrap().renderer, None);
        assert_eq!(
            parse(&["--inline", "--fullscreen"]).unwrap().renderer,
            Some(Fullscreen)
        );
        assert_eq!(
            parse(&["--attach", "--fullscreen", "--inline"])
                .unwrap()
                .renderer,
            Some(Inline)
        );
    }

    /// The prompt, asserting that nothing was taken as a command.
    fn prompt(args: &[&str]) -> Option<String> {
        let opts = parse(args).unwrap();
        assert!(opts.command.is_none(), "{args:?} became a command");
        opts.prompt
    }

    #[test]
    fn a_prompt_that_starts_with_a_dash_is_a_prompt() {
        assert_eq!(
            prompt(&["-p", "--plain", "- Summarise this list\n- and that one"]).as_deref(),
            Some("- Summarise this list\n- and that one")
        );
        assert_eq!(prompt(&["-p", "-\titem"]).as_deref(), Some("-\titem"));
        assert_eq!(prompt(&["--print", "-"]).as_deref(), Some("-"));
    }

    #[test]
    fn with_print_the_words_are_the_prompt_never_a_command() {
        assert_eq!(
            prompt(&["-p", "web", "summarize"]).as_deref(),
            Some("web summarize")
        );
        assert_eq!(
            prompt(&["review", "-p", "this"]).as_deref(),
            Some("review this")
        );
        assert_eq!(prompt(&["-p", "doctor"]).as_deref(), Some("doctor"));
    }

    #[test]
    fn words_without_print_are_an_unknown_command_not_a_prompt() {
        for args in [
            &["doctor"][..],
            &["fix", "the", "bug"],
            &["--think", "hello"],
        ] {
            let error = parse(args).err().unwrap().to_string();
            assert!(error.contains("unknown command"), "{args:?}: {error}");
            assert!(error.contains("bruh -p"), "{error}");
        }
        let error = parse(&["--", "hello"]).err().unwrap().to_string();
        assert!(error.contains("a prompt needs -p"), "{error}");
        assert!(prompt(&["--"]).is_none());
        let error = parse(&["-p"]).err().unwrap().to_string();
        assert!(error.contains("-p needs a prompt"), "{error}");
    }

    #[test]
    fn everything_after_double_dash_is_the_prompt_never_a_command() {
        assert_eq!(
            prompt(&["-p", "--think", "--", "--think"]).as_deref(),
            Some("--think")
        );
        assert_eq!(
            prompt(&["-p", "--", "acp", "stdio"]).as_deref(),
            Some("acp stdio")
        );
        assert_eq!(
            prompt(&["-p", "--", "web", "summarize"]).as_deref(),
            Some("web summarize")
        );
        assert_eq!(
            prompt(&["-p", "--", "providers", "google-ai-ultra/default", "logout"]).as_deref(),
            Some("providers google-ai-ultra/default logout")
        );
        assert_eq!(prompt(&["-p", "--", "--", "x"]).as_deref(), Some("-- x"));
        assert_eq!(prompt(&["-p", "--", ""]).as_deref(), Some(""));
        assert_eq!(prompt(&["-p", "--", "-p"]).as_deref(), Some("-p"));
    }

    #[test]
    fn the_old_provider_flag_keeps_a_server_starting_and_is_refused_elsewhere() {
        // A unit installed before -p ran prompts: the daemon still starts.
        let opts = parse(&["daemon", "--web", "-p", "anthropic/work", "--cwd", "/srv"]).unwrap();
        assert!(matches!(opts.command, Some(super::Command::Daemon)));
        assert_eq!(opts.provider.to_string(), "anthropic/work");
        assert!(opts.provider_explicit && opts.prompt.is_none());
        let opts = parse(&["-p", "kimi-code/default", "web"]).unwrap();
        assert!(matches!(opts.command, Some(super::Command::Web)));
        assert_eq!(opts.provider.to_string(), "kimi-code/default");
        // Anywhere else it would be a paid turn about a provider name.
        for args in [
            &["-p", "anthropic/work"][..],
            &["-p", "openai-compat/default", "-m", "qwen", "fix it"][..],
        ] {
            let error = parse(args).err().unwrap().to_string();
            assert!(error.contains("use `--provider"), "{error}");
        }
        let error = parse(&["daemon", "-p", "a/b", "--provider", "c/d"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("both"), "{error}");
        // Not a provider: a path, or more than one word, is still a prompt.
        assert_eq!(
            prompt(&["-p", "src/main.rs", "is", "broken"]).as_deref(),
            Some("src/main.rs is broken")
        );
        assert_eq!(
            prompt(&["-p", "--", "anthropic/work"]).as_deref(),
            Some("anthropic/work")
        );
        assert_eq!(prompt(&["-p", "fix this"]).as_deref(), Some("fix this"));
    }

    #[test]
    fn a_double_dash_after_a_command_word_does_not_make_it_a_prompt() {
        let error = parse(&["acp", "stdio", "--"]).err().unwrap().to_string();
        assert!(error.contains("ACP support was removed"), "{error}");
    }

    #[test]
    fn after_a_command_word_double_dash_only_ends_options() {
        // Option scanning stopped: `--post` is the file, not the flag.
        let opts = parse(&["review", "--", "validate", "--post"]).unwrap();
        match opts.command {
            Some(super::Command::ReviewValidate { file }) => {
                assert_eq!(file, std::path::PathBuf::from("--post"))
            }
            other => panic!("{:?}", other.is_some()),
        }
        assert!(opts.prompt.is_none() && !opts.post);
    }

    #[test]
    fn attach_and_post_still_refuse_a_literal_prompt() {
        let error = parse(&["--attach", "-p", "--", "hello"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("--attach runs the terminal UI"), "{error}");
        let error = parse(&["--post", "-p", "--", "hello"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("--post requires `review`"), "{error}");
    }

    #[test]
    fn server_options_still_need_a_server_command() {
        let error = parse(&["--http", "-p", "--", "web"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("require `daemon` or `web`"), "{error}");
    }

    #[test]
    fn option_values_with_whitespace_are_still_values() {
        let opts = parse(&["--model", "a model name", "-p", "hello"]).unwrap();
        assert_eq!(opts.model.as_deref(), Some("a model name"));
        assert_eq!(opts.prompt.as_deref(), Some("hello"));
    }

    #[test]
    fn stdin_is_an_explicit_prompt_source() {
        let (opts, prompt_stdin) =
            parse_args(["--prompt-stdin".to_string(), "--goal".to_string()]).unwrap();
        assert!(prompt_stdin && opts.goal && opts.prompt.is_none() && opts.command.is_none());
        let (opts, prompt_stdin) =
            parse_args(["-p".to_string(), "--prompt-stdin".to_string()]).unwrap();
        assert!(prompt_stdin && opts.prompt.is_none());
        assert_eq!(
            prompt(&["-p", "--", "--prompt-stdin"]).as_deref(),
            Some("--prompt-stdin")
        );
        for args in [
            &["--prompt-stdin", "-p", "hello"][..],
            &["--prompt-stdin", "-p", "--", "hello"],
            &["web", "--prompt-stdin"],
            &["--attach", "--prompt-stdin"],
        ] {
            let error = parse(args).err().unwrap().to_string();
            assert!(
                error.contains("--prompt-stdin cannot be combined"),
                "{error}"
            );
        }
    }

    #[test]
    fn version_line_names_the_crate_version() {
        assert!(crate::version_line().starts_with(&format!("bruh {}", env!("CARGO_PKG_VERSION"))));
    }

    #[test]
    fn a_misspelled_flag_is_still_an_error() {
        let error = parse(&["--plian", "-p", "hello"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("unknown option `--plian`"), "{error}");
    }
}

#[cfg(test)]
mod browser_profile_tests {
    use super::*;
    use bruh_tui::BrowserProfile;
    use std::sync::Mutex;

    struct Control(Mutex<Vec<String>>);
    impl BrowserProfile for Control {
        fn list(&self) -> Result<Vec<bruh_proto::pb::BrowserProfile>> {
            self.0.lock().unwrap().push("list".into());
            Ok(vec![bruh_proto::pb::BrowserProfile {
                name: "example".into(),
                path: "/fixture/profile with spaces".into(),
                in_use: true,
                ..Default::default()
            }])
        }
        fn select(&self, source: &str) -> Result<String> {
            self.0.lock().unwrap().push(format!("select:{source}"));
            Ok("selected".into())
        }
        fn unlink(&self) -> Result<String> {
            self.0.lock().unwrap().push("unlink".into());
            Ok("unlinked".into())
        }
    }

    #[test]
    fn bare_plain_command_lists_exact_choices_without_selecting() {
        let control = Control(Mutex::default());
        let text = plain_browser_profile(&control, None).unwrap();
        assert!(text.contains("example (in use)"));
        assert!(text.contains(":browser-profile /fixture/profile with spaces\n"));
        assert!(text.contains("every browser launch, including future changes"));
        assert!(text.contains("Nothing has been selected or imported"));
        assert_eq!(*control.0.lock().unwrap(), ["list"]);
    }

    #[test]
    fn plain_direct_and_unlink_commands_dispatch_once() {
        let control = Control(Mutex::default());
        assert_eq!(
            plain_browser_profile(&control, Some("/fixture/profile with spaces")).unwrap(),
            "selected"
        );
        assert_eq!(
            plain_browser_profile(&control, Some("--unlink")).unwrap(),
            "unlinked"
        );
        assert_eq!(
            *control.0.lock().unwrap(),
            ["select:/fixture/profile with spaces", "unlink"]
        );
    }

    #[test]
    fn frontend_selection_and_unlink_use_fixture_and_keep_static_import() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("prefs.js"), "// original").unwrap();
        let control = BrowserProfiles {
            home: Some(dir.path().to_owned()),
            base: dir.path().join("base"),
        };
        assert!(control.select("").is_err());
        let text = control.select(source.to_str().unwrap()).unwrap();
        assert!(text.contains("every browser launch"));
        let binding = control.base.join(".bruh-source.json");
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&binding).unwrap()).unwrap();
        assert_eq!(
            metadata["source"],
            source.canonicalize().unwrap().to_str().unwrap()
        );
        std::fs::write(source.join("prefs.js"), "// changed later").unwrap();
        assert!(
            control
                .unlink()
                .unwrap()
                .contains("future source access revoked")
        );
        assert!(!binding.exists());
        assert_eq!(
            std::fs::read_to_string(control.base.join("prefs.js")).unwrap(),
            "// original"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("prefs.js")).unwrap(),
            "// changed later"
        );
        assert!(
            control
                .unlink()
                .unwrap()
                .contains("No browser profile source is linked")
        );
    }
}

#[cfg(test)]
mod effort_tests {
    use super::*;
    use bruh_core::provider::EffortRefusal;

    fn not_offered() -> EffortRefusal {
        EffortRefusal::NotOffered {
            have: vec!["low".into(), "high".into()],
        }
    }

    fn refused(
        effort: &str,
        explicit: bool,
        refusal: &EffortRefusal,
        notice: impl FnOnce(String),
    ) -> Result<Option<String>> {
        refused_startup_effort(
            effort,
            explicit,
            &ProviderId::default_instance("anthropic"),
            "model",
            refusal,
            notice,
        )
    }

    #[test]
    fn unavailable_saved_effort_queues_its_warning_before_the_ui_starts() {
        let (notices, mut pending) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(
            refused("removed", false, &not_offered(), |message| {
                notices.send(message).unwrap();
            })
            .unwrap(),
            None
        );
        assert_eq!(
            pending.try_recv().unwrap(),
            "warning: saved effort `removed` is not available for model (have: low|high); using the model default"
        );
        assert!(pending.try_recv().is_err());
    }

    #[test]
    fn unavailable_explicit_effort_is_an_error_without_a_warning() {
        let error = refused("removed", true, &not_offered(), |_| {
            panic!("unexpected effort warning")
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "effort `removed` is not available for model (have: low|high)"
        );
    }

    /// The bench's failure: a revoked key used to read as a missing effort.
    #[test]
    fn an_unavailable_catalog_names_its_cause_not_a_missing_effort() {
        let refusal = EffortRefusal::CatalogUnavailable(
            "anthropic: model catalog returned 401 Unauthorized: invalid x-api-key; \
             check ANTHROPIC_API_KEY or providers.anthropic.<name>.api_key"
                .into(),
        );
        let error = refused("max", true, &refusal, |_| panic!("unexpected warning")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "cannot check effort `max` for model: the anthropic/default model catalog is \
             unavailable: anthropic: model catalog returned 401 Unauthorized: invalid x-api-key; \
             check ANTHROPIC_API_KEY or providers.anthropic.<name>.api_key"
        );
        assert!(!error.to_string().contains("have: none"));

        let mut warned = None;
        assert_eq!(
            refused("max", false, &refusal, |message| warned = Some(message)).unwrap(),
            None
        );
        let warned = warned.unwrap();
        assert!(
            warned.starts_with("warning: cannot check saved effort `max` for model: the anthropic/default model catalog is unavailable: anthropic: model catalog returned 401"),
            "{warned}"
        );
        assert!(warned.ends_with("; using the model default"), "{warned}");
    }

    /// A provider whose catalog was refused, or loaded with one model offering
    /// `low` and `high`.
    struct Catalog {
        refused: bool,
    }

    #[async_trait::async_trait]
    impl bruh_core::provider::Provider for Catalog {
        fn name(&self) -> &str {
            "catalog"
        }
        fn default_model(&self) -> &str {
            "model"
        }
        async fn models(&self) -> Vec<String> {
            if self.refused {
                Vec::new()
            } else {
                vec!["model".into()]
            }
        }
        async fn effort_options(&self, _: &str) -> bruh_core::provider::EffortOptions {
            bruh_core::provider::EffortOptions {
                levels: if self.refused {
                    Vec::new()
                } else {
                    vec!["low".into(), "high".into()]
                },
                default: None,
            }
        }
        fn catalog_error(&self) -> Option<String> {
            self.refused
                .then(|| "catalog: model catalog returned 401 Unauthorized: revoked".into())
        }
        async fn stream(
            &self,
            _: bruh_core::provider::Request<'_>,
            _: &bruh_core::event::EventTx,
        ) -> Result<bruh_core::provider::Response> {
            unreachable!("startup validation makes no request")
        }
    }

    fn agent(refused: bool) -> bruh_core::Agent {
        bruh_core::Agent::new(
            Arc::new(Catalog { refused }),
            bruh_core::mock::tools(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
    }

    #[tokio::test]
    async fn startup_effort_keeps_an_offered_effort_and_explains_a_refused_catalog() {
        for explicit in [false, true] {
            assert_eq!(
                startup_effort(&agent(false), "high", explicit, |_| panic!("warned"))
                    .await
                    .unwrap(),
                Some("high".into())
            );
        }
        let error = startup_effort(&agent(true), "max", true, |_| panic!("warned"))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "cannot check effort `max` for model: the catalog/default model catalog is \
             unavailable: catalog: model catalog returned 401 Unauthorized: revoked"
        );
    }

    #[test]
    fn a_model_the_catalog_does_not_list_is_named_as_such() {
        let refusal = EffortRefusal::ModelNotListed {
            have: vec!["a".into(), "b".into()],
        };
        assert_eq!(
            refused("max", true, &refusal, |_| ())
                .unwrap_err()
                .to_string(),
            "effort `max` is not available for model: the anthropic/default model catalog \
             does not list model (have: a, b)"
        );
    }
}

#[cfg(test)]
mod mcp_name_tests {
    use super::*;

    #[test]
    fn fullscreen_colours_carry_the_tui_settings_and_every_palette_colour() {
        let unset = fullscreen_colours(&bruh_config::Config::default());
        assert!(unset.theme.is_none() && unset.depth.is_none() && unset.kept.is_empty());

        let mut config = bruh_config::Config::default();
        config.tui.theme = bruh_config::TuiTheme::Light;
        config.tui.colors = bruh_config::TuiColors::Ansi16;
        config.palette.markdown.code = Some(bruh_config::Rgb::new(1, 2, 3));
        // The inline status bar's colours are not the full-screen terminal's.
        config.palette.status.background = Some(bruh_config::Rgb::new(7, 8, 9));
        config.palette.syntax.highlights.insert(
            "@keyword".into(),
            bruh_config::Highlight {
                fg: Some(bruh_config::Rgb::new(4, 5, 6)),
                bg: Some(bruh_config::Rgb::new(1, 2, 3)),
                ..Default::default()
            },
        );
        // Tokyo Night's keyword colour: it turns with the scheme's keywords.
        config.palette.agents.root = Some(bruh_config::Rgb::new(187, 154, 247));
        let set = fullscreen_colours(&config);
        assert_eq!(set.theme, Some(bruh_tui_fullscreen_tachyonfx::Theme::Light));
        assert_eq!(set.depth, Some(bruh_tui_fullscreen_tachyonfx::Depth::Ansi16));
        assert_eq!(set.kept, vec![[1, 2, 3], [4, 5, 6]]);
    }

    #[tokio::test]
    async fn palette_projection_follows_accepted_config_revisions() {
        let loader = bruh_config::MemoryLoader::new(bruh_config::Config::default());
        let hub = bruh_config::ConfigHub::start(loader.clone()).await.unwrap();
        let handle = hub.handle();
        let mut runtime =
            bruh_config::runtime::Runtime::new(bruh_config::Config::default(), ["palette", "tui"]);
        let mut projected = runtime
            .project("palette", |c| c.palette.clone(), |p| palette(&p))
            .unwrap();
        let scrollback = runtime
            .project(
                "tui",
                |c| c.tui.clone(),
                |tui| crate::configuration::scrollback(&tui),
            )
            .unwrap();
        runtime.attach(handle.clone()).unwrap();

        assert_eq!(*projected.borrow(), bruh_tui::Palette::default());
        let mut changed = bruh_config::Config::default();
        changed.palette.turns.user = Some(Vec::new());
        changed.palette.turns.bruh = Some(vec![
            bruh_config::Rgb::new(11, 12, 13),
            bruh_config::Rgb::new(14, 15, 16),
        ]);
        changed.palette.status.background = Some(bruh_config::Rgb::new(1, 2, 3));
        changed.palette.state.tool_call.background = Some(bruh_config::Rgb::new(4, 5, 6));
        changed.palette.markdown.code = Some(bruh_config::Rgb::new(7, 8, 9));
        changed.tui.resize_scrollback = bruh_config::ResizeScrollback::Preserve;
        changed.tui.scrollback_items = 5;
        loader.publish(changed);
        handle.settle().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), projected.changed())
            .await
            .expect("palette projection did not react")
            .unwrap();

        assert_eq!(projected.borrow().status.background, [1, 2, 3]);
        assert_eq!(projected.borrow().state.tool_call.background, [4, 5, 6]);
        assert_eq!(projected.borrow().markdown.code, Some([7, 8, 9]));
        assert!(projected.borrow().turns.user.is_empty());
        assert_eq!(
            projected.borrow().turns.bruh,
            vec![[11, 12, 13], [14, 15, 16]]
        );
        runtime.settle(&handle).await.unwrap();
        assert_eq!(
            *scrollback.borrow(),
            bruh_tui::Scrollback {
                rebuild: false,
                items: 5,
            }
        );
        runtime.close().await;
        hub.close().await;
    }

    #[test]
    fn config_accepts_exactly_the_colorschemes_the_tui_has() {
        assert_eq!(bruh_config::COLORSCHEMES, bruh_tui::COLORSCHEMES);
    }

    #[test]
    fn syntax_projection_applies_the_scheme_then_each_group() {
        let mut config = bruh_config::Palette::default();
        config.syntax.colorscheme = Some("monokai".into());
        config.syntax.highlights.insert(
            "@keyword".into(),
            bruh_config::Highlight {
                fg: Some(bruh_config::Rgb::new(1, 2, 3)),
                ..Default::default()
            },
        );
        let projected = (*palette(&config).markdown.syntax).clone();

        let mut expected = bruh_tui::SyntaxPalette::colorscheme("monokai").unwrap();
        expected.set(
            "@keyword",
            bruh_tui::Highlight {
                fg: Some([1, 2, 3]),
                ..Default::default()
            },
        );
        assert_eq!(projected, expected);
        assert_eq!(
            *palette(&bruh_config::Palette::default()).markdown.syntax,
            bruh_tui::SyntaxPalette::default()
        );
    }

    #[test]
    fn configured_mcp_names_are_known_before_discovery_finishes() {
        let mut config = bruh_config::Config::default();
        config.mcp.servers.insert(
            "docs".into(),
            bruh_config::McpServer {
                enabled: false,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(bruh_config::StdioMcpServer {
                    command: "server".into(),
                    args: Vec::new(),
                    cwd: None,
                    env: std::collections::BTreeMap::new(),
                }),
            },
        );
        assert!(configured_mcp_name(&config, "docs.search"));
        assert!(!configured_mcp_name(&config, "docs."));
        assert!(!configured_mcp_name(&config, "doc.search"));
        assert!(!configured_mcp_name(&config, "missing.search"));
    }
}
