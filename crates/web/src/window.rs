//! Transcript windows: which settled entries a snapshot or a page carries
//! (`docs/specs/web.md`, "Transcript windows").

use std::collections::HashMap;

use crate::proto::bruh::web::v1 as pb;
use pb::__buffa::oneof::entry::Kind;

/// The root's window in a snapshot.
pub(crate) const ROOT_BUDGET: usize = 128 * 1024;
/// Every other agent's: it is not on screen until the human opens it.
pub(crate) const AGENT_BUDGET: usize = 16 * 1024;
/// A page of earlier entries.
pub(crate) const PAGE_BUDGET: usize = 128 * 1024;

/// A user-role message, of any origin, starts a turn.
fn starts_turn(entry: &pb::Entry) -> bool {
    matches!(
        &entry.kind,
        Some(Kind::Message(message))
            if message.role.as_known() == Some(pb::message::Role::ROLE_USER)
    )
}

/// The index where the window ending just before `end` starts: whole turns,
/// latest first, while they fit in `budget` encoded bytes, when those fill at
/// least half of it; otherwise the latest entries that fit. Cut only where no
/// tool result after the cut answers a call before it, and never empty while
/// `entries[..end]` is not.
pub(crate) fn start<T>(
    entries: &[T],
    end: usize,
    budget: usize,
    entry_of: impl Fn(&T) -> &pb::Entry,
    size_of: impl Fn(&T) -> usize,
) -> usize {
    let end = end.min(entries.len());
    let calls: HashMap<&str, usize> = entries[..end]
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| match &entry_of(entry).kind {
            Some(Kind::ToolCall(call)) => Some((call.id.as_str(), i)),
            _ => None,
        })
        .collect();
    let mut bytes = 0usize;
    // The earliest call answered by a result at or after the index walked.
    let mut needed = usize::MAX;
    let mut turn = None;
    let mut turn_bytes = 0;
    let mut cut = None;
    // Whole turns, unless so few fit that the window would be thin.
    let pick = |turn: Option<usize>, turn_bytes: usize, cut: Option<usize>| match turn {
        Some(turn) if turn_bytes * 2 >= budget => turn,
        _ => cut.unwrap_or(0),
    };
    for i in (0..end).rev() {
        let entry = entry_of(&entries[i]);
        bytes += size_of(&entries[i]);
        if let Some(Kind::ToolResult(result)) = &entry.kind
            && let Some(&call) = calls.get(result.id.as_str())
        {
            needed = needed.min(call);
        }
        let whole = needed >= i;
        if bytes > budget {
            if cut.is_some() {
                return pick(turn, turn_bytes, cut);
            }
            // Nothing fits: the latest entries down to the first place a cut
            // may go.
            if whole {
                return i;
            }
            continue;
        }
        if whole {
            cut = Some(i);
            if starts_turn(entry) {
                turn = Some(i);
                turn_bytes = bytes;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use buffa::Message as _;

    fn start(entries: &[pb::Entry], end: usize, budget: usize) -> usize {
        super::start(entries, end, budget, |e| e, |e| e.encoded_len() as usize)
    }

    fn message(role: pb::message::Role, text: &str) -> pb::Entry {
        pb::Entry {
            kind: Some(Kind::Message(Box::new(pb::Message {
                role: role.into(),
                text: text.into(),
                ..Default::default()
            }))),
            ..Default::default()
        }
    }
    fn user(text: &str) -> pb::Entry {
        message(pb::message::Role::ROLE_USER, text)
    }
    fn assistant(text: &str) -> pb::Entry {
        message(pb::message::Role::ROLE_ASSISTANT, text)
    }
    fn call(id: &str, args: &str) -> pb::Entry {
        pb::Entry {
            kind: Some(Kind::ToolCall(Box::new(pb::ToolCall {
                id: id.into(),
                name: "bash".into(),
                args: args.into(),
                ..Default::default()
            }))),
            ..Default::default()
        }
    }
    fn result(id: &str, output: &str) -> pb::Entry {
        pb::Entry {
            kind: Some(Kind::ToolResult(Box::new(pb::ToolResult {
                id: id.into(),
                output: output.into(),
                ..Default::default()
            }))),
            ..Default::default()
        }
    }
    fn size(entries: &[pb::Entry]) -> usize {
        entries.iter().map(|e| e.encoded_len() as usize).sum()
    }

    #[test]
    fn everything_that_fits_is_sent_from_the_start() {
        let t = [assistant("hello"), user("hi"), assistant("there")];
        assert_eq!(start(&t, 3, 1024), 0);
        assert_eq!(start(&[], 0, 1024), 0);
    }

    #[test]
    fn whole_latest_turns_that_fit() {
        let big = "x".repeat(400);
        let t = [
            user("one"),
            assistant(&big),
            user("two"),
            assistant(&big),
            user("three"),
            assistant("short"),
        ];
        // Turns two and three fit; one does not.
        let budget = size(&t[2..]) + 10;
        assert!(size(&t) > budget);
        assert_eq!(start(&t, t.len(), budget), 2);
        // A page before index 2 holds turn one.
        assert_eq!(start(&t, 2, budget), 0);
    }

    #[test]
    fn a_latest_turn_too_large_is_cut_without_separating_a_result_from_its_call() {
        let out = "y".repeat(300);
        let t = [
            user("go"),
            call("a", "1"),
            call("b", "2"),
            result("a", &out),
            result("b", &out),
            assistant("done"),
        ];
        // Room for everything but the turn's first message: the calls come
        // with their results.
        assert_eq!(start(&t, t.len(), size(&t[1..])), 1);
        // Room for the results and the answer but not the calls: a result
        // cannot come without its call, so only the answer does.
        assert_eq!(start(&t, t.len(), size(&t[3..]) + 5), 5);
        // Room for call b onwards, but a's result would lose its call.
        assert_eq!(start(&t, t.len(), size(&t[2..])), 5);
    }

    #[test]
    fn whole_turns_too_thin_to_fill_half_the_budget_give_way_to_the_latest_entries() {
        let out = "w".repeat(300);
        let t = [
            user("big job"),
            call("a", "1"),
            result("a", &out),
            call("b", "2"),
            result("b", &out),
            user("[reply from helper] ok"),
            assistant("noted"),
        ];
        // The big turn does not fit; the small one is far under half the
        // budget, so the window takes the big turn's latest exchange too.
        let budget = size(&t[3..]) + 20;
        assert!(size(&t[5..]) * 2 < budget);
        assert_eq!(start(&t, t.len(), budget), 3);
    }

    #[test]
    fn never_empty_even_when_one_entry_exceeds_the_budget() {
        let huge = "z".repeat(2000);
        let t = [user("go"), call("a", "1"), result("a", &huge)];
        // The result alone is over budget; its call has to come with it.
        assert_eq!(start(&t, t.len(), 100), 1);
        let t = [user("go"), assistant(&huge)];
        assert_eq!(start(&t, t.len(), 100), 1);
    }
}
