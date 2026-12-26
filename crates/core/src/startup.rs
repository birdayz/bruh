//! Where the time to a terminal's first frame goes: named marks with the time
//! since the first one, recorded in memory. Nothing here prints; a frontend
//! that is asked to (`BRUH_STARTUP_TRACE`) writes them out after its first
//! frame.

use std::sync::Mutex;
use std::time::{Duration, Instant};

static MARKS: Mutex<Vec<(&'static str, Duration)>> = Mutex::new(Vec::new());
static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Whether marks are kept: only when a trace was asked for.
fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("BRUH_STARTUP_TRACE").is_some())
}

/// Record that `name` happened now. The first mark is time zero.
pub fn mark(name: &'static str) {
    if !enabled() {
        return;
    }
    let start = *START.get_or_init(Instant::now);
    if let Ok(mut marks) = MARKS.lock() {
        marks.push((name, start.elapsed()));
    }
}

/// Every mark so far, in order, and forget them.
pub fn take() -> Vec<(&'static str, Duration)> {
    MARKS
        .lock()
        .map(|mut m| std::mem::take(&mut *m))
        .unwrap_or_default()
}

/// Where a frontend writes the marks, when asked to.
pub fn trace_path() -> Option<std::path::PathBuf> {
    std::env::var_os("BRUH_STARTUP_TRACE").map(Into::into)
}
