//! Who sent a message from another agent or session, read from the header
//! the host wrote on its first line (docs/specs/agents.md § Requests, notes
//! and replies, docs/specs/session-messaging.md, docs/specs/web.md § Agents):
//!
//! - `[request #3 from NAME]`, `[note from NAME]`, an agent's;
//! - `[reply from NAME to #3]` (`#3, #4` for several), `[reply from NAME]`
//!   for one that answers no request of the receiver's;
//! - `[session request #ID from AGENT@OWNER (sID)]` and `[session note …]`,
//!   another session's (without `(sID)` when the sender has no journal: an
//!   external client, a schedule);
//! - `[session handoff from TITLE (sID)]`, a switch's handoff.
//!
//! The text keeps its header, so a reader that does not know `Message.sender`
//! reads it as before; `sender.header` is that exact prefix, for a reader that
//! shows the sender to leave out.

use crate::proto::bruh::web::v1 as pb;
use pb::agent_sender::Kind;

/// Who sent `text`, when it starts with a header.
pub(crate) fn sender(text: &str) -> Option<pb::AgentSender> {
    let (first, body) = text.split_once('\n').unwrap_or((text, ""));
    // The header with the line break after it, if a body follows.
    let header = &text[..text.len() - body.len()];
    let Parsed {
        kind,
        name,
        request,
        session,
        remote,
    } = parse(first)?;
    if name.is_empty() {
        return None;
    }
    Some(pb::AgentSender {
        name,
        kind: kind.into(),
        request,
        session: session.to_owned(),
        header: header.to_owned(),
        remote,
        ..Default::default()
    })
}

struct Parsed<'a> {
    kind: Kind,
    name: String,
    request: String,
    session: &'a str,
    remote: bool,
}

fn parse(first: &str) -> Option<Parsed<'_>> {
    let local = |kind, name: &str, request: &str| Parsed {
        kind,
        name: name.to_owned(),
        request: request.to_owned(),
        session: "",
        remote: false,
    };
    if let Some(reply) = bruh_agents::parse_reply_header(first) {
        let first = reply.requests.first().map(u64::to_string);
        return Some(local(
            Kind::KIND_REPLY,
            reply.from,
            first.as_deref().unwrap_or(""),
        ));
    }
    let inner = first.strip_prefix('[')?.strip_suffix(']')?;
    if let Some(rest) = inner.strip_prefix("request #") {
        let (id, from) = rest.split_once(" from ")?;
        return number(id).then(|| local(Kind::KIND_REQUEST, from, id));
    }
    if let Some(from) = inner.strip_prefix("note from ") {
        return Some(local(Kind::KIND_NOTE, from, ""));
    }
    if let Some(rest) = inner.strip_prefix("session handoff from ") {
        let (title, session) = session_suffix(rest);
        return Some(Parsed {
            kind: Kind::KIND_HANDOFF,
            name: title.to_owned(),
            request: String::new(),
            session,
            remote: true,
        });
    }
    let (kind, rest) = if let Some(rest) = inner.strip_prefix("session request #") {
        (Kind::KIND_REQUEST, rest)
    } else {
        (Kind::KIND_NOTE, inner.strip_prefix("session note #")?)
    };
    let (id, from) = rest.split_once(" from ")?;
    let (from, session) = session_suffix(from);
    let (agent, owner) = from.split_once('@')?;
    Some(Parsed {
        kind,
        // Without a session id the owner is what names the source.
        name: if session.is_empty() {
            from.to_owned()
        } else {
            agent.to_owned()
        },
        request: if kind == Kind::KIND_REQUEST {
            id.to_owned()
        } else {
            String::new()
        },
        session,
        remote: !owner.is_empty(),
    })
}

/// `TITLE (s0123456789ab)` as the title and the session's id; without such a
/// suffix, all of it and no id.
fn session_suffix(text: &str) -> (&str, &str) {
    if let Some(head) = text.strip_suffix(')')
        && let Some((title, id)) = head.rsplit_once(" (")
        && id.len() == 13
        && id.starts_with('s')
        && id[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return (title, id);
    }
    (text, "")
}

fn number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> (Kind, String, String, String, bool, String) {
        let sender = sender(text).unwrap_or_else(|| panic!("no header: {text}"));
        let body = text
            .strip_prefix(sender.header.as_str())
            .expect("the header is the text's prefix");
        assert!(
            sender.header.ends_with(']') || sender.header.ends_with("]\n"),
            "the whole first line and no more: {:?}",
            sender.header
        );
        (
            sender.kind.as_known().unwrap(),
            sender.name,
            sender.request,
            sender.session,
            sender.remote,
            body.to_owned(),
        )
    }

    #[test]
    fn every_header_the_host_writes_names_its_sender() {
        let s = |s: &str| s.to_owned();
        assert_eq!(
            read("[request #3 from root]\nfind it"),
            (
                Kind::KIND_REQUEST,
                s("root"),
                s("3"),
                s(""),
                false,
                s("find it")
            )
        );
        assert_eq!(
            read("[note from tests]\nCI is red\nand more"),
            (
                Kind::KIND_NOTE,
                s("tests"),
                s(""),
                s(""),
                false,
                s("CI is red\nand more")
            )
        );
        assert_eq!(
            read("[reply from scout]\nDone."),
            (
                Kind::KIND_REPLY,
                s("scout"),
                s(""),
                s(""),
                false,
                s("Done.")
            )
        );
        assert_eq!(
            read("[reply from scout to #3]\nDone."),
            (
                Kind::KIND_REPLY,
                s("scout"),
                s("3"),
                s(""),
                false,
                s("Done.")
            )
        );
        assert_eq!(
            read("[reply from scout to #3, #12]\nBoth."),
            (
                Kind::KIND_REPLY,
                s("scout"),
                s("3"),
                s(""),
                false,
                s("Both.")
            )
        );
        assert_eq!(
            read("[session request #r-1 from root@6f1c (s0123456789ab)]\nLook."),
            (
                Kind::KIND_REQUEST,
                s("root"),
                s("r-1"),
                s("s0123456789ab"),
                true,
                s("Look.")
            )
        );
        // Without a journal, the owner names the source: not a local agent.
        assert_eq!(
            read("[session note #r-2 from external@external]\nFYI"),
            (
                Kind::KIND_NOTE,
                s("external@external"),
                s(""),
                s(""),
                true,
                s("FYI")
            )
        );
        assert_eq!(
            read("[session handoff from Auth refactor (s0123456789ab)]\nCheck refresh."),
            (
                Kind::KIND_HANDOFF,
                s("Auth refactor"),
                s(""),
                s("s0123456789ab"),
                true,
                s("Check refresh.")
            )
        );
        assert_eq!(
            read("[session handoff from previous session]\nwork"),
            (
                Kind::KIND_HANDOFF,
                s("previous session"),
                s(""),
                s(""),
                true,
                s("work")
            )
        );
        assert_eq!(
            read("[note from tests]"),
            (Kind::KIND_NOTE, s("tests"), s(""), s(""), false, s(""))
        );
        // The body keeps its own blank lines and indentation.
        assert_eq!(
            read("[note from tests]\n\n    const n = 1;").5,
            "\n    const n = 1;"
        );
    }

    /// The browser gets the sender typed and the text as the receiver read
    /// it, so an older browser still shows it as before; the human's own text
    /// that looks exactly like a header is theirs.
    #[test]
    fn a_message_from_an_agent_reaches_the_browser_with_its_sender() {
        use bruh_core::{Item, item::MessageOrigin};
        use pb::entry::Kind as EntryKind;
        let text = "[reply from scout to #3]\nDone **once**.";
        let from_agent = Item::user_from(text, Some(MessageOrigin::Agent));
        let entry = crate::conversation::entry(&from_agent);
        let Some(EntryKind::Message(message)) = &entry.kind else {
            panic!("a message")
        };
        assert_eq!(message.text, text);
        let sender = message.sender.as_option().expect("a sender");
        assert_eq!(
            (
                sender.name.as_str(),
                sender.kind.as_known(),
                sender.request.as_str(),
                sender.header.as_str()
            ),
            (
                "scout",
                Some(Kind::KIND_REPLY),
                "3",
                "[reply from scout to #3]\n"
            )
        );
        assert_eq!(
            (message.role.as_known(), message.origin.as_known()),
            (
                Some(pb::message::Role::ROLE_USER),
                Some(pb::message::Origin::ORIGIN_AGENT)
            )
        );
        for human in [Item::user(text), Item::assistant(text)] {
            let Some(EntryKind::Message(message)) = crate::conversation::entry(&human).kind else {
                panic!("a message")
            };
            assert!(message.sender.as_option().is_none());
            assert_eq!(message.text, text);
        }
    }

    #[test]
    fn text_without_a_header_is_left_alone() {
        for text in [
            "hello",
            "[request #x from root]\nno number",
            "[reply from a to #3 #4]\nmalformed list",
            "[reply from a to #]\nno number",
            "[reply from a to #3, x]\nnot a number",
            "[note from ]\nnobody",
            "[session note #1 from nobody]\nno owner",
            "[an aside] then text",
            "[note from a] then text",
            "",
        ] {
            assert!(sender(text).is_none(), "{text}");
        }
    }
}
