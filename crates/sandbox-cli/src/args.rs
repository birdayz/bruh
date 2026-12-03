//! The command line. Parsing only; [`crate::run`] executes it.

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "bruh sandbox",
    version,
    about = "Drive a bruh-sandbox-hostd host and its sandboxes",
    after_help = "Through a host, exec/shell/cp/mkdir/guest/port-forward/mount name a sandbox by ID \
                  or name. With --guest they talk to that guest socket directly and take no \
                  sandbox: `bruh sandbox --guest /run/bruh/guest.sock exec ls -l`, \
                  `cp file :/workspace/file`, `mount :/workspace ~/mnt`. umount \
                  needs neither."
)]
pub struct Cli {
    /// The host: its socket (a path or unix:///path), or ssh://[user@]host[:port]
    /// to reach one on another machine through `bruh sandbox dial-stdio` there.
    #[arg(
        long,
        global = true,
        env = "BRUH_SANDBOX_HOST",
        default_value = bruh_sandbox_api::HOST_SOCKET,
        value_name = "ENDPOINT"
    )]
    pub host: String,

    /// For ssh:// hosts: the program run on the remote machine (followed by
    /// `dial-stdio`), when bruh sandbox is not on the SSH user's PATH there.
    #[arg(
        long,
        global = true,
        env = "BRUH_SANDBOX_REMOTE_COMMAND",
        default_value = bruh_sandbox_api::client::DEFAULT_REMOTE_COMMAND,
        value_name = "COMMAND"
    )]
    pub remote_command: String,

    /// Talk to a guest socket directly instead of a host. Only exec, shell, cp,
    /// mkdir, guest, port-forward and mount work then (and umount, which needs
    /// neither).
    #[arg(long, global = true, value_name = "SOCKET")]
    pub guest: Option<String>,

    /// Print the API's JSON messages instead of text.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// The host's identity, versions, capabilities and capacity.
    Host {
        /// Also run the full readiness probe (slow).
        #[arg(long)]
        check: bool,
    },
    /// Live resource, cgroup, VMM and (for one sandbox) guest process view.
    Top(Top),
    /// The guest daemon's version, active calls and drain fence.
    Guest {
        /// The sandbox (ID or name); omitted with --guest.
        sandbox: Option<String>,
    },
    /// Create and start a sandbox, and print it.
    Create(Create),
    /// List sandboxes.
    #[command(alias = "ls")]
    List {
        /// Only sandboxes carrying this label; repeatable.
        #[arg(long = "label", value_name = "K=V", value_parser = key_value)]
        labels: Vec<(String, String)>,
        /// Include deleted sandboxes.
        #[arg(long)]
        all: bool,
    },
    /// Show one sandbox.
    Get { sandbox: String },
    /// Delete a sandbox; its named snapshots are kept.
    #[command(alias = "rm")]
    Delete { sandbox: String },
    /// Freeze a running sandbox, keeping its memory.
    Pause(Lifecycle),
    /// Thaw a paused sandbox, or cold-start a suspended one.
    Start(Lifecycle),
    /// Stop a sandbox and seal its filesystem into a checkpoint.
    Suspend(Suspend),
    /// Run a command in a sandbox and exit with its exit code.
    Exec(Exec),
    /// An interactive login shell: exec -it bash -l.
    Shell {
        /// The sandbox (ID or name); omitted with --guest.
        sandbox: Option<String>,
        /// Working directory inside the sandbox.
        #[arg(long, value_name = "DIR")]
        cwd: Option<String>,
        /// Extra environment; repeatable.
        #[arg(long = "env", short = 'e', value_name = "K=V", value_parser = key_value)]
        env: Vec<(String, String)>,
    },
    /// Copy a file: SB:/path on either side, - for stdin or stdout.
    Cp {
        source: String,
        destination: String,
        /// Create missing parent directories of a sandbox destination.
        #[arg(long, short = 'p')]
        parents: bool,
    },
    /// Create a directory in a sandbox.
    Mkdir {
        /// [SB] PATH: the sandbox is omitted with --guest.
        #[arg(num_args = 1..=2, required = true, value_names = ["SB", "PATH"])]
        args: Vec<String>,
        /// Create missing parents; an existing directory is then not an error.
        #[arg(long, short = 'p')]
        parents: bool,
    },
    /// Named filesystem snapshots of sandboxes (of running ones too, where the
    /// host offers live snapshots).
    #[command(subcommand)]
    Snapshot(SnapshotCommand),
    /// Recorded outcomes of mutations.
    #[command(subcommand)]
    Operation(OperationCommand),
    /// Relay stdin and stdout to this machine's host socket (--host, a path);
    /// what ssh:// clients run on the host machine.
    DialStdio,
    /// Forward local TCP ports to ports inside a sandbox until Ctrl-C.
    PortForward {
        /// SB [ADDR:]LOCAL:REMOTE...: the sandbox (ID or name; omitted with
        /// --guest), then ports. Listen on ADDR (default 127.0.0.1) port LOCAL
        /// (0: pick one, printed) and connect to REMOTE on the sandbox's
        /// loopback.
        #[arg(required = true, value_name = "SB] [[ADDR:]LOCAL:REMOTE")]
        args: Vec<String>,
    },
    /// Mount a sandbox directory here with sshfs (read-only unless
    /// --read-write). Needs sshfs here and an SFTP server in the image.
    Mount {
        /// SB[:PATH]; PATH defaults to /workspace. With --guest: [:PATH].
        #[arg(value_name = "SB[:PATH]")]
        source: String,
        mountpoint: std::path::PathBuf,
        /// Allow writes.
        #[arg(long)]
        read_write: bool,
        /// Return once mounted, leaving the bridge running in the background;
        /// end it with `bruh sandbox umount`.
        #[arg(long)]
        background: bool,
    },
    /// Unmount a `bruh sandbox mount`.
    Umount { mountpoint: std::path::PathBuf },
}

#[derive(Debug, Args)]
pub struct Top {
    /// A sandbox ID or name for a detailed host + guest view; omitted for all
    /// sandboxes on the host.
    #[arg(value_name = "SB")]
    pub sandbox: Option<String>,
    /// Collect one sample and exit (default when not on a terminal or with
    /// --json).
    #[arg(long, short = '1')]
    pub once: bool,
    /// Refresh interval when streaming on a terminal.
    #[arg(long, default_value = "2s", value_name = "DUR", value_parser = duration)]
    pub interval: Duration,
}

#[derive(Debug, Args)]
pub struct Create {
    /// Required, immutable name, unique among live sandboxes on the host:
    /// lowercase letters, digits and '-', starting with a letter.
    #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub name: String,
    /// Choose the sandbox UUID for reservation/retry; omitted: the host generates it.
    #[arg(long, value_name = "UUID")]
    pub id: Option<String>,
    /// An OCI image reference; pin by digest to avoid a registry lookup.
    #[arg(long, value_name = "REF")]
    pub image: Option<String>,
    /// The image platform, e.g. linux/amd64.
    #[arg(long)]
    pub platform: Option<String>,
    /// CPU burst limit in millis: 1000 = one CPU.
    #[arg(long, value_name = "MILLIS")]
    pub cpu: Option<u32>,
    /// CPU admission baseline in millis (1000 = one CPU), positive and no
    /// greater than --cpu. Omitted: defaults to the effective CPU limit;
    /// memory-snapshot clones inherit the source baseline instead.
    /// Requires the host's resource_requests capability (an active pool).
    #[arg(long, value_name = "MILLIS", value_parser = clap::value_parser!(u32).range(1..))]
    pub cpu_request: Option<u32>,
    /// Memory hard limit: bytes, or with a K/M/G/T suffix (powers of 1024).
    #[arg(long, value_name = "BYTES", value_parser = bytes)]
    pub memory: Option<u64>,
    /// Firecracker root disk capacity: bytes or K/M/G/T. At least 1 GiB,
    /// 4 KiB aligned. Requires advertised disk_size support. Omitted: host
    /// default for images, source capacity for snapshots. Filesystem clones
    /// may grow, never shrink; memory clones must retain the source capacity.
    /// Sparse capacity is not preallocated space. Frozen on creation retries.
    #[arg(long, value_name = "BYTES", value_parser = bytes)]
    pub disk: Option<u64>,
    /// Memory admission baseline: bytes or K/M/G/T, positive and no greater
    /// than --memory. Omitted: defaults to the effective memory limit;
    /// memory-snapshot clones inherit the source baseline instead.
    /// Requires the host's resource_requests capability (an active pool).
    #[arg(long, value_name = "BYTES", value_parser = request_bytes)]
    pub memory_request: Option<u64>,
    /// Process limit.
    #[arg(long, value_name = "N")]
    pub pids: Option<u32>,
    /// Start from this snapshot's filesystem.
    #[arg(long, value_name = "SNAPSHOT")]
    pub from_snapshot: Option<String>,
    /// Network: none (loopback only, the default) or full (outbound IPv4,
    /// where the host offers it).
    #[arg(long, value_enum, value_name = "MODE")]
    pub network: Option<Network>,
    /// Run a Docker engine inside the sandbox (DOCKER_HOST is set for
    /// commands). The host rejects it without --network full, or when it
    /// does not offer Docker (see `host`).
    #[arg(long)]
    pub docker: bool,
    /// Docker store at /var/lib/docker: 0 or omitted keeps it on the root
    /// filesystem, persisted across cold starts and snapshotted (crash-consistent).
    /// Nonzero opts into an ephemeral tmpfs of this size: at least 64 MiB, at
    /// most sandbox RAM, counted against RAM and excluded from snapshots.
    /// Needs --docker.
    #[arg(long, value_name = "BYTES", value_parser = bytes, requires = "docker")]
    pub docker_storage: Option<u64>,
    /// The runtime, where the host offers it (see `host`): gvisor (light,
    /// fast to start) or firecracker (a microVM with its own Linux kernel:
    /// Kubernetes, kernel features, heavy builds). Omitted: the host's
    /// default.
    #[arg(long, value_enum, value_name = "RUNTIME")]
    pub runtime: Option<Runtime>,
    /// A label; repeatable.
    #[arg(long = "label", value_name = "K=V", value_parser = key_value)]
    pub labels: Vec<(String, String)>,
    /// Only reserve: resolve the image and pin the ID and name, provisioning
    /// nothing.
    #[arg(long)]
    pub reserve_only: bool,
}

impl Create {
    pub(crate) fn validate_resource_requests(&self) -> Result<(), String> {
        if let Some(disk) = self.disk {
            if !(1 << 30..=i64::MAX as u64).contains(&disk) || !disk.is_multiple_of(4096) {
                return Err(
                    "--disk must be at least 1 GiB, 4 KiB aligned, and fit a signed 64-bit size"
                        .into(),
                );
            }
            if self.runtime == Some(Runtime::Gvisor) {
                return Err("--disk requires runtime firecracker; gvisor does not enforce a root disk quota".into());
            }
        }
        if let Some(request) = self.cpu_request {
            if request == 0 {
                return Err("--cpu-request must be positive".into());
            }
            if let Some(limit) = self.cpu.filter(|limit| *limit != 0)
                && request > limit
            {
                return Err(format!("--cpu-request {request} exceeds --cpu {limit}"));
            }
        }
        if let Some(request) = self.memory_request {
            if request == 0 {
                return Err("--memory-request must be positive".into());
            }
            if let Some(limit) = self.memory.filter(|limit| *limit != 0)
                && request > limit
            {
                return Err(format!(
                    "--memory-request {request} exceeds --memory {limit}"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Network {
    None,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Runtime {
    Gvisor,
    Firecracker,
}

#[derive(Debug, Args)]
pub struct Lifecycle {
    pub sandbox: String,
    /// The operation ID (a UUID) that makes a retry safe; generated when
    /// absent.
    #[arg(long, value_name = "UUID")]
    pub request_id: Option<String>,
    /// Fail unless the sandbox is at this revision.
    #[arg(long, value_name = "N")]
    pub expected_revision: Option<u64>,
}

#[derive(Debug, Args)]
pub struct Suspend {
    #[command(flatten)]
    pub lifecycle: Lifecycle,
    /// Also save memory, so processes resume where they were (where the
    /// sandbox's runtime can: firecracker). Snapshots of it clone warm.
    #[arg(long)]
    pub memory: bool,
}

#[derive(Debug, Args)]
#[command(
    trailing_var_arg = true,
    after_help = "For shell syntax over SSH, run the client locally (also from fish):\n  \
                  bruh sandbox --host 'ssh://user@host' exec dev --shell 'printf \"%s\\n\" \"$HOME\"; pwd'\n\
                  Single-quote the whole shell command so variables, substitutions, pipes and \
                  redirects are evaluated only inside the sandbox."
)]
pub struct Exec {
    /// Stream stdin to the process.
    #[arg(short, long)]
    pub interactive: bool,
    /// Allocate a pseudo-terminal sized like the local one.
    #[arg(short, long)]
    pub tty: bool,
    /// Working directory inside the sandbox.
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,
    /// Extra environment; repeatable.
    #[arg(long = "env", short = 'e', value_name = "K=V", value_parser = key_value)]
    pub env: Vec<(String, String)>,
    /// Kill the process after this long: 30s, 5m, 1h, 500ms; plain numbers are
    /// seconds.
    #[arg(long, value_name = "DUR", value_parser = duration)]
    pub timeout: Option<Duration>,
    /// Run one command string with bash -c inside the sandbox instead of an argv.
    /// Single-quote it in your local shell to prevent local expansion.
    #[arg(long, value_name = "CMD")]
    pub shell: Option<String>,
    /// The sandbox (ID or name); omitted with --guest.
    #[arg(value_name = "SB")]
    pub sandbox: Option<String>,
    /// The command and its arguments; options go before it.
    #[arg(allow_hyphen_values = true, value_name = "CMD")]
    pub command: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum SnapshotCommand {
    /// Snapshot a sandbox's filesystem under a name. A running or paused
    /// sandbox keeps running (a freeze of milliseconds) where the host offers
    /// live snapshots; memory, processes and an explicit tmpfs Docker store are
    /// not kept. The default root-filesystem Docker store is included
    /// (crash-consistent).
    Create {
        sandbox: String,
        name: String,
    },
    #[command(alias = "ls")]
    List,
    Get {
        snapshot: String,
    },
    #[command(alias = "rm")]
    Delete {
        snapshot: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum OperationCommand {
    /// An operation by its ID or request_id.
    Get { id: String },
}

pub fn key_value(arg: &str) -> Result<(String, String), String> {
    let (key, value) = arg
        .split_once('=')
        .ok_or_else(|| format!("expected K=V, got {arg:?}"))?;
    if key.is_empty() {
        return Err(format!("empty key in {arg:?}"));
    }
    Ok((key.into(), value.into()))
}

impl Cli {
    /// Parse a command line, given with the program name, as the binary does.
    /// See [`guest_exec_argv`].
    pub fn parse_args<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString>,
    {
        let cli =
            Self::try_parse_from(guest_exec_argv(args.into_iter().map(Into::into).collect()))?;
        if let Command::Create(create) = &cli.command {
            create.validate_resource_requests().map_err(|error| {
                clap::Error::raw(clap::error::ErrorKind::ValueValidation, error)
            })?;
        }
        Ok(cli)
    }
}

/// Options taking a separate value, global ones and exec's.
const VALUE_OPTIONS: [&str; 7] = [
    "--host",
    "--guest",
    "--remote-command",
    "--cwd",
    "--env",
    "--timeout",
    "--shell",
];

/// With `--guest`, `exec` takes no sandbox, so its first positional word is
/// the command. Clap would still read options after that word as exec's own
/// (`exec grep -i x` would run `grep x` with `-i` for exec), so a `--` is
/// put before it: everything from the command on belongs to the command, as
/// it does after the sandbox through a host. An explicit `--` is left alone.
pub fn guest_exec_argv(mut args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let text = |i: usize, args: &[std::ffi::OsString]| args[i].to_str().map(str::to_string);
    let mut guest = false;
    let mut in_exec = false;
    let mut i = 1;
    while i < args.len() {
        let Some(arg) = text(i, &args) else {
            // Not UTF-8: a positional word.
            if in_exec && guest {
                args.insert(i, "--".into());
            }
            return args;
        };
        if arg == "--" {
            return args;
        }
        if arg == "--guest" || arg.starts_with("--guest=") {
            guest = true;
        }
        if VALUE_OPTIONS.contains(&arg.as_str()) {
            i += 2;
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.is_empty()
        {
            // `-e K=V` and `-ie K=V` take the next word; in `-eK=V` (whose
            // value may end in `e` too) the first `e` takes the rest, as clap
            // does.
            i += if in_exec && cluster.find('e') == Some(cluster.len() - 1) {
                2
            } else {
                1
            };
            continue;
        }
        if !in_exec {
            if arg != "exec" {
                return args;
            }
            in_exec = true;
            i += 1;
            continue;
        }
        // The first positional word after `exec`.
        if guest {
            args.insert(i, "--".into());
        }
        return args;
    }
    args
}

/// Bytes, or a number with a K/M/G/T suffix (optionally followed by `i`
/// and/or `B`), in powers of 1024: `512M`, `4G`, `4GiB`.
pub fn bytes(value: &str) -> Result<u64, String> {
    let text = value.trim();
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let number: u64 = number
        .parse()
        .map_err(|_| format!("expected a size like 512M or 4G, got {value:?}"))?;
    let unit = unit.to_ascii_lowercase();
    let unit = unit.strip_suffix('b').unwrap_or(&unit);
    let unit = unit.strip_suffix('i').unwrap_or(unit);
    let shift = match unit {
        "" => 0,
        "k" => 10,
        "m" => 20,
        "g" => 30,
        "t" => 40,
        _ => return Err(format!("unknown size unit in {value:?}; use K, M, G or T")),
    };
    number
        .checked_mul(1u64 << shift)
        .ok_or_else(|| format!("{value:?} is too large"))
}

fn request_bytes(value: &str) -> Result<u64, String> {
    let bytes = bytes(value)?;
    if bytes == 0 {
        return Err("memory request must be positive".into());
    }
    Ok(bytes)
}

/// `500ms`, `30s`, `5m`, `1h`, or plain seconds.
pub fn duration(value: &str) -> Result<Duration, String> {
    let text = value.trim();
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let number: u64 = number
        .parse()
        .map_err(|_| format!("expected a duration like 30s or 5m, got {value:?}"))?;
    let millis = match unit {
        "ms" => Some(number),
        "" | "s" => number.checked_mul(1000),
        "m" => number.checked_mul(60_000),
        "h" => number.checked_mul(3_600_000),
        _ => {
            return Err(format!(
                "unknown duration unit in {value:?}; use ms, s, m or h"
            ));
        }
    };
    millis
        .map(Duration::from_millis)
        .ok_or_else(|| format!("{value:?} is too long"))
}

/// One `port-forward` spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    pub address: String,
    pub local: u16,
    pub remote: u16,
}

/// `[ADDR:]LOCAL:REMOTE`; ADDR may be a bracketed IPv6 address.
pub fn forward_spec(value: &str) -> Result<Forward, String> {
    let bad = || format!("expected [ADDR:]LOCAL:REMOTE, got {value:?}");
    let (rest, remote) = value.rsplit_once(':').ok_or_else(bad)?;
    let (address, local) = match rest.rsplit_once(':') {
        Some((address, local)) if !local.ends_with(']') => (address, local),
        _ => ("127.0.0.1", rest),
    };
    let address = address
        .strip_prefix('[')
        .and_then(|a| a.strip_suffix(']'))
        .unwrap_or(address);
    if address.is_empty() {
        return Err(bad());
    }
    let local: u16 = local.parse().map_err(|_| bad())?;
    let remote: u16 = remote.parse().map_err(|_| bad())?;
    if remote == 0 {
        return Err(format!("remote port 0 in {value:?}"));
    }
    Ok(Forward {
        address: address.into(),
        local,
        remote,
    })
}
