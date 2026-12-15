use super::*;

fn scan(command: &str, output: &str) -> TestReport {
    of_text(command, output).unwrap_or_else(|| panic!("no report for:\n{output}"))
}

fn names(report: &TestReport) -> Vec<&str> {
    report.failures.iter().map(|f| f.name.as_str()).collect()
}

#[test]
fn only_a_command_that_runs_a_runner_is_scanned() {
    assert!(Scan::new("ls -la").is_none());
    // Reading tests, or a word with "test" in it, is not running them.
    assert!(Scan::new("cat crates/core/src/tools/test_report/tests.rs").is_none());
    assert!(Scan::new("rg latest docs/").is_none());
    assert!(Scan::new("git log --grep=contest").is_none());
    assert!(Scan::new("grep test crates/core/src/tools/test_report/tests.rs").is_none());
    assert!(Scan::new("cat tests.rs | grep test").is_none());
    assert!(Scan::new("rg -n test src").is_none());
    for command in [
        "go test ./...",
        "npm test",
        "npm run test:unit",
        "pnpm vitest run",
        "uv run pytest -q",
        "python -m pytest",
        "cargo nextest run",
        "just test",
        "cd ui && npx vitest run",
    ] {
        assert!(Scan::new(command).is_some(), "{command}");
    }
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
    let suites: Vec<_> = report
        .suites
        .iter()
        .map(|s| (s.name.as_str(), s.failed))
        .collect();
    // A binary with no tests is not a row.
    assert_eq!(
        suites,
        [
            ("bruh_core src/lib.rs", true),
            ("attach tests/attach.rs", false)
        ]
    );
    assert_eq!(names(&report), ["agent::tests::stamps"]);
    let failure = &report.failures[0];
    assert_eq!(failure.suite.as_deref(), Some("bruh_core src/lib.rs"));
    assert!(
        failure
            .message
            .starts_with("thread 'agent::tests::stamps' panicked"),
        "{}",
        failure.message
    );
    assert!(
        failure.message.ends_with(" right: 2"),
        "{}",
        failure.message
    );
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
    for piece in [
        "\u{1b}[2m      Tests \u{1b}[22m \u{1b}[1m\u{1b}[31m2 fai",
        "led\u{1b}[39m\u{1b}[22m | \u{1b}[1m\u{1b}[32m9 passed\u{1b}[39m (11)\n",
    ] {
        scan.push(piece);
    }
    let report = scan.finish().unwrap();
    assert_eq!(
        (report.runner, report.passed, report.failed),
        (TestRunner::Vitest, 9, 2)
    );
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
    assert_eq!(
        (
            report.passed,
            report.failed,
            report.skipped,
            report.duration_ms
        ),
        (2, 1, 1, Some(1234))
    );
    assert_eq!(names(&report), ["agent::tests::b"]);
    assert_eq!(report.failures[0].suite.as_deref(), Some("bruh-core"));
    assert_eq!(
        report.failures[0].message,
        "running 1 test\nthread 'agent::tests::b' panicked at src/agent.rs:3:1:\nboom"
    );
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
    assert_eq!(
        (report.unit, report.passed, report.failed, report.skipped),
        (TestUnit::Tests, 1, 1, 1)
    );
    assert_eq!(names(&report), ["TestServe"]);
    let failure = &report.failures[0];
    assert_eq!(failure.suite.as_deref(), Some("example.com/web"));
    assert_eq!(failure.message, "serve_test.go:12: got 404, want 200");
    let suites: Vec<_> = report
        .suites
        .iter()
        .map(|s| (s.name.as_str(), s.failed))
        .collect();
    assert_eq!(
        suites,
        [("example.com/web", true), ("example.com/parse", false)]
    );

    let quiet = "\
--- FAIL: TestServe (0.01s)
    serve_test.go:12: got 404, want 200
FAIL
FAIL\texample.com/web\t0.020s
ok  \texample.com/parse\t0.003s
?   \texample.com/cmd\t[no test files]
";
    let report = scan("go test ./...", quiet);
    assert_eq!(
        (report.unit, report.passed, report.failed),
        (TestUnit::Packages, 1, 1)
    );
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
    assert_eq!(
        (
            report.passed,
            report.failed,
            report.skipped,
            report.duration_ms
        ),
        (1, 2, 1, Some(410))
    );
    assert_eq!(
        names(&report),
        ["tests/test_a.py::test_two", "tests/test_c.py"]
    );
    assert_eq!(report.failures[0].suite.as_deref(), Some("tests/test_a.py"));
    assert_eq!(report.failures[0].message, "AssertionError: assert 1 == 2");
    let suites: Vec<_> = report
        .suites
        .iter()
        .map(|s| (s.name.as_str(), s.counts.unwrap()))
        .collect();
    assert_eq!(
        suites[0],
        (
            "tests/test_a.py",
            TestCounts {
                passed: 1,
                failed: 1,
                skipped: 0
            }
        )
    );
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
    assert_eq!(
        (
            report.passed,
            report.failed,
            report.skipped,
            report.duration_ms
        ),
        (5, 2, 1, Some(3456))
    );
    assert_eq!(
        names(&report),
        [
            "Settings › keeps the panel open",
            "Settings › closes on escape"
        ]
    );
    assert_eq!(report.failures[0].suite.as_deref(), Some("src/b.test.ts"));
    assert!(
        report.failures[0]
            .message
            .starts_with("    expect(received)"),
        "{}",
        report.failures[0].message
    );
    assert_eq!(
        report.failures[1].message,
        "    TypeError: x is not a function"
    );
    let suites: Vec<_> = report
        .suites
        .iter()
        .map(|s| (s.name.as_str(), s.failed))
        .collect();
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
    assert_eq!(
        (
            report.passed,
            report.failed,
            report.skipped,
            report.duration_ms
        ),
        (6, 1, 1, Some(1320))
    );
    assert_eq!(names(&report), ["Settings > keeps the panel open"]);
    assert_eq!(report.failures[0].suite.as_deref(), Some("src/b.test.ts"));
    assert_eq!(
        report.failures[0].message,
        "AssertionError: expected false to be true\n ❯ src/b.test.ts:12:20"
    );
    let suites: Vec<_> = report
        .suites
        .iter()
        .map(|s| (s.name.as_str(), s.counts.unwrap()))
        .collect();
    assert_eq!(
        suites,
        [
            (
                "src/a.test.ts",
                TestCounts {
                    passed: 3,
                    failed: 0,
                    skipped: 0
                }
            ),
            (
                "src/b.test.ts",
                TestCounts {
                    passed: 3,
                    failed: 1,
                    skipped: 1
                }
            ),
        ]
    );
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
    assert_eq!(
        (report.runner, report.unit),
        (TestRunner::Bazel, TestUnit::Targets)
    );
    assert_eq!((report.passed, report.failed, report.skipped), (2, 1, 1));
    assert_eq!(names(&report), ["//pkg/c:c_test"]);
    assert_eq!(
        report.failures[0].message,
        "/home/u/.cache/bazel/execroot/testlogs/pkg/c/c_test/test.log"
    );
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
    assert_eq!(
        (
            report.failures.len(),
            report.failures_omitted,
            report.failed
        ),
        (MAX_FAILURES, 10, 30)
    );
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

#[test]
fn cargo_names_line_up_even_past_binaries_with_no_tests() {
    // A binary with no tests still prints a result, on stdout; the names are
    // on stderr. They pair one for one, then the empty rows go.
    let mut out = Scan::new("cargo test").unwrap();
    let mut err = Scan::new("cargo test").unwrap();
    err.push("     Running unittests src/lib.rs (target/debug/deps/a-1)\n     Running unittests src/main.rs (target/debug/deps/a-2)\n     Running tests/b.rs (target/debug/deps/b-3)\n   Doc-tests a\n");
    let result = |n: usize| {
        format!(
            "running {n} tests\ntest result: ok. {n} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
        )
    };
    for n in [2, 0, 3, 0] {
        out.push(&result(n));
    }
    let report = Scan::finish_pair(out, err).unwrap();
    let suites: Vec<_> = report.suites.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(suites, ["a src/lib.rs", "b tests/b.rs"]);
    assert_eq!(report.passed, 5);
}

#[test]
fn a_failure_listed_again_adds_nothing_to_its_message() {
    let out = "\
        FAIL [   0.010s] bruh-core tests::b
──── STDERR:             bruh-core tests::b
boom
────────────
     Summary [   1.000s] 2 tests run: 1 passed, 1 failed, 0 skipped
        FAIL [   0.010s] bruh-core tests::b
error: test run failed
";
    let report = scan("cargo nextest run", out);
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].message, "boom");
}

#[test]
fn failures_past_the_listing_are_counted_once_though_named_twice() {
    // libtest names each failure on its `test … FAILED` line, then again on
    // its output's header.
    let mut out = String::new();
    for i in 0..30 {
        out.push_str(&format!("test t{i} ... FAILED\n"));
    }
    for i in 0..30 {
        out.push_str(&format!("---- t{i} stdout ----\npanicked {i}\n"));
    }
    out.push_str("test result: FAILED. 0 passed; 30 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.00s\n");
    let report = scan("cargo test", &out);
    assert_eq!(
        (
            report.failures.len(),
            report.failures_omitted,
            report.failed
        ),
        (MAX_FAILURES, 10, 30)
    );
    assert_eq!(report.failures[3].message, "panicked 3");
}

#[test]
fn two_streams_that_both_report_merge_into_one() {
    let mut out = Scan::new("cargo test && cargo nextest run").unwrap();
    let mut err = Scan::new("cargo test && cargo nextest run").unwrap();
    out.push("running 2 tests\ntest result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.50s\n");
    err.push("        FAIL [   0.010s] web tests::x\nboom\n     Summary [   1.500s] 4 tests run: 3 passed, 1 failed, 0 skipped\n");
    let report = Scan::finish_pair(out, err).unwrap();
    assert_eq!(report.runner, TestRunner::Cargo);
    assert_eq!((report.passed, report.failed, report.skipped), (5, 1, 1));
    assert_eq!(report.duration_ms, Some(1500));
    assert_eq!(report.failures[0].name, "tests::x");
}

#[test]
fn vitest_failures_on_stderr_are_not_counted_again_beside_its_totals() {
    // Vitest writes its failures with logger.error, its totals with log.
    let mut out = Scan::new("npx vitest run").unwrap();
    let mut err = Scan::new("npx vitest run").unwrap();
    err.push(" FAIL  src/b.test.ts > Settings > keeps it open\nAssertionError: nope\n");
    out.push("      Tests  1 failed | 6 passed (7)\n   Duration  1.32s\n");
    let report = Scan::finish_pair(out, err).unwrap();
    assert_eq!((report.passed, report.failed), (6, 1));
    assert_eq!(report.failures[0].message, "AssertionError: nope");
}

#[test]
fn nextest_keeps_the_whole_failure_through_libtests_own_lines() {
    let out = "\
        FAIL [   0.010s] bruh-core agent::tests::b
──── STDOUT:             bruh-core agent::tests::b

running 1 test
test agent::tests::b ... FAILED

failures:

failures:
    agent::tests::b

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 41 filtered out; finished in 0.01s

──── STDERR:             bruh-core agent::tests::b
thread 'agent::tests::b' panicked at src/agent.rs:3:1:
boom
     Summary [   1.234s] 4 tests run: 3 passed, 1 failed, 0 skipped
";
    let report = scan("cargo nextest run", out);
    assert_eq!(report.runner, TestRunner::Nextest);
    assert_eq!((report.passed, report.failed), (3, 1));
    assert_eq!(report.failures.len(), 1);
    assert!(
        report.failures[0].message.contains("boom"),
        "{}",
        report.failures[0].message
    );
}

#[test]
fn jest_console_output_is_not_a_failure() {
    let out = "\
PASS src/a.test.ts
  ● Console

    console.log
      hello

Tests:       3 passed, 3 total
";
    let report = scan("npx jest", out);
    assert_eq!((report.passed, report.failed), (3, 0));
    assert!(report.failures.is_empty());
}

#[test]
fn cargo_names_pair_past_the_suite_listing() {
    let mut out = Scan::new("cargo test --workspace").unwrap();
    let mut err = Scan::new("cargo test --workspace").unwrap();
    for i in 0..80 {
        err.push(&format!(
            "     Running tests/t{i}.rs (target/debug/deps/t{i}-1)\n"
        ));
        out.push(&format!("test result: ok. {} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n", i % 2));
    }
    let report = Scan::finish_pair(out, err).unwrap();
    // Forty binaries had tests; each keeps its own name.
    assert_eq!(report.suites.len(), 40);
    assert_eq!(report.suites[0].name, "t1 tests/t1.rs");
    assert_eq!(report.suites[39].name, "t79 tests/t79.rs");
}

#[test]
fn a_failing_test_of_one_name_in_two_binaries_is_two_failures() {
    let out = "\
     Running unittests src/lib.rs (target/debug/deps/a-1)
test tests::roundtrip ... FAILED
---- tests::roundtrip stdout ----
a failed
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
     Running unittests src/lib.rs (target/debug/deps/b-2)
test tests::roundtrip ... FAILED
---- tests::roundtrip stdout ----
b failed
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
    let report = scan("cargo test", out);
    let failures: Vec<_> = report
        .failures
        .iter()
        .map(|f| (f.suite.as_deref(), f.message.as_str()))
        .collect();
    assert_eq!(
        failures,
        [
            (Some("a src/lib.rs"), "a failed"),
            (Some("b src/lib.rs"), "b failed")
        ]
    );
    assert_eq!(report.failed, 2);
}

#[test]
fn two_runs_in_one_stream_add_up() {
    let out = "\
     Summary [   1.000s] 4 tests run: 4 passed, 0 skipped
     Summary [   2.000s] 3 tests run: 2 passed, 1 failed, 0 skipped
";
    let report = scan("cargo nextest run -p a && cargo nextest run -p b", out);
    assert_eq!(
        (report.passed, report.failed, report.duration_ms),
        (6, 1, Some(3000))
    );
    let out = "      Tests  2 passed (2)\n      Tests  1 failed | 3 passed (4)\n";
    let report = scan("pnpm -r vitest run", out);
    assert_eq!((report.passed, report.failed), (5, 1));
}

#[test]
fn failed_is_never_fewer_than_the_failures_listed_when_counting_tests() {
    // Cut off before its totals: the failures it named still count.
    let report = scan(
        "cargo test",
        "---- a stdout ----\nx\n---- b stdout ----\ny\n",
    );
    assert_eq!(report.failed, 2);
    // Packages are not tests: one failing package, two failing tests.
    let out = "--- FAIL: TestA (0.00s)\n--- FAIL: TestB (0.00s)\nFAIL\texample.com/web\t0.02s\n";
    let report = scan("go test ./...", out);
    assert_eq!(
        (report.unit, report.failed, report.failures.len()),
        (TestUnit::Packages, 1, 2)
    );
}

#[test]
fn each_runners_other_outcomes_count() {
    let report = scan(
        "cargo nextest run",
        "        TIMEOUT [  60.000s] core tests::slow\n     Summary [  61.000s] 3 tests run: 2 passed, 1 timed out, 0 skipped\n",
    );
    assert_eq!(
        (
            report.passed,
            report.failed,
            report.failures[0].name.as_str()
        ),
        (2, 1, "tests::slow")
    );
    let report = scan(
        "bazel test //...",
        "//a:a_test   FLAKY, failed in 1 out of 2 in 1.0s\n//b:b_test   TIMEOUT in 60.0s\n//c:c_test   SKIPPED\n",
    );
    assert_eq!((report.passed, report.failed, report.skipped), (1, 1, 1));
    let report = scan("npx jest", "Tests:       1 todo, 2 passed, 3 total\n");
    assert_eq!((report.passed, report.skipped), (2, 1));
    let report = scan(
        "pytest",
        "==== 2 passed, 1 xfailed, 1 xpassed, 3 deselected in 0.10s ====\n",
    );
    assert_eq!((report.passed, report.skipped), (3, 1));
}

#[test]
fn a_filter_that_matched_nothing_is_reported_with_what_it_left_out() {
    let out = "\
     Running unittests src/lib.rs (target/debug/deps/bruh_md-0f3e9a1b2c3d4e5f)

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 151 filtered out; finished in 0.00s

     Running tests/replay.rs (target/debug/deps/replay-926b1d60e8d186fe)

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s

   Doc-tests bruh_md

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
    let report = scan("cargo test -p bruh-md -- --exact nope", out);
    assert_eq!((report.passed, report.failed, report.skipped), (0, 0, 0));
    assert_eq!(report.filtered, 154);
    // A binary that ran nothing is no suite.
    assert!(report.suites.is_empty());
    // And with a match, what the filter left out rides along.
    let one = scan(
        "cargo test -p bruh-md --lib -- --exact x",
        "running 1 test\ntest x ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 150 filtered out; finished in 0.00s\n",
    );
    assert_eq!((one.passed, one.filtered), (1, 150));
}

#[test]
fn a_test_command_with_no_summary_reports_nothing() {
    // Compiled, then stopped before running: no runner said anything.
    assert!(
        of_text(
            "cargo test",
            "   Compiling bruh-md v0.1.0\nerror: could not compile\n"
        )
        .is_none()
    );
}
