//! `bruh service`: run the daemon as a systemd unit (RFC 0030,
//! docs/specs/daemon.md "Running as a service").
//!
//! Rendering is pure; everything that touches the machine (files, `systemctl`,
//! `sudo`, the socket) goes through [`Host`] so the whole flow is tested
//! against a fake.

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

/// The first line of every file bruh writes. Only such files are rewritten or
/// removed without `--force`.
const MARKER: &str = "# Managed by `bruh service install`";
const INSTALLED_WITH: &str = "# Installed with: ";
const DEFAULT_LISTEN: &str = "127.0.0.1:7777";
const READY_WAIT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(250);

const USAGE: &str = "\
bruh service — run the bruh daemon (browser UI and attach socket) as a systemd unit

Usage:
  bruh service install   [--user | --system] [--unit NAME] [--uid USER] [--linger]
                         [--no-auto-restart] [--dry-run] [--force] [daemon options]
  bruh service uninstall [--user | --system] [--unit NAME]
  bruh service status    [--user | --system] [--unit NAME]

  --user             A unit of your own systemd user manager (the default)
  --system           A system unit in /etc/systemd/system, running as you (or
                     --uid); root steps go through sudo
  --unit NAME        Unit name (default: bruh, i.e. bruh.service)
  --uid USER         The account a system unit runs as (default: you)
  --linger           Run loginctl enable-linger, so a user unit starts at boot
                     and keeps running after logout
  --no-auto-restart  Do not restart the service when the bruh binary is replaced
  --dry-run          Print the files and commands; change nothing
  --force            Overwrite a unit that bruh did not write

Daemon options are those of `bruh daemon` (--listen, --cwd, --allow-host,
--provider/-m/--effort, ...). The unit runs `bruh daemon --web` with them; without
--listen the browser is on http://127.0.0.1:7777, and --cwd defaults to the
current directory. Install is declarative: the unit gets exactly these options.
Secrets go in ~/.bruh/service.env (mode 0600), never in the unit.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    User,
    System,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::System => "system",
        }
    }
    fn flag(self) -> &'static str {
        match self {
            Scope::User => "--user ",
            Scope::System => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Install,
    Uninstall,
    Status,
}

#[derive(Debug, Clone)]
struct Args {
    action: Action,
    /// `None`: not given; install and uninstall then mean `--user`.
    scope: Option<Scope>,
    unit: String,
    uid: Option<String>,
    linger: bool,
    auto_restart: bool,
    dry_run: bool,
    force: bool,
    daemon: Vec<String>,
}

/// Daemon options that take a value. Path values are made absolute.
const VALUE_FLAGS: &[&str] = &[
    "--provider",
    "-m",
    "--model",
    "--effort",
    "--listen",
    "--allow-host",
    "--storage",
    "--browser-viewport",
    "--only",
    "--classifier-model-url",
    "--classifier-model",
];
const PATH_FLAGS: &[&str] = &[
    "--cwd",
    "--socket",
    "--browser",
    "--browser-profile",
    "--skills-dir",
];

fn parse(args: Vec<String>) -> Result<Option<Args>> {
    let mut args = args.into_iter();
    let action = match args.next().as_deref() {
        Some("install") => Action::Install,
        Some("uninstall") => Action::Uninstall,
        Some("status") => Action::Status,
        None | Some("-h" | "--help" | "help") => return Ok(None),
        Some(other) => bail!("unknown service command `{other}`\n\n{USAGE}"),
    };
    let mut parsed = Args {
        action,
        scope: None,
        unit: "bruh".into(),
        uid: None,
        linger: false,
        auto_restart: true,
        dry_run: false,
        force: false,
        daemon: Vec::new(),
    };
    let mut install_only = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = |flag: &str| {
            args.next()
                .ok_or_else(|| anyhow::anyhow!("{flag} needs a value"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            // The service's daemon has no prompt, so nothing may follow an end
            // of options; and an option after it must not still be read here
            // (`-- --force` replacing an unmanaged unit).
            "--" => bail!("`bruh service` takes no arguments after `--`"),
            "--user" | "--system" => {
                let scope = if arg == "--user" {
                    Scope::User
                } else {
                    Scope::System
                };
                if parsed.scope.is_some_and(|s| s != scope) {
                    bail!("--user and --system exclude each other");
                }
                parsed.scope = Some(scope);
            }
            "--unit" => parsed.unit = unit_name(&value("--unit")?)?,
            "--uid" => {
                parsed.uid = Some(value("--uid")?);
                install_only.push(arg);
            }
            "--linger" => {
                parsed.linger = true;
                install_only.push(arg);
            }
            "--no-auto-restart" => {
                parsed.auto_restart = false;
                install_only.push(arg);
            }
            "--dry-run" => {
                parsed.dry_run = true;
                install_only.push(arg);
            }
            "--force" => {
                parsed.force = true;
                install_only.push(arg);
            }
            _ => {
                let takes_value =
                    VALUE_FLAGS.contains(&arg.as_str()) || PATH_FLAGS.contains(&arg.as_str());
                parsed.daemon.push(arg.clone());
                if takes_value {
                    parsed.daemon.push(value(&arg)?);
                }
            }
        }
    }
    if action != Action::Install
        && let Some(flag) = install_only.first().or(parsed.daemon.first())
    {
        bail!("`{flag}` applies only to `bruh service install`");
    }
    if parsed.uid.is_some() && parsed.scope != Some(Scope::System) {
        bail!("--uid needs --system: a user unit always runs as you");
    }
    Ok(Some(parsed))
}

fn unit_name(name: &str) -> Result<String> {
    let name = name.strip_suffix(".service").unwrap_or(name);
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        bail!("--unit needs a plain unit name such as `bruh` or `bruh-lab`");
    }
    Ok(name.to_string())
}

/// The daemon options as they go into `ExecStart`: validated by the same parser
/// `bruh daemon` uses, relative paths made absolute, `--web` and `--cwd`
/// added when absent.
fn daemon_args(host: &dyn Host, given: &[String]) -> Result<Vec<String>> {
    let cwd = host.cwd()?;
    let mut out = Vec::new();
    let mut i = 0;
    while i < given.len() {
        let arg = &given[i];
        if !arg.starts_with('-') {
            bail!("unexpected argument `{arg}`: the daemon takes no prompt or command");
        }
        out.push(arg.clone());
        if PATH_FLAGS.contains(&arg.as_str()) {
            let value = &given[i + 1];
            // `--browser firefox-nightly` names a binary on PATH.
            let absolute = arg != "--browser" || value.contains('/');
            out.push(if absolute {
                absolute_path(&cwd, value)
            } else {
                value.clone()
            });
            i += 1;
        } else if VALUE_FLAGS.contains(&arg.as_str()) {
            out.push(given[i + 1].clone());
            i += 1;
        }
        i += 1;
    }
    if !out.iter().any(|a| a == "--web" || a == "--http") {
        out.insert(0, "--web".into());
    }
    if !out.iter().any(|a| a == "--cwd") {
        out.push("--cwd".into());
        out.push(cwd.display().to_string());
    }
    let mut argv = vec!["daemon".to_string()];
    argv.extend(out.iter().cloned());
    let (opts, _) = crate::parse_args(argv)?;
    if !matches!(opts.command, Some(crate::Command::Daemon)) {
        bail!("not daemon options: {}", given.join(" "));
    }
    for arg in &out {
        if arg.chars().any(char::is_control) {
            bail!("daemon options cannot contain control characters");
        }
    }
    Ok(out)
}

fn absolute_path(cwd: &Path, value: &str) -> String {
    let path = Path::new(value);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    // Lexically, so a path that does not exist yet still works.
    let mut clean = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    clean.display().to_string()
}

fn option<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

/// The account a unit runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    name: String,
    uid: u32,
    home: PathBuf,
}

fn lookup(host: &mut dyn Host, key: &str) -> Result<Account> {
    let out = host.run(&argv(&["getent", "passwd", key]))?;
    let line = out.stdout.lines().next().unwrap_or_default();
    let fields: Vec<&str> = line.split(':').collect();
    if !out.ok || fields.len() < 7 {
        bail!("no account `{key}`");
    }
    Ok(Account {
        name: fields[0].into(),
        uid: fields[2].parse().context("account uid")?,
        home: fields[5].into(),
    })
}

/// Everything install writes and checks, computed before anything changes.
#[derive(Debug, Clone)]
struct Plan {
    scope: Scope,
    unit: String,
    account: Account,
    /// Whether root steps go through `sudo`.
    sudo: bool,
    exe: PathBuf,
    socket: PathBuf,
    listen: SocketAddr,
    service: (PathBuf, String),
    /// The `.path` watcher and its oneshot, unless `--no-auto-restart`.
    upgrade: Option<[(PathBuf, String); 2]>,
}

impl Plan {
    fn files(&self) -> Vec<&(PathBuf, String)> {
        let mut files = vec![&self.service];
        if let Some(upgrade) = &self.upgrade {
            files.extend(upgrade.iter());
        }
        files
    }
}

fn unit_dir(host: &dyn Host, scope: Scope) -> Result<PathBuf> {
    Ok(match scope {
        Scope::System => PathBuf::from("/etc/systemd/system"),
        Scope::User => match host.env("XDG_CONFIG_HOME").filter(|d| d.starts_with('/')) {
            Some(config) => PathBuf::from(config).join("systemd/user"),
            None => PathBuf::from(host.env("HOME").context("HOME is not set")?)
                .join(".config/systemd/user"),
        },
    })
}

fn plan(host: &mut dyn Host, args: &Args) -> Result<Plan> {
    let scope = args.scope.unwrap_or(Scope::User);
    let euid = host.euid();
    let account = match (&args.uid, scope) {
        (Some(user), _) => lookup(host, user)?,
        (None, Scope::System) if euid == 0 => bail!(
            "as root, name the account the service runs as with --uid USER \
             (or run this as that user: bruh uses sudo for the root steps)"
        ),
        (None, _) => {
            let mut me = lookup(host, &euid.to_string())?;
            if let Some(home) = host.env("HOME").filter(|h| h.starts_with('/')) {
                me.home = home.into();
            }
            me
        }
    };
    let exe = host.exe()?;
    let exe_text = exe.display().to_string();
    if exe_text.ends_with(" (deleted)") {
        bail!("this bruh binary was replaced while running; run the new one");
    }
    if exe_text.contains("/target/debug/") || exe_text.contains("/target/release/") {
        host.say(&format!(
            "warning: {exe_text} is a build directory; the unit will run that file"
        ));
    }
    if scope == Scope::System {
        check_owned(host, &exe, account.uid)?;
    }
    let daemon = daemon_args(host, &args.daemon)?;
    let listen: SocketAddr = option(&daemon, "--listen")
        .unwrap_or(DEFAULT_LISTEN)
        .parse()
        .context("--listen needs an IP:port")?;
    let socket = match option(&daemon, "--socket") {
        Some(socket) => PathBuf::from(socket),
        // A system unit has no XDG_RUNTIME_DIR: the daemon uses the home
        // fallback, which `--attach` also tries.
        None if scope == Scope::System => account.home.join(".bruh/run/daemon.sock"),
        None => match host.env("XDG_RUNTIME_DIR").filter(|d| d.starts_with('/')) {
            Some(runtime) => PathBuf::from(runtime).join("bruh/daemon.sock"),
            None => PathBuf::from(format!("/run/user/{}/bruh/daemon.sock", account.uid)),
        },
    };
    let cwd = option(&daemon, "--cwd").expect("added by daemon_args");
    let path = captured_path(host);
    let dir = unit_dir(host, scope)?;
    let unit = &args.unit;
    let wanted_by = match scope {
        Scope::User => "default.target",
        Scope::System => "multi-user.target",
    };

    let mut command = String::from("bruh service install");
    if scope == Scope::System {
        command.push_str(" --system");
    }
    if unit != "bruh" {
        command.push_str(&format!(" --unit {}", shell_word(unit)));
    }
    if let Some(uid) = &args.uid {
        command.push_str(&format!(" --uid {}", shell_word(uid)));
    }
    if !args.auto_restart {
        command.push_str(" --no-auto-restart");
    }
    for arg in &daemon {
        command.push(' ');
        command.push_str(&shell_word(arg));
    }

    let header = format!(
        "{MARKER}; reinstalling rewrites this file.\n\
         # Customize with `systemctl {}edit {unit}`: drop-ins are never touched.\n",
        scope.flag()
    );
    let mut service = header.clone();
    service.push_str(&format!("{INSTALLED_WITH}{command}\n"));
    service.push_str("[Unit]\n");
    service.push_str(&format!(
        "Description=bruh daemon (http://{})\n",
        specifiers(&listen.to_string())
    ));
    service.push_str("StartLimitIntervalSec=0\n");
    if scope == Scope::System && !listen.ip().is_loopback() {
        let mut after = "network-online.target".to_string();
        if is_tailscale(listen.ip()) {
            after.push_str(" tailscaled.service");
        }
        service.push_str(&format!("After={after}\nWants=network-online.target\n"));
    }
    service.push_str("\n[Service]\nType=exec\n");
    if scope == Scope::System {
        service.push_str(&format!("User={}\n", account.name));
    }
    let mut exec = vec![exec_arg(&exe_text)];
    exec.push("daemon".into());
    exec.extend(daemon.iter().map(|a| exec_arg(a)));
    service.push_str(&format!("ExecStart={}\n", exec.join(" ")));
    service.push_str(&format!("WorkingDirectory={}\n", specifiers(cwd)));
    if !path.is_empty() {
        service.push_str(&format!("Environment={}\n", env_assignment("PATH", &path)));
    }
    service.push_str(&format!(
        "EnvironmentFile=-{}\n",
        specifiers(&account.home.join(".bruh/service.env").display().to_string())
    ));
    service.push_str(
        "Restart=on-failure\nRestartSec=5\nKillMode=process\nTimeoutStopSec=30\nLimitNOFILE=65536\n",
    );
    service.push_str(&format!("\n[Install]\nWantedBy={wanted_by}\n"));

    let upgrade = args.auto_restart.then(|| {
        let systemctl = which(host, "systemctl");
        let sleep = which(host, "sleep");
        let watcher = format!(
            "{header}[Unit]\n\
             Description=Watch {exe} for a new install (restarts {unit}.service)\n\
             \n[Path]\n\
             PathChanged={exe}\n\
             Unit={unit}-upgrade.service\n\
             \n[Install]\nWantedBy={wanted_by}\n",
            exe = specifiers(&exe_text),
        );
        let oneshot = format!(
            "{header}[Unit]\n\
             Description=Restart {unit}.service onto the newly installed bruh\n\
             \n[Service]\n\
             Type=oneshot\n\
             # Let the install settle, so one install causes one restart.\n\
             ExecStartPre={sleep} 2\n\
             # try-restart: a stopped service stays stopped.\n\
             ExecStart={systemctl} {}try-restart {unit}.service\n",
            scope.flag(),
        );
        [
            (dir.join(format!("{unit}-upgrade.path")), watcher),
            (dir.join(format!("{unit}-upgrade.service")), oneshot),
        ]
    });

    Ok(Plan {
        scope,
        unit: unit.clone(),
        sudo: scope == Scope::System && euid != 0,
        exe,
        socket,
        listen,
        service: (dir.join(format!("{unit}.service")), service),
        upgrade,
        account,
    })
}

/// A system unit must not run a file that someone other than its account or
/// root could replace.
fn check_owned(host: &dyn Host, exe: &Path, uid: u32) -> Result<()> {
    let mut path = Some(exe);
    while let Some(p) = path {
        let (owner, mode) = host
            .owner_mode(p)
            .with_context(|| format!("inspect {}", p.display()))?;
        if (owner != 0 && owner != uid) || mode & 0o022 != 0 {
            bail!(
                "{} can be changed by someone other than the service's account or root; \
                 a system unit will not run {}",
                p.display(),
                exe.display()
            );
        }
        path = p.parent();
    }
    Ok(())
}

fn captured_path(host: &dyn Host) -> String {
    let mut seen = Vec::<String>::new();
    for dir in host.env("PATH").unwrap_or_default().split(':') {
        if dir.starts_with('/') && host.is_dir(Path::new(dir)) && !seen.iter().any(|d| d == dir) {
            seen.push(dir.to_string());
        }
    }
    seen.join(":")
}

fn which(host: &dyn Host, name: &str) -> String {
    let path = host.env("PATH").unwrap_or_default();
    path.split(':')
        .filter(|d| d.starts_with('/'))
        .chain(["/usr/bin", "/bin"])
        .map(|dir| Path::new(dir).join(name))
        .find(|candidate| host.is_file(candidate))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| name.to_string())
}

fn is_tailscale(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && o[1] & 0xc0 == 64
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// systemd expands `%` specifiers in almost every setting.
fn specifiers(s: &str) -> String {
    s.replace('%', "%%")
}

/// One `ExecStart=` word: `%` and `$` doubled so they stay literal, quoted
/// when it would otherwise split or be read as a separator.
fn exec_arg(s: &str) -> String {
    let plain = !s.is_empty()
        && s != ";"
        && !s
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'));
    let escaped = s.replace('%', "%%").replace('$', "$$");
    if plain {
        escaped
    } else {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn env_assignment(name: &str, value: &str) -> String {
    let assignment = specifiers(&format!("{name}={value}"));
    if assignment
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        format!(
            "\"{}\"",
            assignment.replace('\\', "\\\\").replace('"', "\\\"")
        )
    } else {
        assignment
    }
}

fn shell_word(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

fn systemctl(scope: Scope, sudo: bool, words: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    if sudo {
        out.push("sudo".into());
    }
    out.push("systemctl".into());
    if scope == Scope::User {
        out.push("--user".into());
    }
    out.extend(words.iter().map(|w| w.to_string()));
    out
}

/// What a command printed and whether it succeeded.
#[derive(Debug, Clone, Default)]
pub(crate) struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// The machine, as install sees it.
pub(crate) trait Host {
    fn euid(&self) -> u32;
    fn env(&self, key: &str) -> Option<String>;
    /// Names of environment variables set for this process (values unread).
    fn env_names(&self) -> Vec<String>;
    fn cwd(&self) -> Result<PathBuf>;
    fn exe(&self) -> Result<PathBuf>;
    fn is_dir(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    fn owner_mode(&self, path: &Path) -> Option<(u32, u32)>;
    fn read(&self, path: &Path) -> Option<String>;
    /// Atomically replace `path`, mode 0644; through `sudo` when asked.
    fn write(&mut self, path: &Path, content: &str, sudo: bool) -> Result<()>;
    fn remove(&mut self, path: &Path, sudo: bool) -> Result<()>;
    fn run(&mut self, argv: &[String]) -> Result<Output>;
    /// Whether something accepts connections on this Unix socket.
    fn answers(&self, socket: &Path) -> bool;
    fn port_taken(&self, addr: SocketAddr) -> bool;
    fn sleep(&mut self, duration: Duration);
    fn say(&mut self, line: &str);
}

fn must(host: &mut dyn Host, argv: Vec<String>) -> Result<Output> {
    let out = host.run(&argv)?;
    if !out.ok {
        let detail = out.stderr.trim();
        let hint = if argv.iter().any(|a| a == "--user")
            && (detail.contains("bus") || detail.contains("XDG_RUNTIME_DIR"))
        {
            "\nThere is no systemd user manager in this session; use --system, or log in \
             normally (not su/sudo -u)."
        } else {
            ""
        };
        bail!("`{}` failed: {detail}{hint}", argv.join(" "));
    }
    Ok(out)
}

fn state(host: &mut dyn Host, scope: Scope, words: &[&str]) -> String {
    host.run(&systemctl(scope, false, words))
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default()
}

fn managed(content: &str) -> bool {
    content.starts_with(MARKER)
}

fn install(host: &mut dyn Host, args: &Args) -> Result<()> {
    let plan = plan(host, args)?;
    let scope = plan.scope;
    let unit = format!("{}.service", plan.unit);
    let path_unit = format!("{}-upgrade.path", plan.unit);
    let mut enable = vec!["enable", "--now", unit.as_str()];
    if plan.upgrade.is_some() {
        enable.push(&path_unit);
    }
    if args.dry_run {
        for (path, content) in plan.files() {
            host.say(&format!("# {}\n{content}", path.display()));
        }
        host.say(&format!(
            "$ {}",
            systemctl(scope, plan.sudo, &["daemon-reload"]).join(" ")
        ));
        host.say(&format!(
            "$ {}",
            systemctl(scope, plan.sudo, &enable).join(" ")
        ));
        return Ok(());
    }
    for (path, _) in plan.files() {
        if let Some(old) = host.read(path)
            && !managed(&old)
            && !args.force
        {
            bail!(
                "{} exists and was not written by bruh; move it away or pass --force",
                path.display()
            );
        }
    }
    let other = match scope {
        Scope::User => Scope::System,
        Scope::System => Scope::User,
    };
    if let Ok(dir) = unit_dir(host, other)
        && host.read(&dir.join(&unit)).is_some()
    {
        host.say(&format!(
            "note: a {} unit {unit} exists too; both would serve the same address",
            other.name()
        ));
    }
    let was_active = state(host, scope, &["is-active", &unit]) == "active";
    if !was_active {
        if host.answers(&plan.socket) {
            bail!(
                "another bruh daemon answers on {}; stop it first (a `bruh web`, `bruh daemon` \
                 or another unit)",
                plan.socket.display()
            );
        }
        if host.port_taken(plan.listen) {
            bail!(
                "{} is already in use; stop what listens there (`ss -ltnp`) or pass another --listen",
                plan.listen
            );
        }
    }
    let mut changed = false;
    for (path, content) in plan.files() {
        if host.read(path).as_deref() != Some(content.as_str()) {
            host.write(path, content, plan.sudo)?;
            changed = true;
        }
    }
    if plan.upgrade.is_none() {
        let dir = plan.service.0.parent().expect("unit dir").to_path_buf();
        let stale: Vec<PathBuf> = [path_unit.clone(), format!("{}-upgrade.service", plan.unit)]
            .iter()
            .map(|name| dir.join(name))
            .filter(|p| host.read(p).is_some_and(|c| managed(&c)))
            .collect();
        if !stale.is_empty() {
            let _ = host.run(&systemctl(
                scope,
                plan.sudo,
                &["disable", "--now", &path_unit],
            ));
            for path in stale {
                host.remove(&path, plan.sudo)?;
            }
            changed = true;
        }
    }
    must(host, systemctl(scope, plan.sudo, &["daemon-reload"]))?;
    must(host, systemctl(scope, plan.sudo, &enable))?;
    if was_active && changed {
        must(host, systemctl(scope, plan.sudo, &["restart", &unit]))?;
    }

    let mut linger_note = None;
    if scope == Scope::User {
        let linger = host
            .run(&argv(&[
                "loginctl",
                "show-user",
                &plan.account.name,
                "-p",
                "Linger",
                "--value",
            ]))
            .map(|o| o.stdout.trim().to_string())
            .unwrap_or_default();
        if linger != "yes" {
            if args.linger {
                must(
                    host,
                    argv(&["loginctl", "enable-linger", &plan.account.name]),
                )?;
            } else {
                linger_note = Some(
                    "off: it stops when you log out and starts at login, not boot \
                     (`loginctl enable-linger`, or reinstall with --linger)",
                );
            }
        }
    }

    verify(host, &plan, &unit)?;

    let journal = format!("journalctl {}-u {} -f", scope.flag(), plan.unit);
    let mut lines = vec![
        format!("{unit} ({}) installed, enabled and running", scope.name()),
        format!("  unit     {}", plan.service.0.display()),
        format!(
            "  browser  http://{}   key: {}",
            plan.listen,
            plan.account.home.join(".bruh/web-token").display()
        ),
        format!(
            "  attach   bruh --attach{}",
            option(&args.daemon, "--socket")
                .map(|_| format!(" --socket {}", plan.socket.display()))
                .unwrap_or_default()
        ),
        format!("  logs     {journal}"),
        match plan.upgrade {
            Some(_) => format!(
                "  upgrade  restarts on a new {} ({path_unit})",
                plan.exe.display()
            ),
            None => "  upgrade  not watched (--no-auto-restart)".into(),
        },
    ];
    if let Some(note) = linger_note {
        lines.push(format!("  linger   {note}"));
    }
    let secrets: Vec<String> = host
        .env_names()
        .into_iter()
        .filter(|n| n.ends_with("_API_KEY") || n.ends_with("_TOKEN"))
        .collect();
    if !secrets.is_empty() {
        lines.push(format!(
            "  env      not passed to the service: {}; put what it needs in {} (mode 0600)",
            secrets.join(", "),
            plan.account.home.join(".bruh/service.env").display()
        ));
    }
    let env_file = plan.account.home.join(".bruh/service.env");
    if let Some((_, mode)) = host.owner_mode(&env_file)
        && mode & 0o077 != 0
    {
        lines.push(format!(
            "  warning  {} is readable by others: chmod 600 it",
            env_file.display()
        ));
    }
    for line in lines {
        host.say(&line);
    }
    Ok(())
}

/// The daemon is up when it accepts connections on its socket and the unit is
/// still active a moment later (a failed HTTP bind exits right after the
/// socket bind). Another account's socket cannot be checked from here.
fn verify(host: &mut dyn Host, plan: &Plan, unit: &str) -> Result<()> {
    let scope = plan.scope;
    let checkable = plan.account.uid == host.euid();
    let mut waited = Duration::ZERO;
    let mut up = false;
    while waited < READY_WAIT {
        if !checkable || host.answers(&plan.socket) {
            host.sleep(Duration::from_secs(1));
            up = state(host, scope, &["is-active", unit]) == "active"
                && (!checkable || host.answers(&plan.socket));
            break;
        }
        host.sleep(POLL);
        waited += POLL;
    }
    if up {
        return Ok(());
    }
    let status = state(
        host,
        scope,
        &["status", "--no-pager", "--lines", "20", unit],
    );
    host.say(&status);
    bail!(
        "{unit} is installed but the daemon is not answering on {}; see `journalctl {}-u {}`",
        plan.socket.display(),
        scope.flag(),
        plan.unit
    )
}

fn uninstall(host: &mut dyn Host, args: &Args) -> Result<()> {
    let scope = args.scope.unwrap_or(Scope::User);
    let sudo = scope == Scope::System && host.euid() != 0;
    let dir = unit_dir(host, scope)?;
    let names = [
        format!("{}-upgrade.path", args.unit),
        format!("{}.service", args.unit),
        format!("{}-upgrade.service", args.unit),
    ];
    let mut removed = 0;
    for name in &names {
        let path = dir.join(name);
        match host.read(&path) {
            None => {}
            Some(content) if managed(&content) => {
                if !name.ends_with("-upgrade.service") {
                    let _ = host.run(&systemctl(scope, sudo, &["disable", "--now", name]));
                }
                host.remove(&path, sudo)?;
                removed += 1;
            }
            Some(_) => host.say(&format!("kept {}: bruh did not write it", path.display())),
        }
    }
    if removed == 0 {
        host.say(&format!(
            "no {}.service installed by bruh in the {} scope",
            args.unit,
            scope.name()
        ));
        return Ok(());
    }
    must(host, systemctl(scope, sudo, &["daemon-reload"]))?;
    host.say(&format!(
        "{}.service ({}) stopped and removed",
        args.unit,
        scope.name()
    ));
    let dropins = dir.join(format!("{}.service.d", args.unit));
    if host.is_dir(&dropins) {
        host.say(&format!("kept drop-ins in {}", dropins.display()));
    }
    host.say("kept ~/.bruh (sessions, configuration, web key, service.env)");
    Ok(())
}

fn status(host: &mut dyn Host, args: &Args) -> Result<()> {
    let scopes = match args.scope {
        Some(scope) => vec![scope],
        None => vec![Scope::User, Scope::System],
    };
    let unit = format!("{}.service", args.unit);
    let mut found = false;
    for scope in scopes {
        let path = unit_dir(host, scope)?.join(&unit);
        let Some(content) = host.read(&path) else {
            continue;
        };
        found = true;
        let enabled = state(host, scope, &["is-enabled", &unit]);
        let active = state(host, scope, &["is-active", &unit]);
        host.say(&format!("{unit} ({})", scope.name()));
        host.say(&format!("  unit     {}", path.display()));
        if !managed(&content) {
            host.say("  managed  no: bruh did not write it");
        }
        host.say(&format!("  state    {enabled}, {active}"));
        if let Some(command) = content.lines().find_map(|l| l.strip_prefix(INSTALLED_WITH)) {
            host.say(&format!("  install  {command}"));
        }
        let watcher = format!("{}-upgrade.path", args.unit);
        let upgrade = state(host, scope, &["is-active", &watcher]);
        host.say(&format!(
            "  upgrade  {}",
            if upgrade == "active" {
                format!("restarts when the binary is replaced ({watcher})")
            } else {
                "not watched".into()
            }
        ));
        host.say(&format!(
            "  logs     journalctl {}-u {} -f",
            scope.flag(),
            args.unit
        ));
        if scope == Scope::User
            && let Some(name) = host.env("USER")
        {
            let linger = host
                .run(&argv(&[
                    "loginctl",
                    "show-user",
                    &name,
                    "-p",
                    "Linger",
                    "--value",
                ]))
                .map(|o| o.stdout.trim().to_string())
                .unwrap_or_default();
            if linger != "yes" {
                host.say("  linger   off: stops at logout, starts at login");
            }
        }
    }
    if !found {
        host.say(&format!(
            "{unit} is not installed; see `bruh service install --help`"
        ));
    }
    Ok(())
}

/// `bruh service …`.
pub(crate) async fn run(args: impl Iterator<Item = OsString>) -> Result<()> {
    let args = args
        .map(|a| {
            a.into_string()
                .map_err(|_| anyhow::anyhow!("arguments must be UTF-8"))
        })
        .collect::<Result<Vec<_>>>()?;
    let Some(args) = parse(args)? else {
        print!("{USAGE}");
        return Ok(());
    };
    if !cfg!(target_os = "linux") {
        anyhow::bail!(
            "bruh service needs systemd, so it is Linux-only for now; run `bruh daemon` \
             yourself instead (launchd support: github.com/birdayz/bruh/issues/29)"
        );
    }
    tokio::task::spawn_blocking(move || {
        let mut host = System;
        match args.action {
            Action::Install => install(&mut host, &args),
            Action::Uninstall => uninstall(&mut host, &args),
            Action::Status => status(&mut host, &args),
        }
    })
    .await?
}

/// This machine.
struct System;

impl Host for System {
    fn euid(&self) -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }
    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
    fn env_names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::env::vars_os()
            .filter_map(|(k, _)| k.into_string().ok())
            .collect();
        // Stripped from the environment at startup (secrets.rs).
        if crate::secrets::web_token().is_ok() {
            names.push("BRUH_WEB_TOKEN".into());
        }
        names.sort();
        names.dedup();
        names
    }
    fn cwd(&self) -> Result<PathBuf> {
        Ok(std::env::current_dir()?)
    }
    fn exe(&self) -> Result<PathBuf> {
        Ok(std::env::current_exe()?)
    }
    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }
    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }
    fn owner_mode(&self, path: &Path) -> Option<(u32, u32)> {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).ok().map(|m| (m.uid(), m.mode()))
    }
    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn write(&mut self, path: &Path, content: &str, sudo: bool) -> Result<()> {
        let dir = path.parent().context("unit path has no directory")?;
        let name = path.file_name().context("unit path has no name")?;
        let staged = dir.join(format!(".{}.bruh-new", name.to_string_lossy()));
        if sudo {
            self.say(&format!("$ sudo tee {} && sudo mv …", staged.display()));
            let mut child = std::process::Command::new("sudo")
                .arg("tee")
                .arg(&staged)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .context("run sudo")?;
            std::io::Write::write_all(
                child.stdin.as_mut().expect("piped stdin"),
                content.as_bytes(),
            )?;
            drop(child.stdin.take());
            if !child.wait()?.success() {
                bail!("sudo tee {} failed", staged.display());
            }
            let mut mv = vec!["sudo".to_string(), "mv".into(), "-f".into()];
            mv.push(staged.display().to_string());
            mv.push(path.display().to_string());
            must(self, mv)?;
            return Ok(());
        }
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        std::fs::write(&staged, content).with_context(|| format!("write {}", staged.display()))?;
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(&staged, path).with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }
    fn remove(&mut self, path: &Path, sudo: bool) -> Result<()> {
        if sudo {
            must(
                self,
                vec![
                    "sudo".into(),
                    "rm".into(),
                    "-f".into(),
                    path.display().to_string(),
                ],
            )?;
            return Ok(());
        }
        std::fs::remove_file(path).with_context(|| format!("remove {}", path.display()))
    }
    fn run(&mut self, argv: &[String]) -> Result<Output> {
        if argv.first().is_some_and(|a| a == "sudo") {
            self.say(&format!("$ {}", argv.join(" ")));
        }
        let out = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(std::process::Stdio::inherit())
            .output()
            .with_context(|| format!("run {}", argv[0]))?;
        Ok(Output {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
    fn answers(&self, socket: &Path) -> bool {
        std::os::unix::net::UnixStream::connect(socket).is_ok()
    }
    fn port_taken(&self, addr: SocketAddr) -> bool {
        matches!(
            std::net::TcpListener::bind(addr),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse
        )
    }
    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
    fn say(&mut self, line: &str) {
        println!("{line}");
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
