import { memo, useEffect, useState } from "react";
import { Plus, RefreshCw, Settings2 } from "lucide-react";
import {
  McpServerState,
  QuotaErrorKind,
  QuotaSourceSeverity_Known,
  QuotaStatus,
  type McpServer,
  type McpSettings,
  type Provider,
  type QuotaMeter,
} from "@/gen/bruh/web/v1/web_pb";
import { client } from "@/lib/rpc";
import { useProviderQuota } from "@/lib/provider-quota";
import { providerKey, providerLabel, sameProvider, type ProviderId } from "@/lib/provider";
import { ProviderSignIn } from "./provider-sign-in";
import { McpServerDialog, McpSettingsDialog, NewMcpServerDialog } from "./mcp-manager";
import "./home-status.css";

type SetupProps = {
  onSetUp?: () => void;
  setupRevision?: number;
  onDefaultUnavailable?: (unavailable: boolean) => void;
};

/**
 * The home page's overview: every configured provider with how much of its
 * subscription is left, and the host's MCP servers. Showing the home page is
 * the human demand that reads quota, once; Refresh reads again.
 *
 * Both lists can be long, so the sections sit side by side only while they are
 * short; `data-size="many"` makes them stack, and each list then flows in two
 * columns (see home-status.css).
 */
export const HomeStatus = memo(function HomeStatus({ mcp, mcpSettings, ...setup }: SetupProps & {
  mcp: McpServer[] | null;
  /** What every MCP server shares; absent where the host does not say. */
  mcpSettings?: McpSettings;
}) {
  return (
    <div className="home-status">
      <Providers {...setup} />
      <McpServers servers={mcp} settings={mcpSettings} />
    </div>
  );
});

/** A ready provider with usage is about three rows tall, an unavailable one a single row. */
const MANY_ROWS = 21;
const MANY_SERVERS = 16;

function Providers({ onSetUp, setupRevision, onDefaultUnavailable }: SetupProps) {
  const [providers, setProviders] = useState<Provider[] | null>(null);
  const [failed, setFailed] = useState(false);
  const [refresh, setRefresh] = useState(0);
  const [providerRevision, setProviderRevision] = useState(0);
  useEffect(() => {
    const abort = new AbortController();
    client
      .listProviders({}, { signal: abort.signal })
      .then((response) => {
        if (!abort.signal.aborted) {
          setProviders(response?.providers ?? []);
          onDefaultUnavailable?.(!!response?.defaultProvider && !response.providers.some((p) =>
            sameProvider(p.id, response.defaultProvider) && p.available));
          setFailed(false);
        }
      })
      .catch(() => {
        if (!abort.signal.aborted) setFailed(true);
      });
    return () => abort.abort();
  }, [providerRevision, setupRevision, onDefaultUnavailable]);
  // Usage first: unavailable providers follow as single rows, each group in the
  // order the server lists it, so they never push readings down.
  const ready = providers?.filter((p) => p.available) ?? [];
  const unavailable = providers?.filter((p) => !p.available) ?? [];
  const many = ready.length * 3 + unavailable.length >= MANY_ROWS;
  const row = (p: Provider) => {
    const id: ProviderId = { type: p.id?.type ?? "", name: p.id?.name ?? "" };
    return p.available ? (
      <ProviderRow key={providerKey(id)} id={id} provider={p} refresh={refresh} />
    ) : (
      <UnavailableRow key={providerKey(id)} id={id} provider={p}
        onSignIn={() => setProviderRevision((n) => n + 1)} />
    );
  };
  return (
    <section className="status-panel" aria-label="Providers" data-size={many ? "many" : undefined}>
      <header>
        <h2 className="home-heading">
          Providers {providers?.length ? <span>{ready.length}/{providers.length} ready</span> : null}
        </h2>
        <span className="status-actions">
          <button
            className="status-refresh"
            onClick={() => setRefresh((n) => n + 1)}
            disabled={!ready.length}
            title="Read usage again"
          >
            <RefreshCw size={13} strokeWidth={1.9} aria-hidden="true" />
            Refresh usage
          </button>
          {onSetUp && (
            <button className="status-refresh" onClick={onSetUp}>
              <Plus size={13} strokeWidth={1.9} aria-hidden="true" />
              Set up
            </button>
          )}
        </span>
      </header>
      <div className="status-card">
        {failed ? (
          <p className="status-empty">Could not list providers.</p>
        ) : !providers ? (
          <p className="status-empty">Loading…</p>
        ) : !providers.length ? (
          <p className="status-empty">No providers configured.</p>
        ) : (
          <ul className="status-list provider-list">{[...ready, ...unavailable].map(row)}</ul>
        )}
      </div>
    </section>
  );
}

/** One word and a dot for what a provider or server is doing. Only trouble is coloured. */
function StatusState({ state, children }: { state: string; children: React.ReactNode }) {
  return (
    <span className="status-state" data-state={state}>
      <i className="status-dot" aria-hidden="true" />
      {children}
    </span>
  );
}

function DefaultModel({ model }: { model: string }) {
  return model ? <code title={`Default model: ${model}`}>{model}</code> : null;
}

function UnavailableRow({ id, provider, onSignIn }: {
  id: ProviderId; provider: Provider; onSignIn: () => void;
}) {
  const label = providerLabel(id);
  return (
    <li className="status-row provider-row" data-state="off">
      <div className="status-row-head">
        <strong title={label}>{label}</strong>
        <DefaultModel model={provider.defaultModel} />
        <StatusState state="off">Unavailable</StatusState>
      </div>
      {provider.interactiveLogin && (
        <ProviderSignIn id={id} notice={provider.loginNotice} onComplete={onSignIn} />
      )}
    </li>
  );
}

function ProviderRow({ id, provider, refresh }: { id: ProviderId; provider: Provider; refresh: number }) {
  const view = useProviderQuota(id, provider.available, refresh);
  const report = view.report;
  const meters = report?.snapshot?.meters.filter((m) => !m.disabled) ?? [];
  const failed = report?.status === QuotaStatus.FAILED || report?.status === QuotaStatus.UNAVAILABLE;
  const label = providerLabel(id);
  let usage: React.ReactNode;
  if (view.phase === "loading" && !report) usage = <p className="status-note">Checking usage…</p>;
  else if (view.phase === "error") usage = <p className="status-note" data-tone="warn">Usage unavailable</p>;
  else if (report?.status === QuotaStatus.UNSUPPORTED) usage = <p className="status-note">Does not report usage</p>;
  else if (report && failed && !meters.length)
    usage = <p className="status-note" data-tone="warn">{quotaProblem(report.error?.kind)}</p>;
  else if (meters.length)
    usage = (
      <>
        <ul className="usage-meters" aria-label={`${label} usage`} data-stale={view.stale}>
          {meters.map((meter, index) => <MeterLine key={meter.id ?? index} meter={meter} index={index} />)}
        </ul>
        {(failed || view.stale) && (
          <p className="usage-foot">
            {failed && <span data-tone="warn">{quotaProblem(report?.error?.kind)}</span>}
            {view.stale && (
              <span>
                <b>Stale</b>
                {view.age !== undefined && ` · last known ${agoText(view.age)}`}
              </span>
            )}
          </p>
        )}
      </>
    );
  else if (report) usage = <p className="status-note">No usage reported</p>;
  return (
    <li className="status-row provider-row" data-state="ok">
      <div className="status-row-head">
        <strong title={label}>{label}</strong>
        <DefaultModel model={provider.defaultModel} />
        <StatusState state="ok">Ready</StatusState>
      </div>
      {usage}
    </li>
  );
}

export function quotaProblem(kind: QuotaErrorKind | undefined): string {
  switch (kind) {
    case QuotaErrorKind.AUTHENTICATION_REQUIRED: return "Usage needs signing in again";
    case QuotaErrorKind.PERMISSION_DENIED: return "Usage not permitted";
    case QuotaErrorKind.RATE_LIMITED: return "Usage check rate limited; try later";
    case QuotaErrorKind.TIMEOUT: return "Usage check timed out";
    default: return "Usage unavailable";
  }
}

const percent = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 0 });

/** "3h 12m", "4d 2h" or "42m" for a whole number of minutes. */
function span(minutes: number): string {
  const days = Math.floor(minutes / 1440);
  const hours = Math.floor((minutes % 1440) / 60);
  const rest = minutes % 60;
  if (days) return `${days}d${hours ? ` ${hours}h` : ""}`;
  if (hours) return `${hours}h${rest ? ` ${rest}m` : ""}`;
  return `${rest}m`;
}

/** "in 3h 12m", "in 4d 2h", or "now". */
export function resetsIn(at: string, now = Date.now()): string | undefined {
  const time = new Date(at).getTime();
  if (Number.isNaN(time)) return undefined;
  const minutes = Math.round((time - now) / 60000);
  return minutes <= 0 ? "now" : `in ${span(minutes)}`;
}

/** "45s ago", "12m ago" or "2h 5m ago" for a reading this many milliseconds old. */
export function agoText(age: number): string {
  const minutes = Math.floor(age / 60000);
  return minutes < 1 ? `${Math.floor(age / 1000)}s ago` : `${span(minutes)} ago`;
}

export function meterLabel(meter: QuotaMeter, index: number): string {
  const text = (value: string | undefined) => (value?.trim() ? value.trim() : undefined);
  const window = text(meter.sourceWindowLabel)?.replace(/_/g, " ");
  const label = text(meter.sourceLabel) ?? (window ? window.charAt(0).toLocaleUpperCase() + window.slice(1) : `Allowance ${index + 1}`);
  // Meters with the same label differ by what they cover.
  const scopes = meter.sourceScopeLabels.map(text).filter(Boolean);
  return scopes.length ? `${label} · ${scopes.join(", ")}` : label;
}

function MeterLine({ meter, index }: { meter: QuotaMeter; index: number }) {
  const measure = meter.measure?.kind;
  const label = meterLabel(meter, index);
  const left = measure?.case === "usedFraction" ? Math.max(0, 1 - measure.value) : undefined;
  const severity = meter.sourceSeverity?.kind;
  const tone =
    meter.limitReached || (severity?.case === "known" && severity.value === QuotaSourceSeverity_Known.CRITICAL) || (left !== undefined && left < 0.1)
      ? "critical"
      : (severity?.case === "known" && severity.value === QuotaSourceSeverity_Known.WARNING) || (left !== undefined && left < 0.25)
        ? "warning"
        : "normal";
  // The figure is bold, what it counts is not.
  const [figure, rest] =
    left !== undefined ? [percent.format(left), " left"]
      : measure?.case === "remainingAmount" ? [measure.value.value.toString(), `${measure.value.unit?.trim() ? ` ${measure.value.unit}` : ""} left`]
        : measure?.case === "unlimited" ? ["Unlimited", ""]
          : meter.limitReached ? ["Limit reached", ""]
            : ["", "Unknown"];
  const reset = meter.resetsAt ? resetsIn(meter.resetsAt) : undefined;
  return (
    <li className="usage-meter" data-tone={tone} data-bar={left === undefined ? "none" : undefined}>
      <span className="usage-label" title={label}>{label}</span>
      {left !== undefined ? (
        <span className="usage-bar" role="meter" aria-label={`${label} remaining`} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(Math.min(1, left) * 100)} aria-valuetext={`${figure}${rest}`}>
          <span style={{ width: `${Math.min(1, left) * 100}%` }} />
        </span>
      ) : null}
      <span className="usage-amount">{figure && <b>{figure}</b>}{rest}</span>
      {reset && <span className="usage-reset" title={meter.resetsAt}>resets {reset}</span>}
    </li>
  );
}

export const MCP_STATES: Record<McpServerState, { label: string; state: string }> = {
  [McpServerState.UNSPECIFIED]: { label: "Unknown", state: "off" },
  [McpServerState.APPLYING]: { label: "Starting", state: "busy" },
  [McpServerState.READY]: { label: "Connected", state: "ok" },
  [McpServerState.DEGRADED]: { label: "Failing", state: "bad" },
  [McpServerState.AUTHORIZATION_REQUIRED]: { label: "Needs sign-in", state: "warn" },
  [McpServerState.AUTHORIZING]: { label: "Signing in", state: "busy" },
  [McpServerState.DISABLED]: { label: "Disabled", state: "off" },
};

function McpServers({ servers, settings }: { servers: McpServer[] | null; settings?: McpSettings }) {
  const sorted = servers && [...servers].sort((a, b) => a.id.localeCompare(b.id));
  const connected = servers?.filter((s) => s.state === McpServerState.READY).length ?? 0;
  const enabled = servers?.filter((s) => s.state !== McpServerState.DISABLED).length ?? 0;
  // By name, so the dialog follows the server through reconnects and edits,
  // and closes when it is removed.
  const [open, setOpen] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [editingSettings, setEditingSettings] = useState(false);
  const shownServer = open ? servers?.find((s) => s.id === open) : undefined;
  // Editing needs a host that says how its servers are configured.
  const editable = !!settings;
  return (
    <section className="status-panel" aria-label="MCP servers" data-size={sorted && sorted.length >= MANY_SERVERS ? "many" : undefined}>
      <header>
        <h2 className="home-heading">
          MCP servers {servers?.length ? <span>{connected}/{enabled} connected</span> : null}
        </h2>
        {editable && (
          <span className="status-actions">
            <button className="status-refresh" onClick={() => setEditingSettings(true)} title="Settings every MCP server shares">
              <Settings2 size={13} strokeWidth={1.9} aria-hidden="true" />
              Settings
            </button>
            <button className="status-refresh" onClick={() => setAdding(true)} title="Configure a new MCP server">
              <Plus size={13} strokeWidth={1.9} aria-hidden="true" />
              Add server
            </button>
          </span>
        )}
      </header>
      {shownServer && (
        <McpServerDialog server={shownServer} settings={settings} onClose={() => setOpen(null)} />
      )}
      {adding && (
        <NewMcpServerDialog
          settings={settings}
          onClose={() => setAdding(false)}
          onAdded={(id) => {
            setAdding(false);
            setOpen(id);
          }}
        />
      )}
      {editingSettings && settings && (
        <McpSettingsDialog settings={settings} onClose={() => setEditingSettings(false)} />
      )}
      <div className="status-card">
        {!sorted ? (
          <p className="status-empty">Loading…</p>
        ) : !sorted.length ? (
          <p className="status-empty">No MCP servers configured.</p>
        ) : (
          <ul className="status-list mcp-list">
            {sorted.map((server) => {
              const shown = MCP_STATES[server.state] ?? MCP_STATES[McpServerState.UNSPECIFIED];
              return (
                <li key={server.id} className="status-row mcp-row" data-state={shown.state} title={server.detail || server.endpoint || server.configLocation}>
                  <button className="mcp-row-button" aria-label={`${server.id}: ${shown.label}`} onClick={() => setOpen(server.id)}>
                  <div className="status-row-head">
                    <strong title={server.id}>{server.id}</strong>
                    <span className="status-meta">
                      <code>{server.transport}</code>
                      {server.state === McpServerState.READY && (
                        <small>{server.tools} {server.tools === 1 ? "tool" : "tools"}</small>
                      )}
                    </span>
                    <StatusState state={shown.state}>{shown.label}</StatusState>
                  </div>
                  {server.detail && server.state !== McpServerState.READY && (
                    <p className="status-note">{server.detail}</p>
                  )}
                  </button>
                </li>
              );
            })}
          </ul>
        )}
      </div>
    </section>
  );
}
