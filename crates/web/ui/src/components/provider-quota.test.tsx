// @vitest-environment jsdom
import { act, useLayoutEffect, Suspense, startTransition } from "react";
import { createRoot, type Root } from "react-dom/client";
import { create } from "@bufbuild/protobuf";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { QuotaDetails, ProviderQuota } from "./provider-quota";
import { useProviderQuota, type QuotaView } from "@/lib/provider-quota";
import type { ProviderId } from "@/lib/provider";
import { facts, failedFacts, ScriptedQuota } from "./provider-quota.fixtures";
import { QuotaReportSchema, QuotaStatus, QuotaErrorKind, QuotaSourceSeverity_Known } from "@/gen/bruh/web/v1/web_pb";

let root: Root;
let el: HTMLDivElement;
let mono: number;
const futureProvider = { type: "customfutureprovider", name: "default" };
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.useFakeTimers();
  mono = 0;
  vi.spyOn(performance, "now").mockImplementation(() => mono);
  el = document.createElement("div");
  document.body.append(el);
  root = createRoot(el);
});
afterEach(async () => {
  await act(async () => root.unmount());
  el.remove();
  vi.restoreAllMocks();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});
function button(label: string): HTMLButtonElement {
  const found = [...el.querySelectorAll("button")].find(b => b.textContent?.includes(label));
  if (!found) throw new Error(`Missing button ${label}`);
  return found;
}
async function click(label: string) { await act(async () => button(label).click()); }
async function advance(ms: number) {
  mono += ms;
  await act(async () => vi.advanceTimersByTime(ms));
}

it("reads only human-opened provider quota, never model/effort/redraw/time navigation", async () => {
  const rpc = new ScriptedQuota();
  const render = (model: string, pickerOpen = true) => act(async () => root.render(<div data-model={model}><ProviderQuota provider={{ ...futureProvider }} pickerOpen={pickerOpen} read={rpc.read} /></div>));
  await render("model-a", false);
  await render("model-a");
  expect(rpc.calls).toHaveLength(0);
  await click("Subscription quota");
  expect(rpc.calls.map(c => [c.provider, c.refresh])).toEqual([[futureProvider, false]]);
  expect(el.textContent).toContain("Loading subscription quota");
  expect(button("Refresh quota").disabled).toBe(true);
  await render("alias-a");
  await render("model-b");
  await act(async () => rpc.calls[0].resolve(facts()));
  await advance(120000);
  await render("model-a");
  expect(rpc.calls).toHaveLength(1);
  expect(el.textContent).toContain("Stale observation");
  await click("Refresh quota");
  expect(rpc.calls[1].refresh).toBe(true);
  await act(async () => rpc.calls[1].resolve(facts()));
  await click("Subscription quota");
  await click("Subscription quota");
  expect(rpc.calls[2].refresh).toBe(false);
});

it("keeps one quota demand and monotonic observation freshness for fresh identical identity objects", async () => {
  const rpc = new ScriptedQuota();
  const render = () => act(async () => root.render(<ProviderQuota provider={{ ...futureProvider }} pickerOpen read={rpc.read} />));
  await render();
  await click("Subscription quota");
  await render();
  expect(rpc.calls).toHaveLength(1);
  expect(rpc.calls[0].provider).toEqual(futureProvider);
  expect(rpc.calls[0].signal.aborted).toBe(false);
  const stale = facts();
  stale.freshFor!.seconds = 0n;
  await act(async () => rpc.calls[0].resolve(stale));
  await render();
  expect(rpc.calls).toHaveLength(1);
  expect(el.textContent).toContain("75% remaining");
  expect(el.textContent).toContain("Stale observation");
  await click("Refresh quota");
  expect(rpc.calls[1].refresh).toBe(true);
  await act(async () => rpc.calls[1].resolve(facts()));
  expect(el.textContent).toContain("Stale observation");
  expect(el.textContent).not.toContain("Recent observation");
});

it("isolates quota demand, private data and freshness by both provider type and instance name", async () => {
  const rpc = new ScriptedQuota();
  const commits: QuotaView[] = [];
  function Probe({ provider, refresh }: { provider: ProviderId; refresh: number }) {
    const view = useProviderQuota(provider, true, refresh, rpc.read);
    useLayoutEffect(() => { commits.push(view); });
    return <QuotaDetails view={view} />;
  }
  const render = (provider: ProviderId, refresh = 0) => act(async () => root.render(<Probe provider={{ ...provider }} refresh={refresh} />));
  const first = { type: "customfutureprovider", name: "first" };
  const second = { type: "customfutureprovider", name: "second" };
  const otherType = { type: "anotherprovider", name: "second" };
  await render(first);
  const firstReport = facts();
  firstReport.snapshot!.meters[0].sourceLabel = "first-private-account";
  firstReport.freshFor!.seconds = 0n;
  await act(async () => rpc.calls[0].resolve(firstReport));
  expect(el.textContent).toContain("first-private-account");
  expect(el.textContent).toContain("Stale observation");

  commits.length = 0;
  await render(second, 1);
  expect(commits[0].phase).toBe("loading");
  expect(commits.every(view => view.report === undefined)).toBe(true);
  expect(el.textContent).not.toContain("first-private-account");
  expect(rpc.calls[1].provider).toEqual(second);
  expect(rpc.calls[1].refresh).toBe(false);
  const secondReport = facts(); // The same observedAt on another account is not a cached observation.
  secondReport.snapshot!.meters[0].sourceLabel = "second-private-account";
  await act(async () => rpc.calls[1].resolve(secondReport));
  expect(el.textContent).toContain("second-private-account");
  expect(el.textContent).toContain("Recent observation");
  await render(second, 1);
  expect(rpc.calls).toHaveLength(2);
  expect(el.textContent).toContain("second-private-account");

  commits.length = 0;
  await render(otherType, 2);
  expect(commits.every(view => view.report === undefined)).toBe(true);
  expect(el.textContent).not.toContain("second-private-account");
  expect(rpc.calls[2].provider).toEqual(otherType);
  expect(rpc.calls[2].refresh).toBe(false);
});

it("fences old same-provider account data synchronously on first reopen and refresh commit", async () => {
  const rpc = new ScriptedQuota();
  const commits: QuotaView[] = [];
  function Probe({ open, refresh }: { open: boolean; refresh: number }) {
    const view = useProviderQuota({ type: "customfutureprovider", name: "same-provider" }, open, refresh, rpc.read);
    // Layout effects capture the committed view before passive quota effects run.
    useLayoutEffect(() => { commits.push(view); });
    return <QuotaDetails view={view} />;
  }
  const render = (open: boolean, refresh = 0) => act(async () => root.render(<Probe open={open} refresh={refresh} />));
  await render(true);
  const oldAccount = facts();
  oldAccount.snapshot!.meters[0].sourceLabel = "old-private-account-allowance";
  await act(async () => rpc.calls[0].resolve(oldAccount));
  expect(el.textContent).toContain("old-private-account-allowance");
  await render(false);
  commits.length = 0;
  // Auth/account changes out of band. The new same-provider check stays held.
  await render(true);
  expect(commits[0].phase).toBe("loading");
  expect(commits.every(view => view.report === undefined)).toBe(true);
  expect(el.textContent).not.toContain("old-private-account-allowance");
  await act(async () => rpc.calls[1].resolve(oldAccount));
  expect(el.textContent).toContain("old-private-account-allowance");
  commits.length = 0;
  await render(true, 1);
  expect(commits[0].phase).toBe("loading");
  expect(commits.every(view => view.report === undefined)).toBe(true);
  expect(el.textContent).not.toContain("old-private-account-allowance");
  expect(rpc.calls[2].refresh).toBe(true);
});

it("does not invalidate a committed read when a concurrent provider render is abandoned", async () => {
  const rpc = new ScriptedQuota();
  const suspended = new Promise<void>(() => {});
  function Probe({ provider }: { provider: ProviderId }) {
    const view = useProviderQuota(provider, true, 0, rpc.read);
    if (provider.name === "suspended-provider") throw suspended;
    return <QuotaDetails view={view} />;
  }
  const tree = (provider: ProviderId) => <Suspense fallback={<p>Suspended</p>}><Probe provider={provider} /></Suspense>;
  await act(async () => root.render(tree({ type: "customfutureprovider", name: "committed-provider" })));
  expect(rpc.calls).toHaveLength(1);
  await act(async () => { startTransition(() => root.render(tree({ type: "customfutureprovider", name: "suspended-provider" }))); });
  expect(rpc.calls[0].signal.aborted).toBe(false);
  expect(rpc.calls).toHaveLength(1);
  await act(async () => rpc.calls[0].resolve(facts()));
  expect(el.textContent).toContain("75% remaining");
  expect(el.textContent).not.toContain("Loading subscription quota");
});

it("aborts close/provider change and ignores held late success or failure", async () => {
  const rpc = new ScriptedQuota();
  const render = (provider: ProviderId, pickerOpen = true) => act(async () => root.render(<ProviderQuota provider={provider} pickerOpen={pickerOpen} read={rpc.read} />));
  await render({ type: "customfutureprovider", name: "first" });
  await click("Subscription quota");
  // A hung read does not block closing or switching providers.
  await render({ type: "customfutureprovider", name: "second" });
  expect(rpc.calls[0].signal.aborted).toBe(true);
  expect(rpc.calls[1].provider).toEqual({ type: "customfutureprovider", name: "second" });
  expect(rpc.calls[1].refresh).toBe(false);
  await act(async () => rpc.calls[1].resolve(create(QuotaReportSchema, { status: QuotaStatus.UNSUPPORTED })));
  await act(async () => rpc.calls[0].resolve(facts()));
  expect(el.textContent).toContain("does not report subscription quota");
  expect(el.textContent).not.toContain("75% remaining");
  await click("Refresh quota");
  await click("Subscription quota");
  expect(rpc.calls[2].signal.aborted).toBe(true);
  await act(async () => rpc.calls[2].reject(new Error("secret backend banner")));
  await click("Subscription quota");
  expect(el.textContent).toContain("Loading subscription quota");
  await render({ type: "customfutureprovider", name: "second" }, false);
  expect(rpc.calls[3].signal.aborted).toBe(true);
  await act(async () => rpc.calls[3].resolve(facts()));
  expect(el.textContent).not.toContain("75% remaining");
});

it("uses full monotonic RTT and elapsed freshness, ignores browser wall skew, never revives an old observation", async () => {
  const rpc = new ScriptedQuota();
  await act(async () => root.render(<ProviderQuota provider={{ ...futureProvider }} pickerOpen read={rpc.read} />));
  await click("Subscription quota");
  mono = 3000;
  vi.setSystemTime(new Date("2099-01-01"));
  const reply = facts();
  reply.freshFor!.seconds = 5n;
  await act(async () => rpc.calls[0].resolve(reply));
  expect(el.textContent).toContain("7 seconds old");
  expect(el.textContent).toContain("Recent observation");
  vi.setSystemTime(new Date("1970-01-01"));
  await advance(2000);
  expect(el.textContent).toContain("9 seconds old");
  expect(el.textContent).toContain("Stale observation");
  await click("Refresh quota");
  await act(async () => rpc.calls[1].resolve(failedFacts()));
  expect(el.textContent).toContain("timed out");
  expect(el.textContent).toContain("Stale observation");
  await advance(60000);
  expect(el.textContent).toContain("timed out");
  await click("Refresh quota");
  // Even an erroneously extended cache freshness cannot make this same observation healthy.
  await act(async () => rpc.calls[2].resolve(facts()));
  expect(el.textContent).toContain("Stale observation");
  expect(el.textContent).not.toContain("Recent observation");
  expect(rpc.calls).toHaveLength(3);
});

it("never grants freshness after a slow delivery and replaces all meters on empty success or transport failure", async () => {
  const rpc = new ScriptedQuota();
  await act(async () => root.render(<ProviderQuota provider={{ ...futureProvider }} pickerOpen read={rpc.read} />));
  await click("Subscription quota");
  const reply = facts();
  reply.freshFor!.seconds = 2n;
  mono = 4000;
  await act(async () => rpc.calls[0].resolve(reply));
  expect(el.textContent).toContain("8 seconds old");
  expect(el.textContent).toContain("Stale observation");
  await click("Refresh quota");
  await act(async () => rpc.calls[1].resolve(create(QuotaReportSchema, { status: QuotaStatus.READY, snapshot: { observedAt: "2026-10-14T12:02:00Z" }, age: { seconds: 0n }, freshFor: { seconds: 0n } })));
  expect(el.textContent).toContain("No subscription quota meters reported");
  expect(el.querySelectorAll(".quota-meter")).toHaveLength(0);
  expect(el.textContent).toContain("Stale observation");
  await click("Refresh quota");
  await act(async () => rpc.calls[2].reject(new Error("<script>secret account/token backend banner</script>")));
  expect(el.textContent).toContain("Could not retrieve subscription quota");
  expect(el.textContent).not.toContain("secret");
  expect(el.textContent).not.toContain("Recent observation");
  expect(button("Refresh quota").disabled).toBe(false);
  await advance(60000);
  expect(rpc.calls).toHaveLength(3);
});

it("renders every source-order row safely with exact amount/duration and no model-mapping noise", async () => {
  const report = facts();
  await act(async () => root.render(<QuotaDetails view={{ phase: "loaded", report, age: 4000, stale: false }} />));
  expect(el.querySelectorAll(".quota-meter")).toHaveLength(6);
  expect(el.textContent).toContain('9007199254740993 remaining (unit not supplied)');
  expect(el.textContent).toContain("15m1.123s");
  expect(el.textContent).toContain("arbitrary window");
  expect(el.textContent).toContain("Scope: family A");
  expect(el.textContent).toContain("Scope: other surface");
  expect(el.textContent).not.toContain("Amount unknown");
  expect(el.textContent).toContain("Source permission: not allowed");
  expect(el.textContent).toContain("Reported limit: reached");
  expect(el.textContent).toContain("0% remaining");
  expect(el.textContent).toContain("0% remaining · 12.5% over limit");
  expect(el.textContent).toContain("75% remaining");
  expect(el.textContent).toContain("Explicitly unlimited");
  expect(el.querySelectorAll('[role="meter"]')).toHaveLength(3);
  expect(el.querySelectorAll('[aria-valuenow="0"]')).toHaveLength(2);
  expect(el.querySelector('[aria-valuenow="75"] > span')!.getAttribute("style")).toContain("width: 75%");
  expect(el.textContent).toContain('<img src=x onerror="alert(1)">');
  expect(el.textContent).toContain("<b>shared</b>");
  expect(el.querySelector("img, b, script")).toBeNull();
  expect(el.textContent).not.toMatch(/applicable|mapping|selected model|reported models|model-a|alias-a/i);
  const rows = el.querySelectorAll(".quota-meter");
  expect(rows[0].textContent).not.toContain("Source permission");
  expect(rows[3].textContent).not.toContain("Reported limit");
  expect(rows[2].querySelector('[role="meter"]')).toBeNull();
});

it("shows user-like remaining-quota labels and bars consistently without enabled or bucket jargon", async () => {
  const report = create(QuotaReportSchema, {
    status: QuotaStatus.READY,
    snapshot: { observedAt: "2026-10-14T12:00:00Z", meters: [
      { sourceLabel: "Remaining quota", sourceGroupLabel: "Claude", sourceScopeLabels: ["Claude", "Claude", "Shared scope", "Remaining quota"], sourceWindowLabel: "Weekly", disabled: false, measure: { kind: { case: "usedFraction", value: 0.0141 } } },
      { sourceLabel: "Unused allowance", disabled: false, measure: { kind: { case: "usedFraction", value: 0 } } },
      { sourceLabel: "Exhausted allowance", measure: { kind: { case: "usedFraction", value: 1 } } },
      { sourceLabel: "Inactive allowance", disabled: true, measure: { kind: { case: "usedFraction", value: 0.5 } } },
    ] },
  });
  await act(async () => root.render(<QuotaDetails view={{ phase: "loaded", report, stale: false }} />));
  const rows = el.querySelectorAll(".quota-meter");
  expect([...rows].map(row => row.querySelector(".quota-meter-name")!.textContent)).toEqual(["Remaining quota", "Unused allowance", "Exhausted allowance", "Inactive allowance"]);
  expect(rows[0].textContent).toContain("98.59% remaining");
  expect(rows[0].querySelector('[role="meter"]')!.getAttribute("aria-valuetext")).toBe("98.59% remaining");
  expect(rows[0].querySelector('[role="meter"] > span')!.getAttribute("style")).toContain("width: 98.59%");
  expect(rows[0].textContent).toContain("Group: Claude");
  expect([...rows[0].querySelectorAll("p")].map(p => p.textContent).filter(text => text?.startsWith("Scope:"))).toEqual(["Scope: Claude", "Scope: Claude", "Scope: Shared scope", "Scope: Remaining quota"]);
  expect(rows[1].querySelector('[role="meter"]')!.getAttribute("aria-valuenow")).toBe("100");
  expect(rows[1].textContent).toContain("100% remaining");
  expect(rows[2].querySelector('[role="meter"]')!.getAttribute("aria-valuenow")).toBe("0");
  expect(rows[2].textContent).toContain("0% remaining");
  expect(rows[3].textContent).toContain("Allowance inactive");
  expect(rows[3].querySelector('[role="meter"]')).toBeNull();
  expect(el.textContent).not.toMatch(/bucket|enabled|disabled|mapping|applicable|\bused\b/i);
});

it("names user-like Claude windows generically and complements USED facts rather than inverting provider data", async () => {
  const report = create(QuotaReportSchema, {
    status: QuotaStatus.READY,
    snapshot: { observedAt: "2026-10-14T12:00:00Z", meters: [
      { sourceWindowLabel: "five_hour", sourcePrimary: true, sourceSeverity: { kind: { case: "known", value: QuotaSourceSeverity_Known.NORMAL } }, measure: { kind: { case: "usedFraction", value: 0.22 } } },
      { sourceWindowLabel: "seven_day", sourcePrimary: false, sourceScopeLabels: ["seven_day"], sourceSeverity: { kind: { case: "known", value: QuotaSourceSeverity_Known.WARNING } }, measure: { kind: { case: "usedFraction", value: 0.69 } } },
      { sourceWindowLabel: "seven_day_sonnet", sourcePrimary: false, sourceSeverity: { kind: { case: "known", value: QuotaSourceSeverity_Known.CRITICAL } }, measure: { kind: { case: "usedFraction", value: 0.825 } } },
      { sourceLabel: "Keep_source_label", sourceWindowLabel: "Keep_source_label", sourceGroupLabel: "Keep_source_label", sourceScopeLabels: ["Keep_source_label"], measure: { kind: { case: "usedFraction", value: 1.125 } } },
    ] },
  });
  await act(async () => root.render(<QuotaDetails view={{ phase: "loaded", report, stale: false }} />));
  const rows = el.querySelectorAll(".quota-meter");
  expect([...rows].map(row => row.querySelector(".quota-meter-name")!.textContent)).toEqual(["Five hour", "Seven day", "Seven day sonnet", "Keep_source_label"]);
  expect(rows[0].textContent).toContain("78% remaining");
  expect(rows[1].textContent).toContain("31% remaining");
  expect(rows[2].textContent).toContain("17.5% remaining");
  expect(rows[3].textContent).toContain("0% remaining · 12.5% over limit");
  expect(rows[3].querySelector('[role="meter"]')!.getAttribute("aria-valuetext")).toBe("0% remaining · 12.5% over limit");
  expect(rows[0].textContent).not.toContain("Status:");
  expect(rows[1].textContent).toContain("Status: warning");
  expect(rows[2].textContent).toContain("Status: critical");
  expect(rows[1].textContent).toContain("Scope: seven_day");
  expect(rows[3].textContent).toContain("Scope: Keep_source_label");
  expect(rows[3].textContent).not.toMatch(/Group:|Window:/);
  expect(el.textContent).not.toMatch(/Allowance [123]|normal|primary|mapping|applicable|reported models|\bused\b/i);
  expect(report.snapshot!.meters[1].measure!.kind).toEqual({ case: "usedFraction", value: 0.69 });
});

it("keeps independent scope roles ordered and formats exact amount units naturally", async () => {
  const report = create(QuotaReportSchema, {
    status: QuotaStatus.READY,
    snapshot: { observedAt: "2026-10-14T12:00:00Z", meters: [
      { sourceLabel: "Shared", sourceGroupLabel: "Shared", sourceWindowLabel: "Shared", sourceScopeLabels: ["Shared", "", "  ", "Shared", "Other"], measure: { kind: { case: "remainingAmount", value: { value: 9n, unit: "credits" } } } },
      { sourceLabel: "Distinct", sourceGroupLabel: "Repeated", sourceWindowLabel: "Repeated", sourceScopeLabels: ["Repeated"], measure: { kind: { case: "remainingAmount", value: { value: 9007199254740993n } } } },
    ] },
  });
  await act(async () => root.render(<QuotaDetails view={{ phase: "loaded", report, stale: false }} />));
  const rows = el.querySelectorAll(".quota-meter");
  expect([...rows[0].querySelectorAll("p")].map(p => p.textContent)).toEqual(["Scope: Shared", "Scope: Shared", "Scope: Other"]);
  expect(rows[0].textContent).toContain("9 credits remaining");
  expect(rows[0].textContent).not.toContain("9 remaining credits");
  expect([...rows[1].querySelectorAll("p")].map(p => p.textContent)).toEqual(["Group: Repeated", "Scope: Repeated", "Window: Repeated"]);
  expect(rows[1].textContent).toContain("9007199254740993 remaining (unit not supplied)");
});

it("suppresses a group repeating the raw window heading source without casefolding or removing scopes", async () => {
  const report = create(QuotaReportSchema, {
    status: QuotaStatus.READY,
    snapshot: { observedAt: "2026-10-14T12:00:00Z", meters: [
      { sourceWindowLabel: "session", sourceGroupLabel: "session", sourceScopeLabels: ["session"], measure: { kind: { case: "usedFraction", value: 0.2 } } },
      { sourceWindowLabel: "session", sourceGroupLabel: "Session", measure: { kind: { case: "usedFraction", value: 0.2 } } },
    ] },
  });
  await act(async () => root.render(<QuotaDetails view={{ phase: "loaded", report, stale: false }} />));
  const rows = el.querySelectorAll(".quota-meter");
  expect(rows[0].querySelector(".quota-meter-name")!.textContent).toBe("Session");
  expect(rows[0].textContent).not.toContain("Group: session");
  expect(rows[0].textContent).toContain("Scope: session");
  expect(rows[1].textContent).toContain("Group: Session");
});

it("distinguishes status-only parent facts from genuinely unknown window and amount observations", async () => {
  const report = create(QuotaReportSchema, {
    status: QuotaStatus.READY,
    snapshot: { observedAt: "2026-10-14T12:00:00Z", meters: [
      { measure: { kind: { case: "unknown", value: {} } }, allowed: true, limitReached: false },
      { allowed: false, limitReached: true },
      { sourceLabel: "Source status label", allowed: true, limitReached: true },
      { disabled: true, sourceWindowLabel: "  " },
      { sourceWindowLabel: "Unknown window", allowed: false },
      { duration: { seconds: 0n }, limitReached: true },
      { resetsAt: "2026-10-14T13:00:00Z", allowed: true },
      {},
      { disabled: false, sourcePrimary: true, sourceSeverity: { kind: { case: "known", value: QuotaSourceSeverity_Known.NORMAL } } },
      { sourceLabel: "Source window label", sourceWindowLabel: "Named window", measure: { kind: { case: "unknown", value: {} } }, allowed: true, limitReached: true },
    ] },
  });
  await act(async () => root.render(<QuotaDetails view={{ phase: "loaded", report, stale: false }} />));
  const rows = el.querySelectorAll(".quota-meter");
  expect(rows).toHaveLength(10);
  for (const index of [0, 1, 2, 3]) {
    expect(rows[index].querySelector(".quota-measure")).toBeNull();
    expect(rows[index].querySelector('[role="meter"]')).toBeNull();
    expect(rows[index].textContent).not.toContain("Amount unknown");
  }
  expect(rows[0].querySelector(".quota-meter-name")!.textContent).toBe("Allowance status");
  expect(rows[0].textContent).toContain("Source permission: allowed");
  expect(rows[0].textContent).toContain("Reported limit: not reached");
  expect(rows[1].querySelector(".quota-meter-name")!.textContent).toBe("Allowance status");
  expect(rows[1].textContent).toContain("Source permission: not allowed");
  expect(rows[1].textContent).toContain("Reported limit: reached");
  expect(rows[2].querySelector(".quota-meter-name")!.textContent).toBe("Source status label");
  expect(rows[2].textContent).toContain("Source permission: allowed");
  expect(rows[2].textContent).toContain("Reported limit: reached");
  expect(rows[3].querySelector(".quota-meter-name")!.textContent).toBe("Allowance status");
  expect(rows[3].textContent).toContain("Allowance inactive");
  for (const index of [4, 5, 6, 7, 8, 9]) expect(rows[index].querySelector(".quota-measure")!.textContent).toBe("Amount unknown");
  expect(rows[4].querySelector(".quota-meter-name")!.textContent).toBe("Unknown window");
  expect(rows[5].querySelector(".quota-meter-name")!.textContent).toBe("0s window");
  expect(rows[7].querySelector(".quota-meter-name")!.textContent).toBe("Allowance 8");
  expect(rows[8].querySelector(".quota-meter-name")!.textContent).toBe("Allowance 9");
  expect(rows[9].querySelector(".quota-meter-name")!.textContent).toBe("Source window label");
  expect(el.textContent).not.toMatch(/enabled|primary|normal/i);
});

it("formats exact elapsed window durations locally without calendar inference or bigint rounding", async () => {
  const report = create(QuotaReportSchema, {
    status: QuotaStatus.READY,
    snapshot: {
      observedAt: "2026-10-14T12:00:00Z",
      meters: [
        { duration: { seconds: 604800n } },
        { duration: { seconds: 18001n }, sourceLabel: "Source label unchanged" },
        { duration: { seconds: 901n, nanos: 123000000 } },
        { duration: { seconds: 9007199254740993n, nanos: 1 } },
        { duration: { seconds: 0n, nanos: 1 } },
        { duration: { seconds: 0n } },
      ],
    },
  });
  await act(async () => root.render(<QuotaDetails view={{ phase: "loaded", report, stale: false }} />));
  const rows = el.querySelectorAll(".quota-meter");
  expect(rows[0].querySelector(".quota-meter-name")!.textContent).toBe("7d window");
  expect(rows[1].querySelector(".quota-meter-name")!.textContent).toBe("Source label unchanged");
  expect(rows[1].textContent).toContain("5h1s");
  expect(rows[2].querySelector(".quota-meter-name")!.textContent).toBe("15m1.123s window");
  expect(rows[3].querySelector(".quota-meter-name")!.textContent).toBe("104249991374d7h36m33.000000001s window");
  expect(rows[4].querySelector(".quota-meter-name")!.textContent).toBe("0.000000001s window");
  expect(rows[5].querySelector(".quota-meter-name")!.textContent).toBe("0s window");
  expect(el.textContent).not.toMatch(/weekly|calendar|rolling|starts at/i);
});

it("distinguishes ready empty, unsupported, no data, failures, loading, unknown and source-only hints", async () => {
  const render = (report: ReturnType<typeof facts> | undefined, phase: "loaded" | "loading" | "error" = "loaded") => act(async () => root.render(<QuotaDetails view={{ phase, report, stale: true }} />));
  await render(create(QuotaReportSchema, { status: QuotaStatus.READY, snapshot: { observedAt: "2026-10-14T12:00:00Z" } }));
  expect(el.textContent).toContain("No subscription quota meters reported");
  await render(create(QuotaReportSchema, { status: QuotaStatus.UNSUPPORTED }));
  expect(el.textContent).toContain("does not report subscription quota");
  expect(el.textContent).not.toContain("No subscription quota meters reported");
  await render(create(QuotaReportSchema, { status: QuotaStatus.UNAVAILABLE, error: { kind: QuotaErrorKind.NO_DATA } }));
  expect(el.textContent).toContain("No subscription quota data was supplied");
  await render(create(QuotaReportSchema, { status: QuotaStatus.FAILED, error: { kind: QuotaErrorKind.AUTHENTICATION_REQUIRED } }));
  expect(el.textContent).toContain("Model selection is unchanged");
  await render(create(QuotaReportSchema, {}));
  expect(el.textContent).toContain("state is unknown");
  await render(undefined, "loading");
  expect(el.textContent).toContain("Models remain selectable");
  await render(undefined, "error");
  expect(el.textContent).toContain("Could not retrieve");
  const report = facts();
  report.snapshot!.meters[0].sourceSeverity = { $typeName: "bruh.web.v1.QuotaSourceSeverity", kind: { case: "other", value: "<script>severity</script>" } };
  report.snapshot!.meters[0].sourcePrimary = true;
  report.snapshot!.meters[0].sourceLabel = "  \t";
  report.snapshot!.meters[0].sourceGroupLabel = "\n  ";
  report.snapshot!.meters[0].sourceWindowLabel = "  ";
  report.snapshot!.meters[0].sourceScopeLabels = ["  "];
  await render(report);
  expect(el.textContent).toContain("15m1.123s window");
  expect(el.querySelector(".quota-meter")!.textContent).not.toContain("Scope:");
  expect(el.querySelector(".quota-meter")!.textContent).not.toContain("Group:");
  expect(el.querySelector(".quota-meter")!.textContent).not.toContain("Window not supplied");
  expect(el.textContent).toContain("shared and overlapping limits may apply");
  expect(el.textContent).not.toContain("Source primary allowance");
  expect(el.textContent).toContain("Status: <script>severity</script>");
  expect(el.querySelector("script")).toBeNull();
});

it("puts each allowance's value beside its name, ahead of the bar and the supplied facts", async () => {
  const report = facts();
  await act(async () => root.render(<QuotaDetails view={{ phase: "loaded", report, age: 4000, stale: false }} />));
  const rows = el.querySelectorAll(".quota-meter");
  const head = rows[3].querySelector(".quota-meter-head")!;
  expect(head.querySelector(".quota-meter-name")!.textContent).toBe("exact allowance");
  expect(head.querySelector(".quota-measure")!.textContent).toBe("0% remaining");
  expect(head.nextElementSibling!.getAttribute("role")).toBe("meter");
  // Names are labels, not headings: the picker has no heading level for them to continue.
  expect(el.querySelector("h1, h2, h3, h4, h5, h6")).toBeNull();
  // A status-only allowance has a name and no value.
  expect(rows[1].querySelector(".quota-meter-head .quota-measure")).toBeNull();
});
