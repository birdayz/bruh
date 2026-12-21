use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use bruh_agents::{AgentTools, Caller};
use bruh_core::tool::{Async, Concurrency, Done, Tool, ToolCtx, ToolDef, ToolOut, ToolSet};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::SecretBroker;
use crate::vault::{ItemKind, ListFilter, VaultStatus};

/// `secrets.list`, `secrets.unlock`, and `secrets.revoke`: nested, script-only
/// operations registered per agent via [`bruh_agents::Agents::add_agent_tools`].
pub struct SecretTools {
    broker: Arc<SecretBroker>,
}

impl SecretTools {
    pub fn new(broker: Arc<SecretBroker>) -> Self {
        Self { broker }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    List,
    Unlock,
    Revoke,
}

const KINDS: [Kind; 3] = [Kind::List, Kind::Unlock, Kind::Revoke];

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::List => "secrets.list",
            Kind::Unlock => "secrets.unlock",
            Kind::Revoke => "secrets.revoke",
        }
    }
}

impl AgentTools for SecretTools {
    fn names(&self) -> Vec<String> {
        KINDS.iter().map(|k| k.name().to_string()).collect()
    }

    fn tools(&self, caller: Caller) -> ToolSet {
        self.broker.tools_for_agent(caller.name())
    }
}

pub(crate) fn build_tool_set(broker: SecretBroker, agent: String) -> ToolSet {
    let mut set = ToolSet::new();
    for kind in KINDS {
        let tool = SecretTool {
            broker: broker.clone(),
            agent: agent.clone(),
            kind,
        };
        let def = tool.definition();
        set.push(Arc::new(tool), def);
    }
    set
}

struct SecretTool {
    broker: SecretBroker,
    agent: String,
    kind: Kind,
}

impl SecretTool {
    fn definition(&self) -> ToolDef {
        let (description, parameters) = match self.kind {
            Kind::List => (
                "Discover available vault entries and mint session-scoped opaque field handles \
                 (`bruh_secret_<token>/<field>`). Metadata only; never returns secret values. \
                 Unlocked vaults are re-synced first when their last sync is older than 30 s, so                  entries the human just edited in the password manager show up; pass `refresh: true`                  to force that sync. Returns `{ items, locked, vaults }` (plus `diagnostics` when any                  vault reports non-fatal warnings, such as a failed sync; cached items are still listed then)."
                    .to_string(),
                json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Substring filter against name, folder, or hosts." },
                        "origin": { "type": "string", "description": "Origin URL or host to match against saved URIs." },
                        "vault": { "type": "string", "description": "Optional vault ID." },
                        "kind": { "type": "string", "enum": ["login", "card", "identity", "note", "other"] },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                        "refresh": { "type": "boolean", "description": "Re-sync unlocked vaults from the server before listing, regardless of the last sync's age." }
                    },
                    "additionalProperties": false
                }),
            ),
            Kind::Unlock => (
                "Prompt the human in the active frontend with a masked master-password input \
                 to unlock a locked vault. Credentials never enter script or LLM context."
                    .to_string(),
                json!({
                    "type": "object",
                    "properties": {
                        "vault": { "type": "string", "description": "Optional vault ID; omit to unlock locked interactive vaults." },
                        "reason": { "type": "string", "description": "Why unlocking the vault is needed." }
                    },
                    "required": ["reason"],
                    "additionalProperties": false
                }),
            ),
            Kind::Revoke => (
                "Revoke active target/origin-scoped secret approval leases early. Pass `ref` \
                 (a handle or lease ID) to revoke one item/lease, or omit to revoke all."
                    .to_string(),
                json!({
                    "type": "object",
                    "properties": {
                        "ref": { "type": "string", "description": "Optional handle (`bruh_secret_...`) or lease ID." }
                    },
                    "additionalProperties": false
                }),
            ),
        };
        ToolDef {
            name: self.kind.name().into(),
            description,
            parameters,
            asyncness: Async::Never,
            concurrency: Concurrency::Parallel,
            doc: None,
        }
    }

    async fn call(&self, args: Value) -> Result<Value, String> {
        if !matches!(self.kind, Kind::Revoke) && self.broker.contains_active_handle(&args) {
            return Err(
                "secret handles cannot be passed to `secrets.list` or `secrets.unlock`".into(),
            );
        }
        match self.kind {
            Kind::List => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    query: Option<String>,
                    origin: Option<String>,
                    vault: Option<String>,
                    kind: Option<ItemKind>,
                    limit: Option<usize>,
                    #[serde(default)]
                    refresh: bool,
                }
                let args: Args =
                    serde_json::from_value(args).map_err(|e| format!("bad arguments: {e}"))?;
                if let Some(limit) = args.limit
                    && (limit == 0 || limit > 200)
                {
                    return Err("limit must be between 1 and 200".into());
                }
                let filter = ListFilter {
                    query: args.query,
                    origin: args.origin,
                    kind: args.kind,
                    limit: args.limit,
                };
                let result = self
                    .broker
                    .list_with_refresh(args.vault.as_deref(), &filter, args.refresh)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            Kind::Unlock => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    vault: Option<String>,
                    reason: String,
                }
                let args: Args =
                    serde_json::from_value(args).map_err(|e| format!("bad arguments: {e}"))?;
                if args.reason.trim().is_empty() {
                    return Err("reason must not be empty".into());
                }
                if let Some(vault_id) = args.vault {
                    self.broker
                        .request_unlock(&self.agent, &vault_id, args.reason)
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut out = json!({ "status": "unlocked", "vault": vault_id });
                    if let Some(provider) = self.broker.hub().get(&vault_id)
                        && let Some(diag) = provider.diagnostic().await
                    {
                        out["diagnostics"] = json!({ vault_id: diag });
                    }
                    return Ok(out);
                }

                let statuses = self.broker.hub().status_all().await;
                let locked_interactive: Vec<String> = statuses
                    .iter()
                    .filter_map(|v| match &v.status {
                        VaultStatus::Locked {
                            can_unlock_interactive: true,
                            ..
                        } => Some(v.id.clone()),
                        _ => None,
                    })
                    .collect();

                if locked_interactive.is_empty() {
                    // Unlocking is idempotent: with every vault already open there
                    // is nothing to do, which is not an error.
                    let unlocked: Vec<String> = statuses
                        .iter()
                        .filter(|v| matches!(v.status, VaultStatus::Unlocked))
                        .map(|v| v.id.clone())
                        .collect();
                    if !unlocked.is_empty() {
                        return Ok(json!({ "status": "unlocked", "vaults": unlocked }));
                    }
                    return Err("no interactive locked vault exists".into());
                }

                let mut diagnostics = BTreeMap::new();
                for vault_id in &locked_interactive {
                    self.broker
                        .request_unlock(&self.agent, vault_id, &args.reason)
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(provider) = self.broker.hub().get(vault_id)
                        && let Some(diag) = provider.diagnostic().await
                    {
                        diagnostics.insert(vault_id.clone(), diag);
                    }
                }

                let mut out = json!({
                    "status": "unlocked",
                    "vault": locked_interactive[0],
                });
                if !diagnostics.is_empty() {
                    out["diagnostics"] = json!(diagnostics);
                }
                Ok(out)
            }
            Kind::Revoke => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(rename = "ref")]
                    reference: Option<String>,
                }
                let args: Args =
                    serde_json::from_value(args).map_err(|e| format!("bad arguments: {e}"))?;
                let revoked = self.broker.revoke_by_ref(args.reference.as_deref());
                Ok(json!({ "revoked": revoked }))
            }
        }
    }
}

#[async_trait]
impl Tool for SecretTool {
    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self {
            broker: self.broker.clone(),
            agent: agent.to_string(),
            kind: self.kind,
        }))
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({ "type": "object" }))
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOut {
        match self.call(args).await {
            Ok(value) => ToolOut::Done(Done::json(value)),
            Err(error) => ToolOut::err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::MemoryVault;
    use crate::{ApprovalDecision, SecretRequestKind, SecretTarget, VaultHub};
    use bruh_core::tool::{Exposure, Registry};
    use zeroize::Zeroizing;

    fn make_ctx() -> ToolCtx {
        ToolCtx { cwd: "/tmp".into() }
    }

    #[tokio::test]
    async fn secrets_list_unlock_and_revoke_tools() {
        let vault = Arc::new(MemoryVault::locked("bw", "master123"));
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            "pw_secret_val",
            None,
        );
        let hub = Arc::new(VaultHub::new());
        hub.register(vault);
        let broker = Arc::new(SecretBroker::new(hub));

        let registry = Registry::new();
        broker.register_nested(&registry, "root").unwrap();
        let snap = registry.snapshot();
        assert_eq!(snap.exposure("secrets.list"), Some(Exposure::Nested));
        assert_eq!(snap.exposure("secrets.unlock"), Some(Exposure::Nested));
        assert_eq!(snap.exposure("secrets.revoke"), Some(Exposure::Nested));

        let list_tool = snap.get("secrets.list").unwrap();
        let unlock_tool = snap.get("secrets.unlock").unwrap();
        let revoke_tool = snap.get("secrets.revoke").unwrap();
        let ctx = make_ctx();

        // While locked, secrets.list reports locked: true cleanly.
        let ToolOut::Done(done) = list_tool.run(json!({}), &ctx).await else {
            panic!("expected immediate");
        };
        assert!(!done.is_error);
        let val = done.code_value(true).unwrap();
        assert_eq!(val["locked"], true);
        assert_eq!(val["items"].as_array().unwrap().len(), 0);

        // secrets.unlock prompts and waits for unlock_vault.
        let mut rx = broker.subscribe();
        let unlock_fut = unlock_tool.run(json!({ "reason": "sign in to GitHub" }), &ctx);
        let ui_fut = async {
            loop {
                let pending = broker.pending_requests();
                if let Some(req) = pending.first() {
                    assert!(matches!(req.request, SecretRequestKind::Unlock(_)));
                    broker
                        .unlock_vault("bw", Some(Zeroizing::new("master123".into())))
                        .await
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };
        let (unlock_out, ()) = tokio::join!(unlock_fut, ui_fut);
        let ToolOut::Done(unlock_done) = unlock_out else {
            panic!("expected immediate");
        };
        assert!(!unlock_done.is_error, "{}", unlock_done.text);
        assert_eq!(
            unlock_done.code_value(true).unwrap(),
            json!({ "status": "unlocked", "vault": "bw" })
        );

        // Calling secrets.unlock again without a vault is a no-op once every vault is open.
        let ToolOut::Done(again) = unlock_tool.run(json!({ "reason": "again" }), &ctx).await else {
            panic!("expected immediate");
        };
        assert!(!again.is_error, "{}", again.text);
        assert_eq!(
            again.code_value(true).unwrap(),
            json!({ "status": "unlocked", "vaults": ["bw"] })
        );

        // Now secrets.list returns minted handles.
        let ToolOut::Done(list_done) = list_tool
            .run(json!({ "origin": "https://github.com" }), &ctx)
            .await
        else {
            panic!("expected immediate");
        };
        assert!(!list_done.is_error);
        let listed = list_done.code_value(true).unwrap();
        assert_eq!(listed["locked"], false);
        let pw_ref = listed["items"][0]["fields"]["password"]
            .as_str()
            .unwrap()
            .to_string();

        // Grant a lease, then revoke via secrets.revoke.
        let b2 = broker.clone();
        let pw_clone = pw_ref.clone();
        let auth_task = tokio::spawn(async move {
            b2.authorize_and_resolve(
                "root",
                SecretTarget::Tool {
                    name: "bash".into(),
                    summary: "curl".into(),
                },
                &[pw_clone],
            )
            .await
        });
        let req_id = loop {
            if let Some(req) = broker.pending_requests().first() {
                break req.id.clone();
            }
            rx.changed().await.unwrap();
        };
        broker
            .resolve_request(&req_id, ApprovalDecision::ApproveLease { ttl_secs: None })
            .unwrap();
        let _ = auth_task.await.unwrap().unwrap();
        assert_eq!(broker.state().await.active_leases.len(), 1);

        let ToolOut::Done(rev_done) = revoke_tool.run(json!({ "ref": pw_ref }), &ctx).await else {
            panic!("expected immediate");
        };
        assert!(!rev_done.is_error);
        assert_eq!(rev_done.code_value(true).unwrap(), json!({ "revoked": 1 }));
        assert!(broker.state().await.active_leases.is_empty());
    }
}
