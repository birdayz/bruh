//! The `:` command line and the keys help: what a command asks for, parsed
//! as the inline terminal parses it, and what this renderer offers.

/// A panel this renderer opens over the transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Models,
    Sessions,
    Skills,
    Mcp,
    Tasks,
    Agents,
    Outputs,
    Secrets,
    Help,
}

/// What a `:` command asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Open(Panel),
    Compact,
    Browser,
    BrowserProfile(Option<String>),
    Fork,
    TogglePanel,
    /// Show (empty) or select an effort.
    Effort(String),
    /// Let the model name the session.
    GenerateName,
    /// Name the session; `-` clears it.
    Name(String),
    /// Move the session's working directory: `None` is home.
    Cd(Option<String>),
    Pwd,
    /// Paint every cell again.
    Redraw,
    Quit,
    /// Feedback, for a command this renderer does not run.
    Say(String),
}

pub fn parse(line: &str) -> Command {
    let command = line.strip_prefix(':').unwrap_or(line).trim();
    let (name, args) = command
        .split_once(char::is_whitespace)
        .map_or((command, ""), |(name, args)| (name, args.trim()));
    let bare = args.is_empty();
    match name {
        "help" if bare => Command::Open(Panel::Help),
        "compact" if bare => Command::Compact,
        "mcp" | "mcps" if bare => Command::Open(Panel::Mcp),
        "sessions" if bare => Command::Open(Panel::Sessions),
        "fork" if bare => Command::Fork,
        "panel" if bare => Command::TogglePanel,
        "browser" if bare => Command::Browser,
        "browser-profile" => Command::BrowserProfile((!bare).then(|| args.to_string())),
        "skills" if bare => Command::Open(Panel::Skills),
        "outputs" if bare => Command::Open(Panel::Outputs),
        "secrets" if bare => Command::Open(Panel::Secrets),
        "tasks" if bare => Command::Open(Panel::Tasks),
        "agents" if bare => Command::Open(Panel::Agents),
        "models" | "model" if bare => Command::Open(Panel::Models),
        "effort" => Command::Effort(args.to_string()),
        "name" if bare => Command::GenerateName,
        "name" => Command::Name(args.to_string()),
        "cd" => Command::Cd((!bare).then(|| args.to_string())),
        "pwd" if bare => Command::Pwd,
        "q" | "quit" | "exit" => Command::Quit,
        "redraw" if bare => Command::Redraw,
        "" => Command::Say(String::new()),
        name if inline_only(name) => Command::Say(format!(
            ":{name} is not in the full-screen renderer yet (omit --fullscreen to use it)"
        )),
        _ => Command::Say(format!("E492: Not an editor command: {command}")),
    }
}

fn inline_only(name: &str) -> bool {
    matches!(
        name,
        "root" | "agent" | "delivery" | "diagnostics" | "scripts"
    )
}

/// The commands Tab completes and help lists.
pub fn completions(prefix: &str) -> Vec<&'static str> {
    bruh_tui::overlays::commands()
        .iter()
        .chain(["models", "panel"].iter())
        .copied()
        .filter(|name| name.starts_with(prefix) && !inline_only(name))
        .collect()
}

/// The keys help (F1).
pub fn help() -> Vec<(String, Vec<(String, String)>)> {
    let section = |title: &str, rows: &[(&str, &str)]| {
        (
            title.to_string(),
            rows.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    };
    vec![
        section(
            "Composer",
            &[
                ("Enter", "send (queued behind a running turn)"),
                ("Shift-/Alt-/Ctrl-Enter, Ctrl-J", "new line"),
                ("Ctrl-Space", "dictate (Enter sends, Esc stops)"),
                ("Esc", "stop the running turn"),
                ("↑/↓", "move a line, then earlier messages"),
                ("Ctrl-U / Ctrl-W", "delete to the start / a word"),
                ("Ctrl-C", "clear, or quit when empty"),
                ("Ctrl-D", "quit, when empty"),
                ("Shift-Tab", "next reasoning effort"),
                (":", "command line; Tab completes"),
            ],
        ),
        section(
            "Panels",
            &[
                ("Ctrl-F  (:fork)", "fork the conversation and open the fork"),
                ("Ctrl-N  (:browser)", "view the browser"),
                ("Ctrl-G  (:panel)", "toggle the session panel"),
                ("Alt-↑/↓", "scroll the session panel"),
                (":browser-profile", "choose a Firefox profile"),
                ("Ctrl-P", "provider, model and effort"),
                ("Ctrl-S", "saved sessions"),
                ("Ctrl-K", "skills"),
                ("Ctrl-M  (:mcp)", "MCP servers"),
                ("Ctrl-B", "background tasks"),
                ("Ctrl-T", "agents"),
                ("Ctrl-R", "tool outputs"),
                ("F1  ?", "this help"),
            ],
        ),
        section(
            "Transcript",
            &[
                ("Wheel  PgUp/PgDn", "scroll"),
                ("Ctrl-Home / Ctrl-End", "top / follow the end"),
                ("Tab", "move into the transcript: j/k, Enter, y, g/G"),
                ("Click a tool row", "expand or collapse it"),
                (
                    "Drag  double  triple",
                    "select text, a word, a line; copied on release",
                ),
                ("Right click", "extend the selection"),
                ("⧉", "copy a code block or a whole message"),
                ("Shift-drag", "the terminal's own selection"),
                ("Alt-M", "mouse reporting off and on"),
                ("Ctrl-L  (:redraw)", "paint the screen again"),
            ],
        ),
        (
            "Commands".into(),
            completions("")
                .into_iter()
                .map(|name| (format!(":{name}"), String::new()))
                .collect(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse_as_the_inline_terminal_parses_them() {
        assert_eq!(parse(":effort high"), Command::Effort("high".into()));
        assert_eq!(parse(":effort"), Command::Effort(String::new()));
        assert_eq!(parse(":mcp"), Command::Open(Panel::Mcp));
        assert_eq!(parse(":cd"), Command::Cd(None));
        assert_eq!(parse(":name x y"), Command::Name("x y".into()));
        assert_eq!(parse(":q"), Command::Quit);
        assert_eq!(parse(":fork"), Command::Fork);
        assert!(matches!(parse(":live"), Command::Say(s) if s.contains("E492")));
        assert!(completions("liv").is_empty());
        assert!(matches!(parse(":nope"), Command::Say(s) if s.contains("E492")));
        assert_eq!(completions("se"), vec!["secrets", "sessions"]);
        assert_eq!(parse(":secrets"), Command::Open(Panel::Secrets));
    }
}
