//! Bounded document-data activity, observed without wrapping page APIs.
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::Value;

#[derive(Default)]
pub(crate) struct Activity {
    contexts: HashMap<String, Context>,
}

#[derive(Default)]
struct Context {
    pending: HashSet<String>,
    changed: Option<Instant>,
}

impl Activity {
    pub(crate) fn observe(&mut self, event: &Value) {
        let params = &event["params"];
        let Some(context) = params["context"].as_str() else {
            return;
        };
        match event["method"].as_str() {
            Some("browsingContext.navigationStarted" | "browsingContext.contextDestroyed") => {
                // Requests from the replaced document must not hold its successor open.
                self.contexts.remove(context);
            }
            Some("network.beforeRequestSent") => {
                if !matches!(
                    params["request"]["initiatorType"].as_str(),
                    Some("fetch" | "xmlhttprequest")
                ) {
                    return;
                }
                let Some(request) = params["request"]["request"].as_str() else {
                    return;
                };
                let state = self.contexts.entry(context.to_string()).or_default();
                // Bound page-controlled state even if terminal events never arrive.
                if state.pending.len() < 4096 {
                    state.pending.insert(request.to_string());
                    state.changed = Some(Instant::now());
                }
            }
            Some("network.responseCompleted" | "network.fetchError") => {
                let Some(request) = params["request"]["request"].as_str() else {
                    return;
                };
                if let Some(state) = self.contexts.get_mut(context)
                    && state.pending.remove(request)
                {
                    state.changed = Some(Instant::now());
                }
            }
            _ => {}
        }
    }

    pub(crate) fn busy(&self, context: &str, quiet: Duration) -> bool {
        self.contexts.get(context).is_some_and(|state| {
            !state.pending.is_empty() || state.changed.is_some_and(|at| at.elapsed() < quiet)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(method: &str, context: &str, request: &str, kind: &str) -> Value {
        json!({"method": method, "params": {"context": context,
            "request": {"request": request, "initiatorType": kind}}})
    }

    #[test]
    fn data_requests_are_context_scoped_and_terminal_events_release_them() {
        let mut activity = Activity::default();
        for kind in ["img", "css", "beacon", "script", "other"] {
            activity.observe(&event("network.beforeRequestSent", "tab", kind, kind));
        }
        assert!(!activity.busy("tab", Duration::ZERO));
        activity.observe(&event(
            "network.beforeRequestSent",
            "tab",
            "one",
            "xmlhttprequest",
        ));
        activity.observe(&event("network.beforeRequestSent", "tab", "two", "fetch"));
        assert!(activity.busy("tab", Duration::ZERO));
        assert!(!activity.busy("other", Duration::ZERO));
        activity.observe(&event("network.responseCompleted", "tab", "one", ""));
        assert!(activity.busy("tab", Duration::ZERO));
        activity.observe(&event("network.fetchError", "tab", "two", ""));
        assert!(!activity.busy("tab", Duration::ZERO));
        assert!(activity.busy("tab", Duration::from_secs(1)));
    }

    #[test]
    fn redirects_reuse_request_ids_and_document_replacement_discards_old_work() {
        let mut activity = Activity::default();
        for _ in 0..2 {
            activity.observe(&event(
                "network.beforeRequestSent",
                "tab",
                "redirect",
                "fetch",
            ));
        }
        activity.observe(&event("network.responseCompleted", "tab", "redirect", ""));
        assert!(!activity.busy("tab", Duration::ZERO));
        activity.observe(&event("network.beforeRequestSent", "tab", "old", "fetch"));
        activity.observe(&event("browsingContext.navigationStarted", "tab", "", ""));
        assert!(!activity.busy("tab", Duration::from_secs(1)));
        activity.observe(&event("network.beforeRequestSent", "tab", "new", "fetch"));
        activity.observe(&event("network.fetchError", "tab", "old", ""));
        assert!(activity.busy("tab", Duration::ZERO));
        activity.observe(&event("browsingContext.contextDestroyed", "tab", "", ""));
        assert!(!activity.busy("tab", Duration::ZERO));
    }
}
