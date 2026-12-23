import { useState } from "react";
import { CheckCircle2Icon, CircleDashedIcon, CircleXIcon } from "lucide-react";
import {
  Test,
  TestError,
  TestErrorStack,
  TestName,
  TestResults,
  TestResultsContent,
  TestResultsDuration,
  TestResultsHeader,
  TestResultsProgress,
  TestResultsSummary,
  TestStatus,
  TestSuite,
  TestSuiteContent,
  TestSuiteName,
  TestSuiteStats,
} from "./ai-elements/test-results";
import { CardPreview } from "./card-preview";
import { TestReport_Runner, TestReport_Unit } from "@/gen/bruh/web/v1/effects_pb";
import type { TestReport } from "@/lib/chat";

export const RUNNERS: Partial<Record<TestReport_Runner, string>> = {
  [TestReport_Runner.CARGO]: "cargo test",
  [TestReport_Runner.NEXTEST]: "nextest",
  [TestReport_Runner.GO]: "go test",
  [TestReport_Runner.PYTEST]: "pytest",
  [TestReport_Runner.JEST]: "Jest",
  [TestReport_Runner.VITEST]: "Vitest",
  [TestReport_Runner.BAZEL]: "bazel test",
};
const UNITS = { [TestReport_Unit.PACKAGES]: "packages", [TestReport_Unit.TARGETS]: "targets" } as Partial<Record<TestReport_Unit, "packages" | "targets">>;

const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

const outcomes = [
  { key: "passed", icon: CheckCircle2Icon, color: "text-success" },
  { key: "failed", icon: CircleXIcon, color: "text-destructive" },
  { key: "skipped", icon: CircleDashedIcon, color: "text-warning" },
] as const;

/** A single outcome needs only one count. The bar compares mixed outcomes. */
export function TestResultsCard({ report }: { report: TestReport }) {
  const { passed, failed, skipped, filtered } = report;
  const unit = UNITS[report.unit] ?? "tests";
  const total = passed + failed + skipped;
  const unitWord = unit === "tests" ? "test" : unit === "packages" ? "package" : "target";
  const runner = RUNNERS[report.runner] ?? "Tests";
  const visible = outcomes.filter(({ key }) => report[key] > 0);
  const mixed = visible.length > 1;
  return (
    <TestResults className="test-results-card" summary={{ passed, failed, skipped, total, duration: report.durationMs }} data-failed={failed > 0 || undefined}>
      <TestResultsHeader className="test-results-header">
        <span className="test-results-runner">{runner}</span>
        {mixed && <span className="test-results-unit">{plural(total, unitWord)}</span>}
        <TestResultsSummary className="test-results-summary" data-mixed={mixed || undefined}>
          {total === 0 && (
            <span className="text-warning"><CircleDashedIcon size={14} />No {unit} {filtered ? "matched" : "ran"}</span>
          )}
          {visible.map(({ key, icon: Icon, color }) => (
            <span className={color} key={key}>
              <Icon size={14} />{mixed ? report[key] : plural(total, unitWord)} {key}
            </span>
          ))}
          {!!filtered && <span className="test-results-filtered">{filtered} filtered out</span>}
        </TestResultsSummary>
        <TestResultsDuration className="test-results-duration" />
        {mixed && (
          <TestResultsProgress className="test-results-progress" aria-hidden>
            {visible.map(({ key, color }) => <span key={key} className={color} style={{ flexGrow: report[key] }} />)}
          </TestResultsProgress>
        )}
      </TestResultsHeader>
      <Failures report={report} />
      <Suites report={report} runner={runner} />
    </TestResults>
  );
}

const FAILURE_PREVIEW = 3;
function Failures({ report }: { report: TestReport }) {
  const [all, setAll] = useState(false);
  const { failures, failuresOmitted } = report;
  if (!failures.length && !failuresOmitted) return null;
  return (
    <TestResultsContent className="test-results-content">
      {(all ? failures : failures.slice(0, FAILURE_PREVIEW)).map((failure, index) => (
        <div className="test-results-failure" key={index}>
          <Test name={failure.name} status="failed" className="test-failure-name">
            <TestStatus />
            <TestName />
          </Test>
          {failure.suite && <p className="test-failure-suite">{failure.suite}</p>}
          {failure.message && (
            <TestError className="test-failure-output">
              <CardPreview text={failure.message} label="output">
                {text => <TestErrorStack>{text}</TestErrorStack>}
              </CardPreview>
            </TestError>
          )}
        </div>
      ))}
      {failures.length > FAILURE_PREVIEW && (
        <button type="button" className="text-button test-results-toggle" aria-expanded={all} onClick={() => setAll(!all)}>
          {all ? "Show fewer failures" : `Show ${plural(failures.length - FAILURE_PREVIEW, "more failure")}`}
        </button>
      )}
      {!!failuresOmitted && <p className="test-results-more">{plural(failuresOmitted, "more failure")} omitted</p>}
    </TestResultsContent>
  );
}

function Suites({ report, runner }: { report: TestReport; runner: string }) {
  const { suites, suitesOmitted } = report;
  // A lone unnamed suite (cargo test -q) only repeats the totals.
  if (!suites.length || (suites.length === 1 && !suites[0].name && !suitesOmitted)) return null;
  return (
    <TestSuite name={plural(suites.length + suitesOmitted, "suite")} className="test-suites">
      <TestSuiteName className="test-suites-toggle" />
      <TestSuiteContent>
        {suites.map((suite, index) => {
          const counts = suite.counts;
          const status = suite.failed ? "failed" : counts && !counts.passed ? "skipped" : "passed";
          return (
            <Test key={index} className="test-suite-row" name={suite.name || `${runner} run ${index + 1}`} status={status}>
              <TestStatus role="img" aria-label={status} />
              <TestName className="test-suite-name" title={suite.name ? undefined : "The output did not name this suite"} />
              {counts && <TestSuiteStats className="test-suite-stats" passed={counts.passed} failed={counts.failed} skipped={counts.skipped} />}
            </Test>
          );
        })}
        {!!suitesOmitted && <p className="test-results-more">{plural(suitesOmitted, "more suite")} omitted</p>}
      </TestSuiteContent>
    </TestSuite>
  );
}
