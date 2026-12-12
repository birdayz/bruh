import { useId, useState } from "react";
import { ChevronDown, RefreshCw } from "lucide-react";
import {
  QuotaErrorKind,
  QuotaStatus,
  QuotaSourceSeverity_Known,
  type QuotaDuration,
  type QuotaMeter,
} from "@/gen/bruh/web/v1/web_pb";
import { useProviderQuota, type QuotaRead, type QuotaView } from "@/lib/provider-quota";
import { providerLabel, type ProviderId } from "@/lib/provider";
import "./provider-quota.css";

function suppliedText(value: string | undefined): string | undefined {
  return value?.trim() ? value : undefined;
}

function absoluteTime(value: string): string {
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? "Time unavailable" : new Intl.DateTimeFormat(undefined, {
    year: "numeric", month: "short", day: "numeric", hour: "numeric", minute: "2-digit",
    second: "2-digit", timeZoneName: "short",
  }).format(date);
}

function durationText(duration: QuotaDuration): string {
  let seconds = duration.seconds;
  const parts: string[] = [];
  for (const [unit, size] of [["d", 86400n], ["h", 3600n], ["m", 60n]] as const) {
    const count = seconds / size;
    seconds %= size;
    if (count) parts.push(`${count.toString()}${unit}`);
  }
  const fraction = duration.nanos ? `.${String(duration.nanos).padStart(9, "0").replace(/0+$/, "")}` : "";
  if (seconds || fraction || !parts.length) parts.push(`${seconds.toString()}${fraction}s`);
  return parts.join("");
}

function quotaError(kind: QuotaErrorKind | undefined): string {
  switch (kind) {
    case QuotaErrorKind.AUTHENTICATION_REQUIRED: return "Subscription quota requires authentication. Model selection is unchanged.";
    case QuotaErrorKind.PERMISSION_DENIED: return "Subscription quota permission is unavailable. Model selection is unchanged.";
    case QuotaErrorKind.NO_DATA: return "No subscription quota data was supplied.";
    case QuotaErrorKind.RATE_LIMITED: return "Quota refresh is rate limited. Try again later.";
    case QuotaErrorKind.TIMEOUT: return "Quota refresh timed out.";
    case QuotaErrorKind.INVALID_RESPONSE: return "The quota source returned an invalid response.";
    default: return "Could not retrieve subscription quota. Try refreshing later.";
  }
}

function windowTitle(value: string): string {
  const title = value.trim().replace(/_/g, " ");
  return title.charAt(0).toLocaleUpperCase() + title.slice(1);
}

function Meter({ meter, index, stale }: { meter: QuotaMeter; index: number; stale: boolean }) {
  const sourceLabel = suppliedText(meter.sourceLabel);
  const window = suppliedText(meter.sourceWindowLabel);
  const measure = meter.measure?.kind;
  const statusOnly = (!measure?.case || measure.case === "unknown")
    && (meter.allowed !== undefined || meter.limitReached !== undefined || meter.disabled === true)
    && !window && !meter.duration && !meter.resetsAt;
  const label = sourceLabel || (statusOnly ? "Allowance status" : window ? windowTitle(window) : meter.duration ? `${durationText(meter.duration)} window` : `Allowance ${index + 1}`);
  // Group/window text may repeat the heading. Scope dimensions are separate
  // facts: retain every nonblank label in order, including repeated strings.
  const sourceGroup = suppliedText(meter.sourceGroupLabel);
  const headingSource = sourceLabel || window || label;
  const group = sourceGroup !== headingSource ? sourceGroup : undefined;
  const scopes = meter.sourceScopeLabels.map(suppliedText).filter((value): value is string => value !== undefined);
  const windowDetail = sourceLabel && window !== label ? window : undefined;
  const duration = meter.duration ? durationText(meter.duration) : undefined;
  const fraction = measure?.case === "usedFraction" ? measure.value : undefined;
  const remaining = fraction === undefined ? undefined : Math.max(0, 1 - fraction);
  const percentFormat = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 2 });
  const remainingText = remaining === undefined ? undefined : `${percentFormat.format(remaining)} remaining${fraction! > 1 ? ` · ${percentFormat.format(fraction! - 1)} over limit` : ""}`;
  const severity = meter.sourceSeverity?.kind;
  const tone = severity?.case === "known" && severity.value === QuotaSourceSeverity_Known.CRITICAL ? "critical"
    : severity?.case === "known" && severity.value === QuotaSourceSeverity_Known.WARNING ? "warning" : "normal";
  return (
    <li className="quota-meter" data-tone={tone} data-stale={stale}>
      <div className="quota-meter-head">
        <span className="quota-meter-name">{label}</span>
        {!statusOnly && <strong className="quota-measure">
          {remainingText !== undefined ? remainingText
            : measure?.case === "remainingAmount" ? `${measure.value.value.toString()}${suppliedText(measure.value.unit) ? ` ${measure.value.unit} remaining` : " remaining (unit not supplied)"}`
            : measure?.case === "unlimited" ? "Explicitly unlimited"
            : "Amount unknown"}
        </strong>}
      </div>
      {remaining !== undefined && !meter.disabled && (
        <div className="quota-bar" role="meter" aria-label={`${label} remaining quota`}
          aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.max(0, Math.min(100, remaining * 100))} aria-valuetext={`${remainingText}${stale ? " · stale observation" : ""}`}>
          <span style={{ width: `${Math.max(0, Math.min(100, remaining * 100))}%` }} />
        </div>
      )}
      {group && <p>Group: {group}</p>}
      {scopes.map((scope, scopeIndex) => <p key={scopeIndex}>Scope: {scope}</p>)}
      {(windowDetail || duration) && <p>{windowDetail && `Window: ${windowDetail}`}{windowDetail && duration && " · "}{duration}</p>}
      {meter.allowed !== undefined && <p>Source permission: {meter.allowed ? "allowed" : "not allowed"}</p>}
      {meter.limitReached !== undefined && <p>Reported limit: {meter.limitReached ? "reached" : "not reached"}</p>}
      {meter.disabled === true && <p>Allowance inactive</p>}
      {severity?.case === "other" && <p>Status: {suppliedText(severity.value) || "Unknown"}</p>}
      {severity?.case === "known" && (severity.value === QuotaSourceSeverity_Known.WARNING || severity.value === QuotaSourceSeverity_Known.CRITICAL) && <p>Status: {tone}</p>}
      {meter.resetsAt && <p>Reported reset: <time dateTime={meter.resetsAt} title={meter.resetsAt}>{absoluteTime(meter.resetsAt)}</time></p>}
    </li>
  );
}

export function QuotaDetails({ view }: { view: QuotaView }) {
  const { report } = view;
  if (view.phase === "loading") return <p role="status">Loading subscription quota… Models remain selectable.</p>;
  if (view.phase === "error") return <p role="status">Could not retrieve subscription quota. Try refreshing later.</p>;
  if (!report) return <p>Open quota to retrieve provider observations.</p>;
  const failed = report.status === QuotaStatus.FAILED || report.status === QuotaStatus.UNAVAILABLE;
  const stale = view.stale || failed;
  return (
    <>
      {report.status === QuotaStatus.UNSUPPORTED && <p>This provider does not report subscription quota.</p>}
      {failed && <p role="status">{quotaError(report.error?.kind)}</p>}
      {report.error?.retryAt && <p>Retry advised after: <time dateTime={report.error.retryAt}>{absoluteTime(report.error.retryAt)}</time></p>}
      {report.snapshot && (
        <>
          <p className="quota-observation" role="status">
            {stale ? "Stale observation · refresh to check current quota" : "Recent observation · other usage may change quota"}
            {view.age !== undefined && ` · ${Math.floor(view.age / 1000)} seconds old`}
          </p>
          <p>Observed: <time dateTime={report.snapshot.observedAt} title={report.snapshot.observedAt}>{absoluteTime(report.snapshot.observedAt)}</time></p>
          {report.snapshot.meters.length ? <>
            <p>{report.snapshot.meters.length} reported quota entries · shared and overlapping limits may apply</p>
            <ul className="quota-meters">{report.snapshot.meters.map((meter, index) => <Meter key={index} meter={meter} index={index} stale={stale} />)}</ul>
          </> : <p>No subscription quota meters reported.</p>}
        </>
      )}
      {!report.snapshot && report.status !== QuotaStatus.UNSUPPORTED && !failed && <p>Subscription quota state is unknown.</p>}
    </>
  );
}

export function ProviderQuota({ provider, pickerOpen, read }: { provider: ProviderId | undefined; pickerOpen: boolean; read?: QuotaRead }) {
  const [expanded, setExpanded] = useState(false);
  const [refresh, setRefresh] = useState(0);
  const id = useId();
  const view = useProviderQuota(provider, pickerOpen && expanded, refresh, read);
  return (
    <section className="provider-quota" aria-label="Subscription quota">
      <button className="quota-toggle" aria-expanded={expanded} aria-controls={id} onClick={() => setExpanded(value => !value)}>
        <span>Subscription quota</span><span>{expanded ? "Hide" : "View"}<ChevronDown size={13} aria-hidden="true" /></span>
      </button>
      {expanded && <div id={id} className="quota-details">
        <div className="quota-heading"><strong>{provider ? providerLabel(provider) : "Provider"} quota</strong>
          <button className="quota-refresh" disabled={!provider || view.phase === "loading"} onClick={() => setRefresh(value => value + 1)}><RefreshCw size={12} aria-hidden="true" />Refresh quota</button>
        </div>
        <p>Subscription observations only · not total access or billing balance. Quota does not block model selection.</p>
        <QuotaDetails view={view} />
      </div>}
    </section>
  );
}
