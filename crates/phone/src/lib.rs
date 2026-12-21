//! Driving an Android phone.
//!
//! One tool, `phone`, for the apps that only exist on Android: a phone on a USB
//! cable, reached through `adb`. The shape follows the two tools beside it. Like
//! the browser, the screen is read as elements with refs, so a model taps
//! "Next" rather than a pixel it estimated; like the desktop, a screenshot states
//! how its pixels map to the screen, and coordinates are in the image the model
//! saw.
//!
//! A real phone rather than an emulator, because the apps that only exist on
//! Android are disproportionately the ones that check they are on a real phone
//! (banking, payments, anything with Play Integrity), and because a phone has a
//! camera, a SIM and push notifications. See [the spec](../../../docs/specs/phone.md).

pub mod adb;
pub mod keys;
pub mod live;
pub mod ui;

use adb::{Bridge, Device, parse_devices, quote};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use bruh_core::item::Image;
use bruh_core::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use ui::{Bounds, Element};

/// The longest edge of a screenshot handed to a model. A phone is tall: 1440x2880
/// becomes 640x1280, which is still legible and a quarter of the tokens.
const MOST: u32 = 1280;

/// Past this many images in a session, say so: per-image limits tighten.
const IMAGE_BUDGET: usize = 20;

/// The longest `wait`.
const WAIT_MAX_MS: u64 = 10_000;

/// The longest `wait_for`.
const WAIT_FOR_MAX_MS: u64 = 30_000;

/// How long screenshots of a phone are kept. They are pictures of someone's
/// messages and accounts.
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long the screen gets to settle after an action before the screenshot
/// that was asked for with it.
const SETTLE: Duration = Duration::from_millis(700);

pub struct Phone {
    bridge: Arc<dyn Bridge>,
    shots: PathBuf,
    seq: Arc<AtomicU64>,
    /// Shared across forks so a ref from one agent's read can never be mistaken
    /// for another's.
    generation: Arc<AtomicU64>,
    /// Per device: the last screenshot's mapping.
    looks: tokio::sync::Mutex<HashMap<String, Look>>,
    /// Per device: the last read's elements.
    reads: tokio::sync::Mutex<HashMap<String, Read>>,
    /// Images handed over, and a fingerprint of the last.
    sent: tokio::sync::Mutex<(usize, u64)>,
    /// Who holds each phone: the agent, or a person watching it live.
    hub: Option<Arc<live::Hub>>,
    /// Per device: the change of hands this agent last acted under.
    epochs: tokio::sync::Mutex<HashMap<String, u64>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    /// The screen in device pixels, in the orientation it was captured in.
    screen: (u32, u32),
    /// The image the model was given.
    image: (u32, u32),
}

impl Look {
    fn factors(&self) -> (f64, f64) {
        let per = |s: u32, i: u32| {
            if i == 0 {
                1.0
            } else {
                f64::from(s) / f64::from(i)
            }
        };
        (
            per(self.screen.0, self.image.0),
            per(self.screen.1, self.image.1),
        )
    }

    /// The device pixel at the centre of an image pixel.
    fn screen_point(&self, x: i64, y: i64) -> Result<(i32, i32)> {
        if x < 0 || y < 0 || x >= i64::from(self.image.0) || y >= i64::from(self.image.1) {
            bail!(
                "({x}, {y}) is outside the {}x{} screenshot",
                self.image.0,
                self.image.1
            );
        }
        let (fx, fy) = self.factors();
        Ok((
            ((x as f64 + 0.5) * fx).floor() as i32,
            ((y as f64 + 0.5) * fy).floor() as i32,
        ))
    }

    fn explain(&self) -> String {
        let (w, h) = self.image;
        if self.image == self.screen {
            return format!("image {w}x{h} is the screen, pixel for pixel");
        }
        let (fx, _) = self.factors();
        format!(
            "image {w}x{h} of the {}x{} screen; x/y are in this image (x {fx:.3} = device pixels)",
            self.screen.0, self.screen.1
        )
    }
}

struct Read {
    generation: u64,
    elements: Vec<Element>,
}

impl Phone {
    /// The tool, if this machine has `adb`. Whether a phone is plugged in is
    /// asked at each call, since cables come and go.
    pub fn detect() -> Option<Phone> {
        let adb = adb::Adb::detect()?;
        let mut phone = Phone::with(Arc::new(adb));
        phone.hub = live::hub();
        Some(phone)
    }

    /// Share control with this hub, so a person taking the phone live stops
    /// this tool's input.
    pub fn with_hub(mut self, hub: Arc<live::Hub>) -> Phone {
        self.hub = Some(hub);
        self
    }

    pub fn with(bridge: Arc<dyn Bridge>) -> Phone {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        Phone {
            bridge,
            shots: home.join(".bruh").join("screenshots"),
            seq: Arc::new(AtomicU64::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
            looks: Default::default(),
            reads: Default::default(),
            sent: Default::default(),
            hub: None,
            epochs: Default::default(),
        }
    }

    pub fn with_shots_in(mut self, shots: PathBuf) -> Phone {
        self.shots = shots;
        self
    }

    /// The same phone, with this agent's own screenshots and refs.
    pub fn fork(&self) -> Phone {
        Phone {
            bridge: Arc::clone(&self.bridge),
            shots: self.shots.clone(),
            seq: Arc::clone(&self.seq),
            generation: Arc::clone(&self.generation),
            looks: Default::default(),
            reads: Default::default(),
            sent: Default::default(),
            hub: self.hub.clone(),
            epochs: Default::default(),
        }
    }

    pub fn bridge(&self) -> Arc<dyn Bridge> {
        Arc::clone(&self.bridge)
    }

    async fn devices(&self) -> Result<Vec<Device>> {
        Ok(parse_devices(&self.bridge.devices().await?))
    }

    /// The phone a call means: the one named, or the only one connected.
    async fn device(&self, named: Option<&str>) -> Result<Device> {
        let all = self.devices().await?;
        if let Some(name) = named {
            let lower = name.to_lowercase();
            let found: Vec<&Device> = all
                .iter()
                .filter(|d| {
                    d.serial == name
                        || d.model
                            .as_deref()
                            .is_some_and(|m| m.replace('_', " ").to_lowercase().contains(&lower))
                })
                .collect();
            return match found[..] {
                [one] => usable(one.clone()),
                [] => bail!("no phone matches {name:?}; connected: {}", list(&all)),
                _ => bail!("{name:?} matches several phones: {}", list(&all)),
            };
        }
        match &all[..] {
            [] => bail!(
                "no phone is connected. Plug one in over USB with USB debugging on (Settings → \
                 About phone → tap Build number 7 times, then Developer options → USB debugging)"
            ),
            [one] => usable(one.clone()),
            _ => {
                let ready: Vec<&Device> = all.iter().filter(|d| d.ready()).collect();
                match ready[..] {
                    [one] => Ok(one.clone()),
                    _ => bail!("several phones are connected — pass device: {}", list(&all)),
                }
            }
        }
    }

    async fn sh(&self, d: &Device, command: &str) -> Result<String> {
        let out = self.bridge.shell(&d.serial, command, None).await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    async fn act(&self, args: Args) -> Result<Done> {
        let mut done = match args.action {
            Action::Devices => return self.list_devices().await,
            Action::Wait => {
                let ms = args.wait_ms().unwrap_or(1000).min(WAIT_MAX_MS);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                return Ok(Done::ok(format!("waited {ms} ms")));
            }
            _ => {
                let d = self.device(args.device.as_deref()).await?;
                let note = self.handover(&d, args.action).await?;
                let mut done = match (self.on(&d, &args).await, &note) {
                    (Ok(done), _) => done,
                    (Err(e), None) => return Err(e),
                    (Err(e), Some(note)) => return Err(anyhow!("{note}\n{e:#}")),
                };
                if let Some(note) = note {
                    done.text = format!("{note}\n{}", done.text);
                }
                done
            }
        };
        if args.screenshot == Some(true) && args.action != Action::Screenshot {
            tokio::time::sleep(SETTLE).await;
            let d = self.device(args.device.as_deref()).await?;
            let shot = self.screenshot(&d).await?;
            done.text = format!("{}\n\n{}", done.text, shot.text);
            done.images.extend(shot.images);
        }
        Ok(done)
    }

    /// Whether this agent may act on §d§ now, and what changed hands since it
    /// last did. While a person holds the phone, anything that would press,
    /// type or launch is refused rather than interleaved with their input;
    /// looking is allowed.
    async fn handover(&self, d: &Device, action: Action) -> Result<Option<String>> {
        let Some(hub) = &self.hub else {
            return Ok(None);
        };
        if hub.holder(&d.serial) != live::Holder::Agent && action.acts() {
            bail!(
                "a person has taken over {} in the live view; wait for them to hand it back \
                 (read and screenshot still work)",
                d.name()
            );
        }
        let now = hub.epoch(&d.serial);
        let before = self.epochs.lock().await.insert(d.serial.clone(), now);
        if before.is_some_and(|b| b != now) {
            self.looks.lock().await.remove(&d.serial);
            self.reads.lock().await.remove(&d.serial);
            return Ok(Some(
                "A person used this phone in the live view since your last action: the screen \
                 has probably changed, and earlier refs and screenshots no longer apply."
                    .into(),
            ));
        }
        Ok(None)
    }

    async fn on(&self, d: &Device, args: &Args) -> Result<Done> {
        match args.action {
            Action::Devices | Action::Wait => unreachable!("handled before a device is chosen"),
            Action::Screenshot => self.screenshot(d).await,
            Action::Read => self.read(d).await,
            Action::Tap | Action::LongPress | Action::DoubleTap => {
                let (x, y, what) = self.point(d, args).await?;
                let (cmd, verb) = match args.action {
                    Action::Tap => (format!("input tap {x} {y}"), "tapped"),
                    Action::LongPress => {
                        let ms = args.wait_ms().unwrap_or(800).clamp(300, 10_000);
                        (format!("input swipe {x} {y} {x} {y} {ms}"), "long-pressed")
                    }
                    // Two `input` processes started together: one after the
                    // other would be two JVM starts apart, too slow to count
                    // as a double tap.
                    _ => (
                        format!("input tap {x} {y} & sleep 0.1; input tap {x} {y}; wait"),
                        "double-tapped",
                    ),
                };
                self.sh(d, &cmd).await?;
                Ok(Done::ok(format!("{verb} {what}")))
            }
            Action::Swipe => {
                let (x0, y0, from) = self.point(d, args).await?;
                let (x1, y1) = self.to_point(d, args).await?;
                let ms = args.wait_ms().unwrap_or(300).clamp(50, 5000);
                self.sh(d, &format!("input swipe {x0} {y0} {x1} {y1} {ms}"))
                    .await?;
                Ok(Done::ok(format!(
                    "swiped from {from} to screen ({x1}, {y1}) over {ms} ms"
                )))
            }
            Action::Scroll => self.scroll(d, args).await,
            Action::Type => self.type_text(d, args).await,
            Action::Key => {
                let names = args.key_names();
                if names.is_empty() {
                    bail!("key needs keys, e.g. \"back\", \"home\", \"enter\"");
                }
                let codes: Vec<String> = names
                    .iter()
                    .map(|n| keys::keycode(n))
                    .collect::<Result<_>>()?;
                let repeat = args.repeat.unwrap_or(1).clamp(1, 50);
                let mut all = Vec::new();
                for _ in 0..repeat {
                    all.extend(codes.iter().cloned());
                }
                self.sh(d, &format!("input keyevent {}", all.join(" ")))
                    .await?;
                let times = if repeat > 1 {
                    format!(" ×{repeat}")
                } else {
                    String::new()
                };
                Ok(Done::ok(format!("pressed {}{times}", names.join(", "))))
            }
            Action::Apps => self.apps(d, args).await,
            Action::Launch => {
                let pkg = self.package(d, args).await?;
                let out = self
                    .sh(
                        d,
                        &format!(
                            "monkey -p {} -c android.intent.category.LAUNCHER 1 2>&1",
                            quote(&pkg)
                        ),
                    )
                    .await?;
                if out.contains("No activities found") || out.contains("aborted") {
                    bail!("{pkg} has no launcher activity to start: {}", out.trim());
                }
                Ok(Done::ok(format!("launched {pkg}")))
            }
            Action::Stop => {
                let pkg = self.package(d, args).await?;
                self.sh(d, &format!("am force-stop {}", quote(&pkg)))
                    .await?;
                Ok(Done::ok(format!("stopped {pkg}")))
            }
            Action::Open => {
                let url = args
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .ok_or_else(|| anyhow!("open needs url"))?;
                let out = self
                    .sh(
                        d,
                        &format!(
                            "am start -W -a android.intent.action.VIEW -d {} 2>&1",
                            quote(url)
                        ),
                    )
                    .await?;
                if out.contains("Error") {
                    bail!("the phone could not open {url}: {}", out.trim());
                }
                Ok(Done::ok(format!("opened {url}")))
            }
            Action::Install => {
                let path = args
                    .path
                    .as_deref()
                    .ok_or_else(|| anyhow!("install needs path, an .apk on this machine"))?;
                let path = PathBuf::from(path);
                if !path.is_file() {
                    bail!("{} is not a file", path.display());
                }
                let out = self.bridge.install(&d.serial, &path).await?;
                Ok(Done::ok(format!("installed {}: {out}", path.display())))
            }
            Action::Wake => {
                self.sh(d, "input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard")
                    .await?;
                Ok(Done::ok(
                    "woke the screen and asked to dismiss the lock screen; a PIN or pattern still \
                     has to be entered",
                ))
            }
            Action::WaitFor => self.wait_for(d, args).await,
        }
    }

    async fn list_devices(&self) -> Result<Done> {
        let all = self.devices().await?;
        if all.is_empty() {
            return Ok(Done::ok(
                "no phones connected. Plug one in over USB with USB debugging enabled.",
            ));
        }
        let mut lines = Vec::new();
        for d in &all {
            let mut line = format!("{} — {}", d.name(), d.state);
            if d.ready() {
                let info = self
                    .sh(
                        d,
                        "getprop ro.build.version.release; wm size | tail -n1; \
                         dumpsys power | grep -m1 mWakefulness=",
                    )
                    .await
                    .unwrap_or_default();
                let mut parts = info.lines().map(str::trim);
                if let Some(v) = parts.next().filter(|v| !v.is_empty()) {
                    line.push_str(&format!(", Android {v}"));
                }
                if let Some(size) = parts.next().and_then(|s| s.rsplit(' ').next()) {
                    line.push_str(&format!(", screen {size}"));
                }
                if let Some(w) = parts.next().and_then(|s| s.split('=').nth(1)) {
                    line.push_str(&format!(", {}", w.to_lowercase()));
                }
            } else if d.state == "unauthorized" {
                line.push_str(" — accept the \"Allow USB debugging?\" prompt on the phone");
            }
            lines.push(line);
        }
        Ok(Done::ok(lines.join("\n")))
    }

    /// Where the phone's focus is, and whether its screen is on: one round trip.
    async fn status(&self, d: &Device) -> (Option<String>, Option<bool>) {
        let out = self
            .sh(
                d,
                "dumpsys window | grep -m1 mCurrentFocus=; dumpsys power | grep -m1 mWakefulness=",
            )
            .await
            .unwrap_or_default();
        parse_status(&out)
    }

    async fn screenshot(&self, d: &Device) -> Result<Done> {
        let (png, (focus, awake)) = tokio::join!(
            self.bridge.exec_out(&d.serial, "screencap -p"),
            self.status(d)
        );
        let png = png.context("taking a screenshot")?;
        if png.is_empty() {
            bail!(
                "{} is showing a protected screen (a PIN or fingerprint prompt, or an app that \
                 forbids capture), and Android returns nothing for it. read still sees its \
                 elements; tap by ref",
                d.name()
            );
        }
        let (image, look) = tokio::task::spawn_blocking(move || fit(&png))
            .await
            .context("scaling the screenshot")??;
        self.looks.lock().await.insert(d.serial.clone(), look);

        let mut text = format!("{} — {}", d.name(), look.explain());
        if let Some(f) = &focus {
            text.push_str(&format!("\nforeground: {f}"));
        }
        if awake == Some(false) {
            text.push_str("\nthe screen is off, so this is black — `wake` turns it on");
        }

        let print = fingerprint(&image);
        let mut sent = self.sent.lock().await;
        if sent.0 > 0 && sent.1 == print {
            text.push_str("\nunchanged, pixel for pixel, since the last screenshot");
            return Ok(Done::ok(text));
        }
        sent.0 += 1;
        sent.1 = print;
        if sent.0 > IMAGE_BUDGET {
            text.push_str(&format!(
                "\n{} images so far this session — past about {IMAGE_BUDGET} they crowd the \
                 request; prefer read for what is on screen",
                sent.0
            ));
        }
        drop(sent);
        let path = self.path();
        if bruh_core::write_private_shot(&path, &image).is_ok() {
            text.push_str(&format!("\nsaved {}", path.display()));
        }
        let shots = self.shots.clone();
        tokio::task::spawn_blocking(move || prune(&shots, std::time::SystemTime::now(), KEEP));
        Ok(Done::ok(text).with_images(vec![Image {
            media_type: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(&image),
        }]))
    }

    fn path(&self) -> PathBuf {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        self.shots.join(format!("phone-{secs}-{n}.png"))
    }

    async fn dump(&self, d: &Device) -> Result<Vec<ui::Node>> {
        // `uiautomator` refuses while the screen is animating ("could not get
        // idle state"); another try usually lands.
        let mut last = None;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            match self
                .bridge
                .exec_out(&d.serial, "uiautomator dump /dev/tty")
                .await
            {
                Ok(out) => {
                    let text = String::from_utf8_lossy(&out);
                    if let Some(end) = text.rfind("</hierarchy>") {
                        return Ok(ui::parse(&text[..end + "</hierarchy>".len()]));
                    }
                    last = Some(anyhow!(
                        "uiautomator gave no hierarchy: {}",
                        text.trim().chars().take(300).collect::<String>()
                    ));
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("uiautomator failed")))
    }

    async fn read(&self, d: &Device) -> Result<Done> {
        let nodes = self.dump(d).await?;
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let elements = ui::elements(&nodes, generation);
        let app = ui::foreground(&nodes).unwrap_or("?").to_string();
        let body = ui::describe(&elements);
        let total = nodes.iter().filter(|n| n.interesting()).count();
        let mut text = format!(
            "{} — {app}, {} elements (refs valid until the next read):\n{body}",
            d.name(),
            elements.len()
        );
        if total > elements.len() {
            text.push_str(&format!(
                "… {} more not listed; scroll, or look with screenshot\n",
                total - elements.len()
            ));
        }
        if elements.is_empty() {
            text.push_str(
                "nothing readable — the app may draw its own UI (a game, a canvas, a secure \
                 window). Use screenshot and x/y instead.\n",
            );
        }
        self.reads.lock().await.insert(
            d.serial.clone(),
            Read {
                generation,
                elements,
            },
        );
        Ok(Done::ok(text.trim_end().to_string()))
    }

    async fn element(&self, d: &Device, r: &str) -> Result<Element> {
        let reads = self.reads.lock().await;
        let read = reads.get(&d.serial).ok_or_else(|| {
            anyhow!("no read of this phone yet, so {r:?} names nothing — read first")
        })?;
        let generation = r
            .strip_prefix('p')
            .and_then(|s| s.split_once('_'))
            .and_then(|(g, _)| g.parse::<u64>().ok());
        if generation.is_some_and(|g| g != read.generation) {
            bail!("{r:?} is from an older read; the screen may have changed — read again");
        }
        read.elements
            .iter()
            .find(|e| e.r#ref == r)
            .cloned()
            .ok_or_else(|| anyhow!("no element {r:?} in the last read"))
    }

    /// Where a pointer action happens, in device pixels, and how to say it.
    async fn point(&self, d: &Device, args: &Args) -> Result<(i32, i32, String)> {
        if let Some(r) = &args.r#ref {
            let e = self.element(d, r).await?;
            let b = e
                .node
                .bounds
                .ok_or_else(|| anyhow!("{r} has no position on screen"))?;
            if !e.node.enabled {
                bail!("{r} {} {:?} is disabled", e.node.role(), e.node.label());
            }
            let (x, y) = b.center();
            return Ok((x, y, format!("{r} {} {:?}", e.node.role(), e.node.label())));
        }
        if let (Some(x), Some(y)) = (args.screen_x, args.screen_y) {
            return Ok((x as i32, y as i32, format!("screen ({x}, {y})")));
        }
        let (x, y) = args.xy().ok_or_else(|| {
            anyhow!("needs a ref from read, or x/y in the last screenshot, or screen_x/screen_y")
        })?;
        let look = self
            .looks
            .lock()
            .await
            .get(&d.serial)
            .copied()
            .ok_or_else(|| {
                anyhow!(
                    "no screenshot of this phone yet, so ({x}, {y}) is in no image — take one first"
                )
            })?;
        let (sx, sy) = look.screen_point(x, y)?;
        Ok((
            sx,
            sy,
            format!("({x}, {y}) in the screenshot = screen ({sx}, {sy})"),
        ))
    }

    async fn to_point(&self, d: &Device, args: &Args) -> Result<(i32, i32)> {
        if let (Some(x), Some(y)) = (args.to_screen_x, args.to_screen_y) {
            return Ok((x as i32, y as i32));
        }
        let (Some(x), Some(y)) = (args.to_x, args.to_y) else {
            bail!("swipe needs to_x/to_y (in the screenshot) or to_screen_x/to_screen_y");
        };
        let look = self
            .looks
            .lock()
            .await
            .get(&d.serial)
            .copied()
            .ok_or_else(|| {
                anyhow!(
                    "no screenshot of this phone yet — take one, or use to_screen_x/to_screen_y"
                )
            })?;
        look.screen_point(x, y)
    }

    async fn screen_size(&self, d: &Device) -> Result<(i32, i32)> {
        if let Some(look) = self.looks.lock().await.get(&d.serial) {
            return Ok((look.screen.0 as i32, look.screen.1 as i32));
        }
        let out = self.sh(d, "wm size | tail -n1").await?;
        out.trim()
            .rsplit(' ')
            .next()
            .and_then(|s| s.split_once('x'))
            .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
            .ok_or_else(|| anyhow!("could not read the screen size: {}", out.trim()))
    }

    async fn scroll(&self, d: &Device, args: &Args) -> Result<Done> {
        let direction = args.direction.as_deref().unwrap_or("down");
        let area = if let Some(r) = &args.r#ref {
            self.element(d, r)
                .await?
                .node
                .bounds
                .ok_or_else(|| anyhow!("{r} has no position on screen"))?
        } else {
            let (w, h) = self.screen_size(d).await?;
            // Clear of the status bar and the navigation bar.
            Bounds {
                x0: 0,
                y0: h / 8,
                x1: w,
                y1: h * 7 / 8,
            }
        };
        let (x0, y0, x1, y1) = scroll_path(area, direction)?;
        let amount = args.amount.unwrap_or(1).clamp(1, 10);
        let one = format!("input swipe {x0} {y0} {x1} {y1} 400");
        self.sh(d, &vec![one; amount as usize].join("; ")).await?;
        let times = if amount > 1 {
            format!(" ×{amount}")
        } else {
            String::new()
        };
        Ok(Done::ok(format!("scrolled {direction}{times}")))
    }

    async fn type_text(&self, d: &Device, args: &Args) -> Result<Done> {
        let text = args
            .text
            .as_deref()
            .ok_or_else(|| anyhow!("type needs text"))?;
        let script = type_script(text, args.submit == Some(true))?;
        let mut target = String::new();
        if args.r#ref.is_some() || args.xy().is_some() {
            let (x, y, what) = self.point(d, args).await?;
            self.sh(d, &format!("input tap {x} {y}")).await?;
            tokio::time::sleep(Duration::from_millis(400)).await;
            target = format!(" into {what}");
        }
        if args.clear == Some(true) {
            // To the end of the field, then delete backwards: select-all is not
            // a key every keyboard honours.
            let dels = ["KEYCODE_DEL"; 60].join(" ");
            self.sh(d, &format!("input keyevent KEYCODE_MOVE_END {dels}"))
                .await?;
        }
        // The text reaches the device on stdin and `input` in a variable: never
        // in an argv on this machine, and never re-read by a shell.
        self.bridge
            .shell(&d.serial, TYPE_LOOP, Some(script.as_bytes()))
            .await?;
        // The text itself is never echoed: it may be a password, and the
        // secrets guard would reject a result that repeated it anyway.
        Ok(Done::ok(format!(
            "typed {} characters{target}{}",
            text.chars().count(),
            if args.submit == Some(true) {
                ", then Enter"
            } else {
                ""
            }
        )))
    }

    async fn apps(&self, d: &Device, args: &Args) -> Result<Done> {
        let all = args.all == Some(true);
        let out = self
            .sh(
                d,
                if all {
                    "pm list packages"
                } else {
                    "pm list packages -3"
                },
            )
            .await?;
        let mut pkgs: Vec<&str> = out
            .lines()
            .filter_map(|l| l.trim().strip_prefix("package:"))
            .collect();
        if let Some(q) = args.query.as_deref().or(args.app.as_deref()) {
            let q = q.to_lowercase();
            pkgs.retain(|p| p.to_lowercase().contains(&q));
        }
        pkgs.sort_unstable();
        if pkgs.is_empty() {
            return Ok(Done::ok(if all {
                "no matching packages"
            } else {
                "no matching installed apps (pass all: true to include system packages)"
            }));
        }
        Ok(Done::ok(format!(
            "{} {}:\n{}",
            pkgs.len(),
            if all { "packages" } else { "installed apps" },
            pkgs.join("\n")
        )))
    }

    /// A package name from `app`: exact, or the one installed package containing it.
    async fn package(&self, d: &Device, args: &Args) -> Result<String> {
        let app = args
            .app
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| anyhow!("needs app, a package name like com.whatsapp"))?;
        let out = self.sh(d, "pm list packages").await?;
        let pkgs: Vec<&str> = out
            .lines()
            .filter_map(|l| l.trim().strip_prefix("package:"))
            .collect();
        resolve_package(&pkgs, app)
    }

    async fn wait_for(&self, d: &Device, args: &Args) -> Result<Done> {
        let shown = args
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow!("wait_for needs text to appear on screen"))?;
        let want = shown.to_lowercase();
        let limit = Duration::from_millis(args.wait_ms().unwrap_or(10_000).min(WAIT_FOR_MAX_MS));
        let start = std::time::Instant::now();
        loop {
            let nodes = self.dump(d).await?;
            let hit = nodes.iter().any(|n| {
                n.text.to_lowercase().contains(&want) || n.desc.to_lowercase().contains(&want)
            });
            if hit {
                let mut done = self.read(d).await?;
                done.text = format!(
                    "{shown:?} appeared after {:.1} s\n{}",
                    start.elapsed().as_secs_f64(),
                    done.text
                );
                return Ok(done);
            }
            if start.elapsed() >= limit {
                bail!(
                    "{shown:?} did not appear within {:.0} s; read or screenshot to see what is there",
                    limit.as_secs_f64()
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// Reads `T<text>` and `E` lines from stdin: `input text` for one, Enter for the other.
const TYPE_LOOP: &str = "while IFS= read -r l; do case \"$l\" in E) input keyevent KEYCODE_ENTER;; \
                         T*) input text \"${l#T}\";; esac; done";

/// What [`TYPE_LOOP`] reads, for `text`.
fn type_script(text: &str, submit: bool) -> Result<String> {
    let mut script = String::new();
    for c in keys::chunks(text)? {
        match c {
            keys::Chunk::Text(t) => {
                script.push('T');
                script.push_str(&t);
            }
            keys::Chunk::Enter => script.push('E'),
        }
        script.push('\n');
    }
    if submit {
        script.push_str("E\n");
    }
    Ok(script)
}

/// The swipe that scrolls `area`'s content in `direction`. The finger moves
/// against the content: to bring what is below into view, drag up.
fn scroll_path(area: Bounds, direction: &str) -> Result<(i32, i32, i32, i32)> {
    let (cx, cy) = area.center();
    let dx = area.width() * 3 / 10;
    let dy = area.height() * 3 / 10;
    Ok(match direction {
        "down" => (cx, cy + dy, cx, cy - dy),
        "up" => (cx, cy - dy, cx, cy + dy),
        "right" => (cx + dx, cy, cx - dx, cy),
        "left" => (cx - dx, cy, cx + dx, cy),
        other => bail!("scroll direction is up, down, left or right, not {other:?}"),
    })
}

fn resolve_package(pkgs: &[&str], app: &str) -> Result<String> {
    if pkgs.contains(&app) {
        return Ok(app.to_string());
    }
    let lower = app.to_lowercase();
    let found: Vec<&str> = pkgs
        .iter()
        .copied()
        .filter(|p| p.to_lowercase().contains(&lower))
        .collect();
    match found[..] {
        [one] => Ok(one.to_string()),
        [] => bail!(
            "no installed package matches {app:?}. Install it from the Play Store first (launch \
             com.android.vending), or list what is there with apps"
        ),
        _ => bail!(
            "{app:?} matches several packages: {} — pass the full name",
            found
                .iter()
                .take(15)
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn parse_status(out: &str) -> (Option<String>, Option<bool>) {
    let mut focus = None;
    let mut awake = None;
    for line in out.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("mCurrentFocus=") {
            // Window{c758ae7 u0 com.android.vending/com.google…Activity}
            focus = rest
                .trim_end_matches('}')
                .rsplit(' ')
                .next()
                .filter(|s| !s.is_empty() && *s != "null")
                .map(str::to_string);
        } else if let Some(rest) = line.strip_prefix("mWakefulness=") {
            awake = Some(rest.eq_ignore_ascii_case("awake"));
        }
    }
    (focus, awake)
}

fn usable(d: Device) -> Result<Device> {
    match d.state.as_str() {
        "device" => Ok(d),
        "unauthorized" => bail!(
            "{} has not authorized this computer: unlock it and accept the \"Allow USB \
             debugging?\" prompt (tick \"Always allow\")",
            d.name()
        ),
        "offline" => bail!(
            "{} is offline: reconnect the cable, or toggle USB debugging off and on",
            d.name()
        ),
        other => bail!("{} is in {other} mode, not running Android", d.name()),
    }
}

fn list(all: &[Device]) -> String {
    if all.is_empty() {
        return "none".into();
    }
    all.iter()
        .map(|d| format!("{} [{}]", d.name(), d.state))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The screenshot as sent: scaled so its longest edge fits [`MOST`], and the
/// mapping measured from what came out rather than predicted.
fn fit(png: &[u8]) -> Result<(Vec<u8>, Look)> {
    let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .context("the phone's screenshot was not a PNG this can read")?;
    let screen = (decoded.width(), decoded.height());
    let longest = screen.0.max(screen.1).max(1);
    if longest <= MOST {
        return Ok((
            png.to_vec(),
            Look {
                screen,
                image: screen,
            },
        ));
    }
    let scale = f64::from(MOST) / f64::from(longest);
    let w = ((f64::from(screen.0) * scale).round() as u32).max(1);
    let h = ((f64::from(screen.1) * scale).round() as u32).max(1);
    let small = decoded.resize_exact(w, h, image::imageops::FilterType::Triangle);
    let mut out = std::io::Cursor::new(Vec::new());
    small
        .write_to(&mut out, image::ImageFormat::Png)
        .context("encoding the scaled screenshot")?;
    Ok((
        out.into_inner(),
        Look {
            screen,
            image: (small.width(), small.height()),
        },
    ))
}

fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// Delete this tool's captures older than `keep`. Duplicated from the desktop
/// crate for the reason it gives: ten lines, and neither crate should depend
/// on the other.
fn prune(dir: &std::path::Path, now: std::time::SystemTime, keep: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut gone = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("phone-") && n.ends_with(".png"));
        if !ours {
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

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Devices,
    #[serde(alias = "capture")]
    Screenshot,
    #[serde(alias = "read_page", alias = "ui", alias = "snapshot")]
    Read,
    #[serde(alias = "click", alias = "left_click")]
    Tap,
    #[serde(alias = "double_click")]
    DoubleTap,
    #[serde(alias = "long_click", alias = "right_click")]
    LongPress,
    #[serde(alias = "drag", alias = "left_click_drag")]
    Swipe,
    Scroll,
    Type,
    #[serde(alias = "keypress", alias = "press")]
    Key,
    Apps,
    #[serde(alias = "start", alias = "open_app")]
    Launch,
    #[serde(alias = "force_stop", alias = "close")]
    Stop,
    #[serde(alias = "navigate", alias = "open_url")]
    Open,
    Install,
    Wake,
    Wait,
    WaitFor,
}

impl Action {
    /// Changes something on the phone, as opposed to looking at it.
    fn acts(self) -> bool {
        !matches!(
            self,
            Action::Devices
                | Action::Screenshot
                | Action::Read
                | Action::Apps
                | Action::Wait
                | Action::WaitFor
        )
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Args {
    action: Action,
    #[serde(alias = "serial")]
    device: Option<String>,
    r#ref: Option<String>,
    x: Option<i64>,
    y: Option<i64>,
    coordinate: Option<Vec<i64>>,
    screen_x: Option<i64>,
    screen_y: Option<i64>,
    to_x: Option<i64>,
    to_y: Option<i64>,
    to_screen_x: Option<i64>,
    to_screen_y: Option<i64>,
    #[serde(alias = "scroll_direction")]
    direction: Option<String>,
    #[serde(alias = "scroll_amount")]
    amount: Option<u32>,
    text: Option<String>,
    clear: Option<bool>,
    submit: Option<bool>,
    keys: Option<Keys>,
    repeat: Option<u32>,
    #[serde(alias = "package")]
    app: Option<String>,
    query: Option<String>,
    all: Option<bool>,
    url: Option<String>,
    path: Option<String>,
    duration: Option<f64>,
    #[serde(alias = "duration_ms", alias = "timeout_ms")]
    ms: Option<u64>,
    screenshot: Option<bool>,
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum Keys {
    One(String),
    Many(Vec<String>),
}

impl Args {
    fn xy(&self) -> Option<(i64, i64)> {
        match (self.x, self.y, self.coordinate.as_deref()) {
            (Some(x), Some(y), _) => Some((x, y)),
            (_, _, Some([x, y])) => Some((*x, *y)),
            _ => None,
        }
    }

    fn wait_ms(&self) -> Option<u64> {
        self.ms.or_else(|| {
            self.duration
                .filter(|s| s.is_finite() && *s >= 0.0)
                .map(|s| (s * 1000.0) as u64)
        })
    }

    fn key_names(&self) -> Vec<String> {
        match &self.keys {
            Some(Keys::One(k)) => k
                .split([',', ' '])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            Some(Keys::Many(v)) => v.clone(),
            None => self
                .text
                .iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
        }
    }
}

impl Phone {
    pub fn definition(&self) -> ToolDef {
        ToolDef {
            name: "phone".into(),
            description: "\
                Drive an Android phone connected to this machine over USB: see its screen, tap, \
                type, swipe, open apps. For apps that exist only on Android.\n\n\
                **Read before you tap.** `read` lists what is on screen — text, buttons, fields, \
                switches — each with a ref such as p3_12; `tap`, `type`, `long_press`, `swipe` \
                and `scroll` take that ref. Refs are valid until the next read. When an app \
                draws its own UI and `read` finds nothing, `screenshot` and use x/y: coordinates \
                in the image the screenshot returned, converted by the tool; `screen_x`/`screen_y` \
                are raw device pixels.\n\n\
                Actions:\n\
                - devices: the connected phones and their state\n\
                - read: the elements on screen, with refs\n\
                - screenshot: the screen as an image, scaled to fit 1280\n\
                - tap, double_tap, long_press: ref, or x/y\n\
                - swipe: ref or x/y, to to_x/to_y; duration\n\
                - scroll: direction = up|down|left|right (which way to move through the \
                  content), amount, optional ref of the list to scroll\n\
                - type: text, optional ref to tap first, clear: true to empty the field first, \
                  submit: true to press Enter after. ASCII only. A secret handle works as text\n\
                - key: keys — back, home, recents, enter, backspace, tab, arrows, volume_up/down, \
                  or KEYCODE_*; repeat\n\
                - apps: installed apps, filtered by query; all: true includes system packages\n\
                - launch, stop: app = a package name, or part of one\n\
                - open: url — a link or deep link, handled by whichever app claims it\n\
                - install: path to an .apk on this machine\n\
                - wake: turn the screen on and dismiss a lock screen without a PIN\n\
                - wait: duration seconds; wait_for: text to appear, duration up to 30 s\n\n\
                Any action takes screenshot: true to look at the result once it settled. With \
                several phones connected, pass device (a serial or model). The phone is someone's \
                real device, with their accounts and messages on it: do only what the task asks."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "devices", "read", "screenshot", "tap", "double_tap", "long_press",
                            "swipe", "scroll", "type", "key", "apps", "launch", "stop", "open",
                            "install", "wake", "wait", "wait_for"
                        ],
                        "description": "What to do."
                    },
                    "device": { "type": "string", "description": "Which phone: a serial or model, when several are connected." },
                    "ref": { "type": "string", "description": "An element ref from the last read, e.g. p3_12." },
                    "x": { "type": "integer", "description": "Horizontal position in the last screenshot." },
                    "y": { "type": "integer", "description": "Vertical position in the last screenshot." },
                    "coordinate": { "type": "array", "items": { "type": "integer" }, "description": "[x, y], the same as x/y." },
                    "screen_x": { "type": "integer", "description": "Raw device pixel x, instead of x/y." },
                    "screen_y": { "type": "integer", "description": "Raw device pixel y, instead of x/y." },
                    "to_x": { "type": "integer", "description": "For swipe: where to end, in the screenshot." },
                    "to_y": { "type": "integer", "description": "For swipe: where to end, in the screenshot." },
                    "to_screen_x": { "type": "integer", "description": "For swipe: end in device pixels." },
                    "to_screen_y": { "type": "integer", "description": "For swipe: end in device pixels." },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"], "description": "For scroll." },
                    "amount": { "type": "integer", "description": "For scroll: how many swipes. Default 1." },
                    "text": { "type": "string", "description": "For type: what to type. For wait_for: the text to wait for." },
                    "clear": { "type": "boolean", "description": "For type: empty the field first." },
                    "submit": { "type": "boolean", "description": "For type: press Enter afterwards." },
                    "keys": {
                        "description": "For key: a key name, or several in order.",
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" } }
                        ]
                    },
                    "repeat": { "type": "integer", "description": "For key: press it this many times." },
                    "app": { "type": "string", "description": "For launch and stop: a package name or part of one." },
                    "query": { "type": "string", "description": "For apps: only packages containing this." },
                    "all": { "type": "boolean", "description": "For apps: include system packages." },
                    "url": { "type": "string", "description": "For open." },
                    "path": { "type": "string", "description": "For install: an .apk on this machine." },
                    "duration": { "type": "number", "description": "Seconds: wait, wait_for's limit, long_press or swipe length." },
                    "screenshot": { "type": "boolean", "description": "Take a screenshot once the action settled." }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
            doc: None,
        }
    }
}

#[async_trait::async_trait]
impl Tool for Phone {
    fn fork_for_agent(&self, _agent: &str) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(self.fork()))
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOut {
        let args: Args = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolOut::err(format!("bad arguments: {e}")),
        };
        match self.act(args).await {
            Ok(done) => ToolOut::Done(done),
            Err(e) => ToolOut::err(bruh_core::diagnostics::model_error(&e)),
        }
    }
}

#[cfg(test)]
mod tests;
