//! The drain fence. Every work call holds an [`Active`] until its cleanup has
//! finished: its leader is reaped and, unless it exited on its own, its
//! process group drained; its blocking file work has returned; its socket is
//! closed. `Hold` closes the guest only when nothing is active. The fence is in memory: the host owns
//! durable admission and recovery and must not mistake this for one.
use connectrpc::ConnectError;
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, watch};

/// Calls admitted at once; more fail with
/// `resource_exhausted`.
pub const MAX_ACTIVE: u32 = 1024;

#[derive(Default)]
struct State {
    active: u32,
    hold: Option<String>,
}

pub struct Gate {
    state: Mutex<State>,
    idle: Notify,
    stopping: watch::Sender<bool>,
}

/// One admitted call. Dropping the last clone ends the call's accounting, so
/// every piece of cleanup that can outlive the request owns a clone.
#[derive(Clone)]
pub struct Active(#[allow(dead_code)] Arc<Admission>);

struct Admission(Arc<Gate>);
impl Drop for Admission {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.active -= 1;
        if state.active == 0 {
            self.0.idle.notify_waiters();
        }
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            idle: Notify::new(),
            stopping: watch::channel(false).0,
        }
    }
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Admits one unit of work, unless held or stopping.
    pub fn admit(self: &Arc<Self>) -> Result<Active, ConnectError> {
        let mut state = self.state.lock().unwrap();
        if state.hold.is_some() {
            return Err(ConnectError::unavailable("the guest is held"));
        }
        if *self.stopping.borrow() {
            return Err(ConnectError::unavailable("the guest is shutting down"));
        }
        if state.active >= MAX_ACTIVE {
            return Err(ConnectError::resource_exhausted("too many active calls"));
        }
        state.active += 1;
        Ok(Active(Arc::new(Admission(self.clone()))))
    }

    pub fn hold(&self, token: &str) -> Result<(), ConnectError> {
        let token = uuid(token)?;
        let mut state = self.state.lock().unwrap();
        match &state.hold {
            Some(held) if *held == token => Ok(()),
            Some(_) => Err(ConnectError::failed_precondition(
                "the guest is held by another token",
            )),
            None if state.active > 0 => Err(ConnectError::unavailable(format!(
                "{} calls are still active or cleaning up",
                state.active
            ))),
            None => {
                state.hold = Some(token);
                Ok(())
            }
        }
    }

    pub fn release(&self, token: &str) -> Result<(), ConnectError> {
        let token = uuid(token)?;
        let mut state = self.state.lock().unwrap();
        match &state.hold {
            Some(held) if *held != token => Err(ConnectError::failed_precondition(
                "the guest is held by another token",
            )),
            _ => {
                state.hold = None;
                Ok(())
            }
        }
    }

    /// Active calls and the holding token.
    pub fn status(&self) -> (u32, Option<String>) {
        let state = self.state.lock().unwrap();
        (state.active, state.hold.clone())
    }

    /// Refuses new work and tells running processes to stop.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    /// Resolves once [`Self::stop`] was called.
    pub async fn stopped(&self) {
        let mut stopping = self.stopping.subscribe();
        let _ = stopping.wait_for(|stopping| *stopping).await;
    }

    /// Resolves once nothing is active.
    pub async fn idle(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.state.lock().unwrap().active == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// A strict UUID spelling, normalized to lowercase so alternative spellings
/// cannot acquire different holds.
fn uuid(value: &str) -> Result<String, ConnectError> {
    let valid = value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        });
    if !valid {
        return Err(ConnectError::invalid_argument(
            "the hold token must be a canonical UUID",
        ));
    }
    Ok(value.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use connectrpc::ErrorCode;

    const FIRST: &str = "00000000-0000-0000-0000-00000000000a";
    const SECOND: &str = "00000000-0000-0000-0000-000000000002";

    #[test]
    fn hold_release_semantics() {
        let gate = Gate::new();
        let active = gate.admit().unwrap();
        assert_eq!(gate.hold(FIRST).unwrap_err().code, ErrorCode::Unavailable);
        let clone = active.clone();
        drop(active);
        assert_eq!(gate.status().0, 1);
        drop(clone);
        assert_eq!(gate.status(), (0, None));
        gate.hold(&FIRST.to_ascii_uppercase()).unwrap();
        gate.hold(FIRST).unwrap();
        assert_eq!(gate.status().1.as_deref(), Some(FIRST));
        assert_eq!(
            gate.hold(SECOND).unwrap_err().code,
            ErrorCode::FailedPrecondition
        );
        assert_eq!(gate.admit().err().unwrap().code, ErrorCode::Unavailable);
        assert_eq!(
            gate.release(SECOND).unwrap_err().code,
            ErrorCode::FailedPrecondition
        );
        gate.release(FIRST).unwrap();
        gate.release(FIRST).unwrap();
        gate.release(SECOND).unwrap();
        assert_eq!(
            gate.hold("not-a-uuid").unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        drop(gate.admit().unwrap());
        gate.stop();
        assert_eq!(gate.admit().err().unwrap().code, ErrorCode::Unavailable);
    }
}
