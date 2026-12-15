//! Tests a shell command ran, read from what it printed, for a frontend to show
//! as more than text.
//!
//! Test runners end with lines a reader looks for anyway: libtest's
//! `test result: ok. 12 passed; …`, pytest's `=== 2 failed, 9 passed in 0.4s ===`,
//! Vitest's `Tests  2 failed | 9 passed (11)`. A [`Scan`] reads a command's
//! output line by line as it streams, so the bounded text the model sees can
//! drop the middle of a long run without losing its totals, and remembers the
//! counts, the suites and why each failure failed (cut short). Runners: libtest
//! (`cargo test`), nextest, `go test`, pytest, Jest, Vitest, `bazel test`.
//!
//! Nothing is run and nothing is guessed: a command that names no test runner
//! is not scanned, and a scan that recognises no runner's line reports nothing.

use crate::tool::{TestCounts, TestFailure, TestReport, TestRunner, TestSuite, TestUnit};

/// Suites one report lists at most; the rest are counted.
pub const MAX_SUITES: usize = 64;
/// Failures one report lists at most; the rest are counted.
pub const MAX_FAILURES: usize = 20;
/// Kept of each failure's message.
const MAX_MESSAGE_BYTES: usize = 1500;
const MAX_MESSAGE_LINES: usize = 20;
/// A longer line is read only this far.
const MAX_LINE_BYTES: usize = 8 * 1024;
/// Kept of a suite's or a test's name.
const MAX_NAME_BYTES: usize = 512;
/// Names past the listing remembered, so one seen twice is counted once.
const MAX_OMITTED_NAMES: usize = 4096;
/// libtest results kept for pairing with their names, past which a
/// workspace's binaries go unnamed.
const MAX_CARGO_ROWS: usize = 4096;

/// What ends a failure's message, by the runner that printed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Until {
    /// libtest: the next `---- name stdout ----`, `failures:` or result.
    Cargo,
    /// nextest: the next status line or the summary.
    Nextest,
    /// go: the first line that is not indented, or a subtest's own line.
    Go,
    /// Jest: the next `●` or a file's status.
    Jest,
    /// Vitest: its `⎯⎯⎯` rule or the next failure.
    Vitest,
    /// Bazel: the indented log path that follows.
    Bazel,
}

#[derive(Debug)]
struct Capture {
    failure: usize,
    until: Until,
    lines: usize,
    cut: bool,
}

/// Reads one command's output as it streams; see the module docs.
#[derive(Debug, Default)]
pub struct Scan {
    partial: String,
    overlong: bool,
    runner: Option<TestRunner>,
    counts: TestCounts,
    /// A runner's own summary set the counts; per-test lines no longer add.
    summarised: bool,
    duration_ms: Option<u64>,
    suites: Vec<TestSuite>,
    suites_omitted: usize,
    failures: Vec<TestFailure>,
    failures_omitted: usize,
    /// Tests the runner's filter left out (libtest's `N filtered out`).
    filtered: usize,
    omitted_names: std::collections::HashSet<String>,
    capture: Option<Capture>,
    /// libtest: the binary its next result belongs to (`Running …`).
    cargo_next: Option<String>,
    /// libtest: every binary named, in order, for when results and names
    /// arrive on different streams.
    cargo_names: Vec<String>,
    /// libtest: every binary's result, in order, before naming and capping,
    /// so results and names pair one for one however many there are.
    cargo_rows: Vec<TestSuite>,
    /// Jest: the file now being reported failed, or its failures are being
    /// summed up; only then is a `●` header a test that failed.
    jest_failing: bool,
    /// Jest: the file whose failures follow.
    jest_file: Option<String>,
    /// go: failures waiting for the package that reports them.
    go_waiting: Vec<usize>,
    /// go: a passing or skipped test's line was seen (`-v`), so counts are
    /// of tests; without `-v` go prints only failures, and packages count.
    go_tests: bool,
    /// go -v: the running top-level test and what it logged so far, which
    /// `-v` prints before its `--- FAIL` line rather than after.
    go_log: Option<(String, String)>,
}

impl Scan {
    /// A scan for `command`'s output, when it might run tests.
    pub fn new(command: &str) -> Option<Self> {
        runs_tests(command).then(Self::default)
    }

    /// More output, in any pieces.
    pub fn push(&mut self, chunk: &str) {
        let mut rest = chunk;
        while let Some(at) = rest.find('\n') {
            self.append(&rest[..at]);
            let line = std::mem::take(&mut self.partial);
            self.overlong = false;
            self.line(&line);
            rest = &rest[at + 1..];
        }
        self.append(rest);
    }

    fn append(&mut self, piece: &str) {
        if self.overlong {
            return;
        }
        let room = MAX_LINE_BYTES.saturating_sub(self.partial.len());
        if piece.len() <= room {
            self.partial.push_str(piece);
        } else {
            let mut take = room;
            while take > 0 && !piece.is_char_boundary(take) {
                take -= 1;
            }
            self.partial.push_str(&piece[..take]);
            self.overlong = true;
        }
    }

    /// The report, when a runner's lines were seen.
    pub fn finish(mut self) -> Option<TestReport> {
        let last = std::mem::take(&mut self.partial);
        if !last.is_empty() {
            self.line(&last);
        }
        let runner = self.runner?;
        // A binary with no tests in it says nothing worth a row.
        for row in std::mem::take(&mut self.cargo_rows) {
            if row
                .counts
                .is_some_and(|c| c.passed + c.failed + c.skipped > 0)
            {
                self.suite(row);
            }
        }
        let mut unit = TestUnit::Tests;
        match runner {
            TestRunner::Go if !self.go_tests && !self.summarised => {
                unit = TestUnit::Packages;
                self.counts = TestCounts::default();
                for suite in &self.suites {
                    if suite.failed {
                        self.counts.failed += 1;
                    } else {
                        self.counts.passed += 1;
                    }
                }
            }
            TestRunner::Bazel => unit = TestUnit::Targets,
            _ => {}
        }
        let total = self.counts.passed + self.counts.failed + self.counts.skipped;
        // A run that ran nothing is still worth a report when the runner said
        // so itself (a filter that matched no test); otherwise there was none.
        if total == 0 && self.failures.is_empty() && self.suites.is_empty() && !self.summarised {
            return None;
        }
        for failure in &mut self.failures {
            failure.message = failure.message.trim_end().to_string();
        }
        Some(TestReport {
            runner,
            unit,
            passed: self.counts.passed,
            // Failures listed are tests; so are the counts, unless they count
            // packages or targets.
            failed: if unit == TestUnit::Tests {
                self.counts
                    .failed
                    .max(self.failures.len() + self.failures_omitted)
            } else {
                self.counts.failed
            },
            skipped: self.counts.skipped,
            duration_ms: self.duration_ms,
            suites: self.suites,
            suites_omitted: self.suites_omitted,
            failures: self.failures,
            failures_omitted: self.failures_omitted,
            filtered: self.filtered,
        })
    }

    /// One report from a command's two streams. libtest names each binary on
    /// stderr and reports it on stdout; when those were captured apart, the
    /// names go to the unnamed results in order, if they are as many.
    pub fn finish_pair(mut out: Self, mut err: Self) -> Option<TestReport> {
        for scan in [&mut out, &mut err] {
            let last = std::mem::take(&mut scan.partial);
            if !last.is_empty() {
                scan.line(&last);
            }
        }
        let unnamed = out.cargo_rows.iter().filter(|s| s.name.is_empty()).count();
        if unnamed > 0 && err.cargo_names.len() == unnamed {
            let mut names = err.cargo_names.iter();
            for row in out.cargo_rows.iter_mut().filter(|s| s.name.is_empty()) {
                row.name = names.next().cloned().unwrap_or_default();
            }
        }
        out.absorb(err);
        out.finish()
    }

    /// The other stream's findings, as if they came on this one, before the
    /// totals are worked out once: a runner's summary on one stream and its
    /// failures on the other (Vitest) count those failures once.
    fn absorb(&mut self, other: Self) {
        self.counts = match (self.summarised, other.summarised) {
            (true, false) => self.counts,
            (false, true) => other.counts,
            _ => self.counts.plus(other.counts),
        };
        self.summarised |= other.summarised;
        self.duration_ms = match (self.duration_ms, other.duration_ms) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (x, y) => x.or(y),
        };
        if self.runner.is_none() {
            self.runner = other.runner;
        }
        self.go_tests |= other.go_tests;
        self.cargo_rows.extend(other.cargo_rows);
        for suite in other.suites {
            self.suite(suite);
        }
        self.suites_omitted += other.suites_omitted;
        for failure in other.failures {
            let seen = self
                .failures
                .iter()
                .position(|f| f.name == failure.name && f.suite == failure.suite);
            match seen {
                Some(i) if self.failures[i].message.is_empty() => {
                    self.failures[i].message = failure.message
                }
                Some(_) => {}
                None if self.failures.len() < MAX_FAILURES => self.failures.push(failure),
                None => self.failures_omitted += 1,
            }
        }
        self.failures_omitted += other.failures_omitted;
        self.filtered += other.filtered;
    }

    /// A runner's own totals for one run: they replace what per-test lines
    /// inferred so far, and add to the totals of runs before.
    fn summary(&mut self, counts: TestCounts, duration: Option<u64>) {
        if self.summarised {
            self.counts = self.counts.plus(counts);
            self.add(duration);
        } else {
            self.counts = counts;
            self.duration_ms = duration;
        }
        self.summarised = true;
    }

    fn line(&mut self, raw: &str) {
        let line = strip_ansi(raw);
        let line = line.trim_end();
        let t = line.trim_start();
        if let Some(capture) = &self.capture
            && ends(capture.until, line, t)
        {
            self.capture = None;
        }
        if self.recognise(line, t) {
            return;
        }
        if let Some(capture) = &mut self.capture {
            if capture.lines == 0 && t.is_empty() {
                return;
            }
            let failure = &mut self.failures[capture.failure];
            if capture.lines >= MAX_MESSAGE_LINES
                || failure.message.len() + line.len() > MAX_MESSAGE_BYTES
            {
                if !capture.cut {
                    failure.message.push('…');
                    capture.cut = true;
                }
                return;
            }
            failure
                .message
                .push_str(if matches!(capture.until, Until::Go | Until::Bazel) {
                    t
                } else {
                    line
                });
            failure.message.push('\n');
            capture.lines += 1;
        }
    }

    /// Takes a line one of the runners prints about its tests.
    fn recognise(&mut self, line: &str, t: &str) -> bool {
        // Inside nextest's output for a failure, libtest's own lines (`test x
        // ... FAILED`, `test result:`) are what it printed, not results.
        let in_nextest = self
            .capture
            .as_ref()
            .is_some_and(|c| c.until == Until::Nextest);
        (!in_nextest && self.cargo(t))
            || self.nextest(t)
            || self.go(line, t)
            || self.pytest(t)
            || self.jest(line, t)
            || self.vitest(t)
            || self.bazel(t)
    }

    fn found(&mut self, runner: TestRunner) {
        self.runner.get_or_insert(runner);
    }

    fn suite(&mut self, mut suite: TestSuite) {
        suite.name = cut(&suite.name, MAX_NAME_BYTES);
        if let Some(old) = self
            .suites
            .iter_mut()
            .find(|s| !suite.name.is_empty() && s.name == suite.name)
        {
            old.failed |= suite.failed;
            match (&mut old.counts, suite.counts) {
                (Some(old), Some(new)) => {
                    old.passed += new.passed;
                    old.failed += new.failed;
                    old.skipped += new.skipped;
                }
                (old @ None, new) => *old = new,
                _ => {}
            }
            return;
        }
        if self.suites.len() < MAX_SUITES {
            self.suites.push(suite);
        } else {
            self.suites_omitted += 1;
        }
    }

    /// The failure called `name`, new or already seen; its message follows
    /// when `until` says how it ends.
    fn failure(&mut self, name: &str, suite: Option<&str>, until: Option<Until>) -> Option<usize> {
        let name = cut(name.trim(), MAX_NAME_BYTES);
        let name = name.as_str();
        let key = format!("{}\0{name}", suite.unwrap_or_default());
        if self.omitted_names.contains(&key) {
            // Counted already, past the listing.
            self.capture = None;
            return None;
        }
        // The same test of the same suite: libtest names a failure twice, and
        // nextest lists its failures again after the summary. A test of the
        // same name in another binary, package or file is another failure.
        let suite_of = suite.filter(|s| !s.is_empty());
        let index = match self.failures.iter().position(|f| {
            f.name == name
                && (suite_of.is_none() || f.suite.is_none() || f.suite.as_deref() == suite_of)
        }) {
            // Seen again (a runner lists its failures twice): what it printed
            // is said already, so nothing more is added to it.
            Some(index) if !self.failures[index].message.is_empty() => {
                self.capture = None;
                return Some(index);
            }
            Some(index) => index,
            None if self.failures.len() < MAX_FAILURES => {
                self.failures.push(TestFailure {
                    name: name.into(),
                    suite: suite
                        .filter(|s| !s.is_empty())
                        .map(|s| cut(s, MAX_NAME_BYTES)),
                    message: String::new(),
                });
                self.failures.len() - 1
            }
            None => {
                self.failures_omitted += 1;
                if self.omitted_names.len() < MAX_OMITTED_NAMES {
                    self.omitted_names.insert(key);
                }
                self.capture = None;
                return None;
            }
        };
        self.capture = until.map(|until| Capture {
            failure: index,
            until,
            lines: 0,
            cut: false,
        });
        Some(index)
    }

    fn add(&mut self, duration: Option<u64>) {
        if let Some(ms) = duration {
            self.duration_ms = Some(self.duration_ms.unwrap_or(0) + ms);
        }
    }

    // libtest, as `cargo test` prints it.
    fn cargo(&mut self, t: &str) -> bool {
        if let Some(rest) = t.strip_prefix("Running ")
            && let Some((path, binary)) = rest.rsplit_once(" (")
        {
            let path = path.strip_prefix("unittests ").unwrap_or(path);
            let binary = binary
                .trim_end_matches(')')
                .rsplit('/')
                .next()
                .unwrap_or("");
            let crate_name = binary.rsplit_once('-').map_or(binary, |(name, _)| name);
            let name = format!("{crate_name} {path}").trim().to_string();
            self.cargo_names.push(name.clone());
            self.cargo_next = Some(name);
            return true;
        }
        if let Some(name) = t.strip_prefix("Doc-tests ") {
            let name = format!("{} doc-tests", name.trim());
            self.cargo_names.push(name.clone());
            self.cargo_next = Some(name);
            return true;
        }
        if let Some(rest) = t.strip_prefix("test result: ") {
            let counts = TestCounts {
                passed: number_before(rest, " passed").unwrap_or(0),
                failed: number_before(rest, " failed").unwrap_or(0),
                skipped: number_before(rest, " ignored").unwrap_or(0),
            };
            if !rest.contains(" passed") {
                return false;
            }
            let duration = rest
                .split_once("finished in ")
                .and_then(|(_, d)| duration(d));
            self.filtered += number_before(rest, " filtered out").unwrap_or(0);
            self.found(TestRunner::Cargo);
            self.summary(counts, duration);
            let name = self.cargo_next.take().unwrap_or_default();
            // Every result is a row, even a binary's with no tests, and none
            // is capped yet, so results line up with the binaries' names one
            // for one when those came on the other stream
            // ([`Self::finish_pair`]); empty ones go at the end.
            if self.cargo_rows.len() < MAX_CARGO_ROWS {
                self.cargo_rows.push(TestSuite {
                    name,
                    failed: counts.failed > 0,
                    counts: Some(counts),
                    duration_ms: duration,
                });
            }
            return true;
        }
        if let Some(name) = t
            .strip_prefix("---- ")
            .and_then(|r| r.strip_suffix(" stdout ----"))
        {
            self.found(TestRunner::Cargo);
            let suite = self.cargo_next.clone();
            self.failure(name, suite.as_deref(), Some(Until::Cargo));
            return true;
        }
        if let Some(name) = t
            .strip_prefix("test ")
            .and_then(|r| r.strip_suffix(" ... FAILED"))
        {
            self.found(TestRunner::Cargo);
            let suite = self.cargo_next.clone();
            self.failure(name, suite.as_deref(), None);
            return true;
        }
        false
    }

    fn nextest(&mut self, t: &str) -> bool {
        if let Some(rest) = t.strip_prefix("Summary [") {
            let Some((time, counts)) = rest.split_once(']') else {
                return false;
            };
            if !counts.contains(" run") {
                return false;
            }
            self.found(TestRunner::Nextest);
            let totals = TestCounts {
                passed: number_before(counts, " passed").unwrap_or(0),
                failed: number_before(counts, " failed").unwrap_or(0)
                    + number_before(counts, " timed out").unwrap_or(0),
                skipped: number_before(counts, " skipped").unwrap_or(0),
            };
            self.summary(totals, duration(time.trim()));
            // After the summary nextest lists the failures again: names only.
            self.capture = None;
            return true;
        }
        for status in ["FAIL [", "TIMEOUT [", "SIGSEGV [", "SIGABRT [", "SIGKILL ["] {
            if let Some(rest) = t.strip_prefix(status)
                && let Some((_, test)) = rest.split_once("] ")
            {
                self.found(TestRunner::Nextest);
                let (binary, name) = test.trim().split_once(' ').unwrap_or(("", test.trim()));
                self.failure(name, Some(binary), Some(Until::Nextest));
                return true;
            }
        }
        // Its output headers frame the message rather than belong to it.
        self.capture
            .as_ref()
            .is_some_and(|c| c.until == Until::Nextest)
            && (t.starts_with("──── STD") || t.starts_with("--- STD"))
    }

    fn go(&mut self, line: &str, t: &str) -> bool {
        // Top-level tests only: a subtest's line is indented under its parent.
        for (prefix, status) in [
            ("--- FAIL: ", 'f'),
            ("--- PASS: ", 'p'),
            ("--- SKIP: ", 's'),
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let name = rest.split_once(" (").map_or(rest, |(n, _)| n);
                self.found(TestRunner::Go);
                self.go_tests |= status != 'f';
                if !self.summarised {
                    match status {
                        'f' => self.counts.failed += 1,
                        'p' => self.counts.passed += 1,
                        _ => self.counts.skipped += 1,
                    }
                }
                let logged = match self.go_log.take() {
                    Some((running, log)) if running == name => log,
                    _ => String::new(),
                };
                if status == 'f'
                    && let Some(index) = self.failure(name, None, Some(Until::Go))
                {
                    self.go_waiting.push(index);
                    let failure = &mut self.failures[index];
                    if failure.message.is_empty() && !logged.is_empty() {
                        failure.message = logged;
                        // What follows is already said.
                        self.capture = None;
                    }
                }
                return true;
            }
        }
        if let Some(name) = line.strip_prefix("=== RUN ") {
            let name = name.trim();
            if !name.contains('/') {
                self.go_log = Some((name.into(), String::new()));
            }
            return true;
        }
        if line.starts_with("=== ") && self.go_log.is_some() {
            return true;
        }
        if self.capture.is_none()
            && line.starts_with([' ', '\t'])
            && !t.starts_with("--- ")
            && let Some((_, log)) = &mut self.go_log
        {
            if log.len() + t.len() < MAX_MESSAGE_BYTES && log.lines().count() < MAX_MESSAGE_LINES {
                log.push_str(t);
                log.push('\n');
            }
            return true;
        }
        if t.starts_with("--- ")
            && line.starts_with(' ')
            && t[4..].starts_with(['F', 'P', 'S'])
            && t.contains(": ")
        {
            // A subtest's line: not a test of its own here, and not message.
            return self.runner == Some(TestRunner::Go);
        }
        let (status, rest) = if let Some(rest) = line.strip_prefix("ok  \t") {
            (false, rest)
        } else if let Some(rest) = line.strip_prefix("FAIL\t") {
            (true, rest)
        } else {
            return false;
        };
        let mut fields = rest.split('\t');
        let package = fields.next().unwrap_or("").trim();
        if package.is_empty() {
            return false;
        }
        let time = fields.next().map(str::trim).and_then(duration);
        self.found(TestRunner::Go);
        for index in std::mem::take(&mut self.go_waiting) {
            self.failures[index]
                .suite
                .get_or_insert_with(|| package.into());
        }
        self.add(time);
        self.suite(TestSuite {
            name: package.into(),
            failed: status,
            counts: None,
            duration_ms: time,
        });
        true
    }

    fn pytest(&mut self, t: &str) -> bool {
        for prefix in ["FAILED ", "ERROR "] {
            if let Some(rest) = t.strip_prefix(prefix) {
                let (node, message) = rest.split_once(" - ").unwrap_or((rest, ""));
                let node = node.trim();
                if !(node.contains("::") || node.ends_with(".py")) {
                    return false;
                }
                let file = node.split("::").next().unwrap_or(node);
                self.found(TestRunner::Pytest);
                if let Some(index) = self.failure(node, Some(file), None) {
                    let failure = &mut self.failures[index];
                    if failure.message.is_empty() {
                        failure.message = cut(message, MAX_MESSAGE_BYTES);
                    }
                }
                return true;
            }
        }
        // Verbose: `tests/test_x.py::test_y PASSED [ 10%]`.
        let mut words = t.split_whitespace();
        if let (Some(node), Some(status)) = (words.next(), words.next())
            && node.contains("::")
            && let Some(kind) = match status {
                "PASSED" | "XPASS" => Some('p'),
                "FAILED" | "ERROR" => Some('f'),
                "SKIPPED" | "XFAIL" => Some('s'),
                _ => None,
            }
        {
            let file = node.split("::").next().unwrap_or(node);
            self.found(TestRunner::Pytest);
            let mut counts = TestCounts::default();
            match kind {
                'p' => counts.passed = 1,
                'f' => counts.failed = 1,
                _ => counts.skipped = 1,
            }
            if !self.summarised {
                self.counts.passed += counts.passed;
                self.counts.failed += counts.failed;
                self.counts.skipped += counts.skipped;
            }
            self.suite(TestSuite {
                name: file.into(),
                failed: kind == 'f',
                counts: Some(counts),
                duration_ms: None,
            });
            return true;
        }
        // `==== 2 failed, 9 passed, 1 skipped in 0.41s ====`, or bare with -q.
        let inner = t.trim_matches(|c| c == '=' || c == ' ');
        let Some((parts, time)) = inner.rsplit_once(" in ") else {
            return false;
        };
        let mut counts = TestCounts::default();
        let mut any = false;
        for part in parts.split(", ") {
            let Some((n, word)) = part.trim().split_once(' ') else {
                return false;
            };
            let Ok(n) = n.parse::<usize>() else {
                return false;
            };
            match word {
                "passed" | "xpassed" => counts.passed += n,
                "failed" | "error" | "errors" => counts.failed += n,
                "skipped" | "xfailed" => counts.skipped += n,
                "deselected" | "warning" | "warnings" | "rerun" => {}
                _ => return false,
            }
            any = true;
        }
        let time = time.split_whitespace().next().and_then(duration);
        if !any || time.is_none() {
            return false;
        }
        self.found(TestRunner::Pytest);
        self.summary(counts, time);
        true
    }

    fn jest(&mut self, line: &str, t: &str) -> bool {
        if let Some(rest) = t.strip_prefix("Tests:")
            && rest.contains(" total")
        {
            self.found(TestRunner::Jest);
            self.jest_failing = false;
            let totals = TestCounts {
                passed: number_before(rest, " passed").unwrap_or(0),
                failed: number_before(rest, " failed").unwrap_or(0),
                skipped: number_before(rest, " skipped").unwrap_or(0)
                    + number_before(rest, " todo").unwrap_or(0),
            };
            self.summary(totals, None);
            return true;
        }
        if self.runner == Some(TestRunner::Jest)
            && let Some(rest) = t.strip_prefix("Time:")
        {
            if let Some(ms) = rest.split(',').next().and_then(|d| duration(d.trim())) {
                self.add(Some(ms));
            }
            return true;
        }
        if t.starts_with("Test Suites:") || t.starts_with("Snapshots:") {
            return self.runner == Some(TestRunner::Jest);
        }
        // `PASS src/a.test.ts (1.2 s)`, flush left; Vitest indents its own and
        // names a test with ` > `.
        for (prefix, failed) in [("PASS ", false), ("FAIL ", true)] {
            if let Some(rest) = line.strip_prefix(prefix)
                && !rest.contains(" > ")
                && !rest.starts_with(' ')
            {
                let (file, time) = match rest.split_once(" (") {
                    Some((file, time)) => (file, duration(time.trim_end_matches(')'))),
                    None => (rest, None),
                };
                let file = file.trim();
                if file.is_empty() || file.contains(char::is_whitespace) {
                    return false;
                }
                self.found(TestRunner::Jest);
                self.jest_file = Some(file.into());
                self.jest_failing = failed;
                self.suite(TestSuite {
                    name: file.into(),
                    failed,
                    counts: None,
                    duration_ms: time,
                });
                return true;
            }
        }
        if t == "Summary of all failing tests" && self.runner == Some(TestRunner::Jest) {
            self.jest_failing = true;
            return true;
        }
        // A test that failed, under a failing file: not `● Console`, which
        // Jest prints under any file whose tests logged, passing or not.
        if let Some(name) = t.strip_prefix("● ")
            && self.runner == Some(TestRunner::Jest)
        {
            if self.jest_failing && name != "Console" {
                let file = self.jest_file.clone();
                self.failure(name, file.as_deref(), Some(Until::Jest));
            } else {
                self.capture = None;
            }
            return true;
        }
        false
    }

    fn vitest(&mut self, t: &str) -> bool {
        // `Tests  2 failed | 1009 passed | 1 skipped (1012)`
        if let Some(rest) = t.strip_prefix("Tests ")
            && let Some((parts, _)) = rest.rsplit_once(" (")
        {
            let mut counts = TestCounts::default();
            for part in parts.split('|') {
                let Some((n, word)) = part.trim().split_once(' ') else {
                    return false;
                };
                let Ok(n) = n.parse::<usize>() else {
                    return false;
                };
                match word.trim() {
                    "passed" => counts.passed += n,
                    "failed" => counts.failed += n,
                    "skipped" | "todo" => counts.skipped += n,
                    _ => return false,
                }
            }
            self.found(TestRunner::Vitest);
            self.summary(counts, None);
            return true;
        }
        if t.starts_with("Test Files ") && t.ends_with(')') {
            return true;
        }
        if let Some(rest) = t.strip_prefix("Duration ")
            && self.runner == Some(TestRunner::Vitest)
        {
            self.add(rest.split_whitespace().next().and_then(duration));
            return true;
        }
        // ` ✓ src/a.test.ts (3 tests) 51ms`, ` ❯ src/b.test.ts (5 tests | 1 failed) 20ms`
        if let Some(rest) = t
            .strip_prefix("✓ ")
            .or_else(|| t.strip_prefix("❯ "))
            .or_else(|| t.strip_prefix("× "))
            && let Some((file, rest)) = rest.split_once(" (")
            && let Some((inside, after)) = rest.split_once(')')
            && let Some(total) = number_before(inside, " test")
        {
            let failed = number_before(inside, " failed").unwrap_or(0);
            let skipped = number_before(inside, " skipped").unwrap_or(0);
            self.found(TestRunner::Vitest);
            self.suite(TestSuite {
                name: file.trim().into(),
                failed: failed > 0,
                counts: Some(TestCounts {
                    passed: total.saturating_sub(failed + skipped),
                    failed,
                    skipped,
                }),
                duration_ms: duration(after.trim()),
            });
            return true;
        }
        // ` FAIL  src/b.test.ts > group > name`
        if let Some(rest) = t.strip_prefix("FAIL ")
            && (rest.starts_with(' ') || self.runner == Some(TestRunner::Vitest))
        {
            let rest = rest.trim();
            let (file, name) = rest.split_once(" > ").unwrap_or((rest, rest));
            self.found(TestRunner::Vitest);
            self.failure(name, Some(file.trim()), Some(Until::Vitest));
            return true;
        }
        false
    }

    fn bazel(&mut self, t: &str) -> bool {
        if !(t.starts_with("//") || t.starts_with('@')) {
            return false;
        }
        let Some((target, rest)) = t.split_once(char::is_whitespace) else {
            return false;
        };
        let rest = rest.trim_start();
        let rest = rest.strip_prefix("(cached) ").unwrap_or(rest);
        let (kind, after) = [
            ("PASSED", 'p'),
            ("FLAKY", 'p'),
            ("FAILED TO BUILD", 'f'),
            ("FAILED", 'f'),
            ("TIMEOUT", 'f'),
            ("INCOMPLETE", 'f'),
            ("NO STATUS", 's'),
            ("SKIPPED", 's'),
        ]
        .iter()
        .find_map(|(word, kind)| rest.strip_prefix(word).map(|after| (*kind, after)))
        .unwrap_or(('?', ""));
        if kind == '?' {
            return false;
        }
        let time = after
            .rsplit_once(" in ")
            .and_then(|(_, d)| duration(d.trim()));
        self.found(TestRunner::Bazel);
        match kind {
            'p' => self.counts.passed += 1,
            'f' => self.counts.failed += 1,
            _ => self.counts.skipped += 1,
        }
        self.suite(TestSuite {
            name: target.into(),
            failed: kind == 'f',
            counts: None,
            duration_ms: time,
        });
        if kind == 'f' {
            self.failure(target, None, Some(Until::Bazel));
        }
        true
    }
}

/// Whether `line` ends a failure's message rather than continuing it.
fn ends(until: Until, line: &str, t: &str) -> bool {
    match until {
        Until::Cargo => {
            t.starts_with("---- ")
                || t == "failures:"
                || t == "successes:"
                || t.starts_with("test result: ")
        }
        Until::Nextest => {
            [
                "PASS [",
                "FAIL [",
                "SKIP [",
                "TIMEOUT [",
                "SIGSEGV [",
                "SIGABRT [",
                "Summary [",
                "Cancelling",
            ]
            .iter()
            .any(|p| t.starts_with(p))
                || t.starts_with("────────────")
        }
        Until::Go => !line.starts_with([' ', '\t']) || t.starts_with("--- "),
        Until::Jest => {
            t.starts_with("● ")
                || line.starts_with("PASS ")
                || line.starts_with("FAIL ")
                || t.starts_with("Tests:")
                || t.starts_with("Test Suites:")
        }
        Until::Vitest => {
            t.contains("⎯⎯⎯") || t.starts_with("FAIL ") || t.starts_with("Test Files ")
        }
        Until::Bazel => !(line.starts_with([' ', '\t']) && t.starts_with('/')),
    }
}

/// Whether `command` runs a test runner, as the shell parse reads it: a
/// program named `pytest`, `jest`, `vitest` and the like, or one whose first
/// arguments say `test` (`cargo test`, `go test`, `npm test`, `npm run
/// test:unit`, `bazel test`, `just test`, `uv run pytest`, `python -m
/// pytest`). Reading a test file (`cat tests.rs`) is not running tests.
pub fn runs_tests(command: &str) -> bool {
    // Programs that are test runners themselves.
    const RUNNERS: [&str; 6] = [
        "pytest",
        "py.test",
        "jest",
        "vitest",
        "nextest",
        "cargo-nextest",
    ];
    // Programs that run tests when told to: `test` (or `test:…`, a runner's
    // name) among their first words. `grep test` and `cat tests.rs` are not.
    const LAUNCHERS: [&str; 22] = [
        "cargo", "go", "npm", "pnpm", "yarn", "bun", "deno", "npx", "pnpx", "bunx", "bazel",
        "bazelisk", "just", "make", "uv", "python", "python3", "poetry", "pdm", "hatch", "tox",
        "nox",
    ];
    let names_tests =
        |word: &str| word == "test" || word.starts_with("test:") || RUNNERS.contains(&word);
    bruh_shell::invocations(command)
        .iter()
        .any(|invocation| match invocation.name.as_deref() {
            Some(name) if RUNNERS.contains(&name) => true,
            Some(name) if LAUNCHERS.contains(&name) => invocation
                .args
                .iter()
                .take(3)
                .flatten()
                .any(|arg| names_tests(arg)),
            _ => false,
        })
}

/// The report for output already in hand (a remote shell's).
pub fn of_text(command: &str, text: &str) -> Option<TestReport> {
    let mut scan = Scan::new(command)?;
    scan.push(text);
    scan.finish()
}

/// The number written just before `word`: `number_before("3 passed", " passed")`.
fn number_before(text: &str, word: &str) -> Option<usize> {
    let at = text.find(word)?;
    let digits: String = text[..at]
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.chars().rev().collect::<String>().parse().ok()
}

/// `0.41s`, `1.2 s`, `51ms`, `2m`, `[   1.234s]` inner text; milliseconds.
fn duration(text: &str) -> Option<u64> {
    let text = text.trim().trim_start_matches('(').trim_end_matches(')');
    let digits = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let number: f64 = text[..digits].parse().ok()?;
    let unit = text[digits..].trim_start();
    let ms = if unit.starts_with("ms") {
        number
    } else if unit.starts_with('s') {
        number * 1000.0
    } else if unit.starts_with('m') {
        number * 60_000.0
    } else {
        return None;
    };
    Some(ms.round() as u64)
}

fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.trim().to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", text[..end].trim_end())
}

/// The text without terminal colour and cursor sequences.
fn strip_ansi(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                // An operating system command, to BEL or ST.
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {
                chars.next();
            }
        }
    }
    out.into()
}

#[cfg(test)]
mod tests;
