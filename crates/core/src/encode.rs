//! The pre-encode transform. Total by construction.
//!
//! `encode` is defined for **every** `[Item]`, not just well-formed ones. That
//! is the whole point, and it is why it returns no `Result`: adding a failure
//! case later would mean changing the signature and every call site, loudly.
//!
//! History is an append-only record of what happened, and most of the ways it
//! reaches us carry no guarantee — a file from a killed process, an older
//! version, a hand edit, a fork at an arbitrary point, a compaction that folded
//! an assistant turn and orphaned its results. Repairing at each of those
//! sources is a checklist, and checklists rot: `continue` has a guard for one
//! provider and forgot to mirror it into another, litellm has none and ships
//! 400s. One transform on the only route to the wire cannot be forgotten.
//!
//! Provider-agnostic on purpose. Both APIs reject the same structural mistakes;
//! what each *calls* things stays in its own crate.

use crate::item::{Item, Role, Synthetic};

/// What the transform had to do. Returned so a frontend can say "3 items
/// dropped" instead of silently shredding a session.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// A call with no result. Every provider rejects the pair.
    ClosedOpenCall { id: String },
    /// A result with no call. Rejected just as hard, and less obvious.
    DroppedOrphanResult { id: String },
    /// Nothing to say. An empty content block is not universally accepted.
    DroppedEmptyMessage,
    /// Reasoning with nothing after it. OpenAI: `Item 'rs_…' of type
    /// 'reasoning' was provided without its required following item.`
    DroppedDanglingReasoning,
}

pub struct Encoded {
    pub items: Vec<Item>,
    pub changes: Vec<Change>,
}

impl Encoded {
    pub fn is_unchanged(&self) -> bool {
        self.changes.is_empty()
    }
}

/// Make any history sendable.
///
/// Total: there is no input for which this fails, panics, or produces output a
/// provider would reject for structure. It does not mutate history — the log
/// keeps the mess, this produces a view of it.
///
/// Total is not lossless. Dropping an orphaned result loses what a tool said,
/// which is why every drop is reported rather than silent.
pub fn encode(items: &[Item]) -> Encoded {
    let mut changes = Vec::new();
    let paired = close_pairs(items, &mut changes);
    let items = drop_dangling_reasoning(paired, &mut changes);
    Encoded { items, changes }
}

/// Close every open call and drop every result that answers nothing.
///
/// Open calls are flushed when something arrives that cannot be part of the
/// same exchange — a message or a reasoning block — and again at the end.
/// Between a call and its result there is only ever another call or another
/// result.
fn close_pairs(items: &[Item], changes: &mut Vec<Change>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    let mut open: Vec<String> = Vec::new();

    for item in items {
        match item {
            Item::ToolCall { id, .. } => {
                open.push(id.clone());
                out.push(item.clone());
            }
            Item::ToolResult { id, .. } => {
                match open.iter().position(|o| o == id) {
                    Some(at) => {
                        open.remove(at);
                        out.push(item.clone());
                    }
                    // Answers a call that is not there. Sending it is a 400 on
                    // both providers; the text is lost either way.
                    None => changes.push(Change::DroppedOrphanResult { id: id.clone() }),
                }
            }
            Item::Message { text, .. } if text.trim().is_empty() => {
                changes.push(Change::DroppedEmptyMessage);
            }
            _ => {
                flush(&mut open, &mut out, changes);
                out.push(item.clone());
            }
        }
    }
    flush(&mut open, &mut out, changes);
    out
}

fn flush(open: &mut Vec<String>, out: &mut Vec<Item>, changes: &mut Vec<Change>) {
    for id in open.drain(..) {
        out.push(Item::ToolResult {
            id: id.clone(),
            output: "(no result: the run was interrupted)".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: true,
            presentation: None,
            // We are reading a log, not watching it happen. Whoever could have
            // told us whether this tool touched the disk is gone.
            synthetic: Some(Synthetic::MayHaveRun),
            elapsed: None,
            images: Vec::new(),
        });
        changes.push(Change::ClosedOpenCall { id });
    }
}

/// A reasoning block must be followed by the output it preceded.
///
/// Walked backwards because "is there a valid successor" is the question, and
/// backwards is where the answer already is. A run of consecutive reasoning
/// blocks is fine as long as the run itself lands on something.
fn drop_dangling_reasoning(items: Vec<Item>, changes: &mut Vec<Change>) -> Vec<Item> {
    let mut keep = vec![true; items.len()];
    let mut has_successor = false;

    for (i, item) in items.iter().enumerate().rev() {
        match item {
            Item::Message {
                role: Role::Assistant,
                ..
            }
            | Item::ToolCall { .. } => has_successor = true,
            Item::Reasoning { .. } => {
                if !has_successor {
                    keep[i] = false;
                    changes.push(Change::DroppedDanglingReasoning);
                }
                // A kept block is itself a valid successor for the one before.
            }
            // A user message ends the assistant turn; a tool result cannot be
            // what a reasoning block was reasoning towards.
            _ => has_successor = false,
        }
    }

    items
        .into_iter()
        .zip(keep)
        .filter_map(|(item, keep)| keep.then_some(item))
        .collect()
}

/// Whether this history would be accepted as-is.
///
/// For tests and assertions about the *output* of [`encode`]. Never a
/// precondition for calling it.
pub fn is_sendable(items: &[Item]) -> bool {
    encode(items).is_unchanged()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::Opaque;

    fn call(id: &str) -> Item {
        Item::ToolCall {
            id: id.into(),
            name: "bash".into(),
            args: "{}".into(),
            opaque: None,
        }
    }

    fn result(id: &str) -> Item {
        Item::ToolResult {
            id: id.into(),
            output: "ok".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        }
    }

    fn reasoning() -> Item {
        Item::Reasoning {
            text: "thought".into(),
            opaque: Some(Opaque::new("openai-compat", "m", serde_json::json!({}))),
        }
    }

    fn kinds(items: &[Item]) -> Vec<&'static str> {
        items
            .iter()
            .map(|i| match i {
                Item::Message {
                    role: Role::User, ..
                } => "user",
                Item::Message { .. } => "assistant",
                Item::Reasoning { .. } => "reasoning",
                Item::ToolCall { .. } => "call",
                Item::ToolResult { .. } => "result",
            })
            .collect()
    }

    #[test]
    fn well_formed_history_passes_through_untouched() {
        let items = vec![
            Item::user("go"),
            reasoning(),
            call("a"),
            result("a"),
            Item::assistant("done"),
        ];

        let out = encode(&items);

        assert!(out.is_unchanged(), "{:?}", out.changes);
        assert_eq!(kinds(&out.items), kinds(&items));
    }

    #[test]
    fn an_open_call_gets_a_synthetic_result() {
        // Exactly what a SIGKILL during a tool run leaves on disk.
        let out = encode(&[Item::user("go"), call("a")]);

        assert_eq!(kinds(&out.items), ["user", "call", "result"]);
        assert_eq!(out.changes, vec![Change::ClosedOpenCall { id: "a".into() }]);
        match &out.items[2] {
            Item::ToolResult {
                is_error,
                synthetic,
                ..
            } => {
                assert!(is_error);
                // A UI has to be able to tell this from a tool that really ran.
                assert_eq!(*synthetic, Some(Synthetic::MayHaveRun));
            }
            other => panic!("expected a tool result, got {other:?}"),
        }
    }

    #[test]
    fn an_orphaned_result_is_dropped() {
        // Compaction folding an assistant turn leaves its results behind.
        let out = encode(&[Item::user("go"), result("gone"), Item::assistant("hi")]);

        assert_eq!(kinds(&out.items), ["user", "assistant"]);
        assert_eq!(
            out.changes,
            vec![Change::DroppedOrphanResult { id: "gone".into() }]
        );
    }

    #[test]
    fn open_calls_are_closed_before_the_next_message_not_at_the_end() {
        // Order matters: a result that arrives after the following user message
        // is rejected as hard as no result at all.
        let out = encode(&[call("a"), Item::user("next"), call("b"), result("b")]);

        assert_eq!(
            kinds(&out.items),
            ["call", "result", "user", "call", "result"]
        );
    }

    #[test]
    fn a_batch_of_open_calls_is_closed_in_order() {
        let out = encode(&[call("a"), call("b"), result("b")]);

        assert_eq!(kinds(&out.items), ["call", "call", "result", "result"]);
        // `b` answered itself; only `a` needed inventing.
        assert_eq!(out.changes, vec![Change::ClosedOpenCall { id: "a".into() }]);
    }

    #[test]
    fn trailing_reasoning_is_dropped() {
        // OpenAI: reasoning must be immediately followed by what it preceded.
        let out = encode(&[Item::user("go"), reasoning()]);

        assert_eq!(kinds(&out.items), ["user"]);
        assert_eq!(out.changes, vec![Change::DroppedDanglingReasoning]);
    }

    #[test]
    fn reasoning_before_a_user_message_is_dropped() {
        // The shape an aborted turn leaves: the model thought, said nothing,
        // and the user typed again.
        let out = encode(&[Item::user("a"), reasoning(), Item::user("b")]);

        assert_eq!(kinds(&out.items), ["user", "user"]);
    }

    #[test]
    fn a_run_of_reasoning_survives_if_the_run_lands_on_something() {
        let out = encode(&[reasoning(), reasoning(), call("a"), result("a")]);

        assert!(out.is_unchanged(), "{:?}", out.changes);
        assert_eq!(
            kinds(&out.items),
            ["reasoning", "reasoning", "call", "result"]
        );
    }

    #[test]
    fn a_whole_run_of_dangling_reasoning_goes() {
        let out = encode(&[Item::user("go"), reasoning(), reasoning()]);

        assert_eq!(kinds(&out.items), ["user"]);
        assert_eq!(out.changes.len(), 2);
    }

    #[test]
    fn reasoning_kept_by_a_synthetic_result_is_not_left_dangling() {
        // The two passes interact: closing the call gives the reasoning a
        // successor it did not have in the input.
        let out = encode(&[reasoning(), call("a")]);

        assert_eq!(kinds(&out.items), ["reasoning", "call", "result"]);
    }

    #[test]
    fn empty_messages_are_dropped() {
        let out = encode(&[Item::assistant("   "), Item::user("real")]);

        assert_eq!(kinds(&out.items), ["user"]);
        assert_eq!(out.changes, vec![Change::DroppedEmptyMessage]);
    }

    #[test]
    fn empty_history_is_fine() {
        assert!(encode(&[]).items.is_empty());
    }

    #[test]
    fn encoding_is_idempotent() {
        // If a second pass found more to do, the first pass was not total.
        let nasty = vec![
            result("orphan"),
            reasoning(),
            call("a"),
            Item::user("mid"),
            call("b"),
            result("b"),
            reasoning(),
        ];

        let once = encode(&nasty);
        let twice = encode(&once.items);

        assert!(
            twice.is_unchanged(),
            "second pass changed: {:?}",
            twice.changes
        );
        assert_eq!(kinds(&twice.items), kinds(&once.items));
    }

    #[test]
    fn every_arrangement_of_a_nasty_alphabet_encodes_to_something_sendable() {
        // The contract, brute-forced. Not a proof, but it covers every ordering
        // of the pieces that actually break providers.
        let alphabet = [
            Item::user("u"),
            Item::assistant("a"),
            reasoning(),
            call("x"),
            result("x"),
            result("y"),
        ];

        let n = alphabet.len();
        let mut checked = 0;
        for a in 0..n {
            for b in 0..n {
                for c in 0..n {
                    for d in 0..n {
                        let input = vec![
                            alphabet[a].clone(),
                            alphabet[b].clone(),
                            alphabet[c].clone(),
                            alphabet[d].clone(),
                        ];
                        let out = encode(&input);
                        assert!(
                            encode(&out.items).is_unchanged(),
                            "not sendable after one pass: {:?}",
                            kinds(&input)
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, n * n * n * n);
    }
}
