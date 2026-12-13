import {
  Test,
  TestError,
  TestErrorMessage,
  TestErrorStack,
  TestResults,
  TestResultsContent,
  TestResultsDuration,
  TestResultsHeader,
  TestResultsProgress,
  TestResultsSummary,
  TestSuite,
  TestSuiteContent,
  TestSuiteName,
  TestSuiteStats,
} from "./ai-elements/test-results";
import type { TestReport } from "@/lib/chat";

const RUNNERS: Record<TestReport["runner"], string> = {
  cargo: "cargo test",
  nextest: "nextest",
  go: "go test",
  pytest: "pytest",
  jest: "Jest",
  vitest: "Vitest",
  bazel: "bazel test",
};

const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

/**
 * AI Elements' TestResults for one run a command reported: totals and their
 * bar, each failure with what it printed, then the suites, closed.
 */
export function TestResultsCard({ report }: { report: TestReport }) {
  const total = report.passed + report.failed + report.skipped;
  const unit = report.unit ?? "tests";
  const summary = { passed: report.passed, failed: report.failed, skipped: report.skipped, total, duration: report.duration_ms };
  const failures = report.failures ?? [];
  const suites = report.suites ?? [];
  return (
    <TestResults className="test-results-card" summary={summary} data-failed={report.failed > 0 || undefined}>
      <TestResultsHeader className="test-results-header">
        <div className="test-results-title">
          <span className="test-results-runner">{RUNNERS[report.runner] ?? report.runner}</span>
          <span className="test-results-unit">{plural(total, unit === "tests" ? "test" : unit === "packages" ? "package" : "target")}</span>
        </div>
        <TestResultsSummary />
        <TestResultsDuration />
      </TestResultsHeader>
      {total > 0 && (
        <div className="test-results-progress">
          <TestResultsProgress />
        </div>
      )}
      {(failures.length > 0 || suites.length > 0) && (
        <TestResultsContent className="test-results-content">
          {failures.map((failure) => (
            <div className="test-results-failure" key={`${failure.suite ?? ""}\u0000${failure.name}`}>
              <Test name={failure.name} status="failed" />
              {(failure.message || failure.suite) && (
                <TestError>
                  {failure.suite && <TestErrorMessage>{failure.suite}</TestErrorMessage>}
                  {failure.message && <TestErrorStack>{failure.message}</TestErrorStack>}
                </TestError>
              )}
            </div>
          ))}
          {!!report.failures_omitted && (
            <p className="test-results-more">{plural(report.failures_omitted, "more failure")}</p>
          )}
          {suites.length > 0 && (
            <TestSuite name={plural(suites.length + (report.suites_omitted ?? 0), "suite")} status={report.failed > 0 ? "failed" : "passed"}>
              <TestSuiteName />
              <TestSuiteContent>
                {suites.map((suite) => (
                  <Test key={suite.name} name={suite.name || "unnamed"} status={suite.failed ? "failed" : "passed"} duration={suite.duration_ms}>
                    <span className={suite.failed ? "test-suite-status failed" : "test-suite-status"} aria-hidden />
                    <span className="test-suite-name">{suite.name || "unnamed"}</span>
                    {suite.counts && <TestSuiteStats className="test-suite-stats" {...suite.counts} />}
                  </Test>
                ))}
                {!!report.suites_omitted && <p className="test-results-more">{plural(report.suites_omitted, "more suite")}</p>}
              </TestSuiteContent>
            </TestSuite>
          )}
        </TestResultsContent>
      )}
    </TestResults>
  );
}
