//! The script tool's text blocks (docs/specs/scripting.md#text-blocks): the
//! schema and description they add, `T` in the script, their limits, and the
//! file content that broke JavaScript string syntax in real script calls.

use crate::{Host, Limits, Operation, SourceLimits, TypeScriptEngine, TypeScriptTool};
use bruh_core::execution::Coordinator as _;
use bruh_core::tool::{BuiltinSettings, Tool as _};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// Records every `write` it receives.
#[derive(Default)]
struct Files(Mutex<Vec<(String, String)>>);

#[async_trait::async_trait]
impl Host for Files {
    fn operations(&self) -> Vec<Operation> {
        vec![Operation {
            name: "write".into(),
            description: "Create or overwrite a file.".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]}),
            output_schema: None,
            mcp: None,
        }]
    }
    async fn call(&self, _: &str, args: Value) -> Result<Value, String> {
        let path = args["path"].as_str().unwrap_or_default().to_owned();
        let content = args["content"].as_str().unwrap_or_default().to_owned();
        self.0.lock().unwrap().push((path.clone(), content));
        Ok(json!(format!("wrote {path}")))
    }
}

fn engine(text: bool) -> TypeScriptEngine {
    TypeScriptEngine {
        text,
        ..TypeScriptEngine::default()
    }
}

/// What the model reads of a call: the value on success, the error text on failure.
async fn call(engine: &TypeScriptEngine, args: Value) -> (Result<Value, String>, Arc<Files>) {
    let files = Arc::new(Files::default());
    let result = engine
        .execute(args, files.clone())
        .await
        .map(|shown| shown.get("value").cloned().unwrap_or(Value::Null));
    (result, files)
}

fn settings(text: bool, hint: bool) -> BuiltinSettings {
    BuiltinSettings {
        script_text: text,
        script_text_hint: hint,
        ..BuiltinSettings::default()
    }
}

#[test]
fn text_is_off_by_default_and_configuration_adds_and_removes_only_its_part() {
    let tool = TypeScriptTool::default();
    let off = tool.definition();
    assert!(off.parameters["properties"].get("text").is_none());
    assert!(!off.description.contains("T.name"));
    assert!(!off.description.contains("String.raw"));
    assert!(tool.configure(&settings(false, false), &off).is_none());

    // A wrapper's addition survives every reconfiguration.
    let mut wrapped = off.clone();
    wrapped
        .description
        .push_str("\nRuns on this agent's attached computer.");
    for (text, hint) in [(true, false), (false, true), (true, true)] {
        let (next, def) = tool.configure(&settings(text, hint), &wrapped).unwrap();
        assert_eq!(def.parameters["properties"].get("text").is_some(), text);
        assert_eq!(def.description.contains("T.name"), text, "{text} {hint}");
        assert_eq!(
            def.description.contains("String.raw"),
            hint,
            "{text} {hint}"
        );
        assert!(def.description.ends_with("attached computer."));
        assert_eq!(def.parameters["required"], json!(["source"]));
        // Back off: exactly the original definition.
        let (_, back) = next.configure(&settings(false, false), &def).unwrap();
        assert_eq!(back.description, wrapped.description);
        assert_eq!(back.parameters, wrapped.parameters);
        assert!(next.configure(&settings(text, hint), &def).is_none());
    }
    let (_, on) = tool.configure(&settings(true, false), &off).unwrap();
    assert_eq!(
        on.parameters["properties"]["text"]["additionalProperties"],
        json!({"type": "string"})
    );
}

/// Every model reads the description on every request: the sentences stay short.
#[test]
fn the_text_sentences_stay_within_their_description_budget() {
    let tool = TypeScriptTool::default();
    let off = tool.definition();
    let grown = |text, hint| {
        let (_, def) = tool.configure(&settings(text, hint), &off).unwrap();
        def.description.len() + def.parameters.to_string().len()
            - off.description.len()
            - off.parameters.to_string().len()
    };
    assert!(
        grown(true, false) <= 520,
        "text adds {} bytes",
        grown(true, false)
    );
    assert!(
        grown(false, true) <= 220,
        "hint adds {} bytes",
        grown(false, true)
    );
    assert!(
        grown(true, true) <= 740,
        "both add {} bytes",
        grown(true, true)
    );
}

/// The example the description gives runs as written, backtick included.
#[tokio::test]
async fn the_descriptions_text_example_runs_as_written() {
    let tool = TypeScriptTool::default();
    let (_, def) = tool
        .configure(&settings(true, false), &tool.definition())
        .unwrap();
    let example = def
        .description
        .split("e.g. ")
        .nth(1)
        .and_then(|rest| rest.split("}}.").next())
        .expect("the text sentence has an example");
    // {source: "...", text: {doc: "..."}} as the model would send it.
    let source = example
        .split("source: \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap();
    let doc = example
        .split("doc: \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap();
    assert!(doc.contains('`'), "the example shows a backtick: {doc}");
    let (result, files) = call(
        &engine(true),
        json!({"source": source, "text": {"doc": doc}}),
    )
    .await;
    result.unwrap();
    assert_eq!(
        *files.0.lock().unwrap(),
        [("a.md".to_owned(), doc.to_owned())]
    );
}

#[tokio::test]
async fn blocks_are_a_frozen_global_and_the_bruh_modules_text() {
    let text = json!({"readme": "# Title\n`code` ${x} \\d", "empty": ""});
    let source = "import { text } from 'bruh';
        let assigned = 'refused';
        try { T.readme = 'x'; assigned = 'allowed'; } catch {}
        return {same: text === T, readme: T.readme, empty: T.empty, names: Object.keys(T),
                frozen: Object.isFrozen(T), assigned, json: JSON.parse(JSON.stringify(T)).empty,
                awaited: (await T).readme === T.readme, string: String(T)};";
    let (result, _) = call(&engine(true), json!({"source": source, "text": text})).await;
    let value = result.unwrap();
    assert_eq!(value["same"], true);
    assert_eq!(value["readme"], text["readme"]);
    assert_eq!(value["empty"], "");
    assert_eq!(value["names"], json!(["empty", "readme"]));
    assert_eq!(value["frozen"], true);
    assert_eq!(value["assigned"], "refused");
    assert_eq!(value["json"], "");
    assert_eq!(value["awaited"], true);
    assert_eq!(value["string"], "[object Object]");
    // Returned and logged whole.
    let (result, _) = call(
        &engine(true),
        json!({"source": "console.log(T); return T;", "text": {"a": "1"}}),
    )
    .await;
    assert_eq!(result.unwrap(), json!({"a": "1"}));
    // A script's own T shadows the global.
    let (result, _) = call(
        &engine(true),
        json!({"source": "const T = 5; return T;", "text": {"a": "1"}}),
    )
    .await;
    assert_eq!(result.unwrap(), json!(5));
}

#[tokio::test]
async fn a_missing_block_names_itself_and_the_blocks_passed() {
    let (result, _) = call(
        &engine(true),
        json!({"source": "return T.readme;", "text": {"read_me": "x", "body": "y"}}),
    )
    .await;
    let error = result.unwrap_err();
    assert!(error.contains("ReferenceError"), "{error}");
    assert!(
        error.contains("T.readme: no text block named 'readme'"),
        "{error}"
    );
    assert!(
        error.contains("this call's text blocks: body, read_me"),
        "{error}"
    );
    // On, but the call passed none: say how to pass one.
    let (result, _) = call(&engine(true), json!({"source": "return T['doc'];"})).await;
    let error = result.unwrap_err();
    assert!(error.contains("passed no text blocks"), "{error}");
    assert!(error.contains("text parameter"), "{error}");
    // Off and not passed: no T at all, as before the feature.
    let (result, _) = call(&engine(false), json!({"source": "return typeof T;"})).await;
    assert_eq!(result.unwrap(), json!("undefined"));
    // Off but passed anyway (a stale definition): the blocks still arrive.
    let (result, _) = call(
        &engine(false),
        json!({"source": "return T.a;", "text": {"a": "1"}}),
    )
    .await;
    assert_eq!(result.unwrap(), json!("1"));
}

#[tokio::test]
async fn blocks_are_held_to_the_source_byte_limits_not_its_complexity_limits() {
    let limits = Limits {
        source: SourceLimits {
            bytes: 64,
            total_bytes: 100,
            lexical_units: 24,
            delimiter_depth: 4,
            ..SourceLimits::default()
        },
        ..Limits::default()
    };
    let engine = TypeScriptEngine {
        limits: bruh_core::managed::Managed::fixed(limits),
        text: true,
        ..TypeScriptEngine::default()
    };
    // Far more "lexical units" than the source may have: it is not parsed.
    let (result, _) = call(
        &engine,
        json!({"source": "return T.a.length;", "text": {"a": "( [ { ".repeat(10)}}),
    )
    .await;
    assert_eq!(result.unwrap(), json!(60));
    let (result, _) = call(
        &engine,
        json!({"source": "return 1;", "text": {"big": "x".repeat(65)}}),
    )
    .await;
    let error = result.unwrap_err();
    assert!(
        error.contains("text block 'big' exceeds the byte limit (64 bytes; script.source.bytes)"),
        "{error}"
    );
    let (result, _) = call(
        &engine,
        json!({"source": "return 1;", "text": {"a": "x".repeat(50), "b": "y".repeat(50)}}),
    )
    .await;
    let error = result.unwrap_err();
    assert!(error.contains("script.source.total_bytes"), "{error}");
    for (text, expected) in [
        (json!({"a": 1}), "text.a must be a string"),
        (json!(["a"]), "text must be an object of named strings"),
        (json!({"": "x"}), "text block names must not be empty"),
    ] {
        let (result, files) = call(
            &engine,
            json!({"source": "await write('f', 'ran'); return 1;", "text": text}),
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(files.0.lock().unwrap().is_empty(), "nothing runs");
    }
}

/// File content from real failed script calls (the script-call corpus behind
/// `evals/script-friction`), distilled: each in-language string form the
/// model chose broke or changed the text; the same text as a block arrives
/// byte for byte.
#[tokio::test]
async fn file_content_that_broke_js_strings_arrives_intact_as_a_text_block() {
    let cases: [(&str, &str, String); 6] = [
        (
            "a Python docstring quoting :meth:`...` in String.raw",
            "def analyse(self):\n    \"\"\"Called by :meth:`run` once the document is known.\"\"\"\n    return re.match(r'\\d+\\.\\d', self.text)\n",
            String::new(),
        ),
        (
            "Markdown with inline code and a fence in a template literal",
            "# Build\n\nRun `make test`, then:\n\n```sh\n./run --flag\n```\n",
            String::new(),
        ),
        (
            "a JavaScript template string with escaped backticks but not ${",
            "export const greet = (name) => `hello ${name}`;\n",
            "await write('f', `export const greet = (name) => \\`hello ${name}\\`;\\n`);".into(),
        ),
        (
            "an over-escaped backtick (\\\\`) in a template literal",
            "Use `x` here.\n",
            "await write('f', `Use \\\\`x\\\\` here.\\n`);".into(),
        ),
        (
            "a Go raw string with backslashes in String.raw, backticks escaped",
            "var re = regexp.MustCompile(`\\d+\\.go`)\n",
            "await write('f', String.raw`var re = regexp.MustCompile(\\`\\d+\\.go\\`)\n`);".into(),
        ),
        (
            "a shell line with an invalid escape in a template literal",
            "printf '\\xZZ\\u{zz}' | grep -P '\\d'\n",
            "await write('f', `printf '\\xZZ\\u{zz}' | grep -P '\\d'\n`);".into(),
        ),
    ];
    for (case, content, in_js) in cases {
        // The model's own string form: a template literal or String.raw
        // around the content as it is, unless the case says otherwise.
        let in_js = if !in_js.is_empty() {
            in_js
        } else if case.contains("String.raw") {
            format!("await write('f', String.raw`{content}`);")
        } else {
            format!("await write('f', `{content}`);")
        };
        let (result, files) = call(&engine(true), json!({"source": in_js})).await;
        let written = files.0.lock().unwrap().first().map(|(_, c)| c.clone());
        assert!(
            result.is_err() || written.as_deref() != Some(content),
            "{case}: the in-JS form kept the text, so it is no regression case"
        );
        let (result, files) = call(
            &engine(true),
            json!({"source": "await write('f', T.body);", "text": {"body": content}}),
        )
        .await;
        result.unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(
            files.0.lock().unwrap().first().map(|(_, c)| c.as_str()),
            Some(content),
            "{case}"
        );
    }
}
