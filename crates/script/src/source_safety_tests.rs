//! Compiler regressions run in child processes: a native stack overflow aborts
//! rather than unwinds, and must not take the rest of the test suite with it.
use super::*;
use std::process::{Command, Stdio};

const CHILD_ENV: &str = "BRUH_SOURCE_BOUNDARY_TEST";
const GROUPS: &[(&str, &[&str])] = &[
    ("prefix", &["unary", "new", "await", "yield"]),
    ("operators", &["binary", "assignment", "conditional"]),
    ("postfix", &["member", "nonnull", "arrow"]),
    ("types", &["generic", "keyof", "assertion"]),
    ("delimiters", &["parens", "template"]),
    ("concealed", &["concealed_parens", "concealed_call"]),
    ("indentation", &["if"]),
    ("diagnostics", &["readonly"]),
];

fn source(shape: &str, repeats: usize) -> String {
    let expression = match shape {
        "unary" => format!("{}0", "!".repeat(repeats)),
        "new" => format!("{}Object", "new ".repeat(repeats)),
        "await" => format!("{}0", "await ".repeat(repeats)),
        "yield" => {
            return format!(
                "function* f() {{ return {}0 }}; export default 1",
                "yield ".repeat(repeats)
            );
        }
        "binary" => format!("{}0", "0+".repeat(repeats)),
        "assignment" => format!("{}0", "a=".repeat(repeats)),
        "conditional" => format!("{}0", "0?0:".repeat(repeats)),
        "member" => format!("a{}", ".a".repeat(repeats)),
        "nonnull" => format!("1{}", "!".repeat(repeats)),
        "arrow" => format!("{}0", "a=>".repeat(repeats)),
        "generic" => {
            return format!(
                "type X={}number{}; export default 1",
                "Array<".repeat(repeats),
                ">".repeat(repeats)
            );
        }
        "keyof" | "readonly" => {
            return format!(
                "type X={}number; export default 1",
                format!("{shape} ").repeat(repeats)
            );
        }
        "assertion" => format!("{}0", "<number>".repeat(repeats)),
        "parens" => format!("{}0{}", "(".repeat(repeats), ")".repeat(repeats)),
        "template" => format!("{}0{}", "`${".repeat(repeats), "}`".repeat(repeats)),
        // Raw delimiter counting deliberately counts comments too. Such input
        // exercises recursive compiler work not bounded by raw delimiter depth.
        "concealed_parens" => {
            format!("{}0{}", "(/*)*/".repeat(repeats), ")".repeat(repeats))
        }
        "concealed_call" => {
            format!("{}0{}", "a(/*)*/".repeat(repeats), ")".repeat(repeats))
        }
        "if" => return format!("{}; export default 1", "if(1)".repeat(repeats)),
        _ => panic!("unknown source shape: {shape}"),
    };
    format!("export default {expression}")
}

/// Select the largest repetition count admitted by the actual production
/// guards, including the byte guard; keep boundary tests aligned with defaults.
fn boundary_source(shape: &str) -> String {
    let limits = SourceLimits::default();
    let admitted =
        |text: &str| text.len() <= limits.bytes && check_complexity(text, &limits).is_ok();
    let (mut low, mut high) = (0, limits.lexical_units);
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        if admitted(&source(shape, middle)) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let text = source(shape, low);
    assert!(low > 0, "{shape}: no admitted repetition");
    assert!(admitted(&text), "{shape}: boundary was rejected");
    assert!(
        !admitted(&source(shape, low + 1)),
        "{shape}: did not reach a source admission boundary"
    );
    text
}

#[test]
fn default_source_boundaries_survive_in_subprocesses() {
    // Each case must reach the compiler, not merely pass because an old source
    // cap rejected it. Check admission in both the parent and child process.
    let limits = SourceLimits::default();
    assert_eq!(limits.lexical_units, 32 * 1024);
    assert_eq!(limits.delimiter_depth, 256);
    assert_eq!(limits.bytes, 256 * 1024);
    assert_eq!(limits.characters, 256 * 1024);
    for &(group, shapes) in GROUPS {
        for shape in shapes {
            boundary_source(shape);
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "source_safety_tests::compiler_boundary_child",
                "--nocapture",
            ])
            .env(CHILD_ENV, group)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "compiler boundary group {group}: {status}"
                );
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("compiler boundary group {group} exceeded 30 seconds");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

struct NoHostCalls;
#[async_trait::async_trait]
impl Host for NoHostCalls {
    fn operations(&self) -> Vec<Operation> {
        Vec::new()
    }
    async fn call(&self, _: &str, _: Value) -> Result<Value, String> {
        panic!("compiler boundary tests must not invoke host capabilities")
    }
}

#[tokio::test]
async fn compiler_boundary_child() {
    let Ok(group) = std::env::var(CHILD_ENV) else {
        return;
    };
    let (_, shapes) = GROUPS
        .iter()
        .find(|(name, _)| *name == group)
        .expect("known compiler boundary group");
    for &shape in *shapes {
        let text = boundary_source(shape);
        eprintln!("compiler boundary: {shape}, {} bytes", text.len());
        if shape == "if" || shape == "concealed_call" {
            let input_len = text.len();
            let input = text.clone();
            let admission = Arc::new(tokio::sync::Semaphore::new(1))
                .acquire_owned()
                .await
                .unwrap();
            // Use the same native stack reservation as real compilation.
            let transformed = spawn_worker(admission, move || transform::transpile(&input))
                .unwrap()
                .join()
                .unwrap()
                .unwrap();
            assert!(
                transformed.code.len() <= input_len * 4,
                "{shape}: codegen expanded {input_len} bytes to {} bytes",
                transformed.code.len()
            );
        }
        let result = execute(text, Arc::new(NoHostCalls), Limits::default()).await;
        if shape == "readonly" {
            let error = result.expect_err("readonly number is invalid TypeScript syntax");
            assert!(
                error.0.len() <= 16 * 1024,
                "diagnostic output was unbounded"
            );
            assert!(!error.0.contains("source complexity limit"), "{error}");
        } else if let Err(error) = result {
            // QuickJS has its own bounded stack/heap and may reject deep input.
            // The Oxc compiler must survive first, without relying on admission
            // rejecting the very source these regressions are meant to exercise.
            assert!(
                !error.0.contains("source complexity limit"),
                "{shape}: {error}"
            );
            assert!(!error.0.contains("source byte limit"), "{shape}: {error}");
            assert!(
                !error.0.contains("interpreter thread stopped"),
                "{shape}: {error}"
            );
            assert!(error.0.len() <= 64 * 1024, "{shape}: unbounded guest error");
        }
    }
}
