# RFC 0030 — `bruh service`: run the daemon as a systemd unit

**Status:** implemented; the design of record is
[daemon: Running as a service](../specs/daemon.md#running-as-a-service). Covers
the "Service management and upgrades" item in [TODO](../TODO.md), apart from
`bruh daemon --drain`. The implementation settled these points differently from
the text below:

- **Readiness:** "the daemon answers" means its socket accepts connections and
  the unit is still active a second later, not a `GetAccount` call.
- **Option order:** options are written as given (paths made absolute), not in
  a fixed order.
- **`sudo` and root:** running as root (including under `sudo`) requires
  `--uid`, rather than taking `$SUDO_USER`.
- **Busy port or socket:** the refusal names the socket or port and suggests
  `ss -ltnp`; it does not name the process.
- **`status`:** it shows the recorded install command, but does not detect
  that a newer template would render a different file.

## Problem

Keeping bruh running means writing a unit by hand. A hand-written
`bruh-web.service` with a `bruh-web-restart.{path,service}` pair encodes
lessons that every user has to learn again:

- A user unit gets no login shell, so `PATH` (and with it the `bash` tool's
  `cargo`, `uv`, `node`) has to be copied in by hand.
- The user manager stops at logout and does not start at boot without linger.
- A user unit cannot order itself after a system unit such as `tailscaled`.
  A Tailscale bind therefore fails until the address exists, so the unit needs
  an unlimited retry loop.
- `just install` replaces the binary, but nothing moves the service onto it.
- API keys end up in `Environment=`, which `systemctl show` prints to anyone.
- systemd's default `KillMode=control-group` signals every tool process at
  once, ahead of bruh's own ordered teardown ([lifecycle](../specs/lifecycle.md)).

## Proposal

One command writes the unit, enables and starts it, and checks that the daemon
answers:

```
bruh service install   [--user | --system] [--unit NAME] [--uid USER]
                       [--linger] [--no-auto-restart] [--dry-run] [--force]
                       [daemon options]
bruh service uninstall [--user | --system] [--unit NAME]
bruh service status    [--user | --system] [--unit NAME]
```

### Names

- **`service`, not `systemd`.** `<tool> service install|uninstall` is an
  established pattern (cloudflared, ngrok, netbird). It names what the user
  wants rather than the mechanism, so launchd could later use the same verbs.
- **Flags come from systemd.** `--user` and `--system` mean what they mean
  for `systemctl`. `--unit` and `--uid` mean what they mean for
  `systemd-run`.
- **The default scope is `--user`.** This is the one deliberate departure from
  `systemctl`, which defaults to `--system` because it is an admin tool. bruh
  is a per-user agent: a user unit needs no root and behaves like running
  `bruh web` yourself. `--system` is opt-in and means the same as in systemd.
- **The unit is `bruh.service`**, so `systemctl --user restart bruh` and
  `journalctl --user -u bruh` are the shortest forms. A second instance uses
  `--unit bruh-lab`, which gives `bruh-lab.service`.

### What it runs

`bruh daemon --web` ([daemon](../specs/daemon.md)), plus the daemon options
given to `install`. `bruh daemon` is used rather than `bruh web` because it
requires the socket, so `bruh --attach` reaches the service and a socket
failure is visible.

- With no options, the result is the browser on `127.0.0.1:7777` and the
  socket.
- The options are the ones `bruh daemon` accepts: `--listen`, `--cwd`,
  `--allow-host`, `--socket`, `-p/-m/--effort`, `--storage`, the browser
  flags, `--only`, the skills and context flags, and `--no-secrets`.
- They are parsed by the same parser, so a typo fails at install time, not at
  boot.
- Relative paths are made absolute, and `--cwd` defaults to the current
  directory, as `bruh web` does.
- The options are written in a fixed order, so the unit file is reproducible.

Install is declarative: the unit gets exactly the options passed now. To keep
earlier options, pass them again. `status` prints the `bruh service install …`
command that reproduces the installed unit.

For a host reachable over Tailscale:

```sh
bruh service install --listen 100.64.0.10:7777 --cwd ~/bruh-web \
    --allow-host myhost:7777 --allow-host myhost.example.ts.net:7777
```

### The user unit

`~/.config/systemd/user/bruh.service` (honouring `$XDG_CONFIG_HOME`):

```ini
# Managed by `bruh service install`; reinstalling rewrites this file.
# Customize with `systemctl --user edit bruh`: drop-ins are never touched.
[Unit]
Description=bruh daemon (http://100.64.0.10:7777)
StartLimitIntervalSec=0

[Service]
Type=exec
ExecStart=/home/alice/bin/bruh daemon --web --listen 100.64.0.10:7777 --cwd /home/alice/bruh-web --allow-host myhost:7777 --allow-host myhost.example.ts.net:7777
WorkingDirectory=/home/alice/bruh-web
Environment=PATH=/home/alice/bin:/home/alice/.local/bin:/usr/local/bin:/usr/bin
EnvironmentFile=-%h/.bruh/service.env
Restart=on-failure
RestartSec=5
KillMode=mixed
TimeoutStopSec=30
LimitNOFILE=65536

[Install]
WantedBy=default.target
```

The settings that differ from a typical unit:

- **`ExecStart`** uses the running binary's absolute path (`current_exe`).
  Install warns when that path is inside a Cargo `target/` directory.
- **Quoting.** Arguments use systemd's command-line quoting. `%` is written as
  `%%` and `$` as `$$`, here and in `Environment=`, so a path containing
  them stays literal.
- **`PATH`** is captured from the shell that runs install. Only absolute,
  existing directories are kept, without duplicates. Nothing else from the shell
  environment is copied.
- **Secrets** go in `~/.bruh/service.env`. The file is optional and never
  written by bruh; it should be `0600`. If install sees provider credentials
  set in the shell, such as `*_API_KEY` or `BRUH_WEB_TOKEN`, it names them
  and points to that file. It never copies values into the unit.
- **`Restart=on-failure` with `StartLimitIntervalSec=0`.** The daemon exits 0
  only after a signal, so this restarts crashes and failed binds (Tailscale not
  up yet) without limit, while `systemctl stop` still stops it.
- **`KillMode=mixed`.** `SIGTERM` goes to bruh alone, and bruh runs its
  bounded teardown (a 15 s watchdog). systemd's `SIGKILL` to the whole cgroup
  at `TimeoutStopSec` is only the backstop.
- **`LimitNOFILE`.** Tools, MCP servers and browsers easily exceed the default
  soft limit of 1024.
- **No sandboxing directives** (`ProtectHome`, `ProtectSystem`,
  `NoNewPrivileges`, …). The agent's job is to act with the user's authority,
  and those directives would break `sudo`, Docker and writes under `$HOME`.

**Linger.** If `loginctl show-user` reports `Linger=no`, install says that
bruh stops at logout and does not start at boot, and gives the command that
fixes it. `--linger` runs `loginctl enable-linger` itself. polkit lets an
active user do this without root.

### Upgrades

Unless `--no-auto-restart` is passed, install also writes
`bruh-upgrade.path` and `bruh-upgrade.service`. They generalize the
hand-written pair:

- The `.path` unit sets `PathChanged=` to the `ExecStart` binary.
- The oneshot service waits 2 s so one install causes one restart, then runs
  `systemctl try-restart bruh.service`. `try-restart` leaves a stopped
  service stopped.

Today a restart cancels running turns. Journals survive and conversations
resume when reopened. Once `bruh daemon --drain` exists (TODO), the oneshot
calls it first and the restart waits for idle.

### `--system`

`/etc/systemd/system/bruh.service` differs from the user unit as follows:

- **`User=`/`Group=`** are set to the user running install. Under `sudo`,
  that is `$SUDO_USER`; `--uid` overrides it.
  - Running as root requires an explicit `--uid root`.
  - Install refuses when the binary, or any directory above it, is writable by
    someone other than that user or root. Otherwise it would be an easy
    privilege escalation.
- **`WantedBy=multi-user.target`.** Linger is not involved.
- **Ordering.** For a non-loopback `--listen`, install adds
  `After=network-online.target` and `Wants=network-online.target`. For an
  address in Tailscale's range (100.64.0.0/10, fd7a:115c:a1e0::/48) it also adds
  `After=tailscaled.service`. This ordering is the main reason to choose
  `--system`. `After=` alone pulls nothing in. The retry loop stays.
- **Run it as yourself.** bruh prints each privileged step, then runs it through
  `sudo` (or directly when already root). `sudo bruh …` usually fails anyway,
  because `~/bin` is not in `secure_path`, and it would capture root's
  `PATH`.
- **The socket.** systemd sets `HOME`, `USER` and `SHELL` from `User=`, but
  not `XDG_RUNTIME_DIR`. The daemon therefore binds the existing fallback,
  `~/.bruh/run/daemon.sock`. One spec change in [daemon](../specs/daemon.md)
  is needed: when `--socket` is not given and nothing answers at
  `$XDG_RUNTIME_DIR/bruh/daemon.sock`, the attach client tries
  `~/.bruh/run/daemon.sock`. Without that, `bruh --attach` cannot find a
  system-scope daemon.

### Install, step by step

1. **Parse and render.** Parse the options and render the units. With
   `--dry-run`, print the files and the commands, then stop.
2. **Check before changing anything.**
   - Refuse to overwrite a unit that lacks the `Managed by` header, unless
     `--force` is given.
   - Warn if the other scope already has a unit of the same name.
   - Refuse if another daemon already answers on the socket, or if the
     `--listen` port is taken. Name the process, taken from `SO_PEERCRED` or
     `ss`, for example a hand-written `bruh-web.service`.
3. **Write the files.** Write them atomically (temp file, then rename), then run
   `systemctl [--user] daemon-reload` and `enable --now` for the service and
   the `.path` unit. Starting by default means install is `enable --now`, not
   `enable`. If a reinstall changed the file, `try-restart`.
4. **Check that it runs.** Wait up to 10 s for `GetAccount` to answer on the
   socket, the same call `--attach` makes.
   - On success, print:

     ```
     bruh.service (user) installed, enabled and running
       browser  http://100.64.0.10:7777   key: ~/.bruh/web-token
       attach   bruh --attach
       logs     journalctl --user -u bruh -f
       upgrade  restarts on a new /home/alice/bin/bruh (bruh-upgrade.path)
     ```

   - On failure, print the unit state and the last journal lines, and exit
     non-zero. The unit stays installed so it can be inspected.

`uninstall` does the following:

- runs `disable --now` on the service and the `.path` unit;
- removes only the files that carry the header, then runs `daemon-reload`;
- leaves `bruh.service.d/` drop-ins, `~/.bruh` and `service.env` in place,
  and says so.

`status` shows, for each scope that has the unit:

- the unit path, whether bruh manages it, and the enabled/active state;
- the URL, the linger state, and whether the `.path` unit is armed;
- whether this binary would render a different file. That happens after an
  upgrade changes the template, and the fix is to run the printed install
  command again.

### Where it lives

All of this goes in `crates/cli/src/service.rs`. Nothing goes in core: a unit
file is a frontend's business, and core never assumes a host init system.

- **Rendering** is a pure function from options to files. Golden tests cover
  both scopes, quoting and `%`/`$` escaping, Tailscale ordering, and
  `--no-auto-restart`.
- **`systemctl`, `loginctl` and `sudo`** go through a small runner trait.
  Tests use a fake runner that records the steps, so they need no real systemd
  and no network.
- **Daemon and web are unchanged** apart from the attach socket fallback above.

## Alternatives

- **Static unit files in `dist/` plus docs**, as `bruh-sandbox-hostd` ships.
  They cannot know the user, `PATH`, binary path or options, so users still
  hand-edit them, which is the problem being solved.
- **`systemd-run --user --unit bruh …`.** A transient unit does not survive a
  reboot and cannot be enabled.
- **`bruh daemon --install`.** This mixes running and installing, and
  `uninstall` and `status` have no natural home.
- **`bruh systemd install`.** This is the user's original suggestion. It names
  the mechanism, and a second init system would need a second command. The
  flags stay systemd's either way.

## Open questions

1. **Default to the browser on loopback, or socket-only like plain
   `bruh daemon`?** This proposal picks the browser, because that is why
   people want a long-running bruh.
2. **Should auto-restart on upgrade be on by default before `--drain`
   exists?** It interrupts running turns. This proposal says yes, because this
   repository's own workflow already expects that reconnect.
3. **Linger: a `--linger` flag, or a prompt on a terminal?**
4. **Bind Tailscale addresses with `IP_FREEBIND`.** The daemon could bind an
   address that does not exist yet. That would remove the retry loop and the
   ordering problem in both scopes. It is a separate change.
5. **Later work:** socket activation (`bruh --attach` starting the daemon on
   demand) and `Type=notify` with `READY=1` once both listeners are bound.
