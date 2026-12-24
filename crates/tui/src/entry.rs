//! Reading the protocol's transcript entries (`pb::Entry`), as the
//! terminal draws them.

use bruh_proto::pb;

pub use pb::__buffa::oneof::entry::Kind;
pub use pb::message::{Origin, Role};

/// The entry's message, when it is one.
pub fn message(entry: &pb::Entry) -> Option<&pb::Message> {
    match &entry.kind {
        Some(Kind::Message(message)) => Some(message),
        _ => None,
    }
}

/// Who wrote a message, an unknown role read as the human's.
pub fn role(message: &pb::Message) -> Role {
    match message.role.as_known() {
        Some(Role::Assistant) => Role::Assistant,
        _ => Role::User,
    }
}

/// Where a message the human did not type came from; `None` for the
/// human's own.
pub fn origin(message: &pb::Message) -> Option<Origin> {
    match message.origin.as_known() {
        Some(origin @ (Origin::Runtime | Origin::Compaction | Origin::Agent)) => Some(origin),
        _ => None,
    }
}

/// Something the human typed: what numbers the turns.
pub fn is_human_input(entry: &pb::Entry) -> bool {
    message(entry).is_some_and(|message| role(message) == Role::User && origin(message).is_none())
}

/// A tool call or its result, which the tool projector pairs.
pub fn is_tool(entry: &pb::Entry) -> bool {
    matches!(entry.kind, Some(Kind::ToolCall(_) | Kind::ToolResult(_)))
}
