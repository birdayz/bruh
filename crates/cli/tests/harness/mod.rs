//! Running the real binary against a scripted model, on a real terminal.
//!
//! Three pieces: `vt` is the terminal, `pty` is the wire, and this is the front
//! door — it writes the script, launches `bruh` pointed at it, and gives a test
//! the vocabulary to type.

// A harness that exposes only what today's tests happen to use is one the
// next test has to extend before it can be written. The vocabulary is here in
// full — every key, every way of looking at the screen — and the compiler is
// told not to mind the parts nobody has needed yet.
#![allow(dead_code)]

pub mod daemon;
pub mod pty;
pub mod tool_mode;
pub mod vt;

use std::process::Command;
use std::time::Duration;

pub use pty::Pty;

/// Removes a test's scratch directory when its thread exits: libtest runs each
/// test on a thread of its own, and that exit comes after every `Pty` the test
/// held has been dropped and its child reaped.
struct Scratch {
    dir: std::cell::RefCell<Option<std::path::PathBuf>>,
    keep: std::cell::Cell<bool>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.get_mut().take()
            && !self.keep.get()
        {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

thread_local! {
    static SCRATCH: Scratch = const {
        Scratch {
            dir: std::cell::RefCell::new(None),
            keep: std::cell::Cell::new(false),
        }
    };
}

/// Keep this thread's scratch directory for inspection. Called when a `Pty`
/// drops during a panic: by the time thread-local destructors run the unwind
/// is over and `std::thread::panicking` no longer says so.
fn keep_scratch() {
    let _ = SCRATCH.try_with(|scratch| scratch.keep.set(true));
}

/// The configuration a harness session runs with: the case's own, plus the
/// defaults these tests are written against unless the case sets them itself.
///
/// - `tui.scrollback-items: 0`: cases check that every resumed row survives
///   rebuilds, so the whole ledger is written.
/// - `tools.mode: standard`: see [`tool_mode`]. A case about another mode
///   says so in its config.
pub fn test_config(config: &str) -> String {
    let config = if config.contains("scrollback-items") {
        config.to_string()
    } else if config.contains("tui:\n") {
        config.replacen("tui:\n", "tui:\n  scrollback-items: 0\n", 1)
    } else {
        format!("{config}\ntui:\n  scrollback-items: 0\n")
    };
    tool_mode::with_standard_tools(&config)
}

/// Bytes for the keys a test needs to press.
///
/// Named rather than written inline because `\x0a` at a call site is not
/// readable as Ctrl-J, and because getting one wrong produces a test that
/// passes for the wrong reason.
pub mod key {
    /// What Return sends. Not `\n`: a terminal in raw mode sends carriage
    /// return, and a test that sends the wrong one is testing Ctrl-J.
    pub const ENTER: &[u8] = b"\r";
    pub const ESC: &[u8] = b"\x1b";
    pub const CTRL_J: &[u8] = b"\n";
    pub const CTRL_C: &[u8] = b"\x03";
    pub const CTRL_D: &[u8] = b"\x04";
    pub const CTRL_U: &[u8] = b"\x15";
    pub const CTRL_W: &[u8] = b"\x17";
    pub const CTRL_R: &[u8] = b"\x12";
    pub const CTRL_O: &[u8] = b"\x0f";
    pub const CTRL_F: &[u8] = b"\x06";
    pub const CTRL_A: &[u8] = b"\x01";
    pub const CTRL_E: &[u8] = b"\x05";
    pub const TAB: &[u8] = b"\t";
    pub const CTRL_K: &[u8] = b"\x0b";
    pub const CTRL_L: &[u8] = b"\x0c";
    pub const CTRL_S: &[u8] = b"\x13";
    pub const CTRL_P: &[u8] = b"\x10";
    /// Ctrl-M with kitty keyboard disambiguation. Without it Ctrl-M is the
    /// exact same carriage-return byte as Enter.
    pub const CTRL_M: &[u8] = b"\x1b[109;5u";
    pub const BACKSPACE: &[u8] = b"\x7f";
    pub const UP: &[u8] = b"\x1b[A";
    pub const DOWN: &[u8] = b"\x1b[B";
    pub const LEFT: &[u8] = b"\x1b[D";
    pub const RIGHT: &[u8] = b"\x1b[C";
    pub const ALT_ENTER: &[u8] = b"\x1b\r";
    /// Shift-Enter, as a terminal speaking the kitty protocol encodes it:
    /// codepoint 13, modifier 2. Only reaches the program when the terminal
    /// claimed to support the protocol — see `Vt::kitty`.
    pub const SHIFT_ENTER: &[u8] = b"\x1b[13;2u";
    /// A bracketed paste, which is how a terminal says "this was not typed".
    pub fn paste(text: &str) -> Vec<u8> {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    }
}

pub struct Session {
    script: String,
    cols: u16,
    rows: u16,
    kitty: bool,
    term: &'static str,
    think: bool,
    session: bool,
    storage: Option<String>,
    resume: Vec<bruh_core::Item>,
    resume_usage: Vec<bruh_core::Usage>,
    context: Option<String>,
    skill: Option<String>,
    config: Option<String>,
    no_context: bool,
    resume_path: Option<std::path::PathBuf>,
    /// `--session`: where the journal is written.
    journal: Option<std::path::PathBuf>,
    /// A command the binary runs under, such as a profiler.
    wrapper: Vec<String>,
    /// Another bruh to run than this build's, with environment of its own:
    /// a baseline to measure against.
    program: Option<(std::path::PathBuf, Vec<(String, String)>)>,
}

impl Session {
    /// A session answering from `script`, which is the JSON `bruh_core::mock`
    /// reads.
    pub fn new(script: &str) -> Self {
        Session {
            script: script.to_string(),
            cols: 60,
            rows: 20,
            kitty: false,
            term: "xterm-256color",
            think: false,
            session: false,
            storage: None,
            resume: Vec::new(),
            resume_usage: Vec::new(),
            context: None,
            skill: None,
            config: None,
            no_context: false,
            resume_path: None,
            journal: None,
            wrapper: Vec::new(),
            program: None,
        }
    }

    pub fn size(mut self, cols: u16, rows: u16) -> Self {
        self.cols = cols;
        self.rows = rows;
        self
    }

    pub fn term(mut self, term: &'static str) -> Self {
        self.term = term;
        self
    }

    /// Claim the kitty keyboard protocol, so Shift-Enter is distinguishable.
    pub fn kitty(mut self) -> Self {
        self.kitty = true;
        self
    }

    /// Let this session write a session file, so the way out has something to
    /// offer to resume.
    pub fn session(mut self) -> Self {
        self.session = true;
        self
    }

    pub fn storage(mut self, backend: &str) -> Self {
        self.storage = Some(backend.into());
        self
    }

    pub fn think(mut self) -> Self {
        self.think = true;
        self
    }

    pub fn resume(mut self, items: Vec<bruh_core::Item>) -> Self {
        self.resume = items;
        self
    }

    /// Write the journal at `path` (`--session`); implies a saved session.
    #[allow(dead_code)]
    pub fn journal(mut self, path: std::path::PathBuf) -> Self {
        self.journal = Some(path);
        self.session = true;
        self
    }

    /// Resume a journal already on disk, instead of one written from items.
    pub fn resume_path(mut self, path: std::path::PathBuf) -> Self {
        self.resume_path = Some(path);
        self
    }

    pub fn resume_usage(mut self, usage: Vec<bruh_core::Usage>) -> Self {
        self.resume_usage = usage;
        self
    }

    pub fn context(mut self, contents: &str) -> Self {
        self.context = Some(contents.to_string());
        self
    }

    pub fn skill(mut self, document: &str) -> Self {
        self.skill = Some(document.into());
        self
    }

    pub fn config(mut self, contents: &str) -> Self {
        self.config = Some(contents.to_string());
        self
    }

    /// Run `program` instead of this build's bruh, with `env` set.
    #[allow(dead_code)]
    pub fn program(mut self, program: &std::path::Path, env: &[(&str, &str)]) -> Self {
        self.program = Some((
            program.to_path_buf(),
            env.iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        ));
        self
    }

    /// Run the binary as the last argument of `wrapper` (`perf record … --`).
    #[allow(dead_code)]
    pub fn wrapped(mut self, wrapper: &[&str]) -> Self {
        self.wrapper = wrapper.iter().map(|arg| arg.to_string()).collect();
        self
    }

    pub fn no_context(mut self) -> Self {
        self.no_context = true;
        self
    }

    /// Launch, and wait until the prompt is up.
    pub fn start(self) -> Pty {
        let mut pty = self.start_unready();
        // The prompt is the last thing drawn at startup, so its marker is the
        // signal that everything before it has happened.
        pty.until_within(Duration::from_secs(60), |vt| vt.prompt().is_some());
        pty
    }

    /// This test's scratch HOME and cwd. One per test thread, so a test can
    /// launch several sessions into it and read what they left behind after
    /// they exit; it is removed when the thread ends, unless the test failed.
    pub fn directory() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bruh-render-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        SCRATCH.with(|scratch| *scratch.dir.borrow_mut() = Some(dir.clone()));
        dir
    }

    /// Where `resume` writes the journal a session resumes: in the session
    /// directory, the only place an embedded host (RFC 0037) opens journals
    /// from, so the terminal runs on one as it does for a user.
    pub fn resume_journal() -> std::path::PathBuf {
        Self::directory().join(".bruh/sessions/resume.jsonl")
    }

    /// Launch without waiting, for tests which act during startup rendering.
    pub fn start_unready(self) -> Pty {
        self.launch(Some("--inline"))
    }

    /// As [`Self::start_unready`], full screen.
    #[allow(dead_code)]
    pub fn start_fullscreen_unready(self) -> Pty {
        self.launch(Some("--fullscreen"))
    }

    pub fn start_fullscreen(self) -> Pty {
        let mut pty = self.launch(None);
        pty.until_within(std::time::Duration::from_secs(60), |vt| {
            vt.screen().contains("Message bruh") && !vt.screen().contains("opening the session")
        });
        pty
    }

    fn launch(self, renderer: Option<&str>) -> Pty {
        let dir = Self::directory();
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let script = dir.join("script.json");
        std::fs::write(&script, &self.script).expect("write script");
        // Cases check that every resumed row survives rebuilds, so the harness
        // writes the whole ledger unless a case sets `scrollback-items` itself.
        let config_path = dir.join(".bruh/config.yaml");
        let config = match &self.config {
            Some(config) => Some(config.clone()),
            None if !config_path.exists() => Some(String::new()),
            None => None,
        };
        if let Some(config) = config {
            let config = test_config(&config);
            std::fs::create_dir_all(config_path.parent().unwrap()).expect("config dir");
            std::fs::write(&config_path, config).expect("write config");
        }
        if let Some(context) = &self.context {
            std::fs::write(dir.join("AGENTS.md"), context).expect("write context");
        } else {
            let _ = std::fs::remove_file(dir.join("AGENTS.md"));
        }
        let skill = dir.join(".bruh/skills/fixture/SKILL.md");
        if let Some(document) = &self.skill {
            std::fs::create_dir_all(skill.parent().unwrap()).expect("skill directory");
            std::fs::write(&skill, document).expect("skill fixture");
        } else {
            let _ = std::fs::remove_file(skill);
        }
        let resume = if let Some(path) = &self.resume_path {
            Some(path.clone())
        } else if self.resume.is_empty() {
            None
        } else {
            let path = Self::resume_journal();
            std::fs::create_dir_all(path.parent().unwrap()).expect("session directory");
            let meta = bruh_core::session::Meta {
                provider: bruh_core::provider::ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: dir.display().to_string(),
            };
            use bruh_core::session_store::SessionStore;
            let store =
                bruh_session_store::LocalStore::new(&dir.join(".bruh")).expect("session store");
            // This scratch directory may be reused by several cases on one test thread.
            let _ = std::fs::remove_file(&path);
            let mut session = store.create(&path, &meta).expect("create resume session");
            for item in &self.resume {
                session.append(item).expect("write resumed item");
            }
            for usage in &self.resume_usage {
                session.append_usage(usage).expect("write resumed usage");
            }
            Some(path)
        };

        let bruh = self.program.as_ref().map_or_else(
            || env!("CARGO_BIN_EXE_bruh").into(),
            |(path, _)| path.clone(),
        );
        let mut cmd = match self.wrapper.split_first() {
            Some((program, args)) => {
                let mut cmd = Command::new(program);
                cmd.args(args).arg(&bruh);
                cmd
            }
            None => Command::new(&bruh),
        };
        for (key, value) in self.program.iter().flat_map(|(_, env)| env) {
            cmd.env(key, value);
        }
        cmd.arg("--provider").arg("mock/default");
        if let Some(flag) = renderer {
            cmd.arg(flag);
        }
        if let Some(storage) = &self.storage {
            cmd.arg("--storage").arg(storage);
        }
        // Nothing on disk between runs by default: a session file would make
        // the second run of a test differ from the first.
        if !self.session {
            cmd.arg("--no-session");
        }
        if let Some(path) = &resume {
            cmd.arg("--resume").arg(path);
        }
        if let Some(path) = &self.journal {
            cmd.arg("--session").arg(path);
        }
        if self.think {
            cmd.arg("--think");
        }
        if self.no_context {
            cmd.arg("--no-context-files");
        }
        cmd.env(bruh_core::mock::SCRIPT_ENV, &script);
        cmd.env("HOME", &dir);
        // A daemon of whoever runs the tests must not adopt the terminal.
        cmd.env_remove("XDG_RUNTIME_DIR");
        cmd.current_dir(&dir);
        // Rendering is measured in columns, and a locale that disagrees about
        // how wide a character is would make the same screen assert differently
        // on two machines.
        cmd.env("LANG", "C.UTF-8");
        cmd.env("TERM", self.term);
        cmd.env_remove("NO_COLOR");
        cmd.env_remove("BRUH_THEME");

        let mut pty = Pty::spawn(cmd, self.cols, self.rows).expect("pty");
        pty.vt.kitty = self.kitty;
        pty
    }
}

/// A one-step script that just answers with `text`.
pub fn says(text: &str) -> String {
    format!(
        r#"{{"window":200000,"steps":[{{"text":{},"usage":{{"input":100,"output":10}}}}]}}"#,
        json_string(text)
    )
}

pub fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("string")
}

/// Replace the parts of a cost line that cannot repeat.
///
/// Elapsed time and throughput are measured by the agent against a real clock,
/// so they are the one thing on screen that two identical runs disagree about.
/// Everything else — token counts, wording, layout — is asserted exactly.
pub fn mask_timings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if !c.is_ascii_digit() {
            out.push(c);
            continue;
        }
        let mut num = String::from(c);
        while let Some(d) = chars.peek() {
            if d.is_ascii_digit() || *d == '.' {
                num.push(*d);
                chars.next();
            } else {
                break;
            }
        }
        // Only a number that is a duration or a rate; a token count stays. The
        // unit goes too: the same run can report 0ms or 1.4s for the same work,
        // so keeping `ms` would only pin which side of a second it landed on.
        let rest: String = chars.clone().take(6).collect();
        if rest.starts_with(" tok/s") {
            for _ in 0..6 {
                chars.next();
            }
            out.push_str("<rate>");
        } else if rest.starts_with("ms") {
            for _ in 0..2 {
                chars.next();
            }
            out.push_str("<t>");
        } else if rest.starts_with('s') && !rest[1..].starts_with(|c: char| c.is_alphanumeric()) {
            chars.next();
            out.push_str("<t>");
        } else {
            out.push_str(&num);
        }
    }
    out
}
