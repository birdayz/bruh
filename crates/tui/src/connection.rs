//! An attached terminal's connection to its conversation's host, as the
//! human sees it: the status bar's state, a line below it while it is down,
//! a transcript line when it is lost and when it is back, and what typing
//! does meanwhile.
//!
//! The adapter owns reconnecting; this only shows it and keeps what was typed.
//! Nothing typed while the connection is down is queued to be sent later: a
//! message stays in the editor, a stop or a quit is not waited for.

use super::*;
use link::ConnectionState;
use ratatui::style::{Color, Style};

/// How often the line under the status bar counts down to the next attempt.
pub(super) const COUNTDOWN: Duration = Duration::from_millis(500);

impl Ui {
    /// There is a connection and it is not up: the host hears nothing from
    /// this terminal until it is.
    pub(super) fn offline(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|connection| !connection.state().is_connected())
    }

    /// The line under the status bar counts down to an attempt.
    pub(super) fn counting_down(&self) -> bool {
        matches!(
            self.connection.as_ref().map(|c| c.state()),
            Some(ConnectionState::Reconnecting {
                retry_at: Some(_),
                ..
            })
        )
    }

    /// Ask the adapter to try now, and say so.
    pub(super) fn retry_connection(&mut self) {
        if let Some(connection) = &self.connection {
            connection.retry();
        }
    }

    /// A line the host did not take goes back into the editor, unless
    /// something has been typed there since.
    pub(super) fn keep_draft(&mut self, line: &str) {
        if self.input.is_empty() {
            self.input.insert_str(line);
        }
    }

    /// Enter while the connection is down: the line stays where it is and the
    /// adapter tries again at once.
    pub(super) fn submit_offline(&mut self, line: &str) {
        self.keep_draft(line);
        self.retry_connection();
        self.message =
            Some("not connected to the daemon: kept your message here; retrying now".into());
    }

    /// The connection's state changed: say so where the human is looking.
    /// Coming back is said by the recovery that brings the conversation back,
    /// after it has replaced what was shown.
    pub(super) fn connection_changed(&mut self, state: ConnectionState) -> Result<()> {
        let was = std::mem::replace(&mut self.connection_seen, state.clone());
        if let Some(lost) = lost(&was, &state) {
            let (severity, color) = if lost.for_good {
                (Severity::Error, view::ERROR)
            } else {
                (Severity::Warning, Color::Yellow)
            };
            // Whatever streamed so far is what was seen; it stays above.
            self.flush_streaming()?;
            self.flush_batch()?;
            self.emit(vec![Line::styled(lost.line, Style::default().fg(color))]);
            self.diagnostic(severity, link::CONNECTION, lost.diagnostic);
        }
        self.dirty = true;
        Ok(())
    }

    /// What restoring the connection found, below the conversation it
    /// brought back.
    pub(super) fn reconnected(&mut self, reconnected: &link::Reconnected, turn_ended: bool) {
        let said = back(reconnected, turn_ended);
        self.emit(vec![view::note(&said)]);
        self.diagnostic(
            Severity::Info,
            link::CONNECTION,
            format!("{said} (lost: {})", reconnected.error),
        );
        self.connection_seen = ConnectionState::Connected;
    }

    /// The line under the status bar while the connection is down.
    pub(super) fn connection_line(&self) -> Option<Line<'static>> {
        let text = waiting(&self.connection.as_ref()?.state())?;
        Some(Line::styled(
            view::display_input(&text).replace('\n', " "),
            Style::default().fg(Color::Yellow),
        ))
    }
}

/// A connection just lost.
pub struct Lost {
    pub diagnostic: String,
    /// For the transcript.
    pub line: String,
    /// Not retried until the human asks.
    pub for_good: bool,
}

/// What a change of state means to the human, when it is a loss.
pub fn lost(was: &ConnectionState, state: &ConnectionState) -> Option<Lost> {
    match (was, state) {
        (ConnectionState::Connected, ConnectionState::Reconnecting { error, .. }) => Some(Lost {
            diagnostic: format!("disconnected: {error}"),
            line: format!("⚠ disconnected: {error} · reconnecting; what you type stays here"),
            for_good: false,
        }),
        (ConnectionState::Lost { .. }, ConnectionState::Lost { .. }) => None,
        (_, ConnectionState::Lost { error, .. }) => Some(Lost {
            diagnostic: format!("cannot reconnect to the daemon: {error}"),
            line: format!(
                "✗ cannot reconnect to the daemon: {error} · Enter tries again, Ctrl-D detaches"
            ),
            for_good: true,
        }),
        _ => None,
    }
}

/// What restoring the connection found.
pub fn back(reconnected: &link::Reconnected, turn_ended: bool) -> String {
    let mut said = format!(
        "↻ reconnected to the daemon after {}",
        bruh_core::fmt::duration(reconnected.after)
    );
    if reconnected.replaced {
        said.push_str(" · it no longer had this unsaved conversation, so this is a new one");
    } else if reconnected.reopened {
        said.push_str(" · it had closed the conversation and reopened it from its journal");
    }
    if turn_ended {
        said.push_str(" · the turn that was running ended meanwhile");
    }
    said
}

/// What the terminal waits for while the connection is down.
pub fn waiting(state: &ConnectionState) -> Option<String> {
    Some(match state {
        ConnectionState::Connected => return None,
        ConnectionState::Reconnecting {
            error,
            retry_at: Some(at),
            ..
        } => {
            let wait = at.saturating_duration_since(Instant::now());
            // Most important first: narrow terminals clip the end.
            format!(
                "retrying in {}s · {error} · Enter retries now · Ctrl-D detaches",
                wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
            )
        }
        ConnectionState::Reconnecting {
            error, attempts, ..
        } => format!("reconnecting… (attempt {attempts}) · {error}"),
        ConnectionState::Lost { error, .. } => {
            format!("not retrying: {error} · Enter tries again · Ctrl-D detaches")
        }
    })
}

/// The next change to the connection, or never without one.
pub(super) async fn news(
    watch: &mut Option<tokio::sync::watch::Receiver<ConnectionState>>,
) -> Option<ConnectionState> {
    match watch {
        Some(watch) => {
            watch.changed().await.ok()?;
            Some(watch.borrow_and_update().clone())
        }
        None => std::future::pending().await,
    }
}
