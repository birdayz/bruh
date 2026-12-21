//! Driving a desktop.
//!
//! One tool, `desktop`. It speaks the vocabulary the vendor computer-use tools
//! already established — `screenshot`, `left_click`, `left_click_drag`,
//! `hold_key`, `cursor_position`, `wait` — because a model has seen those names
//! far more often than any we could invent, and a name it has to be taught is a
//! name it gets wrong under pressure. Where the vendors differ from each other
//! the other spelling is an alias, so a call written for either one arrives here
//! meaning what it said.
//!
//! What is *added* to that vocabulary is the part those tools do not have: a
//! desktop made of windows. Both vendor tools take a screen and a coordinate,
//! and that is the design [RFC 0006](../../../docs/rfcs/0006-computer-use.md)
//! rejected, for a measured reason:
//!
//! > A click aimed at a window's remembered rectangle landed in a terminal,
//! > because the window was on a workspace that was not showing on that output.
//!
//! A screen coordinate does not belong to a window; it belongs to whatever is
//! visible there now. So `windows` and `outputs` say what is actually on screen,
//! a screenshot is of one window by default, coordinates are in *that image*,
//! and every action re-checks the window before it acts. `zoom` exists because a
//! window scaled down to 1280 makes small text unreadable, and a model that
//! cannot read a label clicks the wrong one.
//!
//! How any of it is carried out is [`backend::Screen`]'s problem — sway here, X11
//! in a benchmark guest. The tool's surface does not change between them: what a
//! machine cannot do, it says when asked, rather than being described
//! differently.
//!
//! The privacy consequence is taken seriously. A browser photographs pages it
//! was told to visit; this photographs whatever someone is doing. So a window
//! is the unit, a whole output has to be asked for by name, and the copies on
//! disk are swept.

pub mod backend;
pub mod geom;
pub mod keys;
pub mod sway;
pub mod x11;

use anyhow::{Context, Result, anyhow, bail};
use backend::{Screen, Window};
use base64::Engine;
use bruh_core::item::Image;
use bruh_core::process::{Group, isolate};
use bruh_core::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};
use geom::{Mapping, fit_scale, png_size};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Output as ProcessOutput, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use sway::Sway;
use x11::X11;

pub(crate) async fn run_isolated(
    mut cmd: tokio::process::Command,
    context: &str,
) -> Result<ProcessOutput> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    isolate(&mut cmd);
    let child = cmd.spawn().with_context(|| context.to_string())?;
    let group = Group::adopt(child.id());
    let out = child
        .wait_with_output()
        .await
        .with_context(|| context.to_string())?;
    group.release();
    Ok(out)
}

/// The longest edge of an image handed to a model.
///
/// A window is usually smaller than this and is sent at its logical size, which
/// makes the image the coordinate space. An ultrawide output is not: 5120 across
/// becomes 1280 with the factor stated.
const MOST: u32 = 1280;

/// After the click, before anything looks at the result.
const SETTLE: Duration = Duration::from_millis(150);

/// Past this many images in one session, say so: the per-image limits tighten
/// once a request carries more than about twenty.
const IMAGE_BUDGET: usize = 20;

/// A key repeated more than this is a stuck key, not an instruction.
const REPEAT_MAX: u32 = 50;

/// Holding a key for longer than this is a held key nobody meant.
const HOLD_MAX: u32 = 5_000;

/// A desktop is not a place to paste a file into.
const TYPE_MAX: usize = 4_000;

/// Whether an X display is *the* desktop, or just XWayland inside another one.
///
/// `DISPLAY` being set is not enough to conclude X11. Every Wayland session with
/// XWayland running sets it, and driving that display would produce a tool that
/// works on X applications and silently does nothing for the native ones — the
/// worst possible failure, because it looks like the model being bad at clicking.
///
/// So: on a Wayland session that is not one we can talk to, there is no desktop
/// tool. That is the honest answer, and it is what GNOME and KDE need libei for.
fn x11_is_the_desktop(inside_wayland: bool) -> bool {
    !inside_wayland
}

/// The longest `wait`. A model that wants two minutes should say so twice and
/// look at what changed in between, rather than sleeping through it.
const WAIT_MAX: u32 = 10_000;

/// How long a screenshot on disk is worth keeping. Same bargain the browser
/// makes, and it matters more here: these are pictures of someone's desktop.
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub struct Desktop {
    /// Which desktop this drives, and how. Injected: the transport is a wiring
    /// decision, not something the tool's surface reflects.
    screen: Arc<dyn Screen>,
    shots: PathBuf,
    seq: Arc<AtomicU64>,
    /// How many images this agent has handed over, and a hash of the last
    /// one. Both exist for the same reason: images are the expensive part of
    /// looking, and past twenty in one request the limits tighten.
    sent: tokio::sync::Mutex<(usize, u64)>,
    /// The last look at each window: the image's mapping, and the window's
    /// rectangle at the time.
    ///
    /// Both, because they answer different questions. The mapping converts image
    /// coordinates; the rectangle is what tells us the window has moved since —
    /// and for a zoom those are not the same thing, since a zoom's area is a
    /// part of the window rather than the whole of it. Comparing the mapping's
    /// own area against the window would make every zoom look stale.
    seen: tokio::sync::Mutex<std::collections::HashMap<i64, Look>>,
}

impl Desktop {
    /// The tool, if this desktop can be seen.
    ///
    /// `None` when there is no backend, so the model is never offered a tool
    /// that cannot work here — the bargain `bash` makes with `sudo` and
    /// `browser` makes with Firefox.
    pub async fn detect() -> Option<Desktop> {
        // sway and X11 are the only transports; an XQuartz DISPLAY on macOS
        // is not the desktop (github.com/birdayz/bruh/issues/29).
        if !cfg!(target_os = "linux") {
            return None;
        }
        if let Some(sway) = Sway::detect().await {
            return Some(Desktop::with(Box::new(sway)));
        }
        if !x11_is_the_desktop(std::env::var_os("WAYLAND_DISPLAY").is_some()) {
            return None;
        }
        X11::detect().await.map(|x11| Desktop::with(Box::new(x11)))
    }

    /// The tool over a transport somebody else picked.
    pub fn with(screen: Box<dyn Screen>) -> Desktop {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        Desktop {
            screen: Arc::from(screen),
            shots: home.join(".bruh").join("screenshots"),
            seq: Arc::new(AtomicU64::new(0)),
            seen: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            sent: tokio::sync::Mutex::new((0, 0)),
        }
    }

    /// Fresh per-agent look and duplicate-image state sharing the same screen.
    pub fn fork(&self) -> Desktop {
        Desktop {
            screen: Arc::clone(&self.screen),
            shots: self.shots.clone(),
            seq: Arc::clone(&self.seq),
            sent: tokio::sync::Mutex::new((0, 0)),
            seen: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn with_shots_in(mut self, shots: PathBuf) -> Desktop {
        self.shots = shots;
        self
    }

    async fn act(&self, args: Args) -> Result<Done> {
        match args.action {
            Action::Windows => {
                let mut windows = self.screen.windows().await?;
                if windows.is_empty() {
                    return Ok(Done::ok("no windows are open"));
                }
                // Visible first: the ones that can be looked at now are the ones
                // worth reading first.
                windows.sort_by_key(|w| (!w.focused, !w.visible, w.output.clone(), w.id));
                let lines: Vec<String> = windows.iter().map(Window::describe).collect();
                Ok(Done::ok(format!(
                    "windows (id, app, output/workspace, position and size, state, title):\n{}",
                    lines.join("\n")
                )))
            }

            Action::Outputs => {
                let outputs = self.screen.outputs().await?;
                let lines: Vec<String> = outputs
                    .iter()
                    .map(|o| {
                        format!(
                            "{:<10} {},{} {}x{} logical  scale {}  showing {}{}",
                            o.name,
                            o.rect.x,
                            o.rect.y,
                            o.rect.width,
                            o.rect.height,
                            o.scale,
                            o.workspace.as_deref().unwrap_or("-"),
                            if o.focused { "  (focused)" } else { "" },
                        )
                    })
                    .collect();
                Ok(Done::ok(format!(
                    "outputs — sizes are logical; a capture states its own mapping:\n{}",
                    lines.join("\n")
                )))
            }

            Action::MouseMove => {
                let (window, at) = self.aim(&args).await?;
                self.screen.move_to(at.x, at.y).await?;
                Ok(Done::ok(format!(
                    "moved the pointer to {}",
                    at.describe(&window)
                )))
            }

            Action::CursorPosition => {
                let (x, y) = self.screen.cursor().await?;
                let where_it_is = match self.screen.window_at(x, y).await {
                    Ok(Some(w)) => format!(", over {} (window {})", w.name(), w.id),
                    _ => String::new(),
                };
                Ok(Done::ok(format!(
                    "the pointer is at logical screen ({x}, {y}){where_it_is}"
                )))
            }

            Action::Wait => {
                let ms = args.hold_ms.unwrap_or(1000).min(WAIT_MAX);
                tokio::time::sleep(Duration::from_millis(ms as u64)).await;
                Ok(Done::ok(format!(
                    "waited {:.1}s — capture again to see what changed",
                    ms as f64 / 1000.0
                )))
            }

            Action::Click
            | Action::DoubleClick
            | Action::TripleClick
            | Action::RightClick
            | Action::MiddleClick => {
                let (default_button, default_count) = args
                    .action
                    .as_click()
                    .expect("every arm listed here is a click");
                // A named action fixes the button; plain `click` takes one.
                let name = match args.action {
                    Action::Click => args.button.as_deref().unwrap_or(default_button),
                    _ => default_button,
                };
                if !matches!(name, "left" | "middle" | "right") {
                    bail!("`{name}` is not a button: left, middle or right");
                }
                let count = match args.action {
                    Action::Click => args.count.unwrap_or(default_count).clamp(1, 3),
                    _ => default_count,
                };
                let (window, at) = self.aim(&args).await?;
                self.screen.click(at.x, at.y, name, count).await?;
                // Let the application react before anyone photographs it.
                tokio::time::sleep(SETTLE).await;
                let verb = match (name, count) {
                    ("left", 1) => "clicked".to_string(),
                    (_, 1) => format!("{name}-clicked"),
                    _ => format!("{name}-clicked {count} times"),
                };
                Ok(Done::ok(format!("{verb} {}", at.describe(&window))))
            }

            Action::LeftClickDrag | Action::LeftMouseDown | Action::LeftMouseUp
                if !self.screen.can_drag() =>
            {
                bail!("{}", self.screen.no_drag_because())
            }

            Action::LeftMouseDown | Action::LeftMouseUp => {
                let (window, at) = self.aim(&args).await?;
                let button = args.button.as_deref().unwrap_or("left");
                if args.action == Action::LeftMouseDown {
                    self.screen.press(at.x, at.y, button).await?;
                    Ok(Done::ok(format!(
                        "holding the {button} button down at {} — it stays held until released",
                        at.describe(&window)
                    )))
                } else {
                    self.screen.release(at.x, at.y, button).await?;
                    tokio::time::sleep(SETTLE).await;
                    Ok(Done::ok(format!(
                        "released the {button} button at {}",
                        at.describe(&window)
                    )))
                }
            }

            Action::LeftClickDrag => {
                let (window, from) = self.aim(&args).await?;
                let to = self
                    .resolve(
                        &window,
                        args.to_x,
                        args.to_y,
                        args.to_screen_x,
                        args.to_screen_y,
                    )
                    .await?;
                if !window.rect.contains(to.x, to.y) {
                    bail!(
                        "the drag would end at ({}, {}), outside window {}",
                        to.x,
                        to.y,
                        window.id
                    );
                }
                self.screen.drag((from.x, from.y), (to.x, to.y)).await?;
                tokio::time::sleep(SETTLE).await;
                Ok(Done::ok(format!(
                    "dragged from {} to screen ({}, {})",
                    from.describe(&window),
                    to.x,
                    to.y
                )))
            }

            Action::Zoom => {
                let window = self.find(args.window.as_deref()).await?;
                if !window.visible {
                    bail!(
                        "{} is {}, which is not showing",
                        window.name(),
                        window.place()
                    );
                }
                let region = args.region.as_ref().ok_or_else(|| {
                    anyhow!("`zoom` needs `region`: [x0, y0, x1, y1] in the image")
                })?;
                if region.len() != 4 {
                    bail!(
                        "`region` is [x0, y0, x1, y1] — four numbers, in the image's coordinates"
                    );
                }
                let look = *self.seen.lock().await.get(&window.id).ok_or_else(|| {
                    anyhow!(
                        "capture window {} first — `region` is in its image",
                        window.id
                    )
                })?;
                if look.window != window.rect {
                    bail!(
                        "window {} has moved since it was captured — capture it again",
                        window.id
                    );
                }
                let mapping = look.mapping;
                let (w, h) = mapping.image;
                let (rx0, ry0, rx1, ry1) = (region[0], region[1], region[2], region[3]);
                if rx0 < 0
                    || ry0 < 0
                    || rx1 < 0
                    || ry1 < 0
                    || rx0 > i64::from(w)
                    || rx1 > i64::from(w)
                    || ry0 > i64::from(h)
                    || ry1 > i64::from(h)
                {
                    bail!(
                        "region [{rx0}, {ry0}, {rx1}, {ry1}] is outside the {w}x{h} image of window {}",
                        window.id
                    );
                }
                let (x0, y0) = mapping.to_screen(rx0 as f64, ry0 as f64);
                let (x1, y1) = mapping.to_screen(rx1 as f64, ry1 as f64);
                let min_x = i64::from(x0.min(x1));
                let min_y = i64::from(y0.min(y1));
                let max_x = i64::from(x0.max(x1));
                let max_y = i64::from(y0.max(y1));
                let raw = geom::Rect {
                    x: min_x as i32,
                    y: min_y as i32,
                    width: (max_x - min_x).max(1).min(i64::from(i32::MAX)) as i32,
                    height: (max_y - min_y).max(1).min(i64::from(i32::MAX)) as i32,
                };
                let area = raw.intersect(look.window).ok_or_else(|| {
                    anyhow!(
                        "region [{rx0}, {ry0}, {rx1}, {ry1}] falls outside window {}",
                        window.id
                    )
                })?;
                if area.width < 8 || area.height < 8 {
                    bail!(
                        "that region is {}x{} logical — too small to be worth a look",
                        area.width,
                        area.height
                    );
                }
                let shot = self.shoot(area).await?;
                // The zoom becomes the coordinate space for clicking, because
                // clicking precisely is why anyone zooms. Said out loud, since
                // it changes what x/y mean.
                self.seen.lock().await.insert(
                    window.id,
                    Look {
                        mapping: shot.mapping,
                        window: window.rect,
                    },
                );
                Ok(shot.told(&format!(
                    "a {}x{} region of window {} — x/y now refer to THIS image; \
                     capture the window again for the whole of it",
                    area.width, area.height, window.id
                )))
            }

            Action::Scroll => {
                let (window, at) = self.aim(&args).await?;
                let direction = args.direction.as_deref().unwrap_or("down");
                if !matches!(direction, "up" | "down" | "left" | "right") {
                    bail!("`{direction}` is not a direction: up, down, left or right");
                }
                let amount = args.amount.unwrap_or(3).clamp(1, 10);
                self.screen.scroll(at.x, at.y, direction, amount).await?;
                tokio::time::sleep(SETTLE).await;
                Ok(Done::ok(format!(
                    "scrolled {direction} {amount} at {}",
                    at.describe(&window)
                )))
            }

            Action::Type | Action::Key | Action::HoldKey if !self.screen.can_type() => {
                bail!("{}", self.screen.no_type_because())
            }

            Action::Type | Action::Key | Action::HoldKey => {
                // Typing goes wherever the keyboard is pointed, which is not a
                // coordinate — so the check is focus, not geometry.
                let window = self.find(args.window.as_deref()).await?;
                if !window.focused {
                    if !args.focus.unwrap_or(false) {
                        let focused = self
                            .screen
                            .windows()
                            .await?
                            .into_iter()
                            .find(|w| w.focused)
                            .map(|w| w.name())
                            .unwrap_or_else(|| "nothing".into());
                        bail!(
                            "{} is not focused, so this would type into {focused} — pass \
                             `focus: true` to focus it first",
                            window.name()
                        );
                    }
                    self.screen.focus(window.id).await?;
                    // Give the compositor a moment to actually move focus
                    // before the keystrokes arrive.
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }

                if args.action == Action::Type {
                    let text = args
                        .text
                        .as_deref()
                        .ok_or_else(|| anyhow!("`type` needs `text`"))?;
                    if text.is_empty() {
                        bail!("`text` is empty, so there is nothing to type");
                    }
                    if text.chars().count() > TYPE_MAX {
                        bail!("`text` is longer than {TYPE_MAX} characters");
                    }
                    self.screen.type_text(text).await?;
                    Ok(Done::ok(format!(
                        "typed {} characters into {}",
                        text.chars().count(),
                        window.name()
                    )))
                } else {
                    let spec = args
                        .keys
                        .as_ref()
                        .map(Keys::chord)
                        .ok_or_else(|| anyhow!("`key` needs `keys`"))?;
                    let chord = keys::parse(&spec)?;
                    let repeat = args.repeat.unwrap_or(1).clamp(1, REPEAT_MAX);
                    // `hold_key` holds by definition; `key` only if asked.
                    // Bound total hold duration across repeats to HOLD_MAX.
                    let max_each = (HOLD_MAX / repeat).max(1);
                    let hold = match args.action {
                        Action::HoldKey => Some(args.hold_ms.unwrap_or(500).min(max_each)),
                        _ => args.hold_ms.map(|ms| ms.min(max_each)),
                    };
                    self.screen.key(&chord, repeat, hold).await?;
                    let how = match (repeat, hold) {
                        (1, None) => String::new(),
                        (n, None) => format!(" {n} times"),
                        (1, Some(ms)) => format!(", held {ms}ms"),
                        (n, Some(ms)) => format!(" {n} times, each held {ms}ms"),
                    };
                    Ok(Done::ok(format!(
                        "pressed {spec}{how} in {}",
                        window.name()
                    )))
                }
            }

            Action::Focus => {
                let window = self.find(args.window.as_deref()).await?;
                self.screen.focus(window.id).await?;
                Ok(Done::ok(format!(
                    "focused {} {}",
                    window.name(),
                    window.place()
                )))
            }

            Action::Screenshot => match (&args.window, &args.output) {
                (Some(_), Some(_)) => bail!("`capture` takes `window` or `output`, not both"),
                (None, None) => bail!(
                    "`capture` needs `window` (an id or part of a title) — or `output` for a \
                     whole screen, which photographs everything on it"
                ),
                (Some(_), None) => {
                    let window = self.find(args.window.as_deref()).await?;
                    // The refusal that matters. Focusing it here would
                    // rearrange the user's desktop without being asked;
                    // capturing anyway would photograph a different window and
                    // call it this one.
                    if !window.visible {
                        bail!(
                            "{} is {}, which is not showing — nothing is there to photograph. \
                             Use `focus` first if that is what you want.",
                            window.name(),
                            window.place()
                        );
                    }
                    let shot = self.shoot(window.rect).await?;
                    self.seen.lock().await.insert(
                        window.id,
                        Look {
                            mapping: shot.mapping,
                            window: window.rect,
                        },
                    );
                    Ok(shot.told(&format!(
                        "window {} — {} {}",
                        window.id,
                        window.name(),
                        window.place()
                    )))
                }
                (None, Some(name)) => {
                    let outputs = self.screen.outputs().await?;
                    let output = outputs
                        .iter()
                        .find(|o| o.name.eq_ignore_ascii_case(name))
                        .ok_or_else(|| {
                            anyhow!(
                                "no output called `{name}` — there is {}",
                                outputs
                                    .iter()
                                    .map(|o| o.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        })?;
                    let shot = self.shoot(output.rect).await?;
                    Ok(shot.told(&format!(
                        "output {} — everything showing on it, workspace {}",
                        output.name,
                        output.workspace.as_deref().unwrap_or("-")
                    )))
                }
            },
        }
    }

    /// One coordinate pair, from an image or from the screen.
    async fn resolve(
        &self,
        window: &Window,
        x: Option<i64>,
        y: Option<i64>,
        screen_x: Option<i32>,
        screen_y: Option<i32>,
    ) -> Result<At> {
        match (screen_x, screen_y, x, y) {
            (Some(sx), Some(sy), None, None) => Ok(At {
                x: sx,
                y: sy,
                from: None,
            }),
            (None, None, Some(ix), Some(iy)) => {
                let look = *self.seen.lock().await.get(&window.id).ok_or_else(|| {
                    anyhow!(
                        "capture window {} first — `x`/`y` are coordinates in the image a capture \
                         returns. For raw screen coordinates use `screen_x`/`screen_y`.",
                        window.id
                    )
                })?;
                // The window's rectangle, not the mapping's area: after a zoom
                // the mapping covers a part of the window, and comparing that
                // against the whole window would call every zoom stale.
                if look.window != window.rect {
                    bail!(
                        "window {} has moved or resized since it was captured ({}x{} at {},{} \
                         then, {}x{} at {},{} now) — capture it again",
                        window.id,
                        look.window.width,
                        look.window.height,
                        look.window.x,
                        look.window.y,
                        window.rect.width,
                        window.rect.height,
                        window.rect.x,
                        window.rect.y
                    );
                }
                let mapping = look.mapping;
                let (w, h) = mapping.image;
                if ix < 0 || iy < 0 || ix >= i64::from(w) || iy >= i64::from(h) {
                    bail!(
                        "({ix}, {iy}) is outside the {w}x{h} image of window {}",
                        window.id
                    );
                }
                let (sx, sy) = mapping.to_screen(ix as f64, iy as f64);
                Ok(At {
                    x: sx,
                    y: sy,
                    from: Some((ix as i32, iy as i32)),
                })
            }
            _ => bail!(
                "give `x` and `y` (coordinates in this window's captured image), or \
                 `screen_x` and `screen_y`"
            ),
        }
    }

    /// Where a pointer action will happen, and every reason it might not.
    ///
    /// Five checks, and each one is a failure that has actually happened or
    /// would be invisible if it did:
    ///
    /// 1. the window exists;
    /// 2. it is on screen — a hidden window's rectangle belongs to whatever is
    ///    showing there instead, which is how a click aimed at a browser landed
    ///    in a terminal;
    /// 3. it has not moved or resized since the capture the coordinates came
    ///    from, or the mapping describes a window that is no longer there;
    /// 4. the point is inside the image;
    /// 5. the compositor agrees that the resolved point belongs to *this*
    ///    window — the desktop's version of asking what is on top.
    async fn aim(&self, args: &Args) -> Result<(Window, At)> {
        let window = self.find(args.window.as_deref()).await?;
        if !window.visible {
            bail!(
                "{} is {}, which is not showing — a click there would go to whatever is. \
                 Use `focus` first.",
                window.name(),
                window.place()
            );
        }

        let at = self
            .resolve(&window, args.x, args.y, args.screen_x, args.screen_y)
            .await?;

        if !window.rect.contains(at.x, at.y) {
            bail!(
                "({}, {}) is outside window {}, which is {}x{} at {},{}",
                at.x,
                at.y,
                window.id,
                window.rect.width,
                window.rect.height,
                window.rect.x,
                window.rect.y
            );
        }

        // The last check, and the one that catches what nothing else would.
        match self.screen.window_at(at.x, at.y).await? {
            Some(there) if there.id != window.id => bail!(
                "({}, {}) belongs to {}, not to window {} — it is on top there",
                at.x,
                at.y,
                there.name(),
                window.id
            ),
            _ => {}
        }
        Ok((window, at))
    }

    /// The window a request names: an id, or the only one whose title or app
    /// contains the text.
    ///
    /// Ambiguity is refused with the candidates rather than resolved by picking
    /// the first: acting on the wrong window is the failure this tool is built
    /// to avoid.
    async fn find(&self, given: Option<&str>) -> Result<Window> {
        let given = given.ok_or_else(|| anyhow!("which window? an id, or part of its title"))?;
        let windows = self.screen.windows().await?;

        if let Ok(id) = given.trim().parse::<i64>() {
            return windows
                .into_iter()
                .find(|w| w.id == id)
                .ok_or_else(|| anyhow!("no window with id {id} — `windows` lists them"));
        }

        let needle = given.to_lowercase();
        let matched: Vec<Window> = windows
            .into_iter()
            .filter(|w| {
                w.title.to_lowercase().contains(&needle) || w.app.to_lowercase().contains(&needle)
            })
            .collect();
        match matched.len() {
            0 => bail!("no window matching `{given}` — `windows` lists them"),
            1 => Ok(matched.into_iter().next().expect("just counted")),
            _ => {
                // Prefer an unambiguous *visible* match: several windows of one
                // application is the normal case, and only one of them can be
                // looked at.
                let visible: Vec<&Window> = matched.iter().filter(|w| w.visible).collect();
                if let [only] = visible.as_slice() {
                    return Ok((*only).clone());
                }
                bail!(
                    "`{given}` matches {} windows — name one by id:\n{}",
                    matched.len(),
                    matched
                        .iter()
                        .map(Window::describe)
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            }
        }
    }

    async fn shoot(&self, area: geom::Rect) -> Result<Shot> {
        let png = self.screen.capture(area, fit_scale(area, MOST)).await?;
        // Measured, not predicted: `grim` rounds how it likes, and a mapping
        // that disagrees with the image by a pixel is one every coordinate is
        // read through.
        let size =
            png_size(&png).ok_or_else(|| anyhow!("the capture was not a PNG this can measure"))?;
        let mapping = Mapping::new(area, size);
        // Identical pixels are worth a sentence rather than an image. A desktop
        // that has not changed is the common case between two looks at it.
        let print = fingerprint(&png);
        let mut sent = self.sent.lock().await;
        if sent.1 == print && sent.0 > 0 {
            return Ok(Shot {
                image: None,
                path: None,
                mapping,
                note: Some("unchanged, pixel for pixel, from the last capture".into()),
            });
        }
        sent.0 += 1;
        sent.1 = print;
        // Their own limit, and worth passing on: past twenty images in one
        // request the per-image limits tighten, and a long session of looking
        // will get there.
        let note = (sent.0 > IMAGE_BUDGET).then(|| {
            format!(
                "{} images so far this session — past about {IMAGE_BUDGET} they start crowding \
                 the request; capture less often or narrower",
                sent.0
            )
        });
        drop(sent);

        let path = self.path();
        // A failed write loses the human's copy, not the model's.
        let saved = bruh_core::write_private_shot(&path, &png).is_ok();
        // Once per capture, off the hot path: these are pictures of a desktop
        // and they should not pile up forever.
        let shots = self.shots.clone();
        tokio::task::spawn_blocking(move || prune(&shots, std::time::SystemTime::now(), KEEP));

        Ok(Shot {
            image: Some(Image {
                media_type: "image/png".into(),
                data: base64::engine::general_purpose::STANDARD.encode(&png),
            }),
            path: saved.then_some(path),
            mapping,
            note,
        })
    }

    fn path(&self) -> PathBuf {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        self.shots.join(format!("desktop-{secs}-{n}.png"))
    }
}

/// A resolved point: where on screen, and where it came from.
struct At {
    x: i32,
    y: i32,
    /// The image coordinates it was derived from, when it was.
    from: Option<(i32, i32)>,
}

impl At {
    fn describe(&self, window: &Window) -> String {
        let who = {
            let mut w = window.clone();
            w.title = truncate_title(&window.title);
            w.name()
        };
        match self.from {
            Some((ix, iy)) => format!(
                "({ix}, {iy}) in window {} = screen ({}, {}) — on {who}",
                window.id, self.x, self.y
            ),
            None => format!("screen ({}, {}) — on {who}", self.x, self.y),
        }
    }
}

fn truncate_title(title: &str) -> String {
    if title.chars().count() <= 40 {
        return title.to_string();
    }
    format!("{}…", title.chars().take(39).collect::<String>())
}

/// What the model was last shown of a window.
#[derive(Debug, Clone, Copy)]
struct Look {
    mapping: Mapping,
    /// The window's rectangle when the look was taken.
    window: geom::Rect,
}

struct Shot {
    /// `None` when the pixels are the ones already sent.
    image: Option<Image>,
    path: Option<PathBuf>,
    mapping: Mapping,
    note: Option<String>,
}

impl Shot {
    /// The result: what was photographed, how the image maps to the screen, and
    /// where the copy went.
    fn told(self, what: &str) -> Done {
        let mut text = format!("captured {what}\n{}", self.mapping.explain());
        if let Some(path) = &self.path {
            text.push_str(&format!("\nscreenshot: {}", path.display()));
        }
        if let Some(note) = &self.note {
            text.push_str(&format!("\n{note}"));
        }
        match self.image {
            Some(image) => Done::ok(text).with_images(vec![image]),
            None => Done::ok(text),
        }
    }
}

/// A cheap hash — FNV-1a — of a capture, to tell "the same pixels" from "new
/// pixels". A collision costs one skipped image, not a wrong answer.
fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// Delete captures older than `keep`. Deliberately duplicated from the browser
/// crate rather than shared: ten lines, and neither crate should depend on the
/// other to clean up after itself.
fn prune(dir: &std::path::Path, now: std::time::SystemTime, keep: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut gone = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "png") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|at| now.duration_since(at).is_ok_and(|age| age > keep))
            .unwrap_or(false);
        if stale && std::fs::remove_file(&path).is_ok() {
            gone += 1;
        }
    }
    gone
}

impl Desktop {
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "desktop".into(),
            description: "\
                Drive this machine's desktop: see which windows are open, look at one, click in \
                it, type into it.\n\n\
                **A window is the unit, and you screenshot it before you click in it.** `x`/`y` \
                are coordinates in the image a `screenshot` returned — so click what you saw, \
                with no arithmetic. The tool converts, and refuses if the window moved since, if \
                the point is outside the image, or if the compositor says another window is on \
                top there. `screen_x`/`screen_y` take raw logical screen coordinates instead, \
                for when the image is not where the position came from. `coordinate: [x, y]` \
                works too, if that is the spelling you know.\n\n\
                A window on a workspace that is not showing can be neither photographed nor \
                clicked: nothing of it is there, and a click would go to whatever is. `focus` is \
                the deliberate way to change that, and it rearranges the user's desktop.\n\n\
                Actions — pointer and keyboard first, since they are the ones with a shape:\n\
                - screenshot: window = an id or part of a title — one window\n\
                - screenshot: output = a screen's name — everything showing on it, which is more \
                  than the task usually needs and more of the user's business than it needs to see\n\
                - left_click, right_click, middle_click, double_click, triple_click: window, x, y\n\
                - mouse_move: window, x, y — the pointer only\n\
                - left_click_drag: window, x, y (from) and to_x, to_y (release)\n\
                - left_mouse_down, left_mouse_up: for a gesture you build yourself\n\
                - scroll: window, x, y, scroll_direction = up|down|left|right, scroll_amount\n\
                - type: window, text\n\
                - key: window, keys — one chord, e.g. Enter, Tab, ctrl+s; optional repeat\n\
                - hold_key: the same, held for `duration` seconds\n\
                - cursor_position: where the pointer is now\n\
                - wait: duration seconds, for something that is still loading\n\
                And the ones a desktop needs that a bare screen does not:\n\
                - windows: every window with id, app, output, workspace, position, size, state\n\
                - outputs: the screens, their logical sizes and scales\n\
                - zoom: window, region = [x0, y0, x1, y1] in that window's image — a part of it at \
                  full size, for anything too small to read once the window was scaled down. After \
                  a zoom, x/y refer to the zoomed image; screenshot the window again for the whole\n\
                - focus: window — raise it, so only when asked\n\n\
                Typing goes wherever the keyboard is pointed, so `type`, `key` and `hold_key` \
                refuse unless the window is focused; pass `focus: true` to focus it first.\n\n\
                Not every desktop can do every one of these. An action this machine cannot \
                perform fails saying so and why, rather than being described differently here — \
                the surface is the same wherever it runs."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "screenshot", "left_click", "right_click", "middle_click",
                            "double_click", "triple_click", "mouse_move", "left_click_drag",
                            "left_mouse_down", "left_mouse_up", "scroll", "type", "key",
                            "hold_key", "cursor_position", "wait",
                            "windows", "outputs", "zoom", "focus"
                        ],
                        "description": "What to do."
                    },
                    "window": {
                        "type": "string",
                        "description": "A window id from `windows`, or text matching its title or app."
                    },
                    "output": {
                        "type": "string",
                        "description": "For screenshot: a screen's name, e.g. eDP-1. Photographs everything on it."
                    },
                    "x": { "type": "integer", "description": "Horizontal position in the window's captured image." },
                    "y": { "type": "integer", "description": "Vertical position in the window's captured image." },
                    "coordinate": {
                        "type": "array",
                        "description": "[x, y] in the window's captured image — the same as x/y.",
                        "items": { "type": "integer" }
                    },
                    "screen_x": { "type": "integer", "description": "Raw logical screen x, instead of x/y." },
                    "screen_y": { "type": "integer", "description": "Raw logical screen y, instead of x/y." },
                    "button": { "type": "string", "enum": ["left", "middle", "right"], "description": "For left_click and the mouse_down/up pair. Default left." },
                    "count": { "type": "integer", "description": "For left_click: 2 for a double click. Default 1." },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"], "description": "For scroll. Also spelled scroll_direction." },
                    "amount": { "type": "integer", "description": "For scroll: wheel notches. Default 3. Also spelled scroll_amount." },
                    "text": { "type": "string", "description": "For type: the text to type." },
                    "keys": {
                        "description": "For key and hold_key: one chord, e.g. Enter or ctrl+s. A list of key names works too.",
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" } }
                        ]
                    },
                    "focus": { "type": "boolean", "description": "Focus the window first instead of refusing." },
                    "to_x": { "type": "integer", "description": "For left_click_drag: where to release, in image coordinates." },
                    "to_y": { "type": "integer", "description": "For left_click_drag: where to release, in image coordinates." },
                    "start_coordinate": {
                        "type": "array",
                        "description": "For left_click_drag: [x, y] to press at, with `coordinate` the release point.",
                        "items": { "type": "integer" }
                    },
                    "path": {
                        "type": "array",
                        "description": "For left_click_drag: [{x, y}, ...]. Only the first and last points are used.",
                        "items": {
                            "type": "object",
                            "properties": { "x": { "type": "integer" }, "y": { "type": "integer" } },
                            "required": ["x", "y"]
                        }
                    },
                    "to_screen_x": { "type": "integer", "description": "For left_click_drag: release point in screen coordinates." },
                    "to_screen_y": { "type": "integer", "description": "For left_click_drag: release point in screen coordinates." },
                    "repeat": { "type": "integer", "description": "For key: press it this many times in one call." },
                    "duration": { "type": "number", "description": "Seconds: how long hold_key holds, or wait waits." },
                    "hold_ms": { "type": "integer", "description": "The same in milliseconds." },
                    "region": {
                        "type": "array",
                        "description": "For zoom: [x0, y0, x1, y1] in the window's captured image.",
                        "items": { "type": "integer" }
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            // The picture is the point, and two captures at once would race the
            // compositor for no gain.
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
            doc: None,
        }
    }
}

#[async_trait::async_trait]
impl Tool for Desktop {
    fn fork_for_agent(&self, _agent: &str) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(self.fork()))
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOut {
        let mut args: Args = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolOut::err(format!("bad arguments: {e}")),
        };
        args.normalize();
        match self.act(args).await {
            Ok(done) => ToolOut::Done(done),
            Err(e) => ToolOut::err(bruh_core::diagnostics::model_error(&e)),
        }
    }
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Action {
    // Ours: a desktop is made of windows, and none of the vendor toolsets have
    // a name for that.
    Windows,
    Outputs,
    Focus,
    Zoom,

    // Theirs. The canonical spelling is Anthropic's; the aliases are the other
    // names the same action goes by, so a model that learned either vendor's
    // vocabulary reaches the right thing instead of an error.
    #[serde(alias = "capture")]
    Screenshot,
    #[serde(alias = "left_click")]
    Click,
    DoubleClick,
    TripleClick,
    RightClick,
    MiddleClick,
    #[serde(alias = "move")]
    MouseMove,
    #[serde(alias = "drag", alias = "left_click_drag")]
    LeftClickDrag,
    #[serde(alias = "mouse_down")]
    LeftMouseDown,
    #[serde(alias = "mouse_up")]
    LeftMouseUp,
    Scroll,
    Type,
    #[serde(alias = "keypress")]
    Key,
    HoldKey,
    CursorPosition,
    Wait,
}

impl Action {
    /// The click actions are one action with arguments filled in. Anthropic
    /// spells them out separately, so both spellings arrive here and leave as
    /// the same thing.
    fn as_click(self) -> Option<(&'static str, u32)> {
        Some(match self {
            Action::Click => ("left", 1),
            Action::DoubleClick => ("left", 2),
            Action::TripleClick => ("left", 3),
            Action::RightClick => ("right", 1),
            Action::MiddleClick => ("middle", 1),
            _ => return None,
        })
    }
}

/// A point in a `path`.
#[derive(Deserialize, Debug)]
struct Point {
    x: i64,
    y: i64,
}

/// A chord, however it was written: `"ctrl+c"` or `["ctrl", "c"]`. Anthropic
/// puts it in a string, OpenAI in a list.
#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum Keys {
    One(String),
    Many(Vec<String>),
}

impl Keys {
    fn chord(&self) -> String {
        match self {
            Keys::One(s) => s.clone(),
            Keys::Many(parts) => parts.join("+"),
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Args {
    action: Action,
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    output: Option<String>,
    /// Coordinates in the window's captured image.
    #[serde(default)]
    x: Option<i64>,
    #[serde(default)]
    y: Option<i64>,
    /// `[x, y]`, which is how both vendor toolsets pass a point. Same meaning as
    /// `x`/`y`; whichever arrives is used.
    #[serde(default)]
    coordinate: Option<Vec<i64>>,
    #[serde(default)]
    start_coordinate: Option<Vec<i64>>,
    /// A path of `{x, y}` points, as the OpenAI tool spells a drag. Only the
    /// ends are used, and the tool says so rather than pretending otherwise.
    #[serde(default)]
    path: Option<Vec<Point>>,
    /// Raw logical screen coordinates, for when the image is not the source.
    #[serde(default)]
    screen_x: Option<i32>,
    #[serde(default)]
    screen_y: Option<i32>,
    #[serde(default)]
    button: Option<String>,
    #[serde(default)]
    count: Option<u32>,
    #[serde(default, alias = "scroll_direction")]
    direction: Option<String>,
    #[serde(default, alias = "scroll_amount")]
    amount: Option<u32>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    keys: Option<Keys>,
    /// Seconds, as `wait` and `hold_key` take it in both vendor toolsets.
    #[serde(default)]
    duration: Option<f64>,
    /// Focus the window before typing, rather than refusing.
    #[serde(default)]
    focus: Option<bool>,
    #[serde(default)]
    to_x: Option<i64>,
    #[serde(default)]
    to_y: Option<i64>,
    #[serde(default)]
    to_screen_x: Option<i32>,
    #[serde(default)]
    to_screen_y: Option<i32>,
    #[serde(default)]
    repeat: Option<u32>,
    #[serde(default)]
    hold_ms: Option<u32>,
    /// `[x0, y0, x1, y1]` in the image's coordinates.
    #[serde(default)]
    region: Option<Vec<i64>>,
}

impl Args {
    /// Collapse the spellings.
    ///
    /// Three vocabularies name the same point three ways, and everything below
    /// this line should only ever see one of them. Explicit `x`/`y` win, on the
    /// grounds that the more specific thing a caller wrote is the thing they
    /// meant.
    fn normalize(&mut self) {
        if let Some(c) = self.coordinate.take().filter(|c| c.len() == 2) {
            self.x = self.x.or(Some(c[0]));
            self.y = self.y.or(Some(c[1]));
        }
        if let Some(c) = self.start_coordinate.take().filter(|c| c.len() == 2) {
            // Anthropic's drag reads start_coordinate -> coordinate, so the
            // start is the origin and what landed in x/y is the target.
            let (to_x, to_y) = (self.x, self.y);
            self.x = Some(c[0]);
            self.y = Some(c[1]);
            self.to_x = self.to_x.or(to_x);
            self.to_y = self.to_y.or(to_y);
        }
        if let Some(path) = self.path.take()
            && let (Some(first), Some(last)) = (path.first(), path.last())
        {
            self.x = self.x.or(Some(first.x));
            self.y = self.y.or(Some(first.y));
            self.to_x = self.to_x.or(Some(last.x));
            self.to_y = self.to_y.or(Some(last.y));
        }
        if let Some(seconds) = self.duration {
            let ms = (seconds * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32;
            self.hold_ms = self.hold_ms.or(Some(ms));
        }
        // Anthropic's `key` carries the chord in `text`. Nothing else does, so
        // this only applies where `keys` was not given at all.
        if self.keys.is_none()
            && matches!(self.action, Action::Key | Action::HoldKey)
            && let Some(text) = self.text.clone()
        {
            self.keys = Some(Keys::One(text));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Result<Args, serde_json::Error> {
        serde_json::from_value(v)
    }

    /// Every advertised action parses, every action is advertised, and every one
    /// is described — the model has nothing else to go on.
    fn stub() -> Desktop {
        Desktop::with(Box::new(Sway::on("seat0", false)))
    }

    #[test]
    fn the_schema_and_the_description_agree_on_the_actions() {
        let def = stub().definition();
        let listed: Vec<&str> = def.parameters["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            listed,
            [
                "screenshot",
                "left_click",
                "right_click",
                "middle_click",
                "double_click",
                "triple_click",
                "mouse_move",
                "left_click_drag",
                "left_mouse_down",
                "left_mouse_up",
                "scroll",
                "type",
                "key",
                "hold_key",
                "cursor_position",
                "wait",
                "windows",
                "outputs",
                "zoom",
                "focus",
            ]
        );
        for name in &listed {
            args(json!({ "action": name })).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                def.description.contains(name),
                "`{name}` is advertised but not described"
            );
        }
        assert_eq!(def.name, "desktop");
        assert_eq!(def.asyncness, Async::Never);
        assert_eq!(def.concurrency, Concurrency::Exclusive);
    }

    /// The rule that keeps a click honest has to be in the description, because
    /// the description is the only place the model learns it.
    #[test]
    fn the_description_states_the_capture_before_click_rule() {
        let def = stub().definition();
        assert!(
            def.description
                .contains("screenshot it before you click in it"),
            "{}",
            def.description
        );
        assert!(def.description.contains("logical"));
        // And that typing follows focus rather than coordinates.
        assert!(def.description.contains("focused"));
    }

    /// The surface is the same on every transport.
    ///
    /// It used to interpolate "UNAVAILABLE here" into the description when a
    /// capability was missing, which is what the vendors deliberately do not do:
    /// Anthropic ships all seventeen computer members everywhere, and OpenAI
    /// removed the field that told the model what kind of environment it was in.
    /// A description that varies by machine also varies the cached prompt
    /// prefix, and makes a benchmark number incomparable between environments.
    /// What a machine cannot do, it says when asked to do it.
    /// Without `wtype`, `type`, `key` and `hold_key` refuse with the remedy (the
    /// spec), not the generic "cannot type".
    #[tokio::test]
    async fn typing_without_wtype_refuses_with_what_to_install() {
        for action in ["type", "key", "hold_key"] {
            let args =
                norm(json!({"action": action, "window": "foot", "text": "hi", "keys": "Enter"}));
            let err = stub().act(args).await.expect_err("no wtype: refused");
            let said = format!("{err:#}");
            assert!(said.contains("pacman -S wtype"), "{action}: {said}");
        }
    }

    #[test]
    fn the_description_does_not_change_with_the_transport() {
        let said = stub().definition().description;
        assert!(!said.contains("UNAVAILABLE"), "{said}");
        assert!(!said.contains("wtype"), "{said}");
        assert!(!said.contains("sway"), "{said}");
        // And it says that a refusal is how a gap shows up.
        assert!(said.contains("fails saying so and why"), "{said}");
    }

    /// Parsed the way `run` parses: through `normalize`, which is where the
    /// three vocabularies become one.
    fn norm(v: Value) -> Args {
        let mut args: Args = serde_json::from_value(v).expect("should parse");
        args.normalize();
        args
    }

    /// The whole point of the naming: a call written for either vendor's
    /// computer tool arrives here meaning what it said.
    ///
    /// These are the shapes as those tools document them — `coordinate` for a
    /// point, `start_coordinate` for where a drag begins, `text` carrying a
    /// chord for `key`, `duration` in seconds, and OpenAI's `keys` list and
    /// `path`. None of them are our spelling, and all of them work.
    #[test]
    fn a_call_written_for_the_anthropic_tool_means_what_it_says() {
        let a = norm(json!({ "action": "left_click", "coordinate": [100, 200] }));
        assert_eq!((a.x, a.y), (Some(100), Some(200)));
        assert_eq!(a.action.as_click(), Some(("left", 1)));

        let a = norm(json!({ "action": "double_click", "coordinate": [4, 5] }));
        assert_eq!(a.action.as_click(), Some(("left", 2)));
        let a = norm(json!({ "action": "triple_click", "coordinate": [4, 5] }));
        assert_eq!(a.action.as_click(), Some(("left", 3)));
        let a = norm(json!({ "action": "right_click", "coordinate": [4, 5] }));
        assert_eq!(a.action.as_click(), Some(("right", 1)));
        let a = norm(json!({ "action": "middle_click", "coordinate": [4, 5] }));
        assert_eq!(a.action.as_click(), Some(("middle", 1)));

        // start_coordinate is where the press happens, coordinate the release.
        let a = norm(json!({
            "action": "left_click_drag",
            "start_coordinate": [10, 20],
            "coordinate": [30, 40]
        }));
        assert_eq!((a.x, a.y), (Some(10), Some(20)), "the press is the origin");
        assert_eq!((a.to_x, a.to_y), (Some(30), Some(40)));

        // `key` carries its chord in `text`, which nothing else does.
        let a = norm(json!({ "action": "key", "text": "ctrl+s" }));
        assert_eq!(a.keys.as_ref().map(Keys::chord).as_deref(), Some("ctrl+s"));

        // hold_key and wait are in seconds.
        let a = norm(json!({ "action": "hold_key", "text": "shift", "duration": 1.5 }));
        assert_eq!(a.hold_ms, Some(1500));
        let a = norm(json!({ "action": "wait", "duration": 2 }));
        assert_eq!(a.hold_ms, Some(2000));

        // And the scroll parameter names.
        let a = norm(json!({
            "action": "scroll",
            "coordinate": [1, 2],
            "scroll_direction": "down",
            "scroll_amount": 5
        }));
        assert_eq!(a.direction.as_deref(), Some("down"));
        assert_eq!(a.amount, Some(5));
    }

    #[test]
    fn a_call_written_for_the_openai_tool_does_too() {
        // Its click is the plain name, with the button as an argument.
        let a = norm(json!({ "action": "click", "x": 7, "y": 8, "button": "right" }));
        assert_eq!(a.action, Action::Click);
        assert_eq!(a.button.as_deref(), Some("right"));

        // keypress takes a list of key names.
        let a = norm(json!({ "action": "keypress", "keys": ["ctrl", "c"] }));
        assert_eq!(a.action, Action::Key);
        assert_eq!(a.keys.as_ref().map(Keys::chord).as_deref(), Some("ctrl+c"));

        // A drag is a path, and we use its ends.
        let a = norm(json!({
            "action": "drag",
            "path": [{ "x": 1, "y": 2 }, { "x": 5, "y": 6 }, { "x": 9, "y": 10 }]
        }));
        assert_eq!(a.action, Action::LeftClickDrag);
        assert_eq!((a.x, a.y), (Some(1), Some(2)));
        assert_eq!((a.to_x, a.to_y), (Some(9), Some(10)), "the last point");

        let a = norm(json!({ "action": "move", "x": 1, "y": 2 }));
        assert_eq!(a.action, Action::MouseMove);
    }

    /// Every member of Anthropic's computer toolset either has a name here or
    /// is one we deliberately do not have. Written out so adding an action
    /// cannot quietly drift from the vocabulary a model already knows.
    #[test]
    fn every_action_the_vendor_toolsets_name_is_understood() {
        for name in [
            "key",
            "hold_key",
            "type",
            "cursor_position",
            "mouse_move",
            "left_mouse_down",
            "left_mouse_up",
            "left_click",
            "left_click_drag",
            "right_click",
            "middle_click",
            "double_click",
            "triple_click",
            "scroll",
            "wait",
            "screenshot",
            // OpenAI's spellings for the same things.
            "click",
            "drag",
            "keypress",
            "move",
            // And ours, which stay.
            "windows",
            "outputs",
            "zoom",
            "focus",
            "capture",
        ] {
            args(json!({ "action": name })).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    /// An explicit `x` is more specific than a `coordinate`, so it wins. This
    /// matters because a model that sends both has told us the same thing twice
    /// and we should not silently prefer the vaguer one.
    #[test]
    fn an_explicit_coordinate_beats_the_array_form() {
        let a = norm(json!({ "action": "left_click", "x": 1, "y": 2, "coordinate": [9, 9] }));
        assert_eq!((a.x, a.y), (Some(1), Some(2)));
    }

    #[test]
    fn a_coordinate_that_is_not_a_pair_is_ignored_rather_than_guessed() {
        for bad in [json!([1]), json!([1, 2, 3]), json!([])] {
            let a = norm(json!({ "action": "left_click", "coordinate": bad }));
            assert_eq!((a.x, a.y), (None, None));
        }
    }

    #[test]
    fn a_misspelled_argument_is_refused_rather_than_ignored() {
        assert!(args(json!({ "action": "screenshot", "windwo": "firefox" })).is_err());
        let err = args(json!({ "action": "teleport" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("windows"), "{err}");
    }

    /// The one decision `detect` makes that is not "ask and see".
    #[test]
    fn an_x_display_inside_a_wayland_session_is_not_the_desktop() {
        assert!(
            x11_is_the_desktop(false),
            "a bare X session is an X desktop"
        );
        assert!(
            !x11_is_the_desktop(true),
            "XWayland sets DISPLAY inside every Wayland session; driving it would \
             work for X clients and silently do nothing for native ones"
        );
    }

    #[test]
    fn identical_captures_fingerprint_the_same_and_different_ones_do_not() {
        assert_eq!(fingerprint(b"\x89PNGabc"), fingerprint(b"\x89PNGabc"));
        assert_ne!(fingerprint(b"\x89PNGabc"), fingerprint(b"\x89PNGabd"));
        assert_ne!(fingerprint(b""), fingerprint(b"\0"));
    }

    /// A region has to be four numbers, and a zoom needs one.
    #[test]
    fn a_malformed_region_is_refused_by_the_schema_or_the_plan() {
        // Four integers parse; the wrong count is caught where it is used, with
        // the shape named.
        assert!(args(json!({ "action": "zoom", "window": "1", "region": [0, 0, 10, 10] })).is_ok());
        assert!(args(json!({ "action": "zoom", "window": "1", "region": "0,0,10,10" })).is_err());
    }

    #[test]
    fn old_captures_are_swept_and_nothing_else_is() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("desktop-1-0.png"), "x").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "keep me").unwrap();
        let now = std::time::SystemTime::now();

        assert_eq!(prune(dir.path(), now, Duration::from_secs(3600)), 0);
        assert_eq!(
            prune(dir.path(), now + Duration::from_secs(1), Duration::ZERO),
            1
        );
        assert!(dir.path().join("notes.txt").exists());
    }

    fn fake_png(w: u32, h: u32) -> Vec<u8> {
        let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"[..]);
        png.extend_from_slice(&w.to_be_bytes());
        png.extend_from_slice(&h.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png
    }

    struct FakeScreen {
        win: Window,
        can_type: bool,
        captures: std::sync::Mutex<Vec<geom::Rect>>,
        clicks: std::sync::Mutex<Vec<(i32, i32)>>,
        keys: std::sync::Mutex<Vec<(u32, Option<u32>)>>,
        png_bytes: std::sync::Mutex<Vec<u8>>,
    }

    impl FakeScreen {
        fn new(win: Window) -> Self {
            let w = win.rect.width.max(1) as u32;
            let h = win.rect.height.max(1) as u32;
            FakeScreen {
                win,
                can_type: false,
                captures: std::sync::Mutex::new(Vec::new()),
                clicks: std::sync::Mutex::new(Vec::new()),
                keys: std::sync::Mutex::new(Vec::new()),
                png_bytes: std::sync::Mutex::new(fake_png(w, h)),
            }
        }

        fn with_typing(mut self) -> Self {
            self.can_type = true;
            self
        }
    }

    #[async_trait::async_trait]
    impl Screen for FakeScreen {
        fn kind(&self) -> &'static str {
            "fake"
        }
        fn can_type(&self) -> bool {
            self.can_type
        }
        fn can_drag(&self) -> bool {
            false
        }
        async fn outputs(&self) -> Result<Vec<backend::Output>> {
            Ok(Vec::new())
        }
        async fn windows(&self) -> Result<Vec<Window>> {
            Ok(vec![self.win.clone()])
        }
        async fn focus(&self, _id: i64) -> Result<()> {
            Ok(())
        }
        async fn capture(&self, area: geom::Rect, _scale: f64) -> Result<Vec<u8>> {
            self.captures.lock().unwrap().push(area);
            Ok(self.png_bytes.lock().unwrap().clone())
        }
        async fn window_at(&self, _x: i32, _y: i32) -> Result<Option<Window>> {
            Ok(Some(self.win.clone()))
        }
        async fn click(&self, x: i32, y: i32, _button: &str, _count: u32) -> Result<()> {
            self.clicks.lock().unwrap().push((x, y));
            Ok(())
        }
        async fn move_to(&self, _x: i32, _y: i32) -> Result<()> {
            Ok(())
        }
        async fn scroll(&self, _x: i32, _y: i32, _direction: &str, _amount: u32) -> Result<()> {
            Ok(())
        }
        async fn drag(&self, _from: (i32, i32), _to: (i32, i32)) -> Result<()> {
            Ok(())
        }
        async fn type_text(&self, _text: &str) -> Result<()> {
            Ok(())
        }
        async fn key(&self, _chord: &keys::Chord, repeat: u32, hold_ms: Option<u32>) -> Result<()> {
            self.keys.lock().unwrap().push((repeat, hold_ms));
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl Screen for std::sync::Arc<FakeScreen> {
        fn kind(&self) -> &'static str {
            (**self).kind()
        }
        fn can_type(&self) -> bool {
            (**self).can_type()
        }
        fn can_drag(&self) -> bool {
            (**self).can_drag()
        }
        async fn outputs(&self) -> Result<Vec<backend::Output>> {
            (**self).outputs().await
        }
        async fn windows(&self) -> Result<Vec<Window>> {
            (**self).windows().await
        }
        async fn focus(&self, id: i64) -> Result<()> {
            (**self).focus(id).await
        }
        async fn capture(&self, area: geom::Rect, scale: f64) -> Result<Vec<u8>> {
            (**self).capture(area, scale).await
        }
        async fn window_at(&self, x: i32, y: i32) -> Result<Option<Window>> {
            (**self).window_at(x, y).await
        }
        async fn click(&self, x: i32, y: i32, b: &str, c: u32) -> Result<()> {
            (**self).click(x, y, b, c).await
        }
        async fn move_to(&self, x: i32, y: i32) -> Result<()> {
            (**self).move_to(x, y).await
        }
        async fn scroll(&self, x: i32, y: i32, d: &str, a: u32) -> Result<()> {
            (**self).scroll(x, y, d, a).await
        }
        async fn drag(&self, f: (i32, i32), t: (i32, i32)) -> Result<()> {
            (**self).drag(f, t).await
        }
        async fn type_text(&self, t: &str) -> Result<()> {
            (**self).type_text(t).await
        }
        async fn key(&self, c: &keys::Chord, r: u32, h: Option<u32>) -> Result<()> {
            (**self).key(c, r, h).await
        }
    }

    #[tokio::test]
    async fn zoom_refuses_out_of_image_regions_and_stays_inside_window() {
        let dir = tempfile::tempdir().unwrap();
        let win = Window {
            id: 42,
            title: "foot".into(),
            app: "foot".into(),
            output: "DP-1".into(),
            workspace: "1".into(),
            rect: geom::Rect {
                x: 100,
                y: 50,
                width: 800,
                height: 600,
            },
            visible: true,
            focused: true,
        };
        let screen = std::sync::Arc::new(FakeScreen::new(win));
        struct Shared(std::sync::Arc<FakeScreen>);
        #[async_trait::async_trait]
        impl Screen for Shared {
            fn kind(&self) -> &'static str {
                self.0.kind()
            }
            fn can_type(&self) -> bool {
                self.0.can_type()
            }
            fn can_drag(&self) -> bool {
                self.0.can_drag()
            }
            async fn outputs(&self) -> Result<Vec<backend::Output>> {
                self.0.outputs().await
            }
            async fn windows(&self) -> Result<Vec<Window>> {
                self.0.windows().await
            }
            async fn focus(&self, id: i64) -> Result<()> {
                self.0.focus(id).await
            }
            async fn capture(&self, area: geom::Rect, scale: f64) -> Result<Vec<u8>> {
                self.0.capture(area, scale).await
            }
            async fn window_at(&self, x: i32, y: i32) -> Result<Option<Window>> {
                self.0.window_at(x, y).await
            }
            async fn click(&self, x: i32, y: i32, b: &str, c: u32) -> Result<()> {
                self.0.click(x, y, b, c).await
            }
            async fn move_to(&self, x: i32, y: i32) -> Result<()> {
                self.0.move_to(x, y).await
            }
            async fn scroll(&self, x: i32, y: i32, d: &str, a: u32) -> Result<()> {
                self.0.scroll(x, y, d, a).await
            }
            async fn drag(&self, f: (i32, i32), t: (i32, i32)) -> Result<()> {
                self.0.drag(f, t).await
            }
            async fn type_text(&self, t: &str) -> Result<()> {
                self.0.type_text(t).await
            }
            async fn key(&self, c: &keys::Chord, r: u32, h: Option<u32>) -> Result<()> {
                self.0.key(c, r, h).await
            }
        }
        let desktop =
            Desktop::with(Box::new(Shared(screen.clone()))).with_shots_in(dir.path().to_path_buf());
        desktop
            .act(norm(json!({"action": "screenshot", "window": "42"})))
            .await
            .unwrap();

        for bad in [
            [-5000, -5000, 9000, 9000],
            [-1, 0, 100, 100],
            [0, 0, 801, 600],
            [0, 0, 800, 601],
            [100, 100, i64::MAX, 200],
        ] {
            let err = desktop
                .act(norm(
                    json!({"action": "zoom", "window": "42", "region": bad}),
                ))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("outside"), "{bad:?}: {err}");
        }
        // Only the initial screenshot was captured.
        assert_eq!(screen.captures.lock().unwrap().len(), 1);

        // Inclusive upper bound [400, 300, 800, 600] succeeds and captures inside window rect.
        desktop
            .act(norm(
                json!({"action": "zoom", "window": "42", "region": [400, 300, 800, 600]}),
            ))
            .await
            .unwrap();
        let captured = *screen.captures.lock().unwrap().last().unwrap();
        assert_eq!(
            captured,
            geom::Rect {
                x: 500,
                y: 350,
                width: 400,
                height: 300
            }
        );
    }

    #[tokio::test]
    async fn forked_agents_keep_independent_look_and_duplicate_image_state() {
        let dir = tempfile::tempdir().unwrap();
        let win = Window {
            id: 94,
            title: "app".into(),
            app: "app".into(),
            output: "DP-1".into(),
            workspace: "1".into(),
            rect: geom::Rect {
                x: 100,
                y: 50,
                width: 800,
                height: 600,
            },
            visible: true,
            focused: true,
        };
        let screen = std::sync::Arc::new(FakeScreen::new(win));
        struct Shared(std::sync::Arc<FakeScreen>);
        #[async_trait::async_trait]
        impl Screen for Shared {
            fn kind(&self) -> &'static str {
                self.0.kind()
            }
            fn can_type(&self) -> bool {
                self.0.can_type()
            }
            fn can_drag(&self) -> bool {
                self.0.can_drag()
            }
            async fn outputs(&self) -> Result<Vec<backend::Output>> {
                self.0.outputs().await
            }
            async fn windows(&self) -> Result<Vec<Window>> {
                self.0.windows().await
            }
            async fn focus(&self, id: i64) -> Result<()> {
                self.0.focus(id).await
            }
            async fn capture(&self, area: geom::Rect, scale: f64) -> Result<Vec<u8>> {
                self.0.capture(area, scale).await
            }
            async fn window_at(&self, x: i32, y: i32) -> Result<Option<Window>> {
                self.0.window_at(x, y).await
            }
            async fn click(&self, x: i32, y: i32, b: &str, c: u32) -> Result<()> {
                self.0.click(x, y, b, c).await
            }
            async fn move_to(&self, x: i32, y: i32) -> Result<()> {
                self.0.move_to(x, y).await
            }
            async fn scroll(&self, x: i32, y: i32, d: &str, a: u32) -> Result<()> {
                self.0.scroll(x, y, d, a).await
            }
            async fn drag(&self, f: (i32, i32), t: (i32, i32)) -> Result<()> {
                self.0.drag(f, t).await
            }
            async fn type_text(&self, t: &str) -> Result<()> {
                self.0.type_text(t).await
            }
            async fn key(&self, c: &keys::Chord, r: u32, h: Option<u32>) -> Result<()> {
                self.0.key(c, r, h).await
            }
        }
        let root =
            Desktop::with(Box::new(Shared(screen.clone()))).with_shots_in(dir.path().to_path_buf());
        let child = root
            .fork_for_agent("worker")
            .expect("Desktop must fork per agent");
        let ctx = ToolCtx {
            cwd: dir.path().to_path_buf(),
        };
        let done = |out: ToolOut| match out {
            ToolOut::Done(d) => d,
            ToolOut::Deferred(_) => panic!("unexpected deferred tool output"),
        };

        // Root takes a screenshot and gets an image.
        let r1 = done(
            root.run(json!({"action": "screenshot", "window": "94"}), &ctx)
                .await,
        );
        assert_eq!(r1.images.len(), 1);

        // Child's first screenshot of the exact same unchanged window must still receive the image.
        let c1 = done(
            child
                .run(json!({"action": "screenshot", "window": "94"}), &ctx)
                .await,
        );
        assert_eq!(c1.images.len(), 1);

        // Root zooming must not clobber child's full-window coordinate mapping.
        *screen.png_bytes.lock().unwrap() = fake_png(400, 300);
        let z = done(
            root.run(
                json!({"action": "zoom", "window": "94", "region": [0, 0, 400, 300]}),
                &ctx,
            )
            .await,
        );
        assert!(!z.is_error);

        // Child clicks at (400, 300) in its full-window 800x600 image -> screen (500, 350).
        let click = done(
            child
                .run(
                    json!({"action": "left_click", "window": "94", "x": 400, "y": 300}),
                    &ctx,
                )
                .await,
        );
        assert!(!click.is_error);
        assert_eq!(*screen.clicks.lock().unwrap().last().unwrap(), (500, 350));
    }

    #[tokio::test]
    async fn hold_duration_across_repeats_is_bounded_by_hold_max() {
        let dir = tempfile::tempdir().unwrap();
        let win = Window {
            id: 7,
            title: "foot".into(),
            app: "foot".into(),
            output: "DP-1".into(),
            workspace: "1".into(),
            rect: geom::Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            visible: true,
            focused: true,
        };
        let screen = std::sync::Arc::new(FakeScreen::new(win).with_typing());
        let desktop =
            Desktop::with(Box::new(screen.clone())).with_shots_in(dir.path().to_path_buf());

        desktop
            .act(norm(json!({
                "action": "hold_key",
                "window": "7",
                "keys": "Return",
                "repeat": 25,
                "hold_ms": 5000
            })))
            .await
            .unwrap();
        desktop
            .act(norm(json!({
                "action": "hold_key",
                "window": "7",
                "keys": "ctrl+a",
                "repeat": REPEAT_MAX,
                "hold_ms": 5000
            })))
            .await
            .unwrap();
        desktop
            .act(norm(json!({
                "action": "key",
                "window": "7",
                "keys": "a",
                "repeat": REPEAT_MAX,
                "hold_ms": 5000
            })))
            .await
            .unwrap();

        let recorded = screen.keys.lock().unwrap().clone();
        assert_eq!(recorded.len(), 3);
        for (repeat, hold) in recorded {
            let ms = hold.expect("hold duration must be recorded");
            assert!(ms <= HOLD_MAX / repeat, "repeat={repeat} hold={ms}");
            assert!(repeat * ms <= HOLD_MAX, "repeat={repeat} hold={ms}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn desktop_shoot_writes_private_dir_and_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let shots_dir = dir.path().join("nested").join("screenshots");
        let win = Window {
            id: 7,
            title: "foot".into(),
            app: "foot".into(),
            output: "DP-1".into(),
            workspace: "1".into(),
            rect: geom::Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            visible: true,
            focused: true,
        };
        let screen = FakeScreen::new(win);
        *screen.png_bytes.lock().unwrap() = fake_png(800, 600);
        let desktop = Desktop::with(Box::new(screen)).with_shots_in(shots_dir.clone());

        let shot = desktop
            .shoot(geom::Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            })
            .await
            .unwrap();
        let path = shot.path.expect("screenshot must be saved");

        let dir_mode = std::fs::metadata(&shots_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode & 0o077, 0, "shots dir mode was {dir_mode:o}");
        assert_eq!(file_mode & 0o077, 0, "shot file mode was {file_mode:o}");
        assert_eq!(file_mode & 0o600, 0o600, "shot file mode was {file_mode:o}");
    }
}
