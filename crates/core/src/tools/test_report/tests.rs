use super::*;

fn scan(command: &str, output: &str) -> TestReport {
    of_text(command, output).unwrap_or_else(|| panic!("no report for:\n{output}"))
}

fn names(report: &TestReport) -> Vec<&str> {
    report.failures.iter().map(|f| f.name.as_str()).collect()
}

#[test]
fn only_a_command_that_names_a_runner_is_scanned() {
    assert!(Scan::new("ls -la").is_none());
    assert!(Scan::new("cargo test -p bruh-core").is_some());
    assert!(Scan::new("npx jest").is_some());
    assert!(Scan::new("bazel test //...").is_some());
    // Named, but nothing a runner prints.
    assert!(of_text("echo test", "test\n").is_none());
}

#[test]
fn libtest_sums_its_binaries_and_keeps_each_failures_output() {
    let out = "\
   Compiling bruh-core v0.1.0
    Finished \u{60}test\u{60} profile [unoptimized + debuginfo] target(s) in 9.12s
     Running unittests src/lib.rs (target/debug/deps/bruh_core-0f3e9a1b2c3d4e5f)

running 3 tests
test retry::tests::times ... ok
test agent::tests::stamps ... FAILED
test agent::tests::slow ... ignored

failures:

---- agent::tests::stamps stdout ----

thread 'agent::tests::stamps' panicked at crates/core/src/agent.rs:10:5:
assertion \u{60}left == right\u{60} failed
  left: 1
 right: 2


failures:
    agent::tests::stamps

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.25s

     Running tests/attach.rs (target/debug/deps/attach-816a655d3c89e933)

running 2 tests
..
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.50s

   Doc-tests bruh_core

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
    let report = scan("cargo test", out);
    assert_eq!(report.runner, TestRunner::Cargo);
    assert_eq!((report.passed, report.failed, report.skipped), (3, 1, 1));
    assert_eq!(report.duration_ms, Some(1750));
    let suites: Vec<_> = report.suites.iter().map(|s| (s.name.as_str(), s.failed)).collect();
    // A binary with no tests is not a row.
    assert_eq!(suites, [("bruh_core src/lib.rs", true), ("attach tests/attach.rs", false)]);
    assert_eq!(names(&report), ["agent::tests::stamps"]);
    let failure = &report.failures[0];
    assert_eq!(failure.suite.as_deref(), Some("bruh_core src/lib.rs"));
    assert!(failure.message.starts_with("thread 'agent::tests::stamps' panicked"), "{}", failure.message);
    assert!(failure.message.ends_with(" right: 2"), "{}", failure.message);
}

#[test]
fn libtest_names_its_binaries_from_the_other_stream() {
    let mut out = Scan::new("cargo test").unwrap();
    let mut err = Scan::new("cargo test").unwrap();
    err.push("     Running unittests src/lib.rs (target/debug/deps/a-1)\n     Running tests/b.rs (target/debug/deps/b-2)\n");
    out.push("running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n");
    out.push("running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n");
    let report = Scan::finish_pair(out, err).unwrap();
    let suites: Vec<_> = report.suites.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(suites, ["a src/lib.rs", "b tests/b.rs"]);
    assert_eq!(report.passed, 2);
}

#[test]
fn lines_split_across_chunks_and_colour_codes_are_read_whole() {
    let mut scan = Scan::new("npx vitest run").unwrap();
    for piece in ["\u{1b}[2m      Tests \u{1b}[22m \u{1b}[1m\u{1b}[31m2 fai", "led\u{1b}[39m\u{1b}[22m | \u{1b}[1m\u{1b}[32m9 passed\u{1b}[39m (11)\n"] {
        scan.push(piece);
    }
    let report = scan.finish().unwrap();
    assert_eq!((report.runner, report.passed, report.failed), (TestRunner::Vitest, 9, 2));
}

#[test]
fn nextest_takes_its_summary_and_its_failures() {
    let out = "\
    Starting 4 tests across 2 binaries
        PASS [   0.004s] bruh-core retry::tests::a
        FAIL [   0.010s] bruh-core agent::tests::b
──── STDOUT:             bruh-core agent::tests::b
running 1 test
──── STDERR:             bruh-core agent::tests::b
thread 'agent::tests::b' panicked at src/agent.rs:3:1:
boom
        SKIP [   0.000s] bruh-web tests::c
────────────
     Summary [   1.234s] 4 tests run: 2 passed, 1 failed, 1 skipped
";
    let report = scan("cargo nextest run", out);
    assert_eq!(report.runner, TestRunner::Nextest);
    assert_eq!((report.passed, report.failed, report.skipped, report.duration_ms), (2, 1, 1, Some(1234)));
    assert_eq!(names(&report), ["agent::tests::b"]);
    assert_eq!(report.failures[0].suite.as_deref(), Some("bruh-core"));
    assert_eq!(report.failures[0].message, "running 1 test\nthread 'agent::tests::b' panicked at src/agent.rs:3:1:\nboom");
}

#[test]
fn go_counts_tests_with_v_and_packages_without() {
    let verbose = "\
=== RUN   TestParse
--- PASS: TestParse (0.00s)
=== RUN   TestServe
    serve_test.go:12: got 404, want 200
--- FAIL: TestServe (0.01s)
    --- FAIL: TestServe/root (0.00s)
        serve_test.go:20: nope
--- SKIP: TestSlow (0.00s)
FAIL
FAIL\texample.com/web\t0.020s
ok  \texample.com/parse\t(cached)
";
    let report = scan("go test -v ./...", verbose);
    assert_eq!((report.unit, report.passed, report.failed, report.skipped), (TestUnit::Tests, 1, 1, 1));
    assert_eq!(names(&report), ["TestServe"]);
    let failure = &report.failures[0];
    assert_eq!(failure.suite.as_deref(), Some("example.com/web"));
    assert_eq!(failure.message, "serve_test.go:12: got 404, want 200");
    let suites: Vec<_> = report.suites.iter().map(|s| (s.name.as_str(), s.failed)).collect();
    assert_eq!(suites, [("example.com/web", true), ("example.com/parse", false)]);

    let quiet = "\
--- FAIL: TestServe (0.01s)
    serve_test.go:12: got 404, want 200
FAIL
FAIL\texample.com/web\t0.020s
ok  \texample.com/parse\t0.003s
?   \texample.com/cmd\t[no test files]
";
    let report = scan("go test ./...", quiet);
    assert_eq!((report.unit, report.passed, report.failed), (TestUnit::Packages, 1, 1));
    assert_eq!(names(&report), ["TestServe"]);
}

#[test]
fn pytest_reads_its_summary_short_failures_and_verbose_files() {
    let out = "\
============================= test session starts ==============================
tests/test_a.py::test_one PASSED                                         [ 33%]
tests/test_a.py::test_two FAILED                                         [ 66%]
tests/test_b.py::test_three SKIPPED (no network)                         [100%]
=========================== short test summary info ============================
FAILED tests/test_a.py::test_two - AssertionError: assert 1 == 2
ERROR tests/test_c.py - ModuleNotFoundError: No module named 'x'
=================== 1 failed, 1 passed, 1 skipped, 1 error in 0.41s ===================
";
    let report = scan("uv run pytest -v", out);
    assert_eq!(report.runner, TestRunner::Pytest);
    assert_eq!((report.passed, report.failed, report.skipped, report.duration_ms), (1, 2, 1, Some(410)));
    assert_eq!(names(&report), ["tests/test_a.py::test_two", "tests/test_c.py"]);
    assert_eq!(report.failures[0].suite.as_deref(), Some("tests/test_a.py"));
    assert_eq!(report.failures[0].message, "AssertionError: assert 1 == 2");
    let suites: Vec<_> = report.suites.iter().map(|s| (s.name.as_str(), s.counts.unwrap())).collect();
    assert_eq!(suites[0], ("tests/test_a.py", TestCounts { passed: 1, failed: 1, skipped: 0 }));
    // -q prints the totals bare.
    let report = scan("pytest -q", "..F\n3 passed in 0.12s\n");
    assert_eq!((report.passed, report.duration_ms), (3, Some(120)));
}

#[test]
fn jest_reads_files_failures_and_totals() {
    let out = "\
PASS src/a.test.ts
FAIL src/b.test.ts (1.2 s)
  ● Settings › keeps the panel open

    expect(received).toBe(expected) // Object.is equality

    Expected: true
    Received: false

      12 |   it(\"keeps the panel open\", () => {

  ● Settings › closes on escape

    TypeError: x is not a function

Test Suites: 1 failed, 1 passed, 2 total
Tests:       2 failed, 1 skipped, 5 passed, 8 total
Snapshots:   0 total
Time:        3.456 s
";
    let report = scan("npx jest", out);
    assert_eq!(report.runner, TestRunner::Jest);
    assert_eq!((report.passed, report.failed, report.skipped, report.duration_ms), (5, 2, 1, Some(3456)));
    assert_eq!(names(&report), ["Settings › keeps the panel open", "Settings › closes on escape"]);
    assert_eq!(report.failures[0].suite.as_deref(), Some("src/b.test.ts"));
    assert!(report.failures[0].message.starts_with("    expect(received)"), "{}", report.failures[0].message);
    assert_eq!(report.failures[1].message, "    TypeError: x is not a function");
    let suites: Vec<_> = report.suites.iter().map(|s| (s.name.as_str(), s.failed)).collect();
    assert_eq!(suites, [("src/a.test.ts", false), ("src/b.test.ts", true)]);
}

#[test]
fn vitest_reads_files_failures_and_totals() {
    let out = "\
 ✓ src/a.test.ts (3 tests) 51ms
 ❯ src/b.test.ts (5 tests | 1 failed | 1 skipped) 20ms
   × keeps the panel open 12ms

⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯

 FAIL  src/b.test.ts > Settings > keeps the panel open
AssertionError: expected false to be true
 ❯ src/b.test.ts:12:20

⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[1/1]⎯

 Test Files  1 failed | 1 passed (2)
      Tests  1 failed | 6 passed | 1 skipped (8)
   Start at  02:58:05
   Duration  1.32s (transform 20ms)
";
    let report = scan("npx vitest run", out);
    assert_eq!(report.runner, TestRunner::Vitest);
    assert_eq!((report.passed, report.failed, report.skipped, report.duration_ms), (6, 1, 1, Some(1320)));
    assert_eq!(names(&report), ["Settings > keeps the panel open"]);
    assert_eq!(report.failures[0].suite.as_deref(), Some("src/b.test.ts"));
    assert_eq!(report.failures[0].message, "AssertionError: expected false to be true\n ❯ src/b.test.ts:12:20");
    let suites: Vec<_> = report.suites.iter().map(|s| (s.name.as_str(), s.counts.unwrap())).collect();
    assert_eq!(suites, [
        ("src/a.test.ts", TestCounts { passed: 3, failed: 0, skipped: 0 }),
        ("src/b.test.ts", TestCounts { passed: 3, failed: 1, skipped: 1 }),
    ]);
}

#[test]
fn bazel_counts_targets() {
    let out = "\
//pkg/a:a_test                                                  PASSED in 0.3s
//pkg/b:b_test                                          (cached) PASSED in 1.1s
//pkg/c:c_test                                                  FAILED in 2.0s
  /home/u/.cache/bazel/execroot/testlogs/pkg/c/c_test/test.log
//pkg/d:d_test                                               NO STATUS

Executed 2 out of 4 tests: 2 tests pass, 1 fails locally and 1 was skipped.
";
    let report = scan("bazel test //...", out);
    assert_eq!((report.runner, report.unit), (TestRunner::Bazel, TestUnit::Targets));
    assert_eq!((report.passed, report.failed, report.skipped), (2, 1, 1));
    assert_eq!(names(&report), ["//pkg/c:c_test"]);
    assert_eq!(report.failures[0].message, "/home/u/.cache/bazel/execroot/testlogs/pkg/c/c_test/test.log");
    assert_eq!(report.suites.len(), 4);
}

#[test]
fn failures_and_messages_are_bounded() {
    let mut out = String::new();
    for i in 0..30 {
        out.push_str(&format!("---- t{i} stdout ----\n"));
        for _ in 0..50 {
            out.push_str(&format!("{}\n", "x".repeat(100)));
        }
    }
    out.push_str("test result: FAILED. 0 passed; 30 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.00s\n");
    let report = scan("cargo test", &out);
    assert_eq!((report.failures.len(), report.failures_omitted, report.failed), (MAX_FAILURES, 10, 30));
    let message = &report.failures[0].message;
    assert!(message.len() <= MAX_MESSAGE_BYTES + 4, "{}", message.len());
    assert!(message.ends_with('…'));
    // An endless line is read only so far.
    let mut scan = Scan::new("cargo test").unwrap();
    scan.push(&"y".repeat(10 * MAX_LINE_BYTES));
    scan.push("\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n");
    assert_eq!(scan.finish().unwrap().passed, 1);
}

#[test]
fn durations_read_in_each_runners_units() {
    assert_eq!(duration("0.41s"), Some(410));
    assert_eq!(duration("1.2 s"), Some(1200));
    assert_eq!(duration("51ms"), Some(51));
    assert_eq!(duration("2m"), Some(120_000));
    assert_eq!(duration("(cached)"), None);
}
