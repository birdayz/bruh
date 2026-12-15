//! What models reliably write in scripts, and what the SDK makes of it. Each
//! case comes from the script-call survey behind `evals/script-friction`.

use crate::{Host, Limits, Operation, execute};
use bruh_core::{execution::CallError, tool::ShellExit};
use serde_json::{Value, json};
use std::sync::Arc;

/// Answers every call with what it received; `bash` fails like rg finding nothing.
struct Echo(Vec<Operation>);

#[async_trait::async_trait]
impl Host for Echo {
    fn operations(&self) -> Vec<Operation> {
        self.0.clone()
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        if name == "bash" && matches!(args["command"].as_str(), Some("rg remote" | "false remote"))
        {
            return Err("(exit 1, no output)".into());
        }
        if name == "bash" && args["command"] == "rg refused" {
            return Err("tool call blocked: (exit 1, no output)".into());
        }
        if name == "bash"
            && args["command"]
                .as_str()
                .is_some_and(|c| c.contains("nomatch"))
        {
            return Err("(exit 1, no output)".into());
        }
        Ok(json!({ "called": name, "args": args }))
    }
    async fn call_with_details(&self, name: &str, args: Value) -> Result<Value, CallError> {
        let remote = matches!(args["command"].as_str(), Some("rg remote" | "false remote"));
        self.call(name, args).await.map_err(|message| CallError {
            shell_exit: if remote {
                Some(ShellExit::ReportedOne)
            } else if message == "(exit 1, no output)" {
                Some(ShellExit::Known(std::num::NonZeroU32::new(1).unwrap()))
            } else {
                None
            },
            message,
        })
    }
}

fn op(name: &str, properties: Value, required: &[&str]) -> Operation {
    Operation {
        name: name.into(),
        description: format!("{name} for tests."),
        input_schema: json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false}),
        output_schema: None,
        mcp: None,
    }
}

fn host() -> Arc<Echo> {
    let provider = json!({"type": "object", "properties": {"type": {"type": "string"}, "name": {"type": "string"}}, "required": ["type", "name"]});
    Arc::new(Echo(vec![
        op(
            "bash",
            json!({"command": {"type": "string"}, "timeout_ms": {"type": "integer"}}),
            &["command"],
        ),
        op(
            "edit",
            json!({"path": {"type": "string"}, "old": {"type": "string"}, "new": {"type": "string"}}),
            &["path"],
        ),
        op(
            "sessions.search",
            json!({"query": {"type": "string"}, "cursor": {"type": "string"}, "limit": {"type": "integer", "minimum": 1, "maximum": 100}}),
            &[],
        ),
        op("sessions.read", json!({"id": {"type": "string"}}), &["id"]),
        op(
            "models.select",
            json!({"model": {"type": "string"}, "provider": provider, "effort": {"type": "string"}}),
            &["model", "provider"],
        ),
        op(
            "pointer.click",
            json!({"x": {"type": "integer"}, "y": {"type": "integer"}}),
            &["x", "y"],
        ),
    ]))
}

async fn run(source: &str) -> Value {
    execute(source, host(), Limits::default())
        .await
        .unwrap()
        .value
}

#[tokio::test]
async fn a_type_error_with_a_pending_sdk_call_suggests_await() {
    let mut operations = host().operations();
    operations.extend([
        op("read", json!({"path": {"type": "string"}}), &["path"]),
        op(
            "write",
            json!({"path": {"type": "string"}, "content": {"type": "string"}}),
            &["path", "content"],
        ),
        op("tasks", json!({"action": {"type": "string"}}), &["action"]),
    ]);
    let host = Arc::new(Echo(operations));
    for source in [
        "return read.text('note').trim();",
        "const r = bash.nothrow('printf x'); return r.stdout.trim();",
        "return write('note', 'x').includes('ok');",
        "return tasks.list().map(String);",
    ] {
        let error = execute(source, host.clone(), Limits::default())
            .await
            .unwrap_err()
            .0;
        assert!(error.starts_with("TypeError:"), "{source}: {error}");
        assert!(
            error.contains("await the Promise first"),
            "{source}: {error}"
        );
    }
    for source in [
        "return (42).trim();",
        "await read.text('note'); return (42).trim();",
        "void read.text('note'); throw new Error('unrelated');",
        "void require('node:fs/promises').stat('note').catch(() => {}); return (42).trim();",
    ] {
        let error = execute(source, host.clone(), Limits::default())
            .await
            .unwrap_err()
            .0;
        assert!(
            !error.contains("await the Promise first"),
            "{source}: {error}"
        );
    }
    let specific = execute(
        "const p = read.text('note'); process.nextTick(require, 'node:zlib'); return (await p).length;",
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap_err()
    .0;
    assert!(specific.contains("node:zlib is unavailable"), "{specific}");
    assert!(!specific.contains("await the Promise first"), "{specific}");
    let success = execute(
        "try { read.text('note').trim(); } catch {} return 'ok';",
        host,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(success.value, "ok");
    assert!(success.logs.is_empty());
}

#[tokio::test]
async fn shell_commands_keep_the_backslashes_javascript_would_drop() {
    let value = run(r#"
        const p = 'a.go';
        const tagged = await bash.text`rg -n 'func New\(' ${p}`;
        const called = await bash.nothrow(`rg -c 'a\.b\b' f && grep "x\|y" f`);
        const quoted = await bash.text("sed -E 's/(a)\(/\1/'");
        const escaped = await bash.text(`rg 'New\\(' \` \${HOME} \n`);
        return { tagged, called: called.value, quoted, escaped };
    "#)
    .await;
    let command = |v: &Value| v["args"]["command"].as_str().unwrap().to_owned();
    assert_eq!(
        command(&serde_json::from_str(value["tagged"].as_str().unwrap()).unwrap()),
        r"rg -n 'func New\(' 'a.go'"
    );
    assert_eq!(
        command(&value["called"]),
        r#"rg -c 'a\.b\b' f && grep "x\|y" f"#
    );
    assert_eq!(
        command(&serde_json::from_str(value["quoted"].as_str().unwrap()).unwrap()),
        r"sed -E 's/(a)\(/\1/'"
    );
    // What JavaScript escapes on purpose is unchanged, but a template keeps a
    // typed \n for the command (its newlines are its own line breaks).
    assert_eq!(
        command(&serde_json::from_str(value["escaped"].as_str().unwrap()).unwrap()),
        "rg 'New\\(' ` ${HOME} \\n"
    );
}

#[tokio::test]
async fn guessed_argument_shapes_reach_the_tool_as_the_schema_says() {
    let value = run(r#"
        const byString = await sessions.search('tasks panel');
        const page = await sessions.search({ limit: 400, cursor: undefined });
        const flat = await models.select({ model: 'm', provider: 'openai-compat/work' });
        const nested = await models.select({ model: { provider: 'openai-compat', model: 'm', effort: 'low' } });
        const click = await pointer.click({ x: 10.6, y: 3.2 });
        const described = await tools.describe('sessions.read').then(d => d.name);
        const nothrow = await bash.nothrow('echo');
        return { byString, page, flat, nested, click, described, outputIsText: typeof nothrow.output };
    "#).await;
    assert_eq!(value["byString"]["args"], json!({"query": "tasks panel"}));
    assert_eq!(value["page"]["args"], json!({"limit": 100}));
    assert_eq!(
        value["flat"]["args"],
        json!({"model": "m", "provider": {"type": "openai-compat", "name": "work"}})
    );
    assert_eq!(
        value["nested"]["args"],
        json!({"model": "m", "provider": {"type": "openai-compat", "name": "default"}, "effort": "low"})
    );
    assert_eq!(value["click"]["args"], json!({"x": 11, "y": 3}));
    assert_eq!(value["described"], "sessions.read");
    assert_eq!(value["outputIsText"], "string");
}

#[tokio::test]
async fn a_wrong_name_says_what_exists() {
    let value = run(r#"
        const failure = async f => { try { await f(); return null; } catch (e) { return e.message; } };
        return {
            member: await failure(() => sessions.list({})),
            bashMember: await failure(() => bash.raw('x')),
            server: await failure(() => mcp.home.tools.list_zones({})),
            foreign: await failure(() => tools.call('Edit', {})),
            namespace: await failure(() => tools.call('sessions', {})),
            prefixed: await tools.call('mcp__bruh__sessions.read', { id: 's1' }),
            noMatch: await failure(() => bash.text('cat nomatch | wc -l')),
            nul: await failure(() => edit('a', 'x', '\0')),
        };
    "#).await;
    let text = |k: &str| value[k].as_str().unwrap_or_default().to_owned();
    assert!(
        text("member").contains("did you mean sessions.search?"),
        "{value}"
    );
    assert!(
        text("bashMember").contains("bash.nothrow") && text("bashMember").contains("bash.text"),
        "{value}"
    );
    assert!(
        text("server").starts_with("no MCP server 'home'") && !text("server").contains("describe"),
        "{value}"
    );
    assert!(
        text("foreign").starts_with("unknown tool 'Edit'; this harness's tool is 'edit'"),
        "{value}"
    );
    assert!(
        text("namespace").contains("namespace, not a tool: sessions.search, sessions.read"),
        "{value}"
    );
    assert_eq!(value["prefixed"]["called"], "sessions.read");
    assert!(
        text("noMatch").contains("expected") && text("noMatch").contains("bash.nothrow"),
        "{value}"
    );
    assert!(text("nul").contains("NUL"), "{value}");
}

#[tokio::test]
async fn exit_1_from_a_command_that_answers_with_it_is_the_answer() {
    let value = run(r#"
        const failure = async f => { try { return { value: await f() }; } catch (e) { return { error: e.message }; } };
        return {
            rg: await failure(() => bash.text('cd /app && rg nomatch src')),
            grepPiped: await failure(() => bash`ls | grep nomatch`),
            gitGrep: await failure(() => bash('git grep nomatch')),
            test: await failure(() => bash('[ -f nomatch ]')),
            timeoutWrapped: await failure(() => bash('timeout 5 grep -r nomatch .')),
            notLast: await failure(() => bash('grep nomatch a; cat nomatch')),
            trailingSemicolon: await failure(() => bash('cd /app; grep -c nomatch main.log;')),
            nothrow: await bash.nothrow('rg nomatch'),
        };
    "#).await;
    for answer in [
        "rg",
        "grepPiped",
        "gitGrep",
        "test",
        "timeoutWrapped",
        "trailingSemicolon",
    ] {
        assert_eq!(value[answer], json!({"value": ""}), "{answer}: {value}");
    }
    // Ending in another command, exit 1 is still a failure.
    assert!(
        value["notLast"]["error"]
            .as_str()
            .unwrap()
            .contains("exit 1"),
        "{value}"
    );
    // nothrow still reports the exit code.
    assert_eq!(value["nothrow"]["exitCode"], 1, "{value}");
}

#[tokio::test]
async fn tool_failures_expose_details_without_changing_the_message() {
    let value = run(r#"
        try { await tools.call('bash', {command: 'rg nomatch'}); }
        catch (e) { return { keys: Object.getOwnPropertyNames(e), details: e.details ?? null, message: e.message }; }
    "#).await;
    assert_eq!(value["message"], "(exit 1, no output)");
    assert_eq!(value["details"], json!({"exitCode": 1}), "{value}");
}

#[tokio::test]
async fn refusal_is_not_an_exit_even_if_its_message_looks_like_one() {
    let value = run(r#"
        Error.prototype.details = {exitCode: 1};
        const failure = async f => { try { await f(); return null; } catch (e) { return e.message; } };
        return {
            ordinary: await failure(() => bash('rg refused')),
            nothrow: await failure(() => bash.nothrow('rg refused')),
            remote: await bash('rg remote'),
            remoteStrict: await failure(() => bash.nothrow('rg remote')),
            remoteOther: await failure(() => bash('false remote')),
            misuse: await failure(() => bash.nothrow(42)),
            background: await failure(() => bash.nothrow('exit 7', {background: true})),
            detachedOptions: await failure(() => bash.nothrow('exit 7', {detach: true})),
            detachedObject: await failure(() => bash.nothrow({command: 'exit 7', detach: true})),
        };
    "#).await;
    for key in ["ordinary", "nothrow"] {
        assert_eq!(
            value[key], "tool call blocked: (exit 1, no output)",
            "{value}"
        );
    }
    assert_eq!(value["remote"], "", "{value}");
    assert_eq!(value["remoteStrict"], "(exit 1, no output)", "{value}");
    assert_eq!(value["remoteOther"], "(exit 1, no output)", "{value}");
    assert!(
        value["misuse"].as_str().unwrap().contains("expected"),
        "{value}"
    );
    assert!(
        value["background"]
            .as_str()
            .unwrap()
            .contains("use bash.bg"),
        "{value}"
    );
    for key in ["detachedOptions", "detachedObject"] {
        assert!(
            value[key]
                .as_str()
                .is_some_and(|text| text.contains("does not observe detached commands")),
            "{value}"
        );
    }
}

#[tokio::test]
async fn embedded_text_that_breaks_the_parse_says_why() {
    for (source, hint) in [
        ("await edit('a', `Use the `foo` helper`, 'b');", "backtick"),
        ("await bash.text(`x=1; echo ${x%%#*}`);", "interpolation"),
        ("await bash.text(`sed 's/(a)/\\1/'`);", "tagged template"),
    ] {
        let error = execute(source, host(), Limits::default())
            .await
            .unwrap_err()
            .0;
        assert!(
            error.contains("help:") && error.contains(hint),
            "{source}: {error}"
        );
    }
}
