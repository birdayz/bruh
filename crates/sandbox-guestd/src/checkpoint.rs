//! Cross-controller admission fence. It never expires while capture may be in flight.
//! The read-only identity projection changes on clone restore, unlike guest memory.
#[cfg(test)]
#[path = "checkpoint_tests.rs"]
mod tests;
use super::{Access, authorized};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::AsyncReadExt,
    sync::{Mutex, MutexGuard, OwnedSemaphorePermit, Semaphore},
};

pub(super) struct Gate {
    identity: Option<PathBuf>,
    held: Mutex<Option<Hold>>,
}
struct Hold {
    id: String,
    uid: String,
    _permit: OwnedSemaphorePermit,
}
impl Gate {
    pub(super) fn new(identity: Option<PathBuf>) -> Self {
        Self {
            identity,
            held: Mutex::new(None),
        }
    }
    async fn lock(
        &self,
        headers: &HeaderMap,
        calls: &crate::guest::Gate,
        required: bool,
    ) -> Result<(MutexGuard<'_, Option<Hold>>, String), StatusCode> {
        let mut held = self.held.lock().await;
        let uid = match &self.identity {
            Some(path) => {
                let read = async {
                    let mut bytes = Vec::new();
                    tokio::fs::File::open(path)
                        .await?
                        .take(129)
                        .read_to_end(&mut bytes)
                        .await?;
                    Ok::<_, std::io::Error>(bytes)
                };
                let bytes = tokio::time::timeout(std::time::Duration::from_secs(2), read)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                if bytes.is_empty() || bytes.len() > 128 || !bytes.iter().all(u8::is_ascii_graphic)
                {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                String::from_utf8(bytes).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            }
            None if required => return Err(StatusCode::NOT_IMPLEMENTED),
            None => String::new(),
        };
        if let Some(hold) = held.as_ref()
            && hold.uid != uid
        {
            // The restored clone has no inherited execution sessions: the source
            // acquired every permit before capture. Drop only its inherited fence.
            let _ = calls.release(&hold.id);
            *held = None;
        }
        match headers.get("bruh-actor-uid").and_then(|h| h.to_str().ok()) {
            Some(expected) if expected != uid => return Err(StatusCode::PRECONDITION_FAILED),
            None if required => return Err(StatusCode::BAD_REQUEST),
            _ => {}
        }
        Ok((held, uid))
    }
    pub(super) async fn idle(
        &self,
        headers: &HeaderMap,
        capacity: &Semaphore,
        calls: &crate::guest::Gate,
    ) -> StatusCode {
        match self.lock(headers, calls, false).await {
            Ok((_held, _)) if capacity.available_permits() == 16 && calls.status().0 == 0 => {
                StatusCode::NO_CONTENT
            }
            Ok(_) => StatusCode::CONFLICT,
            Err(status) => status,
        }
    }
    pub(super) async fn admit(
        &self,
        headers: &HeaderMap,
        capacity: &Arc<Semaphore>,
        calls: &crate::guest::Gate,
    ) -> Result<OwnedSemaphorePermit, StatusCode> {
        let (held, _) = self.lock(headers, calls, false).await?;
        if held.is_some() {
            return Err(StatusCode::LOCKED);
        }
        capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)
    }
}
fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
pub(super) async fn acquire(
    State(access): State<Access>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> StatusCode {
    if !authorized(&headers, &access.token) {
        return StatusCode::UNAUTHORIZED;
    }
    if !valid_id(&id) {
        return StatusCode::BAD_REQUEST;
    }
    let (mut held, uid) = match access.checkpoint.lock(&headers, &access.calls, true).await {
        Ok(value) => value,
        Err(status) => return status,
    };
    if let Some(hold) = held.as_ref() {
        return if hold.id == id {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::LOCKED
        };
    }
    let Ok(permit) = access.capacity.clone().try_acquire_many_owned(16) else {
        return StatusCode::CONFLICT;
    };
    // No session is open; calls of closed sessions may still be cleaning up.
    if access.calls.hold(&id).is_err() {
        return StatusCode::CONFLICT;
    }
    *held = Some(Hold {
        id,
        uid,
        _permit: permit,
    });
    StatusCode::NO_CONTENT
}
pub(super) async fn release(
    State(access): State<Access>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> StatusCode {
    if !authorized(&headers, &access.token) {
        return StatusCode::UNAUTHORIZED;
    }
    if !valid_id(&id) {
        return StatusCode::BAD_REQUEST;
    }
    let (mut held, _) = match access.checkpoint.lock(&headers, &access.calls, true).await {
        Ok(value) => value,
        Err(status) => return status,
    };
    match held.as_ref() {
        Some(hold) if hold.id != id => return StatusCode::CONFLICT,
        Some(hold) => {
            let _ = access.calls.release(&hold.id);
        }
        None => {}
    }
    *held = None;
    StatusCode::NO_CONTENT
}
pub(super) async fn status(State(access): State<Access>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &access.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match access.checkpoint.lock(&headers, &access.calls, true).await {
        Ok((held, _)) => match held.as_ref() {
            Some(hold) => (StatusCode::OK, hold.id.clone()).into_response(),
            None => StatusCode::NO_CONTENT.into_response(),
        },
        Err(status) => status.into_response(),
    }
}
