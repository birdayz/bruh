use std::collections::{BTreeMap, HashMap};

use super::*;

/// A machine in memory: files, environment, and a log of every command.
#[derive(Default)]
struct Fake {
    euid: u32,
    env: HashMap<String, String>,
    cwd: PathBuf,
    exe: PathBuf,
    dirs: Vec<PathBuf>,
    files: BTreeMap<PathBuf, String>,
    /// `(uid, mode)` per path for ownership checks; absent means root, 0755.
    owners: HashMap<PathBuf, (u32, u32)>,
    commands: Vec<String>,
    sudo_writes: Vec<PathBuf>,
    active: bool,
    /// Set once `enable --now` ran.
    started: bool,
    linger: bool,
    answering: bool,
    port_taken: bool,
    said: Vec<String>,
}

impl Fake {
    fn new() -> Self {
        let mut fake = Fake {
            euid: 1000,
            cwd: "/home/u/work".into(),
            exe: "/home/u/bin/bruh".into(),
            dirs: vec!["/home/u/bin".into(), "/usr/bin".into()],
            ..Default::default()
        };
        for (k, v) in [
            ("HOME", "/home/u"),
            ("USER", "u"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("PATH", "/home/u/bin:relative:/missing:/usr/bin:/home/u/bin"),
        ] {
            fake.env.insert(k.into(), v.into());
        }
        fake.owners.insert("/home/u/bin/bruh".into(), (1000, 0o755));
        fake.owners.insert("/home/u/bin".into(), (1000, 0o755));
        fake.owners.insert("/home/u".into(), (1000, 0o700));
        fake.files
            .insert("/usr/bin/systemctl".into(), String::new());
        fake.files.insert("/usr/bin/sleep".into(), String::new());
        fake
    }
    fn said(&self) -> String {
        self.said.join("\n")
    }
}

impl Host for Fake {
    fn euid(&self) -> u32 {
        self.euid
    }
    fn env(&self, key: &str) -> Option<String> {
        self.env.get(key).cloned()
    }
    fn env_names(&self) -> Vec<String> {
        self.env.keys().cloned().collect()
    }
    fn cwd(&self) -> Result<PathBuf> {
        Ok(self.cwd.clone())
    }
    fn exe(&self) -> Result<PathBuf> {
        Ok(self.exe.clone())
    }
    fn is_dir(&self, path: &Path) -> bool {
        self.dirs.iter().any(|d| d == path)
    }
    fn is_file(&self, path: &Path) -> bool {
        self.files.contains_key(path)
    }
    fn owner_mode(&self, path: &Path) -> Option<(u32, u32)> {
        Some(self.owners.get(path).copied().unwrap_or((0, 0o755)))
    }
    fn read(&self, path: &Path) -> Option<String> {
        self.files.get(path).cloned()
    }
    fn write(&mut self, path: &Path, content: &str, sudo: bool) -> Result<()> {
        if sudo {
            self.sudo_writes.push(path.into());
        }
        self.files.insert(path.into(), content.into());
        Ok(())
    }
    fn remove(&mut self, path: &Path, _sudo: bool) -> Result<()> {
        self.files.remove(path);
        Ok(())
    }
    fn run(&mut self, argv: &[String]) -> Result<Output> {
        let line = argv.join(" ");
        self.commands.push(line.clone());
        let stdout = if argv[0] == "getent" {
            match argv[2].as_str() {
                "1000" | "u" => "u:x:1000:1000::/home/u:/bin/sh\n".into(),
                "0" | "root" => "root:x:0:0::/root:/bin/sh\n".into(),
                _ => return Ok(Output::default()),
            }
        } else if line.contains("is-active") {
            let on = self.active || (line.ends_with(".service") && self.started);
            if on { "active" } else { "inactive" }.into()
        } else if line.contains("Linger") {
            if self.linger { "yes" } else { "no" }.into()
        } else {
            if line.contains("enable --now") {
                // The daemon comes up.
                self.started = true;
                self.answering = true;
            }
            String::new()
        };
        Ok(Output {
            ok: true,
            stdout,
            stderr: String::new(),
        })
    }
    fn answers(&self, _socket: &Path) -> bool {
        self.answering
    }
    fn port_taken(&self, _addr: SocketAddr) -> bool {
        self.port_taken
    }
    fn sleep(&mut self, _duration: Duration) {}
    fn say(&mut self, line: &str) {
        self.said.push(line.into());
    }
}

fn args(words: &[&str]) -> Args {
    parse(words.iter().map(|w| w.to_string()).collect())
        .unwrap()
        .expect("not help")
}

#[test]
fn nothing_after_double_dash_reaches_install() {
    for words in [
        &["install", "--cwd", "/tmp", "--", "--force"][..],
        &["install", "--"][..],
    ] {
        let Err(error) = parse(words.iter().map(|w| w.to_string()).collect()) else {
            panic!("-- was accepted: {words:?}");
        };
        let error = error.to_string();
        assert!(
            error.contains("no arguments after `--`"),
            "{words:?}: {error}"
        );
    }
}

fn unit(fake: &Fake, path: &str) -> String {
    fake.files.get(Path::new(path)).cloned().unwrap_or_default()
}

const USER_UNIT: &str = "/home/u/.config/systemd/user/bruh.service";

#[test]
fn a_user_install_writes_the_unit_enables_it_and_checks_it_answers() {
    let mut fake = Fake::new();
    install(&mut fake, &args(&["install"])).unwrap();
    assert_eq!(
        unit(&fake, USER_UNIT),
        "\
# Managed by `bruh service install`; reinstalling rewrites this file.
# Customize with `systemctl --user edit bruh`: drop-ins are never touched.
# Installed with: bruh service install --web --cwd /home/u/work
[Unit]
Description=bruh daemon (http://127.0.0.1:7777)
StartLimitIntervalSec=0

[Service]
Type=exec
ExecStart=/home/u/bin/bruh daemon --web --cwd /home/u/work
WorkingDirectory=/home/u/work
Environment=PATH=/home/u/bin:/usr/bin
EnvironmentFile=-/home/u/.bruh/service.env
Restart=on-failure
RestartSec=5
KillMode=process
TimeoutStopSec=30
LimitNOFILE=65536

[Install]
WantedBy=default.target
"
    );
    let watcher = unit(&fake, "/home/u/.config/systemd/user/bruh-upgrade.path");
    assert!(watcher.contains("PathChanged=/home/u/bin/bruh\nUnit=bruh-upgrade.service\n"));
    let oneshot = unit(&fake, "/home/u/.config/systemd/user/bruh-upgrade.service");
    assert!(oneshot.contains("ExecStartPre=/usr/bin/sleep 2\n"));
    assert!(oneshot.contains("ExecStart=/usr/bin/systemctl --user try-restart bruh.service\n"));
    let commands: Vec<&str> = fake
        .commands
        .iter()
        .map(String::as_str)
        .filter(|c| c.starts_with("systemctl") && !c.contains("is-active"))
        .collect();
    assert_eq!(
        commands,
        [
            "systemctl --user daemon-reload",
            "systemctl --user enable --now bruh.service bruh-upgrade.path",
        ]
    );
    let said = fake.said();
    assert!(
        said.contains("bruh.service (user) installed, enabled and running"),
        "{said}"
    );
    assert!(said.contains("http://127.0.0.1:7777"), "{said}");
    assert!(said.contains("linger   off"), "{said}");
}

#[test]
fn daemon_options_are_validated_and_paths_made_absolute() {
    let mut fake = Fake::new();
    let planned = plan(
        &mut fake,
        &args(&[
            "install",
            "--listen",
            "100.100.1.2:7777",
            "--cwd",
            "../web",
            "--allow-host",
            "box:7777",
            "--skills-dir",
            "./skills",
            "--browser",
            "firefox-nightly",
        ]),
    )
    .unwrap();
    assert!(
        planned.service.1.contains(
            "ExecStart=/home/u/bin/bruh daemon --web --listen 100.100.1.2:7777 \
             --cwd /home/u/web --allow-host box:7777 --skills-dir /home/u/work/skills \
             --browser firefox-nightly\n"
        ),
        "{}",
        planned.service.1
    );
    assert!(planned.service.1.contains("WorkingDirectory=/home/u/web\n"));
    assert_eq!(
        planned.listen,
        "100.100.1.2:7777".parse::<SocketAddr>().unwrap()
    );
    // A user unit cannot order after a system unit.
    assert!(!planned.service.1.contains("After="));

    for bad in [
        &["install", "--listen", "nonsense"][..],
        &["install", "--frobnicate"],
        &["install", "a prompt"],
        &["install", "--resume", "x.jsonl"],
    ] {
        let parsed = parse(bad.iter().map(|w| w.to_string()).collect());
        let result = parsed.and_then(|a| plan(&mut Fake::new(), &a.unwrap()));
        assert!(result.is_err(), "{bad:?} was accepted");
    }
}

#[test]
fn no_resume_is_forwarded_to_the_daemon() {
    let planned = plan(&mut Fake::new(), &args(&["install", "--no-resume"])).unwrap();
    assert!(
        planned
            .service
            .1
            .contains(" daemon --web --no-resume --cwd "),
        "{}",
        planned.service.1
    );
}

#[test]
fn exec_words_escape_specifiers_variables_and_spaces() {
    assert_eq!(exec_arg("/plain/path"), "/plain/path");
    assert_eq!(exec_arg("100%"), "100%%");
    assert_eq!(exec_arg("$HOME"), "$$HOME");
    assert_eq!(exec_arg("my dir"), "\"my dir\"");
    assert_eq!(exec_arg("say \"hi\"\\"), "\"say \\\"hi\\\"\\\\\"");
    assert_eq!(exec_arg(";"), "\";\"");
    assert_eq!(exec_arg(""), "\"\"");
    assert_eq!(env_assignment("PATH", "/a b:/c%"), "\"PATH=/a b:/c%%\"");
    assert_eq!(shell_word("it's"), "'it'\\''s'");
}

#[test]
fn a_system_unit_runs_as_the_installing_user_after_tailscale_through_sudo() {
    let mut fake = Fake::new();
    install(
        &mut fake,
        &args(&["install", "--system", "--listen", "100.64.0.10:7777"]),
    )
    .unwrap();
    let service = unit(&fake, "/etc/systemd/system/bruh.service");
    assert!(service.contains("User=u\n"), "{service}");
    assert!(
        service.contains(
            "After=network-online.target tailscaled.service\nWants=network-online.target\n"
        )
    );
    assert!(service.contains("WantedBy=multi-user.target\n"));
    assert!(service.contains("# Customize with `systemctl edit bruh`"));
    assert_eq!(fake.sudo_writes.len(), 3);
    assert!(
        fake.commands
            .contains(&"sudo systemctl enable --now bruh.service bruh-upgrade.path".into())
    );
    let oneshot = unit(&fake, "/etc/systemd/system/bruh-upgrade.service");
    assert!(oneshot.contains("ExecStart=/usr/bin/systemctl try-restart bruh.service\n"));
    // No linger for a system unit.
    assert!(!fake.commands.iter().any(|c| c.contains("loginctl")));
}

#[test]
fn a_system_unit_refuses_root_without_uid_and_a_binary_others_can_replace() {
    let mut root = Fake::new();
    root.euid = 0;
    let error = install(&mut root, &args(&["install", "--system"])).unwrap_err();
    assert!(error.to_string().contains("--uid"), "{error}");

    let mut fake = Fake::new();
    let error = install(&mut fake, &args(&["install", "--system", "--uid", "root"])).unwrap_err();
    assert!(error.to_string().contains("can be changed"), "{error}");

    let mut loose = Fake::new();
    loose.owners.insert("/home/u/bin".into(), (1000, 0o777));
    let error = install(&mut loose, &args(&["install", "--system"])).unwrap_err();
    assert!(error.to_string().contains("/home/u/bin"), "{error}");

    assert!(parse(vec!["install".into(), "--uid".into(), "x".into()]).is_err());
}

#[test]
fn install_will_not_overwrite_a_unit_bruh_did_not_write_unless_forced() {
    let mut fake = Fake::new();
    fake.files
        .insert(USER_UNIT.into(), "[Service]\nExecStart=/bin/true\n".into());
    let error = install(&mut fake, &args(&["install"])).unwrap_err();
    assert!(error.to_string().contains("--force"), "{error}");
    assert!(fake.commands.iter().all(|c| !c.contains("enable")));
    install(&mut fake, &args(&["install", "--force"])).unwrap();
    assert!(managed(&unit(&fake, USER_UNIT)));
}

#[test]
fn install_refuses_while_another_daemon_holds_the_socket_or_port() {
    let mut fake = Fake::new();
    // Our unit is inactive, so whoever answers is someone else.
    fake.answering = true;
    let error = install(&mut fake, &args(&["install"])).unwrap_err();
    assert!(error.to_string().contains("another bruh daemon"), "{error}");
    assert!(fake.commands.iter().all(|c| !c.contains("enable")));
    let mut taken = Fake::new();
    taken.port_taken = true;
    let error = install(&mut taken, &args(&["install"])).unwrap_err();
    assert!(error.to_string().contains("already in use"), "{error}");
    // With our unit active, a reinstall restarts it instead of refusing.
    fake.active = true;
    install(&mut fake, &args(&["install"])).unwrap();
    assert!(
        fake.commands
            .contains(&"systemctl --user restart bruh.service".into())
    );
}

#[test]
fn reinstalling_the_same_unit_changes_and_restarts_nothing() {
    let mut fake = Fake::new();
    install(&mut fake, &args(&["install"])).unwrap();
    fake.active = true;
    fake.commands.clear();
    install(&mut fake, &args(&["install"])).unwrap();
    assert!(
        !fake
            .commands
            .iter()
            .any(|c| c.contains("restart bruh.service"))
    );
}

#[test]
fn no_auto_restart_removes_the_watcher_an_earlier_install_wrote() {
    let mut fake = Fake::new();
    install(&mut fake, &args(&["install"])).unwrap();
    install(&mut fake, &args(&["install", "--no-auto-restart"])).unwrap();
    assert!(
        !fake
            .files
            .keys()
            .any(|p| p.to_string_lossy().contains("upgrade"))
    );
    assert!(
        fake.commands
            .contains(&"systemctl --user disable --now bruh-upgrade.path".into())
    );
    assert!(fake.said().contains("not watched"));
}

#[test]
fn linger_is_enabled_only_when_asked() {
    let mut fake = Fake::new();
    install(&mut fake, &args(&["install", "--linger"])).unwrap();
    assert!(fake.commands.contains(&"loginctl enable-linger u".into()));
}

#[test]
fn a_daemon_that_never_answers_fails_the_install() {
    struct Silent(Fake);
    impl Host for Silent {
        fn euid(&self) -> u32 {
            self.0.euid()
        }
        fn env(&self, k: &str) -> Option<String> {
            self.0.env(k)
        }
        fn env_names(&self) -> Vec<String> {
            self.0.env_names()
        }
        fn cwd(&self) -> Result<PathBuf> {
            self.0.cwd()
        }
        fn exe(&self) -> Result<PathBuf> {
            self.0.exe()
        }
        fn is_dir(&self, p: &Path) -> bool {
            self.0.is_dir(p)
        }
        fn is_file(&self, p: &Path) -> bool {
            self.0.is_file(p)
        }
        fn owner_mode(&self, p: &Path) -> Option<(u32, u32)> {
            self.0.owner_mode(p)
        }
        fn read(&self, p: &Path) -> Option<String> {
            self.0.read(p)
        }
        fn write(&mut self, p: &Path, c: &str, s: bool) -> Result<()> {
            self.0.write(p, c, s)
        }
        fn remove(&mut self, p: &Path, s: bool) -> Result<()> {
            self.0.remove(p, s)
        }
        fn run(&mut self, a: &[String]) -> Result<Output> {
            self.0.run(a)
        }
        fn answers(&self, _: &Path) -> bool {
            false
        }
        fn port_taken(&self, a: SocketAddr) -> bool {
            self.0.port_taken(a)
        }
        fn sleep(&mut self, d: Duration) {
            self.0.sleep(d)
        }
        fn say(&mut self, l: &str) {
            self.0.say(l)
        }
    }
    let mut silent = Silent(Fake::new());
    let error = install(&mut silent, &args(&["install"])).unwrap_err();
    assert!(error.to_string().contains("not answering"), "{error}");
    // Installed anyway, for inspection.
    assert!(silent.0.files.contains_key(Path::new(USER_UNIT)));
}

#[test]
fn dry_run_changes_nothing() {
    let mut fake = Fake::new();
    install(&mut fake, &args(&["install", "--dry-run"])).unwrap();
    assert!(!fake.files.contains_key(Path::new(USER_UNIT)));
    assert!(
        fake.said()
            .contains("# /home/u/.config/systemd/user/bruh.service")
    );
    assert!(
        fake.said()
            .contains("$ systemctl --user enable --now bruh.service")
    );
}

#[test]
fn uninstall_removes_only_what_bruh_wrote() {
    let mut fake = Fake::new();
    install(&mut fake, &args(&["install"])).unwrap();
    fake.files.insert(
        "/home/u/.config/systemd/user/bruh-upgrade.service".into(),
        "hand-written\n".into(),
    );
    uninstall(&mut fake, &args(&["uninstall"])).unwrap();
    assert!(!fake.files.contains_key(Path::new(USER_UNIT)));
    assert!(fake.files.contains_key(Path::new(
        "/home/u/.config/systemd/user/bruh-upgrade.service"
    )));
    assert!(
        fake.commands
            .contains(&"systemctl --user disable --now bruh.service".into())
    );
    assert!(
        fake.said()
            .contains("kept /home/u/.config/systemd/user/bruh-upgrade.service")
    );
    assert!(
        parse(vec![
            "uninstall".into(),
            "--listen".into(),
            "1.2.3.4:5".into()
        ])
        .is_err()
    );
}

#[test]
fn status_reports_the_command_that_reproduces_the_unit() {
    let mut fake = Fake::new();
    install(
        &mut fake,
        &args(&[
            "install",
            "--unit",
            "bruh-lab",
            "--listen",
            "127.0.0.1:7788",
        ]),
    )
    .unwrap();
    fake.said.clear();
    status(&mut fake, &args(&["status", "--unit", "bruh-lab.service"])).unwrap();
    let said = fake.said();
    assert!(said.contains("bruh-lab.service (user)"), "{said}");
    assert!(
        said.contains(
            "install  bruh service install --unit bruh-lab --web --listen 127.0.0.1:7788 --cwd /home/u/work"
        ),
        "{said}"
    );
}
