import { memo, useEffect, useState } from "react";
import { Plug, RefreshCw, Sparkles } from "lucide-react";
import {
  McpServerState,
  QuotaErrorKind,
  QuotaSourceSeverity_Known,
  QuotaStatus,
  type McpServer,
  type Provider,
  type QuotaMeter,
} from "@/gen/bruh/web/v1/web_pb";
import { client } from "@/lib/rpc";
import { useProviderQuota } from "@/lib/provider-quota";
import { providerKey, providerLabel, type ProviderId } from "@/lib/provider";
import { ProviderSignIn } from "./provider-sign-in";
import "./home-status.css";

/**
 * The home page's overview: every configured provider with how much of its
 * subscription is left, and the host's MCP servers. Showing the home page is
 * the human demand that reads quota, once; Refresh reads again.
 */
export const HomeStatus = memo(function HomeStatus({ mcp }: { mcp: McpServer[] | null }) {
  return (
    <div className="home-status">
      <Providers />
      <McpServers servers={mcp} />
    </div>
  );
});

function Providers() {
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
          setFailed(false);
        }
      })
      .catch(() => {
        if (!abort.signal.aborted) setFailed(true);
      });
    return () => abort.abort();
  }, [providerRevision]);
  const ready = providers?.filter((p) => p.available).length ?? 0;
  return (
    <section className="status-panel" aria-label="Providers">
      <header>
        <Sparkles size={15} aria-hidden="true" />
        <h2>Providers</h2>
        {providers && <span>{ready}/{providers.length} ready</span>}
        <button
          className="status-refresh"
          onClick={() => setRefresh((n) => n + 1)}
          disabled={!providers?.some((p) => p.available)}
          title="Read usage again"
        >
          <RefreshCw size={12} aria-hidden="true" />
          Refresh usage
        </button>
      </header>
      {failed ? (
        <p className="status-empty">Could not list providers.</p>
      ) : !providers ? (
        <p className="status-empty">Loading…</p>
      ) : !providers.length ? (
        <p className="status-empty">No providers configured.</p>
      ) : (
        <ul className="status-list">
          {providers.map((p) => {
            const id: ProviderId = { type: p.id?.type ?? "", name: p.id?.name ?? "" };
            return <ProviderRow key={providerKey(id)} id={id} provider={p} refresh={refresh}
              onSignIn={() => setProviderRevision((n) => n + 1)} />;
          })}
        </ul>
      )}
    </section>
  );
}

function ProviderRow({ id, provider, refresh, onSignIn }: {
  id: ProviderId; provider: Provider; refresh: number; onSignIn: () => void;
}) {
  const view = useProviderQuota(id, provider.available, refresh);
  const report = view.report;
  const meters = report?.snapshot?.meters.filter((m) => !m.disabled) ?? [];
  let usage: React.ReactNode;
  if (!provider.available) usage = <p className="status-note">Not signed in</p>;
  else if (view.phase === "loading" && !report) usage = <p className="status-note">Checking usage…</p>;
  else if (view.phase === "error") usage = <p className="status-note">Usage unavailable</p>;
  else if (report?.status === QuotaStatus.UNSUPPORTED) usage = <p className="status-note">Does not report usage</p>;
  else if (report && (report.status === QuotaStatus.FAILED || report.status === QuotaStatus.UNAVAILABLE) && !meters.length)
    usage = <p className="status-note">{quotaProblem(report.error?.kind)}</p>;
  else if (meters.length)
    usage = (
      <ul className="usage-meters" data-stale={view.stale}>
        {meters.map((meter, index) => <MeterLine key={meter.id ?? index} meter={meter} index={index} />)}
      </ul>
    );
  else if (report) usage = <p className="status-note">No usage reported</p>;
  return (
    <li className="status-row provider-row">
      <div className="status-row-head">
        <i className="status-dot" data-state={provider.available ? "ok" : "off"} aria-hidden="true" />
        <strong>{providerLabel(id)}</strong>
        {provider.defaultModel && <code>{provider.defaultModel}</code>}
        <span className="status-chip" data-state={provider.available ? "ok" : "off"}>
          {provider.available ? "Ready" : "Unavailable"}
        </span>
      </div>
      {usage}
      {!provider.available && provider.interactiveLogin && (
        <ProviderSignIn id={id} notice={provider.loginNotice} onComplete={onSignIn} />
      )}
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

/** "in 3h 12m", "in 4d 2h", or "now". */
export function resetsIn(at: string, now = Date.now()): string | undefined {
  const time = new Date(at).getTime();
  if (Number.isNaN(time)) return undefined;
  const minutes = Math.round((time - now) / 60000);
  if (minutes <= 0) return "now";
  const days = Math.floor(minutes / 1440);
  const hours = Math.floor((minutes % 1440) / 60);
  const rest = minutes % 60;
  if (days) return `in ${days}d${hours ? ` ${hours}h` : ""}`;
  if (hours) return `in ${hours}h${rest ? ` ${rest}m` : ""}`;
  return `in ${rest}m`;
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
  const amount =
    left !== undefined ? `${percent.format(left)} left`
      : measure?.case === "remainingAmount" ? `${measure.value.value.toString()}${measure.value.unit?.trim() ? ` ${measure.value.unit}` : ""} left`
        : measure?.case === "unlimited" ? "Unlimited"
          : meter.limitReached ? "Limit reached"
            : "Unknown";
  const reset = meter.resetsAt ? resetsIn(meter.resetsAt) : undefined;
  return (
    <li className="usage-meter" data-tone={tone}>
      <span className="usage-label" title={label}>{label}</span>
      {left !== undefined ? (
        <span className="usage-bar" role="meter" aria-label={`${label} remaining`} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(Math.min(1, left) * 100)}>
          <span style={{ width: `${Math.min(1, left) * 100}%` }} />
        </span>
      ) : <span className="usage-bar-none" />}
      <span className="usage-amount">{amount}</span>
      <span className="usage-reset" title={meter.resetsAt}>{reset ? `resets ${reset}` : ""}</span>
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

function McpServers({ servers }: { servers: McpServer[] | null }) {
  const sorted = servers && [...servers].sort((a, b) => a.id.localeCompare(b.id));
  const connected = servers?.filter((s) => s.state === McpServerState.READY).length ?? 0;
  const enabled = servers?.filter((s) => s.state !== McpServerState.DISABLED).length ?? 0;
  return (
    <section className="status-panel" aria-label="MCP servers">
      <header>
        <Plug size={15} aria-hidden="true" />
        <h2>MCP servers</h2>
        {servers && <span>{connected}/{enabled} connected</span>}
      </header>
      {!sorted ? (
        <p className="status-empty">Loading…</p>
      ) : !sorted.length ? (
        <p className="status-empty">No MCP servers configured.</p>
      ) : (
        <ul className="status-list mcp-list">
          {sorted.map((server) => {
            const shown = MCP_STATES[server.state] ?? MCP_STATES[McpServerState.UNSPECIFIED];
            return (
              <li key={server.id} className="status-row" title={server.detail || server.endpoint || server.configLocation}>
                <div className="status-row-head">
                  <i className="status-dot" data-state={shown.state} aria-hidden="true" />
                  <strong>{server.id}</strong>
                  <code>{server.transport}</code>
                  {server.state === McpServerState.READY && (
                    <small>{server.tools} {server.tools === 1 ? "tool" : "tools"}</small>
                  )}
                  <span className="status-chip" data-state={shown.state}>{shown.label}</span>
                </div>
                {server.detail && server.state !== McpServerState.READY && (
                  <p className="status-note">{server.detail}</p>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
