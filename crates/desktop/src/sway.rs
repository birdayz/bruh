//! The wlroots backend: sway's IPC for what is where, `grim` for pixels.
//!
//! Subprocesses rather than a Wayland client, deliberately. `swaymsg` and
//! `grim` are what a person on this desktop already has, they need no
//! permission dialog and no daemon, and the protocols underneath them
//! (`wlr-screencopy`, and the compositor's own tree) are the same ones an
//! in-process client would speak. When that client exists it replaces this file
//! and nothing above notices.
//!
//! Parsing is separated from running, so the tree walking is tested against a
//! recorded shape rather than against whatever happens to be open.

use crate::run_isolated;
use anyhow::{Context, Result, bail};
use bruh_core::process::{Group, isolate};
use serde_json::Value;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::backend::{Output, Screen, Window};
use crate::geom::Rect;
use crate::keys::Chord;

pub struct Sway {
    /// The seat input is injected through. Read once, because a session has one
    /// and asking per click is a subprocess for a constant.
    pub seat: String,
    /// Whether `wtype` was found. Without it there is no way to type on this
    /// desktop — sway's IPC moves a cursor and presses buttons, and has no
    /// command that means "type this string". Kept once true.
    can_type: AtomicBool,
    /// Look on PATH again while `wtype` has not been found, so installing it
    /// takes effect in a running session. Off for a pinned answer (`on`).
    recheck: bool,
}

/// The refusal when `wtype` is missing: the gap and the remedy in one message.
pub const NO_WTYPE: &str = "typing needs `wtype`, which is not on PATH: sway's IPC can move and \
     click the pointer but has no command that types text. Install the `wtype` package \
     (Arch: `pacman -S wtype`; Debian/Ubuntu: `apt install wtype`); it is picked up without \
     restarting.";

impl Sway {
    /// A backend for a known seat. For tests, and for a frontend that wants to
    /// pin the seat rather than take the first one.
    pub fn on(seat: impl Into<String>, can_type: bool) -> Sway {
        Sway {
            seat: seat.into(),
            can_type: AtomicBool::new(can_type),
            recheck: false,
        }
    }

    /// The backend, if this is a sway session with the tools it needs.
    ///
    /// Both halves are checked because half a backend is worse than none: a
    /// tool that can list windows and not photograph them would be advertised
    /// as able to do both. Typing is the exception — it is reported rather than
    /// required, because seeing and clicking are useful without it.
    pub async fn detect() -> Option<Sway> {
        std::env::var_os("SWAYSOCK")?;
        let sway = Sway::on("seat0", false);
        sway.tree().await.ok()?;
        // `grim -h` rather than a capture: asking whether the binary is there
        // should not photograph anyone's screen.
        let mut grim_cmd = tokio::process::Command::new("grim");
        grim_cmd.arg("-h").stdin(Stdio::null());
        let grim = run_isolated(grim_cmd, "running grim -h").await.ok()?;
        if !grim.status.success() {
            return None;
        }

        let seat = sway
            .ipc("get_seats")
            .await
            .ok()
            .and_then(|v| v[0]["name"].as_str().map(str::to_string))
            .unwrap_or_else(|| "seat0".into());
        // Whether the binary is there, not whether it will run. `wtype -h`
        // would have been the obvious probe and is worthless: wtype exits 0 for
        // an option it does not recognise, so the check would pass for any
        // executable of that name. It also means starting an input tool during
        // startup detection, which is a poor idea on someone's desktop.
        let can_type = Self::which("wtype");

        Some(Sway {
            seat,
            can_type: AtomicBool::new(can_type),
            recheck: true,
        })
    }

    /// Whether typing works now: found before, or found on PATH this time.
    fn typing(&self) -> bool {
        self.typing_with(|| Self::which("wtype"))
    }

    /// `typing`, with the PATH lookup passed in (tests).
    fn typing_with(&self, find: impl FnOnce() -> bool) -> bool {
        if self.can_type.load(Ordering::Relaxed) {
            return true;
        }
        if !self.recheck || !find() {
            return false;
        }
        self.can_type.store(true, Ordering::Relaxed);
        true
    }

    /// Whether a program is on PATH, without running it.
    fn which(program: &str) -> bool {
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&path).any(|dir| {
            let candidate = dir.join(program);
            std::fs::metadata(&candidate).is_ok_and(|m| {
                use std::os::unix::fs::PermissionsExt;
                m.is_file() && m.permissions().mode() & 0o111 != 0
            })
        })
    }

    async fn ipc(&self, kind: &str) -> Result<Value> {
        let mut cmd = tokio::process::Command::new("swaymsg");
        cmd.args(["-r", "-t", kind]).stdin(Stdio::null());
        let out = run_isolated(cmd, &format!("running swaymsg -t {kind}")).await?;
        if !out.status.success() {
            bail!(
                "swaymsg -t {kind} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    pub async fn tree(&self) -> Result<Value> {
        self.ipc("get_tree").await
    }

    pub async fn outputs(&self) -> Result<Vec<Output>> {
        Ok(parse_outputs(&self.ipc("get_outputs").await?))
    }

    pub async fn windows(&self) -> Result<Vec<Window>> {
        Ok(parse_windows(&self.tree().await?))
    }

    /// Focus a window, which is also to say: rearrange the user's desktop.
    /// Only ever on an explicit request.
    pub async fn focus(&self, id: i64) -> Result<()> {
        let mut cmd = tokio::process::Command::new("swaymsg");
        cmd.args(["--", &format!("[con_id={id}]"), "focus"])
            .stdin(Stdio::null());
        let out = run_isolated(cmd, "running swaymsg focus").await?;
        if !out.status.success() {
            bail!(
                "could not focus window {id}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Put the pointer somewhere, in logical coordinates.
    pub async fn cursor_to(&self, x: i32, y: i32) -> Result<()> {
        self.seat_cmd(&["cursor", "set", &x.to_string(), &y.to_string()])
            .await
    }

    /// Move the pointer by a delta.
    ///
    /// Not the same as `cursor set` for a drag: with a button held the
    /// compositor has an implicit pointer grab, and an absolute warp does not
    /// move it — measured, the press and the release arrived at the same point
    /// with no motion between them. Relative movement does.
    pub async fn cursor_by(&self, dx: i32, dy: i32) -> Result<()> {
        self.seat_cmd(&["cursor", "move", &dx.to_string(), &dy.to_string()])
            .await
    }

    /// Press or release a mouse button.
    ///
    /// Split rather than a single "click" so a future drag has the halves it
    /// needs, and so a failed release is visible instead of leaving a button
    /// held down across the whole desktop.
    pub async fn button(&self, button: &str, down: bool) -> Result<()> {
        let what = if down { "press" } else { "release" };
        self.seat_cmd(&["cursor", what, button]).await
    }

    /// A wheel notch. Sway spells the axes as buttons, as X11 did.
    pub async fn wheel(&self, button: &str) -> Result<()> {
        self.button(button, true).await?;
        self.button(button, false).await
    }

    async fn seat_cmd(&self, rest: &[&str]) -> Result<()> {
        let mut args = vec!["--".to_string(), "seat".to_string(), self.seat.clone()];
        args.extend(rest.iter().map(|s| (*s).to_string()));
        let mut cmd = tokio::process::Command::new("swaymsg");
        cmd.args(&args).stdin(Stdio::null());
        let out = run_isolated(cmd, "running swaymsg seat").await?;
        if !out.status.success() {
            bail!(
                "swaymsg {} failed: {}",
                rest.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Type text into whatever has keyboard focus.
    pub async fn type_text(&self, text: &str) -> Result<()> {
        self.wtype(crate::keys::typing(text)).await
    }

    /// Press one chord, optionally repeated, optionally held down.
    pub async fn press_chord(
        &self,
        chord: &crate::keys::Chord,
        repeat: u32,
        hold_ms: Option<u32>,
    ) -> Result<()> {
        self.wtype(crate::keys::call(chord, repeat, hold_ms)).await
    }

    /// Whether this backend can drag. It cannot, and the reason is measured.
    ///
    /// While a button is held the compositor has an implicit pointer grab, and
    /// synthetic movement through `swaymsg seat … cursor` is not delivered
    /// inside it — neither `set` nor `move`. The application sees the press and
    /// the release at the same point with no motion between them, which is two
    /// clicks and not a drag. The same commands move the pointer perfectly when
    /// no button is held, which is why clicking works.
    ///
    /// What would fix it is a virtual pointer device — the
    /// `wlr-virtual-pointer` protocol in this process, or `ydotool` with access
    /// to `/dev/uinput` — because those generate real pointer events rather than
    /// asking the compositor to move its own cursor.
    pub const CAN_DRAG: bool = false;

    /// Press, travel, release. Kept because the halves are right and only the
    /// delivery is missing: a virtual-pointer backend would use exactly this.
    #[allow(dead_code)]
    pub(crate) async fn drag_unsupported(
        &self,
        from: (i32, i32),
        to: (i32, i32),
        steps: u32,
    ) -> Result<()> {
        self.cursor_to(from.0, from.1).await?;
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        self.button("button1", true).await?;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        // Relative, and accumulated so the deltas sum exactly to the target
        // rather than drifting by a rounding step per move.
        let steps = steps.max(2);
        let mut done = (0, 0);
        for step in 1..=steps {
            let want = |a: i32, b: i32| {
                ((f64::from(b - a) * f64::from(step) / f64::from(steps)).round()) as i32
            };
            let (wx, wy) = (want(from.0, to.0), want(from.1, to.1));
            self.cursor_by(wx - done.0, wy - done.1).await?;
            done = (wx, wy);
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        self.button("button1", false).await
    }

    async fn wtype(&self, call: crate::keys::Call) -> Result<()> {
        if !self.typing() {
            bail!("{NO_WTYPE}");
        }
        let mut cmd = tokio::process::Command::new("wtype");
        cmd.args(&call.args)
            .stdin(if call.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolate(&mut cmd);
        let mut child = cmd.spawn().context("running wtype")?;
        let group = Group::adopt(child.id());
        if let Some(text) = &call.stdin {
            use tokio::io::AsyncWriteExt;
            let mut stdin = child.stdin.take().expect("stdin was piped");
            stdin.write_all(text.as_bytes()).await?;
            // Dropped, so wtype sees the end of input and stops waiting.
            drop(stdin);
        }
        let out = child
            .wait_with_output()
            .await
            .context("waiting for wtype")?;
        group.release();
        // `wtype` exits 0 when it did nothing. Measured: `wtype -Z` prints
        // "Missing argument to -Z" on stderr and exits **zero**, so an option it
        // does not recognise, or a key name it cannot resolve, is reported only
        // there. Trusting the status alone makes a silent no-op look like a
        // successful keystroke, which is the worst available failure: the model
        // believes it typed, and acts on that.
        let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() || !said.is_empty() {
            bail!("wtype said: {said}");
        }
        Ok(())
    }

    /// The window a point belongs to: the topmost visible one containing it.
    ///
    /// This is the desktop's `elementFromPoint`, and the reason it exists is a
    /// measured failure — a click aimed at a window's remembered rectangle
    /// landed in a terminal, because the window was on a workspace that was not
    /// showing. Later siblings and floating windows are above earlier ones, so
    /// the last match in tree order wins.
    pub async fn window_at(&self, x: i32, y: i32) -> Result<Option<Window>> {
        Ok(parse_windows(&self.tree().await?)
            .into_iter()
            .rfind(|w| w.visible && w.rect.contains(x, y)))
    }

    /// Photograph a logical rectangle at a chosen scale.
    ///
    /// `-s` is what makes the image's relationship to the screen a number we
    /// picked rather than one the output imposed: `-s 1` returns the logical
    /// size on a 2x display exactly as it does on a 1x one.
    pub async fn capture(&self, area: Rect, scale: f64) -> Result<Vec<u8>> {
        let geometry = format!("{},{} {}x{}", area.x, area.y, area.width, area.height);
        let mut cmd = tokio::process::Command::new("grim");
        cmd.args(["-s", &format!("{scale}"), "-g", &geometry, "-"])
            .stdin(Stdio::null());
        let out = run_isolated(cmd, "running grim").await?;
        if !out.status.success() {
            bail!(
                "grim could not capture {geometry}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        if out.stdout.is_empty() {
            bail!("grim returned no image for {geometry}");
        }
        Ok(out.stdout)
    }
}

pub fn parse_outputs(value: &Value) -> Vec<Output> {
    value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|o| o["active"].as_bool().unwrap_or(false))
        .map(|o| Output {
            name: o["name"].as_str().unwrap_or_default().to_string(),
            rect: rect_of(&o["rect"]),
            // A missing scale is 1, not zero: dividing by it later is the whole
            // point of having it.
            scale: o["scale"].as_f64().unwrap_or(1.0),
            workspace: o["current_workspace"].as_str().map(str::to_string),
            focused: o["focused"].as_bool().unwrap_or(false),
        })
        .collect()
}

/// Walk the tree, carrying down the output and workspace a window sits in.
///
/// Sway nests output → workspace → container, and containers nest further for
/// splits and tabs. Only the leaves — the ones with an `app_id` or X11
/// properties — are windows.
pub fn parse_windows(tree: &Value) -> Vec<Window> {
    let mut found = Vec::new();
    walk(tree, "", "", &mut found);
    found
}

fn walk(node: &Value, output: &str, workspace: &str, found: &mut Vec<Window>) {
    let (output, workspace) = match node["type"].as_str() {
        Some("output") => (node["name"].as_str().unwrap_or(output), workspace),
        Some("workspace") => (output, node["name"].as_str().unwrap_or(workspace)),
        _ => (output, workspace),
    };

    let app = node["app_id"]
        .as_str()
        // XWayland windows have no app_id; their class is the closest thing,
        // and `DISPLAY` being live means they exist.
        .or_else(|| node["window_properties"]["class"].as_str())
        .or_else(|| node["window_properties"]["instance"].as_str());

    if let Some(app) = app
        && let Some(id) = node["id"].as_i64()
    {
        found.push(Window {
            id,
            title: node["name"].as_str().unwrap_or_default().to_string(),
            app: app.to_string(),
            output: output.to_string(),
            workspace: workspace.to_string(),
            rect: rect_of(&node["rect"]),
            visible: node["visible"].as_bool().unwrap_or(false),
            focused: node["focused"].as_bool().unwrap_or(false),
        });
    }

    for kind in ["nodes", "floating_nodes"] {
        for child in node[kind].as_array().map(Vec::as_slice).unwrap_or_default() {
            walk(child, output, workspace, found);
        }
    }
}

fn rect_of(value: &Value) -> Rect {
    let get = |k: &str| value[k].as_i64().unwrap_or(0) as i32;
    Rect {
        x: get("x"),
        y: get("y"),
        width: get("width"),
        height: get("height"),
    }
}

/// Sway's timings, measured rather than guessed.
///
/// A press sent in the same instant as the move is delivered before the surface
/// under the pointer has had its enter event, and the application never sees the
/// click. A press and its release are not the same instant either.
const ENTER: std::time::Duration = std::time::Duration::from_millis(60);
const HOLD: std::time::Duration = std::time::Duration::from_millis(25);

#[async_trait::async_trait]
impl Screen for Sway {
    fn kind(&self) -> &'static str {
        "sway"
    }

    fn can_type(&self) -> bool {
        self.typing()
    }

    fn no_type_because(&self) -> &'static str {
        NO_WTYPE
    }

    fn can_drag(&self) -> bool {
        Sway::CAN_DRAG
    }

    fn no_drag_because(&self) -> &'static str {
        "while a button is held the compositor has an implicit pointer grab, and movement asked \
         for through sway's IPC is not delivered inside it — the application would see a press and \
         a release at the same point. It needs a virtual pointer device (the wlr-virtual-pointer \
         protocol, or ydotool with access to /dev/uinput). Clicking, scrolling and typing are \
         unaffected."
    }

    async fn outputs(&self) -> Result<Vec<Output>> {
        Sway::outputs(self).await
    }

    async fn windows(&self) -> Result<Vec<Window>> {
        Sway::windows(self).await
    }

    async fn focus(&self, id: i64) -> Result<()> {
        Sway::focus(self, id).await
    }

    async fn capture(&self, area: Rect, scale: f64) -> Result<Vec<u8>> {
        Sway::capture(self, area, scale).await
    }

    async fn window_at(&self, x: i32, y: i32) -> Result<Option<Window>> {
        Sway::window_at(self, x, y).await
    }

    async fn click(&self, x: i32, y: i32, button: &str, count: u32) -> Result<()> {
        let button = match button {
            "middle" => "button2",
            "right" => "button3",
            _ => "button1",
        };
        self.cursor_to(x, y).await?;
        tokio::time::sleep(ENTER).await;
        for _ in 0..count.max(1) {
            self.button(button, true).await?;
            tokio::time::sleep(HOLD).await;
            self.button(button, false).await?;
            tokio::time::sleep(HOLD).await;
        }
        Ok(())
    }

    async fn move_to(&self, x: i32, y: i32) -> Result<()> {
        self.cursor_to(x, y).await
    }

    // press/release are deliberately not implemented: the trait's default
    // refuses with the same grab explanation as drag, which is the truth here.
    // A press this backend delivers is real, but the movement between a press
    // and its release is not, so a gesture built out of them would silently
    // become a click.

    async fn scroll(&self, x: i32, y: i32, direction: &str, amount: u32) -> Result<()> {
        // Sway spells wheel axes as buttons, the way X11 did.
        let button = match direction {
            "up" => "button4",
            "left" => "button6",
            "right" => "button7",
            _ => "button5",
        };
        self.cursor_to(x, y).await?;
        tokio::time::sleep(ENTER).await;
        for _ in 0..amount.max(1) {
            self.wheel(button).await?;
            tokio::time::sleep(HOLD).await;
        }
        Ok(())
    }

    async fn drag(&self, from: (i32, i32), to: (i32, i32)) -> Result<()> {
        self.drag_unsupported(from, to, 12).await
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        Sway::type_text(self, text).await
    }

    async fn key(&self, chord: &Chord, repeat: u32, hold_ms: Option<u32>) -> Result<()> {
        self.press_chord(chord, repeat, hold_ms).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The shape of a sway tree, written by hand rather than recorded.
    ///
    /// A real `get_tree` from a working desktop contains every window title on
    /// it — chat threads, mail subjects, document names. That is not something
    /// to commit to a repository for the sake of a test, so this reproduces the
    /// *structure*: outputs, workspaces, nested containers, a Wayland window
    /// and an XWayland one, a visible workspace and a hidden one.
    fn tree() -> Value {
        json!({
          "type": "root", "name": "root", "rect": { "x": 0, "y": 0, "width": 10880, "height": 1440 },
          "nodes": [
            {
              "type": "output", "name": "eDP-1",
              "rect": { "x": 0, "y": 0, "width": 1920, "height": 1200 },
              "nodes": [
                {
                  "type": "workspace", "name": "10", "visible": true,
                  "rect": { "x": 0, "y": 0, "width": 1920, "height": 1200 },
                  "nodes": [
                    {
                      "id": 41, "type": "con", "name": "a terminal", "app_id": "foot",
                      "visible": true, "focused": false,
                      "rect": { "x": 0, "y": 34, "width": 1920, "height": 1166 },
                      "nodes": [], "floating_nodes": []
                    }
                  ],
                  "floating_nodes": []
                }
              ]
            },
            {
              "type": "output", "name": "DP-1",
              "rect": { "x": 1920, "y": 0, "width": 5120, "height": 1440 },
              "nodes": [
                {
                  "type": "workspace", "name": "8", "visible": true,
                  "rect": { "x": 1920, "y": 0, "width": 5120, "height": 1440 },
                  "nodes": [
                    {
                      // A split container: a window's parent is not always a
                      // workspace.
                      "id": 90, "type": "con", "layout": "splith",
                      "rect": { "x": 1920, "y": 34, "width": 5120, "height": 1396 },
                      "nodes": [
                        {
                          "id": 94, "type": "con", "name": "a page — Firefox",
                          "app_id": "firefox", "visible": true, "focused": true,
                          "rect": { "x": 5494, "y": 34, "width": 1536, "height": 1396 },
                          "nodes": [], "floating_nodes": []
                        },
                        {
                          // XWayland: no app_id, a class instead.
                          "id": 95, "type": "con", "name": "a viewer",
                          "window_properties": { "class": "remote-viewer", "instance": "remote-viewer" },
                          "visible": true, "focused": false,
                          "rect": { "x": 1920, "y": 34, "width": 3574, "height": 1396 },
                          "nodes": [], "floating_nodes": []
                        }
                      ],
                      "floating_nodes": []
                    }
                  ],
                  "floating_nodes": []
                },
                {
                  "type": "workspace", "name": "2", "visible": false,
                  "rect": { "x": 1920, "y": 0, "width": 5120, "height": 1440 },
                  "nodes": [
                    {
                      "id": 43, "type": "con", "name": "something else", "app_id": "firefox",
                      "visible": false, "focused": false,
                      "rect": { "x": 2400, "y": 34, "width": 2310, "height": 1396 },
                      "nodes": [], "floating_nodes": []
                    }
                  ],
                  "floating_nodes": []
                }
              ]
            }
          ]
        })
    }

    #[test]
    fn every_window_is_found_with_where_it_lives() {
        let found = parse_windows(&tree());
        let ids: Vec<i64> = found.iter().map(|w| w.id).collect();
        assert_eq!(
            ids,
            [41, 94, 95, 43],
            "walked in the wrong order or missed one"
        );

        let firefox = found.iter().find(|w| w.id == 94).unwrap();
        assert_eq!(firefox.app, "firefox");
        assert_eq!(firefox.output, "DP-1");
        assert_eq!(firefox.workspace, "8");
        assert_eq!(
            firefox.rect,
            Rect {
                x: 5494,
                y: 34,
                width: 1536,
                height: 1396
            }
        );
        assert!(firefox.visible && firefox.focused);
    }

    /// A window nested in a split container still belongs to the workspace and
    /// output above it — carrying those down the walk is the whole job.
    #[test]
    fn a_nested_window_keeps_its_output_and_workspace() {
        let found = parse_windows(&tree());
        let nested = found.iter().find(|w| w.id == 95).unwrap();
        assert_eq!(nested.output, "DP-1");
        assert_eq!(nested.workspace, "8");
        // And an XWayland window is named by its class, since it has no app_id.
        assert_eq!(nested.app, "remote-viewer");
    }

    /// The distinction the whole tool turns on: a window on a workspace that is
    /// not showing cannot be clicked, and the point where it used to be belongs
    /// to whatever is showing there instead.
    #[test]
    fn a_window_on_a_hidden_workspace_is_not_visible() {
        let found = parse_windows(&tree());
        let hidden = found.iter().find(|w| w.id == 43).unwrap();
        assert!(!hidden.visible);
        assert_eq!(hidden.workspace, "2");
        assert!(
            hidden.describe().contains("(hidden)"),
            "{}",
            hidden.describe()
        );
    }

    #[test]
    fn a_container_that_is_not_a_window_is_not_listed() {
        // Node 90 is a split container with a rect and children, and no app.
        assert!(parse_windows(&tree()).iter().all(|w| w.id != 90));
    }

    #[test]
    fn outputs_come_back_with_their_scale_and_only_while_active() {
        let outputs = parse_outputs(&json!([
            { "name": "eDP-1", "active": true, "focused": false, "scale": 2.0,
              "current_workspace": "10",
              "rect": { "x": 0, "y": 0, "width": 1920, "height": 1200 } },
            { "name": "DP-1", "active": true, "focused": true, "scale": 1.0,
              "current_workspace": "8",
              "rect": { "x": 1920, "y": 0, "width": 5120, "height": 1440 } },
            { "name": "HDMI-A-2", "active": false, "rect": {} }
        ]));
        assert_eq!(outputs.len(), 2, "an inactive output was listed");
        assert_eq!(outputs[0].scale, 2.0);
        assert_eq!(outputs[0].workspace.as_deref(), Some("10"));
        assert_eq!(outputs[1].rect.x, 1920);
        assert!(outputs[1].focused);
    }

    /// A missing scale must read as 1, because everything downstream divides by
    /// it.
    #[test]
    fn a_scaleless_output_reads_as_unscaled() {
        let outputs = parse_outputs(&json!([
            { "name": "X", "active": true, "rect": { "x": 0, "y": 0, "width": 800, "height": 600 } }
        ]));
        assert_eq!(outputs[0].scale, 1.0);
    }

    #[test]
    fn a_long_title_is_shortened_rather_than_wrapped() {
        let line = Window {
            id: 1,
            title: "x".repeat(200),
            app: "some-very-long-application-id".into(),
            output: "DP-1".into(),
            workspace: "8".into(),
            rect: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            visible: true,
            focused: false,
        }
        .describe();
        assert!(line.len() < 160, "{}", line.len());
        assert!(line.contains('…'));
    }

    #[test]
    fn a_tree_that_makes_no_sense_yields_no_windows_rather_than_panicking() {
        for junk in [
            json!({}),
            json!([]),
            json!(null),
            json!({ "nodes": "not an array" }),
        ] {
            assert!(parse_windows(&junk).is_empty());
        }
    }

    /// A detected backend looks for `wtype` again while it is missing, so an
    /// install takes effect without a restart, and keeps a found answer; a pinned
    /// one never looks.
    #[test]
    fn typing_is_rechecked_until_wtype_is_found() {
        let detected = Sway {
            seat: "seat0".into(),
            can_type: AtomicBool::new(false),
            recheck: true,
        };
        assert!(!detected.typing_with(|| false));
        assert!(detected.typing_with(|| true), "installed later: found");
        assert!(detected.typing_with(|| false), "kept once found");

        let pinned = Sway::on("seat0", false);
        assert!(!pinned.typing_with(|| panic!("a pinned answer does not look")));
    }

    /// The refusal names what to install, on the distributions this runs on.
    #[test]
    fn the_refusal_says_what_to_install() {
        let said = Sway::on("seat0", false).no_type_because();
        assert!(
            said.contains("pacman -S wtype") && said.contains("apt install wtype"),
            "{said}"
        );
        assert!(said.contains("without restarting"), "{said}");
        assert!(!said.contains("  "), "no stray whitespace: {said}");
    }

    // sway is Linux-only, and the check reads /proc.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_isolated_command_kills_its_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args([
            "-c",
            &format!("sleep 60 & echo $! > {}; wait", pidfile.display()),
        ]);
        let mut fut = Box::pin(run_isolated(cmd, "running sleep"));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let child_pid: i32 = loop {
            tokio::select! {
                res = &mut fut => panic!("sleep exited early: {res:?}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {
                    if let Ok(s) = std::fs::read_to_string(&pidfile)
                        && let Ok(p) = s.trim().parse::<i32>()
                    {
                        break p;
                    }
                    assert!(tokio::time::Instant::now() < deadline, "child never wrote pid");
                }
            }
        };
        let proc_dir = std::path::PathBuf::from(format!("/proc/{child_pid}"));
        assert!(proc_dir.exists());
        drop(fut);
        for _ in 0..50 {
            let dead = std::fs::read_to_string(proc_dir.join("stat"))
                .map(|s| s.contains(") Z "))
                .unwrap_or(true);
            if dead {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("process {child_pid} survived dropping run_isolated future");
    }
}
