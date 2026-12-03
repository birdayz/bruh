//! The seam between what the tool decides and what carries it out.
//!
//! Everything worth having in this crate is above this line: resolving which
//! window is meant, converting image coordinates through a measured mapping,
//! refusing a click whose target moved or is covered, and saying what happened.
//! None of that is specific to a compositor.
//!
//! Below the line is one of:
//!
//! - **sway**, driving the real desktop through its IPC and `grim`;
//! - **a bridge**, driving a virtual machine through a benchmark harness that
//!   executes actions inside the guest.
//!
//! The methods are *actions*, not primitives — `click`, not "move the pointer
//! then press a button". Each backend expresses an action in its own idiom, and
//! the knowledge of how to make one land (the pointer needs 60ms to arrive
//! before a press; a real click has a duration) belongs with the backend that
//! needs it rather than in the tool.

use anyhow::{Result, anyhow};
use async_trait::async_trait;

use crate::geom::Rect;
use crate::keys::Chord;

/// A screen, in logical coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub name: String,
    pub rect: Rect,
    /// What the compositor divides pixels by. Not ours to change — see `geom`.
    pub scale: f64,
    pub workspace: Option<String>,
    pub focused: bool,
}

/// A window, as whoever owns the screen sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// The backend's own id. Stable while the window lives.
    pub id: i64,
    pub title: String,
    /// `app_id` for a Wayland window, the X11 class for an XWayland one.
    pub app: String,
    pub output: String,
    pub workspace: String,
    pub rect: Rect,
    /// Whether it is on screen *now*. A window on a hidden workspace is not,
    /// and cannot be clicked — the point where it used to be belongs to
    /// whatever is showing there instead.
    pub visible: bool,
    pub focused: bool,
}

impl Window {
    /// Where this window is, in words, leaving out what the backend does not
    /// know.
    ///
    /// Not every backend knows everything. X has no workspaces of its own — a
    /// window on another virtual desktop is unmapped, so it is not in the list
    /// at all — and a sentence assembled from a format string with holes in it
    /// ("on  workspace ") reads like a bug and gets reported as one.
    pub fn place(&self) -> String {
        match (self.output.as_str(), self.workspace.as_str()) {
            ("", "") => String::new(),
            (output, "") => format!("on {output}"),
            ("", workspace) => format!("on workspace {workspace}"),
            (output, workspace) => format!("on {output} workspace {workspace}"),
        }
    }

    /// The window, named the way a sentence names it.
    pub fn name(&self) -> String {
        if self.app.is_empty() {
            format!("\"{}\"", self.title)
        } else {
            format!("{} \"{}\"", self.app, self.title)
        }
    }

    /// How to say which window this is, in one line.
    pub fn describe(&self) -> String {
        let where_ = format!("{} {}", self.output, self.workspace);
        let state = match (self.focused, self.visible) {
            (true, _) => " (focused)",
            (false, true) => " (visible)",
            (false, false) => " (hidden)",
        };
        format!(
            "{:<6} {:<16} {:<14} {},{} {}x{}{}  {}",
            self.id,
            shorten(&self.app, 16),
            where_,
            self.rect.x,
            self.rect.y,
            self.rect.width,
            self.rect.height,
            state,
            shorten(&self.title, 60),
        )
    }
}

pub fn shorten(s: &str, most: usize) -> String {
    if s.chars().count() <= most {
        return s.to_string();
    }
    format!(
        "{}…",
        s.chars().take(most.saturating_sub(1)).collect::<String>()
    )
}

/// What a backend can do, and what it will admit it cannot.
///
/// The two `can_` answers are how a capability that does not work here becomes
/// a sentence in the tool's description rather than a failure at the moment of
/// use.
#[async_trait]
pub trait Screen: Send + Sync {
    fn kind(&self) -> &'static str;
    fn can_type(&self) -> bool;
    fn can_drag(&self) -> bool;
    /// Why not, when it cannot. Said at the moment of asking, because the
    /// description is the same on every transport.
    fn no_drag_because(&self) -> &'static str {
        "this desktop cannot drag"
    }
    fn no_type_because(&self) -> &'static str {
        "this desktop cannot type"
    }

    async fn outputs(&self) -> Result<Vec<Output>>;
    async fn windows(&self) -> Result<Vec<Window>>;
    async fn focus(&self, id: i64) -> Result<()>;

    /// Photograph a logical rectangle at a chosen scale, as PNG bytes.
    async fn capture(&self, area: Rect, scale: f64) -> Result<Vec<u8>>;

    /// Which visible window owns a point, if any. The desktop's
    /// `elementFromPoint`.
    async fn window_at(&self, x: i32, y: i32) -> Result<Option<Window>>;

    async fn click(&self, x: i32, y: i32, button: &str, count: u32) -> Result<()>;
    async fn move_to(&self, x: i32, y: i32) -> Result<()>;
    async fn scroll(&self, x: i32, y: i32, direction: &str, amount: u32) -> Result<()>;
    async fn drag(&self, from: (i32, i32), to: (i32, i32)) -> Result<()>;

    /// Hold a button down, and let it go. Separate from `click` because the
    /// vendor toolsets expose them separately, so a model may build its own
    /// gesture out of them.
    ///
    /// A transport that cannot move the pointer while a button is held cannot
    /// honour these either — the two are the same limitation — so the default
    /// refuses with the same explanation as `drag`.
    async fn press(&self, _x: i32, _y: i32, _button: &str) -> Result<()> {
        Err(anyhow!("{}", self.no_drag_because()))
    }
    async fn release(&self, _x: i32, _y: i32, _button: &str) -> Result<()> {
        Err(anyhow!("{}", self.no_drag_because()))
    }

    /// Where the pointer is now, in logical screen coordinates.
    ///
    /// Not every compositor will say. Sway's IPC lists the pointer devices on a
    /// seat and no coordinates for any of them, so this is a real gap and not an
    /// unimplemented method.
    async fn cursor(&self) -> Result<(i32, i32)> {
        Err(anyhow!("this desktop does not report where the pointer is"))
    }
    async fn type_text(&self, text: &str) -> Result<()>;
    async fn key(&self, chord: &Chord, repeat: u32, hold_ms: Option<u32>) -> Result<()>;
}
