use std::sync::{Arc, Mutex, OnceLock};

use bruh_core::provider::{Request, Turn};
use reqwest::header::{HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};

use crate::{Auth, Codex, auth, gateway};

pub(crate) const HEADER: &str = "x-codex-turn-state";

#[derive(PartialEq, Eq)]
struct Owner {
    instance: String,
    conversation: String,
    account: String,
    bearer: auth::Fingerprint,
    gateway_key: Option<[u8; 32]>,
}

#[derive(Default)]
struct Slot(Mutex<Option<(Owner, Arc<OnceLock<String>>)>>);

pub(crate) fn for_auth(
    codex: &Codex,
    req: &Request<'_>,
    auth: &Auth,
    extra: &gateway::ExtraHeaders,
) -> Option<Arc<OnceLock<String>>> {
    Turn::with_current(|turn| {
        let slot = turn.state::<Slot>();
        let owner = Owner {
            instance: codex.session_id.clone(),
            conversation: req.conversation_id.unwrap_or(&codex.session_id).into(),
            account: auth.account_id.clone(),
            bearer: auth::fingerprint(&auth.access_token),
            gateway_key: extra
                .key
                .as_ref()
                .map(|value| Sha256::digest(value.as_bytes()).into()),
        };
        let mut entry = slot.0.lock().unwrap();
        if let Some((old, state)) = entry.as_ref()
            && old == &owner
        {
            return Arc::clone(state);
        }
        let state = Arc::new(OnceLock::new());
        *entry = Some((owner, Arc::clone(&state)));
        state
    })
}

pub(crate) fn request_header(state: Option<&Arc<OnceLock<String>>>) -> Option<HeaderValue> {
    let mut header = HeaderValue::from_str(state?.get()?).ok()?;
    header.set_sensitive(true);
    Some(header)
}

pub(crate) fn capture(state: Option<&Arc<OnceLock<String>>>, headers: &HeaderMap) {
    if let Some(state) = state
        && let Some(value) = headers.get(HEADER).and_then(|value| value.to_str().ok())
        && !value.is_empty()
    {
        let _ = state.set(value.to_owned());
    }
}
