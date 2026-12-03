//! X11, through the tools every X desktop already has.
//!
//! This exists for two reasons. The first is that half the world still runs X,
//! and the second is that the benchmark guests do: an OSWorld image is an
//! Ubuntu desktop on `:0`, and a tool that only speaks to sway cannot be
//! measured against anybody.
//!
//! It is also the transport that proves the seam is real. X11 can do the two
//! things Wayland would not let us do — a synthetic drag, and asking where the
//! pointer is — and it cannot do the one thing sway does for free: tell you
//! which windows are on which output without being asked window by window. The
//! capability set is genuinely different in both directions, which is why the
//! trait carries capabilities instead of the tool assuming them.
//!
//! `xdotool` for input and geometry, ImageMagick's `import` for pixels. Both
//! are one process per call, which is slower than a socket and completely
//! adequate next to the settle times a real desktop needs anyway.

use crate::run_isolated;
use anyhow::{Context, Result, anyhow, bail};
use std::process::Stdio;
use tokio::process::Command;

use crate::backend::{Output, Screen, Window};
use crate::geom::Rect;
use crate::keys::Chord;

/// An X display, named the way `DISPLAY` names it.
pub struct X11 {
    pub display: String,
    #[cfg(test)]
    xdotool_bin: String,
}

impl X11 {
    /// Whether this machine has an X display we can drive.
    ///
    /// Only that the display answers and `xdotool` is there to talk to it.
    /// Whether an X display is *the* desktop or XWayland inside a Wayland
    /// session is not a question this can answer — see `x11_is_the_desktop` in
    /// the crate root, which is the caller's job to ask first.
    pub async fn detect() -> Option<X11> {
        let display = std::env::var("DISPLAY").ok()?;
        let x11 = Self::on(&display);
        // `getdisplaygeometry` fails if the display is not there, and its
        // absence also tells us xdotool itself is missing.
        x11.xdotool(&["getdisplaygeometry"]).await.ok()?;
        Some(x11)
    }

    pub fn on(display: &str) -> X11 {
        X11 {
            display: display.to_string(),
            #[cfg(test)]
            xdotool_bin: "xdotool".to_string(),
        }
    }

    fn xdotool_program(&self) -> &str {
        #[cfg(test)]
        return &self.xdotool_bin;
        #[cfg(not(test))]
        return "xdotool";
    }

    async fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env("DISPLAY", &self.display)
            .stdin(Stdio::null());
        let out = run_isolated(cmd, &format!("running {program}")).await?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!(
                "{program} {}: {}",
                args.first().copied().unwrap_or(""),
                if err.is_empty() {
                    format!("exited {}", out.status)
                } else {
                    err
                }
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    async fn xdotool(&self, args: &[&str]) -> Result<String> {
        self.run(self.xdotool_program(), args).await
    }
}

/// Ensures a pressed mouse button or held key is released even if the future
/// is cancelled before the normal release step runs.
struct ReleaseGuard {
    program: String,
    display: String,
    args: Vec<String>,
    armed: bool,
}

impl ReleaseGuard {
    fn new(program: &str, display: &str, args: &[&str]) -> Self {
        Self {
            program: program.to_string(),
            display: display.to_string(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::process::Command::new(&self.program)
                .args(&self.args)
                .env("DISPLAY", &self.display)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// `xdotool getwindowgeometry --shell` emits shell assignments. Parsed here so
/// the parsing is testable without an X server.
pub(crate) fn parse_geometry(out: &str) -> Option<Rect> {
    Some(Rect {
        x: shell_var(out, "X")?,
        y: shell_var(out, "Y")?,
        width: shell_var(out, "WIDTH")?,
        height: shell_var(out, "HEIGHT")?,
    })
}

/// One `KEY=value` line out of xdotool's `--shell` output.
fn shell_var(out: &str, key: &str) -> Option<i32> {
    out.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('=')?.trim().parse().ok())
}

/// `xdotool getmouselocation --shell`, same shape.
pub(crate) fn parse_mouse(out: &str) -> Option<(i32, i32)> {
    Some((shell_var(out, "X")?, shell_var(out, "Y")?))
}

/// `xrandr --query`'s connected lines: `HDMI-1 connected 1920x1080+1920+0 ...`.
pub(crate) fn parse_xrandr(out: &str) -> Vec<Output> {
    let mut outputs = Vec::new();
    for line in out.lines() {
        let mut words = line.split_whitespace();
        let Some(name) = words.next() else { continue };
        if words.next() != Some("connected") {
            continue;
        }
        // The mode may be preceded by "primary".
        let mode = words.find(|w| w.contains('x') && w.contains('+'));
        let Some(mode) = mode else { continue };
        let Some(rect) = parse_mode(mode) else {
            continue;
        };
        outputs.push(Output {
            name: name.to_string(),
            rect,
            // X has no per-output scale factor the way wl_output does; a
            // fractional-scaling X desktop has already baked it into the mode.
            scale: 1.0,
            focused: false,
            workspace: None,
        });
    }
    outputs
}

/// `1920x1080+1920+0`, and the rotated forms xrandr writes the same way.
fn parse_mode(mode: &str) -> Option<Rect> {
    let (size, rest) = mode.split_once('+')?;
    let (w, h) = size.split_once('x')?;
    let (x, y) = rest.split_once('+')?;
    Some(Rect {
        x: x.parse().ok()?,
        y: y.parse().ok()?,
        width: w
            .trim_end_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .ok()?,
        height: h.parse().ok()?,
    })
}

/// The window list, once each id has been asked about.
///
/// Separate from the asking so the rules — what counts as a window, which one
/// is focused, which output it is on — can be tested without an X server.
pub(crate) fn assemble(
    rows: Vec<(i64, String, String, Rect)>,
    focused: Option<i64>,
    outputs: &[Output],
) -> Vec<Window> {
    let mut windows = Vec::new();
    for (id, title, app, rect) in rows {
        // X keeps 1x1 windows around for input handling and icons. They are not
        // on screen in any sense a click could use.
        if rect.width <= 1 || rect.height <= 1 || title.is_empty() {
            continue;
        }
        windows.push(Window {
            id,
            title,
            app,
            output: outputs
                .iter()
                .find(|o| {
                    o.rect
                        .contains(rect.x + rect.width / 2, rect.y + rect.height / 2)
                })
                .map(|o| o.name.clone())
                .unwrap_or_default(),
            rect,
            focused: Some(id) == focused,
            // Everything `xdotool search --onlyvisible` returns is mapped. X has
            // no workspaces of its own; a window on another virtual desktop is
            // unmapped, so it is not in the list at all.
            visible: true,
            workspace: String::new(),
        });
    }
    windows
}

/// `_NET_CLIENT_LIST_STACKING(WINDOW): window id # 0x2a00003, 0x1c00003, ...`
///
/// Bottom to top, which is the order the window manager keeps them in.
pub(crate) fn parse_stacking(out: &str) -> Vec<i64> {
    let Some((_, list)) = out.split_once('#') else {
        return Vec::new();
    };
    list.split(',')
        .filter_map(|piece| {
            let piece = piece.trim();
            let hex = piece
                .strip_prefix("0x")
                .or_else(|| piece.strip_prefix("0X"))?;
            i64::from_str_radix(hex, 16).ok()
        })
        .collect()
}

/// The window a point belongs to: the last one in stacking order whose
/// rectangle contains it.
///
/// A window the stacking list does not mention is ranked *below* every window
/// it does. This is a deliberate choice between two wrong answers.
///
/// `_NET_CLIENT_LIST_STACKING` lists managed windows. Override-redirect ones — a
/// menu, a tooltip, a drag icon — are not in it and are genuinely on top, so
/// ranking them low can miss a menu covering the point. Ranking them high is
/// worse: the desktop-background window is also unmanaged and spans a whole
/// output, and if it won, every point on the screen would resolve to it and
/// every click through this tool would be refused as covered. A missed transient
/// beats a tool that refuses everything.
pub(crate) fn topmost(stacking: &[i64], windows: Vec<Window>, x: i32, y: i32) -> Option<Window> {
    let depth = |id: i64| stacking.iter().position(|s| *s == id);
    windows
        .into_iter()
        .filter(|w| w.rect.contains(x, y))
        .max_by_key(|w| (depth(w.id).is_some(), depth(w.id).unwrap_or(0), w.id))
}

const ENTER: std::time::Duration = std::time::Duration::from_millis(40);

#[async_trait::async_trait]
impl Screen for X11 {
    fn kind(&self) -> &'static str {
        "x11"
    }

    fn can_type(&self) -> bool {
        true
    }

    fn can_drag(&self) -> bool {
        true
    }

    async fn outputs(&self) -> Result<Vec<Output>> {
        // xrandr is the detailed answer; a display without it still has a size.
        if let Ok(out) = self.run("xrandr", &["--query"]).await {
            let outputs = parse_xrandr(&out);
            if !outputs.is_empty() {
                return Ok(outputs);
            }
        }
        let geom = self.xdotool(&["getdisplaygeometry"]).await?;
        let mut parts = geom.split_whitespace();
        let width = parts.next().and_then(|w| w.parse().ok()).unwrap_or(0);
        let height = parts.next().and_then(|h| h.parse().ok()).unwrap_or(0);
        Ok(vec![Output {
            name: self.display.clone(),
            rect: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            scale: 1.0,
            focused: false,
            workspace: None,
        }])
    }

    async fn windows(&self) -> Result<Vec<Window>> {
        let ids = self
            .xdotool(&["search", "--onlyvisible", "--name", ""])
            .await
            .unwrap_or_default();
        let focused = self
            .xdotool(&["getwindowfocus"])
            .await
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok());
        let outputs = self.outputs().await.unwrap_or_default();

        let mut rows = Vec::new();
        for id in ids.split_whitespace().take(WINDOW_MAX) {
            let Ok(num) = id.parse::<i64>() else { continue };
            let Ok(title) = self.xdotool(&["getwindowname", id]).await else {
                continue;
            };
            let Ok(geom) = self.xdotool(&["getwindowgeometry", "--shell", id]).await else {
                continue;
            };
            let Some(rect) = parse_geometry(&geom) else {
                continue;
            };
            // The class, so `window` can match on an application name the way
            // it does on sway. A third process per window, and worth it: it is
            // the name a person would use, and older xdotool has no such
            // command, so its absence is not an error.
            let app = self
                .xdotool(&["getwindowclassname", id])
                .await
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            rows.push((num, title.trim().to_string(), app, rect));
        }
        Ok(assemble(rows, focused, &outputs))
    }

    async fn focus(&self, id: i64) -> Result<()> {
        let id = id.to_string();
        self.xdotool(&["windowactivate", "--sync", &id]).await?;
        Ok(())
    }

    async fn capture(&self, area: Rect, scale: f64) -> Result<Vec<u8>> {
        let geometry = format!("{}x{}+{}+{}", area.width, area.height, area.x, area.y);
        let mut args = vec![
            "-window".to_string(),
            "root".to_string(),
            "-crop".to_string(),
            geometry,
            "+repage".to_string(),
        ];
        if (scale - 1.0).abs() > f64::EPSILON {
            args.push("-resize".to_string());
            args.push(format!("{:.4}%", scale * 100.0));
        }
        args.push("png:-".to_string());
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = Command::new("import")
            .args(&borrowed)
            .env("DISPLAY", &self.display)
            .stdin(Stdio::null())
            .output()
            .await
            .context("running import")?;
        if !out.status.success() || out.stdout.is_empty() {
            bail!("import: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(out.stdout)
    }

    async fn window_at(&self, x: i32, y: i32) -> Result<Option<Window>> {
        // Not by moving the pointer there and asking what it is over. That is
        // the obvious way with xdotool and it is wrong twice: it perturbs the
        // very state the caller is about to act on, and it races anything else
        // moving the pointer. Stacking order plus geometry answers the same
        // question without touching anything.
        let stacking = self
            .run("xprop", &["-root", "_NET_CLIENT_LIST_STACKING"])
            .await
            .unwrap_or_default();
        let windows = self.windows().await?;
        Ok(topmost(&parse_stacking(&stacking), windows, x, y))
    }

    async fn click(&self, x: i32, y: i32, button: &str, count: u32) -> Result<()> {
        let n = match button {
            "middle" => "2",
            "right" => "3",
            _ => "1",
        };
        self.xdotool(&["mousemove", "--sync", &x.to_string(), &y.to_string()])
            .await?;
        tokio::time::sleep(ENTER).await;
        self.xdotool(&["click", "--repeat", &count.max(1).to_string(), n])
            .await?;
        Ok(())
    }

    async fn move_to(&self, x: i32, y: i32) -> Result<()> {
        self.xdotool(&["mousemove", "--sync", &x.to_string(), &y.to_string()])
            .await?;
        Ok(())
    }

    async fn scroll(&self, x: i32, y: i32, direction: &str, amount: u32) -> Result<()> {
        let n = match direction {
            "up" => "4",
            "left" => "6",
            "right" => "7",
            _ => "5",
        };
        self.xdotool(&["mousemove", "--sync", &x.to_string(), &y.to_string()])
            .await?;
        self.xdotool(&["click", "--repeat", &amount.max(1).to_string(), n])
            .await?;
        Ok(())
    }

    async fn drag(&self, from: (i32, i32), to: (i32, i32)) -> Result<()> {
        self.xdotool(&[
            "mousemove",
            "--sync",
            &from.0.to_string(),
            &from.1.to_string(),
        ])
        .await?;
        tokio::time::sleep(ENTER).await;
        // Armed before the press is sent: a cancellation while `mousedown`
        // is still running must release the button too.
        let mut guard = ReleaseGuard::new(self.xdotool_program(), &self.display, &["mouseup", "1"]);
        self.xdotool(&["mousedown", "1"]).await?;
        // Intermediate points, because applications that implement dragging
        // themselves need motion to react to, not a teleport.
        let moved: Result<()> = async {
            for step in 1..=DRAG_STEPS {
                let t = step as f64 / DRAG_STEPS as f64;
                let x = from.0 + ((to.0 - from.0) as f64 * t).round() as i32;
                let y = from.1 + ((to.1 - from.1) as f64 * t).round() as i32;
                self.xdotool(&["mousemove", "--sync", &x.to_string(), &y.to_string()])
                    .await?;
            }
            tokio::time::sleep(ENTER).await;
            Ok(())
        }
        .await;
        let released = self.xdotool(&["mouseup", "1"]).await;
        guard.disarm();
        moved?;
        released?;
        Ok(())
    }

    async fn press(&self, x: i32, y: i32, button: &str) -> Result<()> {
        let n = match button {
            "middle" => "2",
            "right" => "3",
            _ => "1",
        };
        self.xdotool(&["mousemove", "--sync", &x.to_string(), &y.to_string()])
            .await?;
        tokio::time::sleep(ENTER).await;
        self.xdotool(&["mousedown", n]).await?;
        Ok(())
    }

    async fn release(&self, x: i32, y: i32, button: &str) -> Result<()> {
        let n = match button {
            "middle" => "2",
            "right" => "3",
            _ => "1",
        };
        self.xdotool(&["mousemove", "--sync", &x.to_string(), &y.to_string()])
            .await?;
        self.xdotool(&["mouseup", n]).await?;
        Ok(())
    }

    async fn cursor(&self) -> Result<(i32, i32)> {
        let out = self.xdotool(&["getmouselocation", "--shell"]).await?;
        parse_mouse(&out).ok_or_else(|| anyhow!("could not read the pointer position from xdotool"))
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        // `--` so a leading dash in the text is not read as a flag, and
        // --clearmodifiers so a key the user happens to be holding does not
        // turn the whole string into shortcuts.
        self.xdotool(&["type", "--clearmodifiers", "--delay", "12", "--", text])
            .await?;
        Ok(())
    }

    async fn key(&self, chord: &Chord, repeat: u32, hold_ms: Option<u32>) -> Result<()> {
        let spelling = chord.x11();
        if let Some(ms) = hold_ms {
            // Armed before the press is sent: a cancellation while `keydown`
            // is still running must release the key too.
            let mut guard = ReleaseGuard::new(
                self.xdotool_program(),
                &self.display,
                &["keyup", "--clearmodifiers", &spelling],
            );
            self.xdotool(&["keydown", "--clearmodifiers", &spelling])
                .await?;
            tokio::time::sleep(std::time::Duration::from_millis(ms as u64)).await;
            let released = self
                .xdotool(&["keyup", "--clearmodifiers", &spelling])
                .await;
            guard.disarm();
            released?;
            return Ok(());
        }
        self.xdotool(&[
            "key",
            "--clearmodifiers",
            "--repeat",
            &repeat.max(1).to_string(),
            &spelling,
        ])
        .await?;
        Ok(())
    }
}

/// How many points a drag is broken into.
const DRAG_STEPS: u32 = 12;

/// Two processes per window is the cost of this list, so it has a ceiling. A
/// desktop with more than this many windows open has other problems.
const WINDOW_MAX: usize = 60;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_comes_out_of_xdotools_shell_form() {
        let out = "WINDOW=54525954\nX=1928\nY=34\nWIDTH=1912\nHEIGHT=1046\nSCREEN=0\n";
        assert_eq!(
            parse_geometry(out),
            Some(Rect {
                x: 1928,
                y: 34,
                width: 1912,
                height: 1046
            })
        );
    }

    #[test]
    fn a_negative_position_survives_because_x_allows_one() {
        let out = "X=-12\nY=-8\nWIDTH=100\nHEIGHT=50\n";
        let rect = parse_geometry(out).unwrap();
        assert_eq!((rect.x, rect.y), (-12, -8));
    }

    #[test]
    fn geometry_without_a_size_is_not_a_rectangle() {
        assert_eq!(parse_geometry("X=1\nY=2\n"), None);
        assert_eq!(parse_geometry(""), None);
        assert_eq!(parse_geometry("WIDTH=oops\nHEIGHT=2\nX=0\nY=0\n"), None);
    }

    #[test]
    fn the_pointer_position_is_read_from_the_same_shape() {
        let out = "X=960\nY=540\nSCREEN=0\nWINDOW=12345\n";
        assert_eq!(parse_mouse(out), Some((960, 540)));
        assert_eq!(parse_mouse("SCREEN=0\n"), None);
    }

    #[test]
    fn xrandr_gives_one_output_per_connected_line() {
        let out = "\
Screen 0: minimum 320 x 200, current 3840 x 1080, maximum 16384 x 16384
eDP-1 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 344mm x 194mm
   1920x1080     60.01*+  40.00
HDMI-1 connected 1920x1080+1920+0 (normal left inverted right x axis y axis) 530mm x 300mm
DP-2 disconnected (normal left inverted right x axis y axis)
";
        let outputs = parse_xrandr(out);
        assert_eq!(outputs.len(), 2, "disconnected outputs are not outputs");
        assert_eq!(outputs[0].name, "eDP-1");
        assert_eq!(outputs[0].rect.x, 0);
        assert_eq!(outputs[1].name, "HDMI-1");
        assert_eq!(outputs[1].rect.x, 1920);
        // X bakes scaling into the mode, so nothing here should claim otherwise.
        assert!(outputs.iter().all(|o| o.scale == 1.0));
    }

    #[test]
    fn a_rotated_output_still_parses() {
        let out = "DP-1 connected 1080x1920+0+0 left (normal left inverted right) 300mm x 530mm\n";
        let outputs = parse_xrandr(out);
        assert_eq!(outputs.len(), 1);
        assert_eq!(
            (outputs[0].rect.width, outputs[0].rect.height),
            (1080, 1920)
        );
    }

    #[test]
    fn xrandr_noise_is_not_an_output() {
        for junk in [
            "",
            "Screen 0: minimum 320 x 200, current 3840 x 1080\n",
            "eDP-1 connected\n",
            "eDP-1 connected garbage\n",
        ] {
            assert!(parse_xrandr(junk).is_empty(), "{junk:?}");
        }
    }

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_window_with_no_area_or_no_name_is_not_listed() {
        let rows = vec![
            (
                1,
                "real".to_string(),
                "xterm".to_string(),
                rect(0, 0, 800, 600),
            ),
            (
                2,
                "an input proxy".to_string(),
                String::new(),
                rect(0, 0, 1, 1),
            ),
            (3, String::new(), "xterm".to_string(), rect(0, 0, 800, 600)),
        ];
        let windows = assemble(rows, None, &[]);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].title, "real");
    }

    #[test]
    fn a_window_is_on_the_output_its_middle_is_over() {
        let outputs = parse_xrandr(
            "eDP-1 connected 1920x1080+0+0 (normal)\nHDMI-1 connected 1920x1080+1920+0 (normal)\n",
        );
        let rows = vec![
            (
                1,
                "left".to_string(),
                String::new(),
                rect(100, 100, 400, 300),
            ),
            (
                2,
                "right".to_string(),
                String::new(),
                rect(2000, 100, 400, 300),
            ),
            (
                3,
                "off in space".to_string(),
                String::new(),
                rect(9000, 9000, 400, 300),
            ),
        ];
        let windows = assemble(rows, Some(2), &outputs);
        assert_eq!(windows[0].output, "eDP-1");
        assert_eq!(windows[1].output, "HDMI-1");
        assert_eq!(
            windows[2].output, "",
            "no output claims it, so none is named"
        );
        assert!(windows[1].focused, "the focused id is the focused window");
        assert!(!windows[0].focused);
    }

    #[test]
    fn a_window_straddling_two_outputs_belongs_to_the_one_with_its_middle() {
        let outputs = parse_xrandr(
            "eDP-1 connected 1920x1080+0+0 (normal)\nHDMI-1 connected 1920x1080+1920+0 (normal)\n",
        );
        // Starts on the left output, but most of it is on the right.
        let rows = vec![(
            1,
            "straddling".to_string(),
            String::new(),
            rect(1800, 0, 400, 300),
        )];
        assert_eq!(assemble(rows, None, &outputs)[0].output, "HDMI-1");
    }

    #[test]
    fn the_stacking_list_is_read_bottom_to_top() {
        let out =
            "_NET_CLIENT_LIST_STACKING(WINDOW): window id # 0x2a00003, 0x1c00003, 0x4400001\n";
        assert_eq!(parse_stacking(out), vec![0x2a00003, 0x1c00003, 0x4400001]);
    }

    #[test]
    fn no_stacking_information_is_an_empty_list_not_a_panic() {
        for junk in [
            "",
            "_NET_CLIENT_LIST_STACKING:  not found.\n",
            "_NET_CLIENT_LIST_STACKING(WINDOW): window id # \n",
            "# nonsense, 0xzz",
        ] {
            assert!(parse_stacking(junk).len() <= 1, "{junk:?}");
        }
    }

    fn window(id: i64, r: Rect) -> Window {
        Window {
            id,
            title: format!("w{id}"),
            app: String::new(),
            output: String::new(),
            workspace: String::new(),
            rect: r,
            visible: true,
            focused: false,
        }
    }

    #[test]
    fn a_point_belongs_to_the_window_highest_in_the_stack() {
        let under = window(1, rect(0, 0, 800, 600));
        let over = window(2, rect(100, 100, 200, 200));
        // 2 is above 1.
        let stacking = vec![1, 2];
        let got = topmost(&stacking, vec![under.clone(), over.clone()], 150, 150);
        assert_eq!(got.map(|w| w.id), Some(2));
        // Outside the upper one, the lower one owns the point.
        let got = topmost(&stacking, vec![under.clone(), over.clone()], 500, 500);
        assert_eq!(got.map(|w| w.id), Some(1));
        // Outside both.
        assert!(topmost(&stacking, vec![under, over], 900, 900).is_none());
    }

    #[test]
    fn reversing_the_stack_reverses_the_answer() {
        let a = window(1, rect(0, 0, 400, 400));
        let b = window(2, rect(0, 0, 400, 400));
        assert_eq!(
            topmost(&[1, 2], vec![a.clone(), b.clone()], 10, 10).map(|w| w.id),
            Some(2)
        );
        assert_eq!(topmost(&[2, 1], vec![a, b], 10, 10).map(|w| w.id), Some(1));
    }

    /// The choice between two wrong answers, pinned so it cannot drift: a
    /// window the stacking list does not mention loses to one it does. If it
    /// won, the unmanaged desktop-background window would own every point and
    /// every click would be refused as covered.
    #[test]
    fn an_unlisted_window_loses_to_a_listed_one() {
        let desktop = window(99, rect(0, 0, 1920, 1080));
        let app = window(1, rect(100, 100, 400, 400));
        let got = topmost(&[1], vec![desktop, app], 200, 200);
        assert_eq!(got.map(|w| w.id), Some(1));
    }

    #[test]
    fn with_no_stacking_information_at_all_a_point_still_finds_a_window() {
        let app = window(7, rect(0, 0, 400, 400));
        assert_eq!(topmost(&[], vec![app], 10, 10).map(|w| w.id), Some(7));
    }

    #[test]
    fn x11_says_it_can_do_the_two_things_wayland_could_not() {
        let x11 = X11::on(":0");
        assert!(x11.can_drag(), "xdotool moves the pointer while held");
        assert!(x11.can_type());
        assert_eq!(x11.kind(), "x11");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drag_and_hold_release_on_error_and_cancellation() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let bin = dir.path().join("fake-xdotool");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = \"mousemove\" ] && [ \"$3\" = \"15\" ]; then exit 1; fi\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let x11 = X11 {
            display: ":99".into(),
            xdotool_bin: bin.display().to_string(),
        };

        // 1. Intermediate mousemove failure still sends mouseup 1.
        let err = x11.drag((10, 10), (70, 70)).await.unwrap_err();
        assert!(err.to_string().contains("mousemove"), "{err}");
        let lines = std::fs::read_to_string(&log).unwrap();
        assert!(lines.contains("mousedown 1\n"), "{lines}");
        assert!(lines.contains("mouseup 1\n"), "{lines}");

        // 2. Cancelling key hold during sleep sends keyup via drop guard.
        std::fs::write(&log, "").unwrap();
        let chord = crate::keys::parse("ctrl+a").unwrap();
        let mut hold_fut = Box::pin(x11.key(&chord, 1, Some(5000)));
        for _ in 0..50 {
            tokio::select! {
                res = &mut hold_fut => panic!("hold finished early: {res:?}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {
                    if std::fs::read_to_string(&log).unwrap_or_default().contains("keydown") {
                        break;
                    }
                }
            }
        }
        drop(hold_fut);
        let lines = std::fs::read_to_string(&log).unwrap();
        assert!(lines.contains("keydown --clearmodifiers"), "{lines}");
        assert!(lines.contains("keyup --clearmodifiers"), "{lines}");
    }
}
