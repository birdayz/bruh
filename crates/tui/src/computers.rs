//! The computer an agent's machine tools run on, as the indicator beside it
//! shows it (`docs/specs/computers.md#indicator`): an agent status's
//! [`pb::ExecutionTarget`]. An agent on `local` has none.

use bruh_proto::pb;
use pb::execution_target::Connection;

/// Whether its calls run there: connected, or a connection being made.
fn connection(target: &pb::ExecutionTarget) -> Connection {
    match target.connection.as_known() {
        Some(Connection::CONNECTION_CONNECTED) => Connection::CONNECTION_CONNECTED,
        Some(Connection::CONNECTION_CONNECTING) => Connection::CONNECTION_CONNECTING,
        // None: its calls are refused, never run here instead.
        _ => Connection::CONNECTION_DISCONNECTED,
    }
}

/// `⌁devbox`, and how its connection stands unless it serves calls.
pub fn badge(target: &pb::ExecutionTarget) -> String {
    let id = &target.computer;
    match connection(target) {
        Connection::CONNECTION_CONNECTED => format!("⌁{id}"),
        Connection::CONNECTION_CONNECTING => format!("⌁{id} connecting"),
        _ => format!("⌁{id} disconnected"),
    }
}

/// Where its calls run, in place of the session's directory:
/// `⌁devbox:/workspace`.
pub fn location(target: &pb::ExecutionTarget) -> String {
    if connection(target) == Connection::CONNECTION_CONNECTED && !target.cwd.is_empty() {
        format!("⌁{}:{}", target.computer, target.cwd)
    } else {
        badge(target)
    }
}

pub fn style(target: &pb::ExecutionTarget) -> ratatui::style::Style {
    use ratatui::style::{Color, Style};
    // As a call's heading names its computer.
    Style::default().fg(match connection(target) {
        Connection::CONNECTION_CONNECTED => Color::Magenta,
        Connection::CONNECTION_CONNECTING => Color::Yellow,
        _ => Color::Red,
    })
}
