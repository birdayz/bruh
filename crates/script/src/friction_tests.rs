//! What models reliably write in scripts, and what the SDK makes of it. Each
//! case comes from the script-call survey behind `evals/script-friction`.

use crate::{Host, Limits, Operation, execute};
use bruh_core::execution::CallError;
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
        self.call(name, args).await.map_err(CallError::from)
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
            json!({"command": {"type": "string"}, "timeout_ms": {"type": "integer"}, "background": {"type": "boolean"}}),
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
        "const r = bash('printf x'); return r.stdout.trim();",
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
        const tagged = await bash`rg -n 'func New\(' ${p}`;
        const called = await bash(`rg -c 'a\.b\b' f && grep "x\|y" f`);
        const quoted = await bash("sed -E 's/(a)\(/\1/'");
        const escaped = await bash(`rg 'New\\(' \` \${HOME} \n`);
        const quoted_tag = await bash`grep -E "a|\"User|b" ${p}`;
        const background = await bash.bg(`grep "x\|y" f`);
        return { tagged, called, quoted, escaped, quoted_tag, background };
    "#)
    .await;
    let command = |key: &str| value[key]["args"]["command"].as_str().unwrap().to_owned();
    assert_eq!(command("tagged"), r"rg -n 'func New\(' 'a.go'");
    assert_eq!(command("called"), r#"rg -c 'a\.b\b' f && grep "x\|y" f"#);
    assert_eq!(command("quoted"), r"sed -E 's/(a)\(/\1/'");
    // A template is the command as written: only \`, \${ and \\ unescape.
    assert_eq!(command("escaped"), r"rg 'New\(' ` ${HOME} \n");
    assert_eq!(command("quoted_tag"), r#"grep -E "a|\"User|b" 'a.go'"#);
    assert_eq!(command("background"), r#"grep "x\|y" f"#);
    assert_eq!(value["background"]["args"]["background"], true);
}

#[tokio::test]
async fn task_launch_command_literals_keep_shell_backslashes() {
    let mut ops = host().operations();
    ops[0].input_schema["x-bruh-background"] = json!(true);
    ops[0].input_schema["properties"]["service"] = json!({"type":"boolean"});
    ops.push(op("tasks", json!({}), &[]));
    let value = execute(
        r#"
        const job = await bash.start(`grep "x\|y" f`);
        const service = await tools.bash.service({ command: "grep 'a\.b' f" });
        return { job, service };
        "#,
        Arc::new(Echo(ops)),
        Limits::default(),
    )
    .await
    .unwrap()
    .value;
    assert_eq!(value["job"]["args"]["command"], r#"grep "x\|y" f"#);
    assert_eq!(value["job"]["args"]["background"], true);
    assert_eq!(value["service"]["args"]["command"], r"grep 'a\.b' f");
    assert_eq!(value["service"]["args"]["service"], true);
}

#[tokio::test]
async fn a_template_value_goes_only_where_quoting_keeps_it_data() {
    let value = run(r#"
        const v = '; echo marker';
        const refused = [];
        for (const [call, where] of [
            [() => bash`echo $${v}`, 'after "$"'],
            [() => bash`echo \\${v}`, 'after a backslash'],
            [() => bash`echo 'v=${v}'`, "'…' quotes"],
            [() => bash`echo "v=${v}"`, '"…" quotes'],
            [() => bash`echo "a $(date) ${v}"`, '"…" quotes'],
            [() => bash`echo $'a\' ${v}'`, "$'…' quotes"],
            [() => bash`echo \`a \\\` ${v}\``, 'backticks'],
            [() => bash`true # ${v}`, 'a comment'],
            [() => bash`true \\
# ${v}`, 'a comment'],
            [() => bash`cat <<A
x
A
# ${v}`, 'a comment'],
            [() => bash`cat <<EOF
${v}
EOF`, 'a heredoc'],
            [() => bash`cat <<'EOF'
x
${v}
EOF`, 'a heredoc'],
            [() => bash`cat <<A
	A
${v}
A`, 'a heredoc'],
            [() => bash`cat <<A
x\\
A
${v}
A`, 'a heredoc'],
            [() => bash`cat <<A <<B
A
${v}
B`, 'a heredoc'],
            [() => bash`cat <<${v}
EOF`, 'heredoc delimiter'],
            [() => bash`cat <<$'E'
$E
${v}
E`, 'unusual heredoc'],
            [() => bash`cat <\\
<EOF
${v}
EOF`, 'unusual heredoc'],
            [() => bash`cat <<EO\\
F
EO
${v}
EOF`, 'unusual heredoc'],
            [() => bash`[[ $l =~ (^|x)#(.*) ]] && echo '
id: ${v}'`, 'regex'],
            [() => bash`echo "$(case a in a) echo "${v}";; esac)"`, '"case"'],
            [() => bash`echo $((1 + ${v}))`, 'arithmetic'],
            [() => bash`((n = ${v}))`, 'arithmetic'],
            [() => bash`for((i=0;i<${v};i++)); do :; done`, 'arithmetic'],
            [() => bash`if((${v})); then :; fi`, 'arithmetic'],
            [() => bash`echo $((1+(2)+(3)+ ${v}))`, 'arithmetic'],
            [() => bash`echo $(( $(echo ${v}) ))`, 'arithmetic'],
            [() => bash`echo $[ ${v} ]`, 'arithmetic'],
            [() => bash`echo \${x:-${v}}`, 'expansion'],
            [() => bash`echo \${x:-'}' ${v}}`, 'expansion'],
            [() => bash`echo $\\
{x:-${v}}`, 'expansion'],
            [() => bash`echo \${x:-{} # }'
echo ' ${v}`, "'…' quotes"],
            [() => bash`((1))#'
echo ' ${v}`, "'…' quotes"],
            [() => bash`echo \`x\`#' ${v}`, "'…' quotes"],
            [() => bash`echo $(x)#' ${v}`, "'…' quotes"],
            [() => bash`echo ${v}#' ${v}`, "'…' quotes"],
            [() => bash`cat <(x)#'
${v}`, "'…' quotes"],
            [() => bash`echo "$( (a); echo "b ${v}")"`, '"…" quotes'],
            [() => bash`printf %s ${Buffer.from([0xff, 0x41])}`, 'not UTF-8'],
        ]) {
            try { await call(); refused.push(`ran, not ${where}`); }
            catch (e) { refused.push(e.name === 'TypeError' && e.message.includes(where) ? '' : `${where}: ${e.message}`); }
        }
        const x = 'X';
        const ran = [];
        for (const call of [
            () => bash`ls ${x} --name=${x} dir/${x}${x} >${x}`,
            () => bash`echo "$(cat ${x})" '#' "a\"b" $HOME $$ $# ${x}`,
            () => bash`cat <<EOF >${x}
body $(date) '
EOF
echo a#b ${x} # tail`,
            () => bash`cat <<-"END"
	text "
	END
echo \\$${x} \\\\${x} <<<${x}`,
            () => bash`(cd /tmp && ls ${x}); echo \${HOME} $((1+2)) ${x}`,
            () => bash`printf %s ${Buffer.from('\ufffd ok')}`,
            () => bash`cat <<<a
echo ${x}`,
            () => bash`case a in a) echo ${x};; esac`,
            () => bash`# c
echo ${x}`,
            () => bash`echo $(lowercase ${x})`,
        ]) {
            ran.push((await call()).args.command);
        }
        return { refused, ran };
    "#)
    .await;
    let refused = value["refused"].as_array().unwrap();
    assert_eq!(refused.len(), 39);
    for (n, outcome) in refused.iter().enumerate() {
        assert_eq!(outcome, "", "case {n}");
    }
    assert_eq!(value["ran"].as_array().unwrap().len(), 10);
    assert_eq!(value["ran"][0], "ls 'X' --name='X' dir/'X''X' >'X'");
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
        return { byString, page, flat, nested, click, described };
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
            noMatch: await failure(() => bash('cat nomatch | wc -l')),
            nul: await failure(() => edit('a', 'x', '\0')),
        };
    "#).await;
    let text = |k: &str| value[k].as_str().unwrap_or_default().to_owned();
    assert!(
        text("member").contains("did you mean sessions.search?"),
        "{value}"
    );
    assert!(
        text("bashMember").contains("bash.bg") && text("bashMember").contains("{exitCode, stdout, stderr}"),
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
    // A failure the host reports is passed on as it is, without advice.
    assert_eq!(text("noMatch"), "(exit 1, no output)", "{value}");
    assert!(text("nul").contains("NUL"), "{value}");
}

/// A failed call that is not a command's exit (this host's refusals and
/// launcher failures) rejects with the host's message, whatever the command
/// and whatever the message looks like: no exit-1 answers, no details.
#[tokio::test]
async fn a_failure_without_an_exit_status_rejects_unchanged() {
    let value = run(r#"
        Error.prototype.details = {exitCode: 1};
        const failure = async f => { try { return { value: await f() }; } catch (e) { return { error: e.message, own: Object.keys(e) }; } };
        return {
            grep: await failure(() => bash('cd /app && rg nomatch src')),
            refused: await failure(() => bash('rg refused')),
            remote: await failure(() => bash('rg remote')),
            tagged: await failure(() => bash`ls | grep nomatch`),
            raw: await failure(() => tools.call('bash', {command: 'false remote'})),
            misuse: await failure(() => bash(42)),
        };
    "#).await;
    for key in ["grep", "remote", "tagged", "raw"] {
        assert_eq!(value[key], json!({"error": "(exit 1, no output)", "own": []}), "{key}: {value}");
    }
    assert_eq!(value["refused"]["error"], "tool call blocked: (exit 1, no output)", "{value}");
    assert!(
        value["misuse"]["error"].as_str().unwrap().contains("expected"),
        "{value}"
    );
}

#[tokio::test]
async fn embedded_text_that_breaks_the_parse_says_why() {
    for (source, hint) in [
        (
            "await edit('a', `Use the `foo` helper`, 'b');",
            "The backtick at script.ts:1:26 ends",
        ),
        // \\` meant as \`: a backslash, then the end of the template.
        (
            r"await edit('a', `Use \\`foo\\` helper`, 'b');",
            "At script.ts:1:24, \\\\` is a literal backslash",
        ),
        ("const s = `a ${b c}`;", "interpolation"),
        // At statement level the parser's only help is a semicolon.
        (
            "const s = `a `b` c`;",
            "The backtick at script.ts:1:14 ends",
        ),
        // The same, with the error away from the backtick: `pass ` - v
        // parses, and the semicolon is missing only after `v`.
        (
            "const s = `pass `-v flag` here`;",
            "The backtick at script.ts:1:17 ends",
        ),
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

/// Real commands and file text from the bench transcripts that failed to parse
/// (docs/specs/scripting.md, "Template text that cannot be JavaScript stays text").
#[tokio::test]
async fn template_text_that_cannot_be_javascript_stays_text() {
    let value = run(r#"
        const loop = await bash('for f in /app/documents/*.pdf; do echo ==== "${f##*/}"; done');
        const called = await bash(`for f in *.pdf; do echo "${f##*/}" "${#files[@]}"; done`);
        const raw = await bash(String.raw`printf "==== %s\n" "${1##*/}" "${out:-none}"`);
        const sed = await bash(`tail -8 smtp.log | sed -E 's/(confirm\+)[a-f0-9]+/\1[redacted]/g'`);
        const tagged = await bash`sed -E 's#(https?://[^ ?]+)\?[^ )]+#\1#g' ${'f'}`;
        const hook = await edit('post-receive', 'x', `branch="${refname#refs/heads/}"
git --git-dir="${GIT_DIR:-/git/server}" archive "$newrev"`);
        const text = `n=${#arr[@]} \1 ${'js'}`;
        return { loop, called, raw, sed, tagged, hook, text };
    "#)
    .await;
    let command = |key: &str| value[key]["args"]["command"].as_str().unwrap().to_owned();
    assert_eq!(
        command("loop"),
        r#"for f in /app/documents/*.pdf; do echo ==== "${f##*/}"; done"#
    );
    assert_eq!(
        command("called"),
        r#"for f in *.pdf; do echo "${f##*/}" "${#files[@]}"; done"#
    );
    assert_eq!(
        command("raw"),
        r#"printf "==== %s\n" "${1##*/}" "${out:-none}""#
    );
    assert_eq!(
        command("sed"),
        r"tail -8 smtp.log | sed -E 's/(confirm\+)[a-f0-9]+/\1[redacted]/g'"
    );
    assert_eq!(
        command("tagged"),
        r"sed -E 's#(https?://[^ ?]+)\?[^ )]+#\1#g' 'f'"
    );
    assert_eq!(
        value["hook"]["args"]["new"],
        "branch=\"${refname#refs/heads/}\"\ngit --git-dir=\"${GIT_DIR:-/git/server}\" archive \"$newrev\""
    );
    assert_eq!(value["text"], r"n=${#arr[@]} \1 js");
}

#[tokio::test]
async fn kept_template_text_does_not_move_error_locations() {
    let error = execute(
        r"const a = `${x:-y} \1`; missing();",
        host(),
        Limits::default(),
    )
    .await
    .unwrap_err()
    .0;
    assert!(error.contains("script.ts:1:25"), "{error}");
}

#[tokio::test]
async fn an_undefined_interpolation_says_how_to_write_the_shell_variable() {
    let error = execute(
        r#"const r = await bash(`set -o pipefail; make | tail; echo "status=${PIPESTATUS[0]}"`);"#,
        host(),
        Limits::default(),
    )
    .await
    .unwrap_err()
    .0;
    assert!(
        error.starts_with("ReferenceError: PIPESTATUS is not defined"),
        "{error}"
    );
    assert!(error.contains(r"write \${ there instead of ${"), "{error}");
    // A misspelt binding outside templates gets no such hint.
    let error = execute("return PIPESTATUS;", host(), Limits::default())
        .await
        .unwrap_err()
        .0;
    assert!(!error.contains("interpolation"), "{error}");
}

/// A kept element is read from the source, whose CRLFs the parser's raw value
/// no longer has: each CRLF before an insertion must not shift what is removed.
#[tokio::test]
async fn kept_template_text_survives_crlf_line_ends() {
    let value = run(
        "const cmd = await bash(`a\r\n${x:-y}\r\n\r\n\r\n\r\n\\1é`);\r\nconst raw = String.raw`a\r\n${x:-y}`;\r\nreturn { cmd, raw };",
    )
    .await;
    assert_eq!(value["cmd"]["args"]["command"], "a\n${x:-y}\n\n\n\n\\1é");
    assert_eq!(value["raw"], "a\n${x:-y}");
}

/// Every script.ts:L:C location in an error.
fn locations(error: &str) -> Vec<String> {
    error
        .split("script.ts:")
        .skip(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_digit() || *c == ':')
                .collect::<String>()
                .trim_end_matches(':')
                .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn parse_errors_after_kept_text_show_the_script_as_written() {
    // Each pair differs only where the first has text to keep, at the same
    // length, so every location must be the same.
    for (kept, plain, written, hint) in [
        (
            r"await bash(`sed 's/(a)/\1/' f`); foo(;",
            r"await bash(`sed 's/(a)/x1/' f`); foo(;",
            r"'s/(a)/\1/'",
            "",
        ),
        (
            "await edit('a', 'b', `echo ${f##*/} and `x` y`);",
            "await edit('a', 'b', `echo .{f##*/} and `x` y`);",
            "echo ${f##*/} and",
            "The backtick at script.ts:",
        ),
    ] {
        let kept_error = execute(kept, host(), Limits::default())
            .await
            .unwrap_err()
            .0;
        let plain_error = execute(plain, host(), Limits::default())
            .await
            .unwrap_err()
            .0;
        assert!(!locations(&kept_error).is_empty(), "{kept_error}");
        assert_eq!(
            locations(&kept_error),
            locations(&plain_error),
            "{kept_error}\n{plain_error}"
        );
        assert!(kept_error.contains(written), "{kept_error}");
        assert!(
            !kept_error.contains(r"\\1") && !kept_error.contains(r"\${"),
            "{kept_error}"
        );
        assert!(kept_error.contains(hint), "{kept_error}");
    }
}

/// Semantic errors carry no script.ts location, only the snippet and its
/// markers: with the kept text written back, the whole error is the plain one.
#[tokio::test]
async fn semantic_errors_after_kept_text_show_the_script_as_written() {
    for tail in ["", " return a;"] {
        let kept = format!(r"await bash(`sed 's/(a)/\1/' f`); let a; let a;{tail}");
        let plain = kept.replace(r"\1", "x1");
        let kept_error = execute(&kept, host(), Limits::default())
            .await
            .unwrap_err()
            .0;
        let plain_error = execute(&plain, host(), Limits::default())
            .await
            .unwrap_err()
            .0;
        assert!(kept_error.contains("already been declared"), "{kept_error}");
        assert_eq!(kept_error.replace(r"\1", "x1"), plain_error, "{tail}");
    }
}

/// Commands from the bench transcripts where the model doubled a backslash out
/// of JavaScript habit. Since #46 the shell got both, and grep, printf, sed and
/// awk silently matched or printed a literal backslash.
#[tokio::test]
async fn a_doubled_backslash_in_a_shell_template_is_one() {
    let value = run(r#"
        const p = 'dist/chunk.js';
        const grep = await bash(`grep -n 'srcaddr\\|cirrus_src' hw/display/cirrus_vga_rop2.h | head`);
        const printf = await bash(`printf 'module e\\n\\ngo 1.21\\n' > go.mod`);
        const sed = await bash`sed -n '/async _doBatch\\|private.*_doBatch/,+60p' ${p}`;
        const awk = await bash({command: `awk '{o=gsub(/\\(/,"(");c=gsub(/\\)/,")")} 1' f`});
        const gitGrep = await bash(`git grep -lE '\\b(n|np|numpy)\\.(int|float)\\b'`);
        const four = await bash(`printf '%s\n' '\\\\server\\share'`);
        const single = await bash(`grep -E 'a\.b|\(x\)' f && sed 's/(a)/\1/' g && printf '\x41\n'`);
        return { grep, printf, sed, awk, gitGrep, four, single };
    "#)
    .await;
    let command = |key: &str| value[key]["args"]["command"].as_str().unwrap().to_owned();
    assert_eq!(
        command("grep"),
        r"grep -n 'srcaddr\|cirrus_src' hw/display/cirrus_vga_rop2.h | head"
    );
    assert_eq!(
        command("printf"),
        r"printf 'module e\n\ngo 1.21\n' > go.mod"
    );
    assert_eq!(
        command("sed"),
        r"sed -n '/async _doBatch\|private.*_doBatch/,+60p' 'dist/chunk.js'"
    );
    assert_eq!(
        command("awk"),
        r#"awk '{o=gsub(/\(/,"(");c=gsub(/\)/,")")} 1' f"#
    );
    assert_eq!(
        command("gitGrep"),
        r"git grep -lE '\b(n|np|numpy)\.(int|float)\b'"
    );
    // Four are two, as in JavaScript.
    assert_eq!(command("four"), r"printf '%s\n' '\\server\share'");
    // Single backslashes still reach the shell as written (#46).
    assert_eq!(
        command("single"),
        r"grep -E 'a\.b|\(x\)' f && sed 's/(a)/\1/' g && printf '\x41\n'"
    );
}
