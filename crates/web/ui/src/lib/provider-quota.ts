import { useEffect, useRef, useState } from "react";
import { client } from "./rpc";
import { sameProvider, type ProviderId } from "./provider";
import { QuotaStatus, type QuotaDuration, type QuotaReport } from "@/gen/bruh/web/v1/web_pb";

export type QuotaRead = (
  provider: ProviderId,
  refresh: boolean,
  signal: AbortSignal,
) => Promise<QuotaReport | undefined>;

const readQuota: QuotaRead = async (provider, refresh, signal) =>
  (await client.getProviderQuota({ provider, refresh }, { signal, timeoutMs: 15000 })).report;

type Receipt = { report: QuotaReport; received: number; age: number; freshFor: number };
export type QuotaView = {
  phase: "notRequested" | "loading" | "loaded" | "error";
  report?: QuotaReport;
  age?: number;
  stale: boolean;
};

function milliseconds(duration: QuotaDuration | undefined): number {
  return duration ? Number(duration.seconds) * 1000 + duration.nanos / 1e6 : 0;
}

/** Only human demand starts reads. The timer advances presentation, never I/O. */
export function useProviderQuota(provider: ProviderId | undefined, open: boolean, refresh: number, read: QuotaRead = readQuota): QuotaView {
  const [state, setState] = useState<{
    provider: ProviderId | undefined;
    generation: number;
    phase: QuotaView["phase"];
    receipt?: Receipt;
  }>({ provider, generation: 0, phase: "notRequested" });
  const [now, setNow] = useState(() => performance.now());
  const lastDemand = useRef<{ provider: ProviderId; refresh: number } | undefined>(undefined);
  const previous = useRef<{ provider: ProviderId; receipt: Receipt } | undefined>(undefined);
  // Adjust this component's render state before commit, rather than a shared
  // ref: an abandoned concurrent render must not invalidate the committed read.
  const [demand, setDemand] = useState({ provider, open, refresh, read, generation: 0 });
  let generation = demand.generation;
  if (!sameProvider(demand.provider, provider) || demand.open !== open || demand.refresh !== refresh || demand.read !== read) {
    generation += 1;
    setDemand({ provider, open, refresh, read, generation });
  }

  useEffect(() => {
    if (!open || !provider) return;
    const controller = new AbortController();
    const started = performance.now();
    setState({ provider, generation, phase: "loading" });
    const force = sameProvider(lastDemand.current?.provider, provider) && lastDemand.current?.refresh !== refresh;
    lastDemand.current = { provider, refresh };
    read(provider, force, controller.signal).then((report) => {
      if (controller.signal.aborted) return;
      const received = performance.now();
      const rtt = Math.max(0, received - started);
      setNow(received);
      if (!report) {
        setState({ provider, generation, phase: "error" });
        return;
      }
      const receipt: Receipt = {
        report, received,
        age: milliseconds(report.age) + rtt,
        freshFor: report.status === QuotaStatus.FAILED ? 0 : Math.max(0, milliseconds(report.freshFor) - rtt),
      };
      const old = previous.current;
      if (old && sameProvider(old.provider, provider) && report.snapshot && old.receipt.report.snapshot?.observedAt === report.snapshot.observedAt) {
        const elapsed = Math.max(0, received - old.receipt.received);
        receipt.age = Math.max(receipt.age, old.receipt.age + elapsed);
        receipt.freshFor = Math.min(receipt.freshFor, Math.max(0, old.receipt.freshFor - elapsed));
      }
      previous.current = { provider, receipt };
      setState({ provider, generation, phase: "loaded", receipt });
    }).catch(() => {
      // Quota transport diagnostics are not account UI wording (or login triggers).
      if (!controller.signal.aborted) setState({ provider, generation, phase: "error" });
    });
    return () => controller.abort();
  }, [provider?.type, provider?.name, open, refresh, read, generation]);

  useEffect(() => {
    if (!open || !state.receipt) return;
    const timer = window.setInterval(() => setNow(performance.now()), 1000);
    return () => window.clearInterval(timer);
  }, [open, state.receipt]);

  if (!open || !provider) return { phase: "notRequested", stale: true };
  if (!sameProvider(state.provider, provider) || state.generation !== generation) return { phase: "loading", stale: true };
  const receipt = state.receipt;
  const elapsed = receipt ? Math.max(0, now - receipt.received) : 0;
  return {
    phase: state.phase,
    report: receipt?.report,
    age: receipt?.report.snapshot ? receipt.age + elapsed : undefined,
    stale: !receipt || elapsed >= receipt.freshFor,
  };
}
