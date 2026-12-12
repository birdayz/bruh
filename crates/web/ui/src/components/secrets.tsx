import { useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  KeyRound,
  LoaderCircle,
  Lock,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
  Unlock,
} from "lucide-react";
import {
  SecretDecision,
  SecretOriginMatch,
  VaultState,
  type SecretApprovalInfo,
  type SecretApprovalItemInfo,
  type SecretRequestInfo,
  type SecretState,
  type SecretTargetInfo,
  type VaultUnlockInfo,
} from "@/gen/bruh/web/v1/web_pb";
import { client, errorMessage } from "@/lib/rpc";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

const FIVE_MINUTES_SECS = 300n;

function formatTarget(target?: SecretTargetInfo): string {
  switch (target?.kind.case) {
    case "browser":
      return `Browser · ${target.kind.value.origin}`;
    case "tool":
      return target.kind.value.summary
        ? `Tool · ${target.kind.value.name} (${target.kind.value.summary})`
        : `Tool · ${target.kind.value.name}`;
    case "elicitation":
      return target.kind.value.message
        ? `MCP · ${target.kind.value.server} (${target.kind.value.message})`
        : `MCP · ${target.kind.value.server}`;
    default:
      return "Unknown target";
  }
}

function originMatchView(match: SecretOriginMatch): {
  label: string;
  tone: "ok" | "warn" | "danger";
} {
  switch (match) {
    case SecretOriginMatch.MATCHES:
      return { label: "✓ Matches saved host", tone: "ok" };
    case SecretOriginMatch.MISMATCH:
      return { label: "⚠ Origin mismatch", tone: "danger" };
    case SecretOriginMatch.NO_SAVED_URIS:
      return { label: "⚠ Item has no saved URIs", tone: "warn" };
    case SecretOriginMatch.INSECURE_HTTP:
      return { label: "⚠ Insecure HTTP", tone: "danger" };
    case SecretOriginMatch.EXTERNAL_TOOL:
      return { label: "⚠ External tool receives plaintext", tone: "warn" };
    default:
      return { label: "Verify target", tone: "warn" };
  }
}

function ApprovalItem({ item }: { item: SecretApprovalItemInfo }) {
  const match = originMatchView(item.originMatch);
  return (
    <div className="secret-item">
      <div className="secret-item-header">
        <div className="secret-item-title">
          <strong>{item.itemName}</strong>
          <span className="secret-meta-pill">{item.vault}</span>
          {item.folder && <span className="secret-meta-pill">{item.folder}</span>}
        </div>
        <span className={`secret-match-badge tone-${match.tone}`}>{match.label}</span>
      </div>
      <div className="secret-item-details">
        {item.username && (
          <div>
            <span className="secret-detail-label">Account:</span>{" "}
            <code>{item.username}</code>
          </div>
        )}
        {item.fields.length > 0 && (
          <div>
            <span className="secret-detail-label">Fields:</span>{" "}
            <code>{item.fields.join(", ")}</code>
          </div>
        )}
      </div>
      {item.warnings.length > 0 && (
        <ul className="secret-warnings" aria-label="Security warnings">
          {item.warnings.map((warning, i) => (
            <li key={i}>
              <AlertTriangle size={12} aria-hidden="true" />
              <span>{warning}</span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function ApprovalPromptCard({
  conversationId,
  request,
  approval,
  connected,
}: {
  conversationId: string;
  request: SecretRequestInfo;
  approval: SecretApprovalInfo;
  connected: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const agentName = approval.agent || "root";

  const decide = async (decision: SecretDecision, ttlSecs?: bigint) => {
    if (busy || !connected) return;
    setBusy(true);
    setError(null);
    try {
      await client.resolveSecretRequest({
        conversationId,
        requestId: request.id,
        decision,
        ...(ttlSecs !== undefined ? { ttlSecs } : {}),
        denyReason: "",
      });
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section
      className="secret-prompt-card"
      role="region"
      aria-label={`Secret approval request for ${agentName}`}
    >
      <div className="secret-prompt-header">
        <div className="secret-prompt-title">
          <ShieldAlert size={16} aria-hidden="true" />
          <span>Secret approval requested</span>
          <span className="secret-agent-badge">{agentName}</span>
        </div>
        <span className="secret-target">{formatTarget(approval.target)}</span>
      </div>
      <div className="secret-items-list">
        {approval.items.map((item, i) => (
          <ApprovalItem key={`${item.vault}:${item.itemId}:${i}`} item={item} />
        ))}
      </div>
      {error && (
        <p className="secret-inline-error" role="alert">
          {error}
        </p>
      )}
      <div className="secret-prompt-actions">
        <button
          type="button"
          className="secret-btn-primary"
          disabled={busy || !connected}
          onClick={() => void decide(SecretDecision.APPROVE_ONCE)}
        >
          {busy ? <LoaderCircle size={13} className="animate-spin" /> : <CheckCircle2 size={13} />}
          Approve once
        </button>
        <button
          type="button"
          className="secret-btn-secondary"
          disabled={busy || !connected}
          onClick={() => void decide(SecretDecision.APPROVE_LEASE, FIVE_MINUTES_SECS)}
        >
          Approve 5m
        </button>
        <button
          type="button"
          className="secret-btn-danger"
          disabled={busy || !connected}
          onClick={() => void decide(SecretDecision.DENY)}
        >
          Deny
        </button>
      </div>
    </section>
  );
}

function UnlockPromptCard({
  conversationId,
  request,
  unlock,
  connected,
}: {
  conversationId: string;
  request: SecretRequestInfo;
  unlock: VaultUnlockInfo;
  connected: boolean;
}) {
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const agentName = unlock.agent || "root";
  const inputId = `secret-unlock-${request.id}`;

  const submitUnlock = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busy || !connected) return;
    const submitted = password;
    setPassword("");
    setBusy(true);
    setError(null);
    try {
      await client.unlockVault({
        conversationId,
        vault: unlock.vault,
        password: submitted,
      });
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  const cancelUnlock = async () => {
    if (busy || !connected) return;
    setPassword("");
    setBusy(true);
    setError(null);
    try {
      await client.resolveSecretRequest({
        conversationId,
        requestId: request.id,
        decision: SecretDecision.DENY,
        denyReason: "cancelled",
      });
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section
      className="secret-prompt-card"
      role="region"
      aria-label={`Unlock vault ${unlock.vault}`}
    >
      <div className="secret-prompt-header">
        <div className="secret-prompt-title">
          <KeyRound size={16} aria-hidden="true" />
          <span>
            Unlock vault <strong>{unlock.vault}</strong>
          </span>
          <span className="secret-agent-badge">{agentName}</span>
        </div>
      </div>
      {unlock.reason && <p className="secret-unlock-reason">{unlock.reason}</p>}
      <form className="secret-unlock-form" onSubmit={(e) => void submitUnlock(e)}>
        <label htmlFor={inputId} className="sr-only">
          Master password for {unlock.vault}
        </label>
        <input
          id={inputId}
          type="password"
          autoComplete="off"
          className="secret-password-input"
          placeholder="Master password (leave blank for pinentry)"
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          disabled={busy || !connected}
        />
        <div className="secret-prompt-actions">
          <button
            type="submit"
            className="secret-btn-primary"
            disabled={busy || !connected}
          >
            {busy ? <LoaderCircle size={13} className="animate-spin" /> : <Unlock size={13} />}
            Unlock
          </button>
          <button
            type="button"
            className="secret-btn-secondary"
            disabled={busy || !connected}
            onClick={() => void cancelUnlock()}
          >
            Cancel
          </button>
        </div>
      </form>
      {error && (
        <p className="secret-inline-error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
}

export function SecretPrompts({
  conversationId,
  secrets,
  connected,
}: {
  conversationId: string;
  secrets: SecretState;
  connected: boolean;
}) {
  if (!secrets.pendingRequests.length) return null;
  return (
    <div className="secret-prompts" aria-live="polite">
      {secrets.pendingRequests.map((req) => {
        if (req.kind.case === "approval") {
          return (
            <ApprovalPromptCard
              key={req.id}
              conversationId={conversationId}
              request={req}
              approval={req.kind.value}
              connected={connected}
            />
          );
        }
        if (req.kind.case === "unlock") {
          return (
            <UnlockPromptCard
              key={req.id}
              conversationId={conversationId}
              request={req}
              unlock={req.kind.value}
              connected={connected}
            />
          );
        }
        return null;
      })}
    </div>
  );
}

export function SecretsDialog({
  open,
  onOpenChange,
  conversationId,
  secrets,
  connected,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  conversationId: string;
  secrets: SecretState;
  connected: boolean;
}) {
  const [passwords, setPasswords] = useState<Record<string, string>>({});
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const run = async (key: string, fn: () => Promise<unknown>) => {
    if (busyKey || !connected) return;
    setBusyKey(key);
    setError(null);
    try {
      await fn();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusyKey(null);
    }
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          setPasswords({});
          setError(null);
        }
        onOpenChange(next);
      }}
    >
      <DialogContent className="secrets-dialog">
        <DialogHeader>
          <DialogTitle>Vaults &amp; Secret Leases</DialogTitle>
          <DialogDescription>
            Unlock or lock vaults on your host, and review or revoke active
            approval leases for this conversation.
          </DialogDescription>
        </DialogHeader>
        {error && (
          <p className="secret-inline-error" role="alert">
            {error}
          </p>
        )}
        <div className="secrets-dialog-section">
          <h4>Vaults</h4>
          {!secrets.vaults.length ? (
            <p className="secret-empty-note">No vaults configured.</p>
          ) : (
            <div className="secrets-dialog-list">
              {secrets.vaults.map((vault) => (
                <div key={vault.id} className="secrets-dialog-row">
                  <div className="secrets-row-info">
                    <div className="secrets-row-title">
                      <strong>{vault.id}</strong>
                      <span className="secret-meta-pill">{vault.kind}</span>
                      <span
                        className={`secret-match-badge ${
                          vault.state === VaultState.UNLOCKED
                            ? "tone-ok"
                            : vault.state === VaultState.LOCKED
                              ? "tone-warn"
                              : "tone-danger"
                        }`}
                      >
                        {vault.state === VaultState.UNLOCKED
                          ? "Unlocked"
                          : vault.state === VaultState.LOCKED
                            ? "Locked"
                            : "Unavailable"}
                      </span>
                    </div>
                    {vault.reason && (
                      <div className="secrets-row-sub">{vault.reason}</div>
                    )}
                  </div>
                  <div className="secrets-row-actions">
                    {vault.state === VaultState.UNLOCKED && (
                      <>
                        <button
                          type="button"
                          className="secret-btn-secondary"
                          disabled={!!busyKey || !connected}
                          onClick={() =>
                            void run(`sync:${vault.id}`, () =>
                              client.syncVault({ conversationId, vault: vault.id }),
                            )
                          }
                        >
                          <RefreshCw size={12} />
                          Sync
                        </button>
                        <button
                          type="button"
                          className="secret-btn-secondary"
                          disabled={!!busyKey || !connected}
                          onClick={() =>
                            void run(`lock:${vault.id}`, () =>
                              client.lockVault({ conversationId, vault: vault.id }),
                            )
                          }
                        >
                          <Lock size={12} />
                          Lock
                        </button>
                      </>
                    )}
                    {vault.state === VaultState.LOCKED && vault.canUnlockInteractive && (
                      <form
                        className="secrets-inline-unlock"
                        onSubmit={(e) => {
                          e.preventDefault();
                          const pw = passwords[vault.id] ?? "";
                          setPasswords((prev) => ({ ...prev, [vault.id]: "" }));
                          void run(`unlock:${vault.id}`, () =>
                            client.unlockVault({
                              conversationId,
                              vault: vault.id,
                              password: pw,
                            }),
                          );
                        }}
                      >
                        <input
                          type="password"
                          autoComplete="off"
                          aria-label={`Password for ${vault.id}`}
                          className="secret-password-input"
                          placeholder="Password"
                          value={passwords[vault.id] ?? ""}
                          onChange={(e) =>
                            setPasswords((prev) => ({
                              ...prev,
                              [vault.id]: e.target.value,
                            }))
                          }
                          disabled={!!busyKey || !connected}
                        />
                        <button
                          type="submit"
                          className="secret-btn-primary"
                          disabled={!!busyKey || !connected}
                        >
                          <Unlock size={12} />
                          Unlock
                        </button>
                      </form>
                    )}
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
        <div className="secrets-dialog-section">
          <div className="secrets-section-header">
            <h4>Active leases</h4>
            {secrets.activeLeases.length > 0 && (
              <button
                type="button"
                className="secret-btn-danger"
                disabled={!!busyKey || !connected}
                onClick={() =>
                  void run("revoke-all", () =>
                    client.revokeSecretLease({ conversationId, leaseId: "" }),
                  )
                }
              >
                Revoke all
              </button>
            )}
          </div>
          {!secrets.activeLeases.length ? (
            <p className="secret-empty-note">No active secret leases.</p>
          ) : (
            <div className="secrets-dialog-list">
              {secrets.activeLeases.map((lease) => (
                <div key={lease.id} className="secrets-dialog-row">
                  <div className="secrets-row-info">
                    <div className="secrets-row-title">
                      <strong>{lease.itemName}</strong>
                      <span className="secret-meta-pill">{lease.agent || "root"}</span>
                      <span className="secret-meta-pill">{lease.vault}</span>
                    </div>
                    <div className="secrets-row-sub">
                      {lease.targetLabel} · fields:{" "}
                      <code>{lease.fields.join(", ")}</code> · {String(lease.expiresInSecs)}s
                      left
                    </div>
                  </div>
                  <div className="secrets-row-actions">
                    <button
                      type="button"
                      className="secret-btn-danger"
                      disabled={!!busyKey || !connected}
                      onClick={() =>
                        void run(`revoke:${lease.id}`, () =>
                          client.revokeSecretLease({
                            conversationId,
                            leaseId: lease.id,
                          }),
                        )
                      }
                    >
                      Revoke
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      </DialogContent>
    </Dialog>
  );
}

export function SecretsPill({
  secrets,
  onClick,
}: {
  secrets: SecretState;
  onClick: () => void;
}) {
  const hasAny =
    secrets.vaults.length > 0 ||
    secrets.activeLeases.length > 0 ||
    secrets.pendingRequests.length > 0;
  if (!hasAny) return null;
  const pending = secrets.pendingRequests.length;
  const leases = secrets.activeLeases.length;
  const count = pending || leases;
  const detail =
    pending > 0
      ? `${pending} pending secret request${pending === 1 ? "" : "s"}`
      : leases > 0
        ? `${leases} active secret lease${leases === 1 ? "" : "s"}`
        : null;
  return (
    <button
      type="button"
      className={`fork-button secrets-pill ${pending > 0 ? "has-pending" : ""}`}
      aria-label={detail ? `Secrets: ${detail}` : "Secrets: vaults and leases"}
      title={detail ?? "Vaults and secret leases"}
      onClick={onClick}
    >
      {pending > 0 ? <ShieldAlert size={15} /> : <ShieldCheck size={15} />}
      <span className="pill-text">
        <span className="pill-label">Secrets</span>
        {count > 0 && (
          <>
            <span className="pill-sep"> · </span>
            <span className="pill-count">{count}</span>
          </>
        )}
      </span>
    </button>
  );
}
