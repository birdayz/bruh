//! Pairing tool calls with their results, for frontends that cannot revise
//! what they have already printed.
//!
//! A terminal's scrollback is append-only — not by our choice, and not fixable
//! by any amount of cleverness with escape sequences. So a call written the
//! moment it starts is out of reach by the time its result arrives, and with
//! several calls running the results arrive in whatever order they finish. The
//! only way to put a result under its own call is to write neither until both
//! exist.
//!
//! Here rather than in a frontend because two already need it and the third
//! would get it wrong quietly: the symptom is not a crash, it is a transcript
//! that reads correctly and attributes the wrong output to the wrong call. A
//! frontend that *can* revise — a GUI, an editor pane — wants the raw events
//! instead and should ignore this entirely.

use crate::tool::Done;

/// A tool call, and its result once there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub args: String,
    /// `None` while it is still running.
    pub done: Option<Done>,
}

/// One round trip's calls, in the order the model asked for them.
#[derive(Debug, Default)]
pub struct Batch {
    calls: Vec<Call>,
}

impl Batch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a call, from `Event::ToolStart`.
    pub fn start(&mut self, id: String, name: String, args: String) {
        self.calls.push(Call {
            id,
            name,
            args,
            done: None,
        });
    }

    /// Attach a result, from `Event::ToolEnd`.
    ///
    /// To the first still-open call with that id. Ids are unique in practice,
    /// but ours can be rewritten to a hash, and a hash collides — the same
    /// reasoning as `State::pending`.
    pub fn finish(&mut self, id: &str, done: Done) {
        if let Some(call) = self
            .calls
            .iter_mut()
            .find(|c| c.id == id && c.done.is_none())
        {
            call.done = Some(done);
        }
    }

    /// Remove the first finished call with this id, regardless of calls around it.
    ///
    /// A frontend uses this when it withheld a parallel request until its result:
    /// the completed pair can be appended immediately without visually assigning
    /// that result to whichever request happened to be printed last.
    pub fn take_finished(&mut self, id: &str) -> Option<Call> {
        let at = self
            .calls
            .iter()
            .position(|call| call.id == id && call.done.is_some())?;
        Some(self.calls.remove(at))
    }

    /// Every call that can be written whole now, oldest first.
    ///
    /// The longest finished prefix, not every finished call: releasing a result
    /// that a still-open earlier call would later be written above is exactly
    /// the reordering this exists to prevent. It costs a finished call its place
    /// in line behind a slower one that was asked for first — which is the call
    /// the reader is already waiting on, so nothing is withheld that they were
    /// not watching for anyway.
    pub fn ready(&mut self) -> Vec<Call> {
        let n = self
            .calls
            .iter()
            .position(|c| c.done.is_none())
            .unwrap_or(self.calls.len());
        self.calls.drain(..n).collect()
    }

    /// Everything left, finished or not.
    ///
    /// For the end of a round trip. Holding a call means it can be lost, and a
    /// turn that was interrupted or errored has calls that will never be
    /// answered; dropping them silently would hide work that really ran.
    pub fn drain(&mut self) -> Vec<Call> {
        std::mem::take(&mut self.calls)
    }

    /// What is still held, for a frontend that wants to show it somewhere it
    /// can repaint.
    pub fn open(&self) -> &[Call] {
        &self.calls
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(ids: &[&str]) -> Batch {
        let mut b = Batch::new();
        for id in ids {
            b.start((*id).into(), "sleep".into(), "{}".into());
        }
        b
    }

    fn names(calls: &[Call]) -> Vec<&str> {
        calls.iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn a_lone_call_is_ready_as_soon_as_it_answers() {
        let mut b = batch(&["a"]);
        assert!(b.ready().is_empty());
        b.finish("a", Done::ok("out"));
        assert_eq!(names(&b.ready()), ["a"]);
        assert!(b.is_empty());
    }

    /// The reordering this exists to prevent: `b` finishing first must not
    /// reach a transcript before `a`, which was asked for first.
    #[test]
    fn a_finished_parallel_call_can_be_taken_with_its_own_request() {
        let mut batch = batch(&["slow", "fast"]);
        batch.finish("fast", Done::ok("fast result"));

        let fast = batch.take_finished("fast").unwrap();

        assert_eq!(fast.id, "fast");
        assert_eq!(fast.done, Some(Done::ok("fast result")));
        assert_eq!(names(batch.open()), ["slow"]);
    }

    #[test]
    fn a_finished_call_waits_for_an_open_one_in_front_of_it() {
        let mut b = batch(&["a", "b"]);
        b.finish("b", Done::ok("fast"));

        assert!(b.ready().is_empty(), "released out of order");

        b.finish("a", Done::ok("slow"));
        assert_eq!(names(&b.ready()), ["a", "b"]);
    }

    /// And once the blocker clears, everything behind it goes at once rather
    /// than one call per event.
    #[test]
    fn clearing_the_head_releases_the_whole_finished_run() {
        let mut b = batch(&["a", "b", "c", "d"]);
        for id in ["b", "c"] {
            b.finish(id, Done::ok(id));
        }
        assert!(b.ready().is_empty());

        b.finish("a", Done::ok("a"));
        assert_eq!(names(&b.ready()), ["a", "b", "c"]);
        assert_eq!(names(b.open()), ["d"]);
    }

    #[test]
    fn draining_keeps_the_unanswered_rather_than_dropping_them() {
        let mut b = batch(&["a", "b"]);
        b.finish("a", Done::ok("out"));

        let left = b.drain();

        assert_eq!(names(&left), ["a", "b"]);
        assert_eq!(left[1].done, None);
        assert!(b.is_empty());
    }

    /// Our ids can be a hash of the call, and a hash collides. Pairing by the
    /// first still-open one means a repeat closes the earlier call rather than
    /// overwriting a result that was already delivered.
    #[test]
    fn a_repeated_id_closes_the_older_call_first() {
        let mut b = batch(&["dup", "dup"]);

        b.finish("dup", Done::ok("first"));
        b.finish("dup", Done::ok("second"));

        let out = b.ready();
        assert_eq!(out[0].done, Some(Done::ok("first")));
        assert_eq!(out[1].done, Some(Done::ok("second")));
    }

    /// A result for a call nobody announced is dropped, not stored: there is
    /// no line for it to go under, and inventing one would be a fabrication.
    #[test]
    fn a_result_with_no_call_is_ignored() {
        let mut b = batch(&["a"]);
        b.finish("ghost", Done::ok("out"));
        assert!(b.ready().is_empty());
        assert_eq!(b.open()[0].done, None);
    }
}
