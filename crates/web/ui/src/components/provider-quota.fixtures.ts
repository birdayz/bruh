// Invented normalized data only; no account, credentials, provider parsing or UI expectations.
import { create } from "@bufbuild/protobuf";
import { QuotaReportSchema, QuotaDurationSchema, QuotaErrorSchema, QuotaStatus, QuotaErrorKind } from "@/gen/bruh/web/v1/web_pb";
import type { QuotaRead } from "@/lib/provider-quota";
import type { ProviderId } from "@/lib/provider";

export const facts = () => create(QuotaReportSchema, {
  status: QuotaStatus.READY,
  age: { seconds: 4n }, freshFor: { seconds: 60n },
  snapshot: {
    observedAt: "2026-10-14T12:00:00.123456789Z",
    meters: [
      { sourceLabel: '<img src=x onerror="alert(1)">', sourceGroupLabel: "<b>shared</b>", sourceScopeLabels: ["family A", "other surface"], sourceWindowLabel: "arbitrary window",
        duration: { seconds: 901n, nanos: 123000000 }, measure: { kind: { case: "usedFraction", value: 0.25 } } },
      { sourceLabel: "parent status", measure: { kind: { case: "unknown", value: {} } }, allowed: false, limitReached: true },
      { measure: { kind: { case: "remainingAmount", value: { value: 9007199254740993n } } }, disabled: true },
      { sourceLabel: "exact allowance", applicability: { kind: { case: "models", value: { ids: ["model-a", "alias-a"] } } }, measure: { kind: { case: "usedFraction", value: 1 } }, resetsAt: "2026-10-14T13:00:00Z" },
      { sourceLabel: "overage", applicability: { kind: { case: "allModels", value: {} } }, measure: { kind: { case: "usedFraction", value: 1.125 } } },
      { sourceLabel: "unlimited", measure: { kind: { case: "unlimited", value: {} } } },
    ],
  },
});

export const failedFacts = () => create(QuotaReportSchema, {
  ...facts(), status: QuotaStatus.FAILED, freshFor: create(QuotaDurationSchema, { seconds: 0n }),
  error: create(QuotaErrorSchema, { kind: QuotaErrorKind.TIMEOUT, retryAt: "2026-10-14T12:01:00Z" }),
});

/** Held completions intentionally ignore abort, testing the consumer's late-result guard. */
export class ScriptedQuota {
  calls: { provider: ProviderId; refresh: boolean; signal: AbortSignal; resolve: (value: ReturnType<typeof facts> | undefined) => void; reject: (error: Error) => void }[] = [];
  read: QuotaRead = (provider, refresh, signal) => new Promise((resolve, reject) => {
    this.calls.push({ provider, refresh, signal, resolve, reject });
  });
}
