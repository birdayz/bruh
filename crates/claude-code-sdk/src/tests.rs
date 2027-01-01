//! Offline provider/lifecycle checks. The bridge is a shell fixture, not Node,
//! the Agent SDK, a native Claude installation, or a network connection.
#![cfg(target_os = "linux")]

use super::*;
use bruh_core::event;
use bruh_core::item::Image;
use bruh_core::provider::{OutputOptions, ResponseFailure, ToolChoice, ToolSpec};
use std::path::Path;
use tempfile::TempDir;
use tokio::time::timeout;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_ID: &str = "__REQUEST_ID__";
const SESSION_MARK: &str = "__SESSION__";

struct Fixture {
    directory: TempDir,
    root: PathBuf,
    bridge: PathBuf,
}

impl Fixture {
    fn native_root(&self) -> PathBuf {
        let root = self.directory.path().join("native");
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn new(start: Vec<Value>, continuation: Vec<Value>) -> Self {
        Self::scripted(start, continuation, "")
    }

    fn scripted(start: Vec<Value>, continuation: Vec<Value>, after_emit: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("runtime");
        let bridge = directory.path().join("mock bridge.sh");
        let script = format!(
            r#"directory=$(dirname "$0")
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([0-9][0-9]*[-a-z]*\)".*/\1/p')
  named=$(printf '%s\n' "$line" | sed -n 's/.*"session":"\([0-9a-f-]\{{36\}}\)".*/\1/p')
  [ -n "$named" ] && session=$named
  case "$line" in
    *'"op":"probe"'*)
      printf '%s\n' "$line" >> "$directory/probes.jsonl"
      sed "s/{FRAME_ID}/$id/g" "$directory/probe.jsonl"
      continue;;
    *'"op":"catalog"'*) response=catalog; id=catalog;;
    *'"op":"continue"'*) response=continue;;
    *)
      response=start
      starts=$(( $(cat "$directory/starts" 2>/dev/null || echo 0) + 1 ))
      printf '%s' "$starts" > "$directory/starts"
      [ -f "$directory/start.$starts.jsonl" ] && response=start.$starts;;
  esac
  printf '%s\n' "$line" >> "$directory/requests.jsonl"
  sed "s/{FRAME_ID}/$id/g; s/{SESSION_MARK}/$session/g" "$directory/$response.jsonl"
  {after_emit}
done
"#
        );
        std::fs::write(&bridge, script).unwrap();
        let pending: Vec<_> = start
            .iter()
            .filter(|frame| frame["event"]["content_block"]["type"] == "tool_use")
            .map(|frame| frame["event"]["content_block"]["id"].clone())
            .collect();
        write_frames(
            &directory.path().join("probe.jsonl"),
            &[
                json!({"v":1,"id":FRAME_ID,"type":"ready","kind":if pending.is_empty() { "final" } else { "tools" },"pending":pending}),
            ],
        );
        for (name, frames) in [("start", start), ("continue", continuation)] {
            write_frames(&directory.path().join(format!("{name}.jsonl")), &frames);
        }
        Self {
            directory,
            root,
            bridge,
        }
    }

    fn provider(&self) -> ClaudeCodeSdk {
        self.provider_with_settings(Settings::default())
    }

    fn provider_with_settings(&self, settings: Settings) -> ClaudeCodeSdk {
        let mut provider = ClaudeCodeSdk::from_settings(settings).unwrap();
        provider.node = PathBuf::from("/bin/sh");
        provider.bridge = Some(self.bridge.clone());
        provider.runtime_root = Some(self.root.clone());
        provider.workspace = Some(self.directory.path().to_path_buf());
        provider.native_root = Some(self.native_root());
        provider.setup_timeout = Duration::from_secs(2);
        provider.inactivity_timeout = Duration::from_secs(2);
        provider.catalog = AsyncMutex::new(Some(Catalog {
            at: Instant::now(),
            models: vec![Model {
                value: "alias".into(),
                display_name: None,
                resolved_model: Some("resolved".into()),
                supported_effort_levels: vec!["low".into(), "high".into()],
                context_window: None,
            }],
        }));
        provider
    }

    fn write_catalog(&self, models: Value) {
        self.write_catalog_frames(&[json!({"v":1,"id":FRAME_ID,"type":"catalog","models":models})]);
    }

    fn write_catalog_frames(&self, frames: &[Value]) {
        write_frames(&self.directory.path().join("catalog.jsonl"), frames);
    }

    fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(self.directory.path().join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn requests_at_least(&self, count: usize) {
        timeout(TEST_TIMEOUT, async {
            while self.requests().len() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("mock bridge did not receive requests");
    }

    async fn file_written(&self, name: &str) {
        timeout(TEST_TIMEOUT, async {
            while !self.directory.path().join(name).exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("mock bridge did not write its event file");
    }

    async fn directories(&self, expected: usize) {
        timeout(TEST_TIMEOUT, async {
            loop {
                let count = std::fs::read_dir(&self.root)
                    .map(|entries| entries.count())
                    .unwrap_or(0);
                if count == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("private actor directories did not reach expected count");
    }
}

fn write_frames(path: &Path, frames: &[Value]) {
    let output: String = frames.iter().map(|frame| format!("{frame}\n")).collect();
    std::fs::write(path, output).unwrap();
}

const SYSTEM: &str = "exact system\n";

fn request<'a>(key: Option<&'a str>, items: &'a [Item], tools: &'a [ToolSpec]) -> Request<'a> {
    Request {
        conversation_id: key,
        model: "alias",
        effort: Some("high"),
        system: SYSTEM,
        items,
        tools,
        output: OutputOptions::default(),
    }
}

fn tools() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: json!({"type":"object", "properties":{"path":{"type":"string"}}}),
    }]
}

fn wire_name(tools: &[ToolSpec]) -> String {
    wire::encode(&request(None, &[], tools), "resolved")
        .unwrap()
        .config["tools"][0]["name"]
        .as_str()
        .unwrap()
        .into()
}

fn call(id: &str) -> Item {
    Item::ToolCall {
        id: id.into(),
        name: "read".into(),
        args: "{}".into(),
        opaque: None,
    }
}

fn result(id: &str) -> Item {
    Item::ToolResult {
        output_kind: Default::default(),
        metadata: Default::default(),
        id: id.into(),
        output: format!("result for {id}").into(),
        elapsed: None,
        is_error: false,
        presentation: None,
        synthetic: None,
        images: Vec::new(),
    }
}

fn raw_start() -> Value {
    json!({"type":"message_start", "message":{
        "type":"message", "role":"assistant", "id":"msg_test", "model":"resolved", "content":[],
        "usage":{"input_tokens":7, "cache_read_input_tokens":3, "output_tokens":1}
    }})
}

fn raw_response(blocks: Vec<Value>, reason: &str) -> Vec<Value> {
    let mut raw = vec![raw_start()];
    for (index, block) in blocks.into_iter().enumerate() {
        raw.push(json!({"type":"content_block_start", "index":index, "content_block":block}));
        raw.push(json!({"type":"content_block_stop", "index":index}));
    }
    raw.push(json!({"type":"message_delta", "delta":{"stop_reason":reason}, "usage":{"output_tokens":9}}));
    raw.push(json!({"type":"message_stop"}));
    raw
}

fn frames(events: Vec<Value>, boundary: Option<&str>) -> Vec<Value> {
    let mut frames: Vec<_> = events
        .into_iter()
        .map(|event| json!({"v":1,"id":FRAME_ID,"type":"event","event":event}))
        .collect();
    if let Some(kind) = boundary {
        frames.push(json!({"v":1,"id":FRAME_ID,"type":"boundary","kind":kind}));
    }
    frames
}

fn text_frames(text: &str) -> Vec<Value> {
    frames(
        raw_response(vec![json!({"type":"text", "text":text})], "end_turn"),
        Some("final"),
    )
}

fn reusable_text_frames(text: &str) -> Vec<Value> {
    let mut frames = text_frames(text);
    frames.last_mut().unwrap()["reusable"] = json!(true);
    frames
}

fn tool_frames(tools: &[ToolSpec], ids: &[&str]) -> Vec<Value> {
    let name = wire_name(tools);
    frames(
        raw_response(
            ids.iter()
                .map(|id| json!({"type":"tool_use", "id":id, "name":name, "input":{}}))
                .collect(),
            "tool_use",
        ),
        Some("tools"),
    )
}

async fn stream(provider: &ClaudeCodeSdk, req: Request<'_>) -> Result<Response> {
    let (tx, _rx) = event::channel();
    timeout(TEST_TIMEOUT, provider.stream(req, &tx))
        .await
        .expect("provider request hung")
}

fn snapshot(req: &Request<'_>) -> Snapshot {
    let encoded = wire::encode(req, "resolved").unwrap();
    Snapshot::new(req, &encoded.config)
}

#[tokio::test]
async fn gateway_helper_is_cached_for_catalog_and_new_inference_actors() {
    for (route, key) in [
        ("https://first.invalid", "first-key"),
        ("http://second.invalid:8080", "second-key"),
    ] {
        let fixture = Fixture::new(text_frames("done"), vec![]);
        fixture.write_catalog(json!([{"value":"alias","resolvedModel":"resolved"}]));
        let helper = fixture.directory.path().join("helper ; literal.sh");
        std::fs::write(
            &helper,
            format!("printf 'called\n' >> \"$1\"\nprintf '%s' '{key}'\n"),
        )
        .unwrap();
        let provider = fixture.provider_with_settings(Settings {
            base_url: Some(route.into()),
            api_key_command: vec![
                "/bin/sh".into(),
                helper.to_string_lossy().into_owned(),
                fixture
                    .directory
                    .path()
                    .join("helper-calls")
                    .to_string_lossy()
                    .into_owned(),
            ],
            extra_headers: [("x-gateway-key".into(), "{api_key}".into())].into(),
            ..Settings::default()
        });
        let original = std::fs::read_to_string(&fixture.bridge).unwrap();
        std::fs::write(&fixture.bridge, format!("[ \"$ANTHROPIC_BASE_URL\" = '{route}' ] || exit 1\n[ \"$ANTHROPIC_CUSTOM_HEADERS\" = 'x-gateway-key: {key}' ] || exit 1\n{original}")).unwrap();
        *provider.catalog.lock().await = None;
        assert_eq!(provider.models().await, ["alias"]);
        for _ in 0..2 {
            assert!(
                stream(&provider, request(None, &[Item::user("hello")], &[]))
                    .await
                    .is_ok()
            );
        }
        assert_eq!(
            std::fs::read_to_string(fixture.directory.path().join("helper-calls")).unwrap(),
            "called\n"
        );
    }
}

#[tokio::test]
async fn gateway_helper_failure_prevents_actor_start_without_fallback() {
    let fixture = Fixture::new(text_frames("must not run"), vec![]);
    let provider = fixture.provider_with_settings(Settings {
        base_url: Some("https://gateway.invalid".into()),
        api_key_command: vec!["/missing/secret-program".into(), "secret-arg".into()],
        extra_headers: [("x-gateway-key".into(), "{api_key}".into())].into(),
        ..Settings::default()
    });
    assert_eq!(
        provider.spawn(None).await.err().unwrap().to_string(),
        "claude-code-sdk: gateway key helper failed"
    );
    assert_eq!(std::fs::read_dir(&fixture.root).unwrap().count(), 0);
}

#[test]
fn settings_default_and_deserialization_reject_unknown_fields() {
    assert!(Settings::default().config_dir.is_none());
    assert!(
        serde_json::from_value::<Settings>(json!({}))
            .unwrap()
            .config_dir
            .is_none()
    );
    assert!(
        serde_json::from_value::<Settings>(json!({"config_dir": null}))
            .unwrap()
            .config_dir
            .is_none()
    );
    let settings: Settings =
        serde_json::from_value(json!({"config_dir": "/native/account"})).unwrap();
    assert_eq!(settings.config_dir, Some(PathBuf::from("/native/account")));
    for value in [
        json!({"configDir": "/native/account"}),
        json!({"unknown": true}),
        json!({"config_dir": 1}),
    ] {
        assert!(serde_json::from_value::<Settings>(value).is_err());
    }
}

#[test]
fn settings_require_an_absolute_explicit_config_directory_without_reading_it() {
    for path in ["", ".", "relative/config", "~/account"] {
        let error = ClaudeCodeSdk::from_settings(Settings {
            config_dir: Some(PathBuf::from(path)),
            ..Settings::default()
        })
        .err()
        .unwrap();
        assert!(error.to_string().contains("config_dir must be absolute"));
    }
    let directory = tempfile::tempdir().unwrap();
    let absent = directory.path().join("not created");
    assert!(!absent.exists());
    let provider = ClaudeCodeSdk::from_settings(Settings {
        config_dir: Some(absent.clone()),
        ..Settings::default()
    })
    .unwrap();
    assert_eq!(provider.config_dir, Some(absent));
    assert!(ClaudeCodeSdk::new().config_dir.is_none());
    assert!(ClaudeCodeSdk::default().config_dir.is_none());
}

#[tokio::test]
async fn a_gateway_request_limit_lowers_the_declared_byte_limit() {
    let default = ClaudeCodeSdk::new().request_limits("opus").await;
    assert_eq!(default.bytes, Some(32 * 1024 * 1024));
    let gateway = ClaudeCodeSdk::from_settings(Settings {
        max_request_bytes: Some(10 << 20),
        ..Settings::default()
    })
    .unwrap();
    assert_eq!(gateway.request_limits("opus").await.bytes, Some(10 << 20));
    for bytes in [0, 32 * 1024 * 1024 + 1] {
        let error = ClaudeCodeSdk::from_settings(Settings {
            max_request_bytes: Some(bytes),
            ..Settings::default()
        })
        .err()
        .unwrap();
        assert!(error.to_string().contains("max_request_bytes"));
    }
}

#[test]
fn a_cache_ttl_overrides_ambient_cache_switches_in_the_child() {
    let settings: Settings = serde_json::from_str(r#"{"cache_ttl":"5m"}"#).unwrap();
    assert_eq!(settings.cache_ttl, Some(CacheTtl::FiveMinutes));
    assert!(serde_json::from_str::<Settings>(r#"{"cache_ttl":"2h"}"#).is_err());
    let mut command = tokio::process::Command::new("true");
    process::cache_environment(&mut command, CacheTtl::OneHour);
    let env: HashMap<_, _> = command
        .as_std()
        .get_envs()
        .map(|(name, value)| (name.to_str().unwrap(), value.and_then(|v| v.to_str())))
        .collect();
    assert_eq!(env["CLAUDE_CODE_PROMPT_CACHE_TTL"], Some("1h"));
    assert_eq!(env["CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL"], Some("1h"));
    assert_eq!(env["FORCE_PROMPT_CACHING_5M"], None);
    assert_eq!(env["ENABLE_PROMPT_CACHING_1H"], None);
}

#[test]
fn settings_child_environment_is_instance_scoped_for_catalog_and_inference() {
    const CHILD: &str = "BRUH_SDK_SETTINGS_TEST_CHILD";
    const AUTH: &[&str] = &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
        "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
        "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
        "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
    ];
    if std::env::var_os(CHILD).is_none() {
        // Seed only this isolated test process, never the test runner's global
        // environment. Its mock bridge children must inherit or override it.
        let ambient = tempfile::tempdir().unwrap();
        std::fs::write(ambient.path().join("account"), "ambient").unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "tests::settings_child_environment_is_instance_scoped_for_catalog_and_inference",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("CLAUDE_CONFIG_DIR", ambient.path())
            .env("BRUH_SDK_TEST_KEEP_ENV", "preserved");
        for name in AUTH {
            command.env(name, format!("fake-{name}"));
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "isolated settings test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    async fn run() {
        let ambient = PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR").unwrap());
        let first = Fixture::new(text_frames("first"), vec![]);
        let second = Fixture::new(text_frames("second"), vec![]);
        let defaults = Fixture::new(text_frames("ambient"), vec![]);
        let first_config = first.directory.path().join("native account one");
        let second_config = second.directory.path().join("native account two");
        for (path, account) in [(&first_config, "first"), (&second_config, "second")] {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("account"), account).unwrap();
        }
        let first_provider = first.provider_with_settings(Settings {
            config_dir: Some(first_config.clone()),
            ..Settings::default()
        });
        let second_provider = second.provider_with_settings(Settings {
            config_dir: Some(second_config.clone()),
            ..Settings::default()
        });
        let default_provider = defaults.provider();
        let dump: String = std::iter::once("CLAUDE_CONFIG_DIR")
            .chain(AUTH.iter().copied())
            .chain(std::iter::once("BRUH_SDK_TEST_KEEP_ENV"))
            .map(|name| format!("printf '%s=%s\\n' '{name}' \"${{{name}-unset}}\"\n"))
            .collect();
        let script = format!(
            r#"directory=$(dirname "$0")
while IFS= read -r line; do
  case "$line" in
    *'"op":"catalog"'*) response=catalog; id=catalog;;
    *) response=start; id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([0-9][0-9]*\)".*/\1/p');;
  esac
  {{
    {dump}
    printf 'selected=%s\n' "$(cat "$CLAUDE_CONFIG_DIR/account")"
  }} > "$directory/$response.environment"
  sed "s/{FRAME_ID}/$id/g" "$directory/$response.jsonl"
done
"#
        );
        for fixture in [&first, &second, &defaults] {
            std::fs::write(&fixture.bridge, &script).unwrap();
            write_frames(
                &fixture.directory.path().join("catalog.jsonl"),
                &[
                    json!({"v":1,"id":"catalog","type":"catalog","models":[{"value":"alias","resolvedModel":"resolved"}]}),
                ],
            );
        }
        async fn check(
            fixture: &Fixture,
            provider: &ClaudeCodeSdk,
            config: PathBuf,
            account: &str,
            explicit: bool,
        ) {
            *provider.catalog.lock().await = None;
            assert_eq!(provider.models().await, ["alias"]);
            assert_eq!(
                stream(provider, request(None, &[Item::user("hello")], &[]))
                    .await
                    .unwrap()
                    .items[0],
                Item::assistant(account)
            );
            let mut expected = format!("CLAUDE_CONFIG_DIR={}\n", config.display());
            for name in AUTH {
                let value = if explicit {
                    "unset".into()
                } else {
                    format!("fake-{name}")
                };
                expected.push_str(&format!("{name}={value}\n"));
            }
            expected.push_str(&format!(
                "BRUH_SDK_TEST_KEEP_ENV=preserved\nselected={account}\n"
            ));
            for operation in ["catalog", "start"] {
                assert_eq!(
                    std::fs::read_to_string(
                        fixture
                            .directory
                            .path()
                            .join(format!("{operation}.environment"))
                    )
                    .unwrap(),
                    expected,
                    "{account} {operation}"
                );
            }
            fixture.directories(0).await;
        }
        tokio::join!(
            check(&first, &first_provider, first_config, "first", true),
            check(&second, &second_provider, second_config, "second", true),
            check(
                &defaults,
                &default_provider,
                ambient.clone(),
                "ambient",
                false
            ),
        );
        assert_eq!(
            std::env::var_os("CLAUDE_CONFIG_DIR"),
            Some(ambient.into_os_string())
        );
        for name in AUTH {
            assert_eq!(std::env::var(name).unwrap(), format!("fake-{name}"));
        }
    }
    tokio::runtime::Runtime::new().unwrap().block_on(run());
}

#[test]
fn snapshot_checks_every_request_control_even_with_tools_withheld() {
    let definitions = tools();
    let items = [Item::user("hello")];
    let base = request(Some("a"), &items, &definitions);
    let expected = snapshot(&base);
    assert!(snapshot(&base) == expected);
    let mut changed = base.clone();
    changed.conversation_id = Some("b");
    assert!(
        snapshot(&changed) == expected,
        "routing is not prompt state"
    );
    changed.model = "different-alias-for-same-model";
    assert!(snapshot(&changed) != expected);
    changed = base.clone();
    changed.system = "edited system";
    assert!(snapshot(&changed) != expected);
    changed = base.clone();
    changed.effort = None;
    assert!(snapshot(&changed) != expected);
    changed = base.clone();
    changed.output.tool_choice = ToolChoice::None;
    let withheld = snapshot(&changed);
    assert!(withheld != expected);
    for field in ["name", "description", "parameters"] {
        let mut definitions = definitions.clone();
        match field {
            "name" => definitions[0].name = "other".into(),
            "description" => definitions[0].description = "changed".into(),
            _ => definitions[0].parameters = json!({"type":"object","additionalProperties":false}),
        }
        let mut req = base.clone();
        req.tools = &definitions;
        assert!(snapshot(&req) != expected, "ignored {field}");
        req.output.tool_choice = ToolChoice::None;
        assert!(snapshot(&req) != withheld, "ignored withheld {field}");
    }
}

#[tokio::test]
async fn reusable_final_continues_user_suffix_through_tools_and_another_final() {
    let definitions = tools();
    let fixture = Fixture::new(
        reusable_text_frames("first answer"),
        tool_frames(&definitions, &["call_a"]),
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("hello")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    fixture.directories(1).await;
    assert!(
        provider.shared.state.lock().unwrap().parked[&history_key("a", SYSTEM)]
            .pending
            .is_empty()
    );
    items.extend([Item::user("read one"), Item::user("and two")]);
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(response.items, [call("call_a")]);
    let commands = fixture.requests();
    assert_eq!(commands[1]["op"], "continue");
    assert_eq!(
        commands[1]["messages"],
        json!([{"role":"user","content":[
            {"type":"text","text":"read one"}, {"type":"text","text":"and two"}
        ]}])
    );
    items.extend(response.items);
    items.push(result("call_a"));
    write_frames(
        &fixture.directory.path().join("probe.jsonl"),
        &[json!({"v":1,"id":FRAME_ID,"type":"ready","kind":"tools","pending":["call_a"]})],
    );
    write_frames(
        &fixture.directory.path().join("continue.jsonl"),
        &reusable_text_frames("finished"),
    );
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    assert!(
        provider.shared.state.lock().unwrap().parked[&history_key("a", SYSTEM)]
            .pending
            .is_empty()
    );
    items.push(Item::user("one more"));
    write_frames(
        &fixture.directory.path().join("probe.jsonl"),
        &[json!({"v":1,"id":FRAME_ID,"type":"ready","kind":"final","pending":[]})],
    );
    write_frames(
        &fixture.directory.path().join("continue.jsonl"),
        &text_frames("last answer"),
    );
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(response.items, [Item::assistant("last answer")]);
    assert_eq!(
        fixture
            .requests()
            .iter()
            .map(|frame| frame["op"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["start", "continue", "continue", "continue"]
    );
    fixture.directories(0).await;
}

#[tokio::test]
async fn final_continuation_encodes_only_new_users_even_when_history_merges() {
    let fixture = Fixture::new(reusable_text_frames("answer"), text_frames("next"));
    let provider = fixture.provider();
    let history = vec![Item::user("already answered")];
    let req = request(Some("a"), &history, &[]);
    provider.park(
        history_key("a", SYSTEM),
        Parked {
            session: None,
            actor: provider.spawn(None).await.unwrap(),
            snapshot: snapshot(&req),
            history: history.clone(),
            pending: HashSet::new(),
            at: Instant::now(),
        },
    );
    let mut items = history;
    items.extend([Item::user("new one"), Item::user("new two")]);
    stream(&provider, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    assert_eq!(
        fixture.requests()[0]["messages"],
        json!([{"role":"user","content":[
            {"type":"text","text":"new one"}, {"type":"text","text":"new two"}
        ]}])
    );
    fixture.directories(0).await;
}

#[tokio::test]
async fn final_mismatch_reconstructs_instead_of_reusing() {
    for mismatch in [
        "prefix",
        "system",
        "model",
        "effort",
        "tools",
        "choice",
        "empty",
        "assistant",
        "expired",
    ] {
        let fixture = Fixture::new(
            reusable_text_frames("answer"),
            text_frames("must not resume"),
        );
        let provider = fixture.provider();
        let mut items = vec![Item::user("hello")];
        let response = stream(&provider, request(Some("a"), &items, &[]))
            .await
            .unwrap();
        items.extend(response.items);
        if mismatch != "empty" {
            items.push(if mismatch == "assistant" {
                Item::assistant("injected")
            } else {
                Item::user("next")
            });
        }
        if mismatch == "prefix" {
            items[0] = Item::user("edited");
        }
        if mismatch == "expired" {
            provider
                .shared
                .state
                .lock()
                .unwrap()
                .parked
                .get_mut(&history_key("a", SYSTEM))
                .unwrap()
                .at = Instant::now() - IDLE;
        }
        let definitions = tools();
        let mut req = request(Some("a"), &items, &[]);
        match mismatch {
            "system" => req.system = "changed",
            "model" => req.model = "resolved",
            "effort" => req.effort = Some("low"),
            "tools" => req.tools = &definitions,
            "choice" => req.output.tool_choice = ToolChoice::None,
            _ => {}
        }
        stream(&provider, req).await.unwrap();
        assert_eq!(fixture.requests()[1]["op"], "start", "{mismatch}");
        drop(provider);
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn final_requires_an_explicit_boolean_reusable_flag() {
    for reusable in [None, Some(json!(false)), Some(json!("true"))] {
        let mut output = text_frames("answer");
        if let Some(value) = reusable {
            output.last_mut().unwrap()["reusable"] = value;
        }
        let fixture = Fixture::new(output, vec![]);
        let provider = fixture.provider();
        let response = stream(&provider, request(Some("a"), &[Item::user("hello")], &[]))
            .await
            .unwrap();
        assert_eq!(response.items, [Item::assistant("answer")]);
        assert!(provider.shared.state.lock().unwrap().parked.is_empty());
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn silent_final_is_not_parked_even_if_marked_reusable() {
    let mut output = frames(raw_response(vec![], "end_turn"), Some("final"));
    output.last_mut().unwrap()["reusable"] = json!(true);
    let fixture = Fixture::new(output, vec![]);
    let provider = fixture.provider();
    let error = stream(&provider, request(Some("a"), &[Item::user("hello")], &[]))
        .await
        .err()
        .unwrap();
    assert!(error.downcast_ref::<ResponseFailure>().unwrap().is_silent());
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    fixture.directories(0).await;
}

#[tokio::test]
async fn a_refused_call_ends_at_a_final_boundary_as_the_refusal() {
    let tools = tools();
    let mut raw = raw_response(
        vec![json!({"type":"tool_use", "id":"cut", "name":wire_name(&tools), "input":{}})],
        "refusal",
    );
    let delta = raw.len() - 2;
    raw[delta]["delta"]["stop_details"] = json!({"type":"refusal", "category":"cyber", "explanation":"Cyber safeguards flagged this message."});
    let fixture = Fixture::new(frames(raw, Some("final")), vec![]);
    let provider = fixture.provider();
    let error = stream(
        &provider,
        request(Some("a"), &[Item::user("hello")], &tools),
    )
    .await
    .err()
    .unwrap();
    let message = error.to_string();
    assert!(
        error.downcast_ref::<ResponseFailure>().is_some(),
        "{message}"
    );
    assert!(message.contains("category=cyber"), "{message}");
    assert!(
        message.contains("Cyber safeguards flagged this message."),
        "{message}"
    );
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    fixture.directories(0).await;
}

#[tokio::test]
async fn final_health_handshake_rejects_malformed_stale_and_unresponsive_actors() {
    let ready = json!({"v":1,"id":FRAME_ID,"type":"ready","kind":"final","pending":[]});
    let mut cases = vec![vec![]];
    for (key, value) in [
        ("v", json!(2)),
        ("id", json!("stale")),
        ("type", json!("boundary")),
        ("kind", json!("tools")),
        ("pending", json!(["unexpected"])),
        ("pending", json!([1])),
        ("pending", Value::Null),
    ] {
        let mut frame = ready.clone();
        frame[key] = value;
        cases.push(vec![frame]);
    }
    cases.push(vec![
        json!({"v":1,"id":FRAME_ID,"type":"error","message":"SDK query ended while idle"}),
    ]);
    for probe in cases {
        let fixture = Fixture::new(
            reusable_text_frames("answer"),
            text_frames("must not resume"),
        );
        let mut provider = fixture.provider();
        provider.setup_timeout = Duration::from_millis(100);
        let mut items = vec![Item::user("hello")];
        let response = stream(&provider, request(Some("a"), &items, &[]))
            .await
            .unwrap();
        items.extend(response.items);
        items.push(Item::user("next"));
        write_frames(&fixture.directory.path().join("probe.jsonl"), &probe);
        stream(&provider, request(Some("a"), &items, &[]))
            .await
            .unwrap();
        assert_eq!(fixture.requests()[1]["op"], "start");
        drop(provider);
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn final_response_decodes_accounts_and_cleans_actor() {
    let mut output = text_frames("done");
    output.last_mut().unwrap()["context_windows"] = json!({"resolved":123456,"invalid":0});
    let fixture = Fixture::new(output, vec![]);
    let provider = fixture.provider();
    assert_eq!(provider.context_window("alias").await, None);
    assert_eq!(provider.context_window("resolved").await, None);
    let items = [Item::user("hello")];
    let response = stream(&provider, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    assert_eq!(response.items, [Item::assistant("done")]);
    assert_eq!(response.usage.input, 10);
    assert_eq!(response.usage.output, 9);
    assert_eq!(provider.context_window("alias").await, Some(123456));
    assert_eq!(provider.context_window("resolved").await, Some(123456));
    assert_eq!(provider.context_window("invalid").await, None);
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    assert!(provider.shared.state.lock().unwrap().busy.is_empty());
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE);
    fixture.directories(0).await;
}

#[tokio::test]
async fn tools_park_and_reversed_results_continue_the_same_actor_by_id() {
    let definitions = tools();
    let fixture = Fixture::new(
        tool_frames(&definitions, &["call_a", "call_b"]),
        text_frames("finished"),
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read both")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(response.items, [call("call_a"), call("call_b")]);
    assert_eq!(provider.shared.state.lock().unwrap().parked.len(), 1);
    fixture.directories(1).await;
    items.extend(response.items);
    items.extend([
        result("call_b"),
        result("call_a"),
        Item::user("steer one"),
        Item::user("steer two"),
    ]);
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(response.items, [Item::assistant("finished")]);
    let commands = fixture.requests();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["op"], "start");
    assert_eq!(commands[1]["op"], "continue");
    let content = commands[1]["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 4);
    assert_eq!(content[0]["tool_use_id"], "call_b");
    assert_eq!(content[1]["tool_use_id"], "call_a");
    assert_eq!(content[2]["text"], "steer one");
    assert_eq!(content[3]["text"], "steer two");
    fixture.directories(0).await;
}

#[tokio::test]
async fn parked_match_requires_exact_prefix_and_complete_uninterrupted_results() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    let definitions = tools();
    let history = vec![Item::user("first"), call("call_a"), call("call_b")];
    let seed = request(Some("a"), &history[..1], &definitions);
    let parked = Parked {
        session: None,
        actor: provider.spawn(None).await.unwrap(),
        snapshot: snapshot(&seed),
        history: history.clone(),
        pending: HashSet::from(["call_a".into(), "call_b".into()]),
        at: Instant::now(),
    };
    for suffix in [
        vec![result("call_a"), result("call_b")],
        vec![result("call_b"), result("call_a"), Item::user("after")],
    ] {
        let mut items = history.clone();
        items.extend(suffix);
        let req = request(Some("a"), &items, &definitions);
        assert!(parked.matches(&req, &snapshot(&req)));
    }
    for suffix in [
        vec![],
        vec![result("call_a")],
        vec![Item::user("too early"), result("call_a"), result("call_b")],
        vec![result("call_a"), Item::user("between"), result("call_b")],
        vec![result("call_a"), result("call_a"), result("call_b")],
        vec![result("unknown"), result("call_a"), result("call_b")],
        vec![
            result("call_a"),
            result("call_b"),
            Item::assistant("injected"),
        ],
    ] {
        let mut items = history.clone();
        items.extend(suffix);
        let req = request(Some("a"), &items, &definitions);
        assert!(
            !parked.matches(&req, &parked.snapshot),
            "accepted {items:?}"
        );
    }
    let mut replaced = history.clone();
    replaced[0] = Item::user("edited same-length history");
    replaced.extend([result("call_a"), result("call_b")]);
    assert!(!parked.matches(
        &request(Some("a"), &replaced, &definitions),
        &parked.snapshot
    ));
    drop(parked);
    fixture.directories(0).await;
}

#[tokio::test]
async fn same_count_edits_and_image_payload_edits_reconstruct_instead_of_resume() {
    for edit_image in [false, true] {
        let definitions = tools();
        let fixture = Fixture::new(
            tool_frames(&definitions, &["call_a"]),
            text_frames("must not resume"),
        );
        let provider = fixture.provider();
        let mut previous_result = result("historical");
        if let Item::ToolResult { images, .. } = &mut previous_result {
            images.push(Image {
                media_type: "image/png".into(),
                data: "old-image".into(),
            });
        }
        let mut items = vec![
            Item::user("old text"),
            call("historical"),
            previous_result,
            Item::user("next"),
        ];
        let response = stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        items.extend(response.items);
        items.push(result("call_a"));
        if edit_image {
            if let Item::ToolResult { images, .. } = &mut items[2] {
                images[0].data = "new-image".into();
            }
        } else {
            items[0] = Item::user("new text");
        }
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        let commands = fixture.requests();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[1]["op"], "start", "reused stale history");
        let serialized = commands[1]["messages"].to_string();
        assert!(serialized.contains(if edit_image { "new-image" } else { "new text" }));
        drop(provider);
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn compaction_reconstructs_and_does_not_deliver_results_into_old_query() {
    let definitions = tools();
    let fixture = Fixture::new(tool_frames(&definitions, &["call_a"]), text_frames("stale"));
    let provider = fixture.provider();
    let initial = [
        Item::user("large old conversation"),
        Item::assistant("previous answer"),
        Item::user("work"),
    ];
    let response = stream(&provider, request(Some("a"), &initial, &definitions))
        .await
        .unwrap();
    let mut compacted = vec![Item::user("checkpoint of previous work")];
    compacted.extend(response.items);
    compacted.push(result("call_a"));
    stream(&provider, request(Some("a"), &compacted, &definitions))
        .await
        .unwrap();
    let commands = fixture.requests();
    assert_eq!(commands[1]["op"], "start");
    assert!(
        !commands[1]["messages"]
            .to_string()
            .contains("large old conversation")
    );
    drop(provider);
    fixture.directories(0).await;
}

#[tokio::test]
async fn rebuilt_text_after_tool_results_is_the_prompt_and_its_silent_answer_is_reported() {
    let definitions = tools();
    let silent = frames(
        raw_response(
            vec![json!({"type":"thinking", "thinking":"", "signature":"sig"})],
            "end_turn",
        ),
        Some("final"),
    );
    let fixture = Fixture::new(silent, vec![]);
    let provider = fixture.provider();
    let items = [
        Item::user("work"),
        call("call_a"),
        result("call_a"),
        Item::user("summarize"),
    ];
    let error = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .err()
        .unwrap();
    let failure = error
        .downcast_ref::<ResponseFailure>()
        .expect("discarded measured usage");
    assert!(failure.is_silent(), "{error}");
    let commands = fixture.requests();
    assert_eq!(commands[0]["op"], "start");
    let messages = commands[0]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(
        messages[3],
        json!({"role":"user", "content":[{"type":"text", "text":"summarize"}]})
    );
    drop(provider);
    fixture.directories(0).await;
}

#[tokio::test]
async fn changed_system_reconstructs_while_other_conversation_stays_parked() {
    let definitions = tools();
    let fixture = Fixture::new(
        tool_frames(&definitions, &["call_a"]),
        text_frames("continued"),
    );
    let provider = fixture.provider();
    let items = [Item::user("read")];
    let a = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    let b = stream(&provider, request(Some("b"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(provider.shared.state.lock().unwrap().parked.len(), 2);
    let mut a_items = items.to_vec();
    a_items.extend(a.items);
    a_items.push(result("call_a"));
    let mut req = request(Some("a"), &a_items, &definitions);
    req.system = "new system";
    stream(&provider, req).await.unwrap();
    assert!(
        provider
            .shared
            .state
            .lock()
            .unwrap()
            .parked
            .contains_key(&history_key("b", SYSTEM))
    );
    let mut b_items = items.to_vec();
    b_items.extend(b.items);
    b_items.push(result("call_a"));
    stream(&provider, request(Some("b"), &b_items, &definitions))
        .await
        .unwrap();
    let commands = fixture.requests();
    assert_eq!(commands[2]["op"], "start");
    assert_eq!(commands[2]["config"]["system"], "new system");
    assert_eq!(commands[3]["op"], "continue");
    drop(provider);
    fixture.directories(0).await;
}

#[tokio::test]
async fn missing_conversation_identity_does_not_cache_a_pending_actor() {
    let definitions = tools();
    let fixture = Fixture::new(tool_frames(&definitions, &["call_a"]), vec![]);
    let provider = fixture.provider();
    stream(
        &provider,
        request(None, &[Item::user("read")], &definitions),
    )
    .await
    .unwrap();
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    fixture.directories(0).await;
}

#[tokio::test]
async fn final_waits_for_confirmed_boundary_not_merely_message_stop() {
    let raw = raw_response(vec![json!({"type":"text", "text":"answer"})], "end_turn");
    let fixture = Fixture::scripted(
        frames(raw, None),
        vec![],
        "touch \"$directory/stopped\"; while [ ! -f \"$directory/release\" ]; do sleep 0.01; done; sed \"s/__REQUEST_ID__/$id/g\" \"$directory/final.jsonl\"",
    );
    write_frames(
        &fixture.directory.path().join("final.jsonl"),
        &[json!({"v":1,"id":FRAME_ID,"type":"boundary","kind":"final"})],
    );
    let provider = fixture.provider();
    let items = [Item::user("hello")];
    let (tx, _rx) = event::channel();
    let mut future = Box::pin(provider.stream(request(Some("a"), &items, &[]), &tx));
    timeout(TEST_TIMEOUT, async {
        loop {
            tokio::select! {
                _ = &mut future => panic!("accepted unconfirmed final output"),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {
                    if fixture.directory.path().join("stopped").exists() { break; }
                }
            }
        }
    })
    .await
    .expect("mock did not reach message_stop");
    assert!(
        timeout(Duration::from_millis(30), &mut future)
            .await
            .is_err()
    );
    std::fs::write(fixture.directory.path().join("release"), "").unwrap();
    let response = timeout(TEST_TIMEOUT, future).await.unwrap().unwrap();
    assert_eq!(response.items, [Item::assistant("answer")]);
    fixture.directories(0).await;
}

#[tokio::test]
async fn same_identity_is_busy_and_cancellation_releases_permit_and_actor() {
    let fixture = Fixture::scripted(frames(vec![raw_start()], None), vec![], "sleep 60");
    let provider = Arc::new(fixture.provider());
    let task_provider = provider.clone();
    let task = tokio::spawn(async move {
        stream(
            &task_provider,
            request(Some("same"), &[Item::user("first")], &[]),
        )
        .await
    });
    fixture.requests_at_least(1).await;
    let error = stream(
        &provider,
        request(Some("same"), &[Item::user("second")], &[]),
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains("already has an active request"));
    assert_eq!(fixture.requests().len(), 1);
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE - 1);
    task.abort();
    match task.await {
        Err(error) => assert!(error.is_cancelled()),
        Ok(_) => panic!("cancelled request completed"),
    }
    assert!(provider.shared.state.lock().unwrap().busy.is_empty());
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE);
    fixture.directories(0).await;
}

#[tokio::test]
async fn distinct_conversations_are_independent_concurrent_requests() {
    let fixture = Fixture::scripted(frames(vec![raw_start()], None), vec![], "sleep 60");
    let provider = Arc::new(fixture.provider());
    let mut tasks = Vec::new();
    for key in ["a", "b"] {
        let provider = provider.clone();
        tasks.push(tokio::spawn(async move {
            stream(&provider, request(Some(key), &[Item::user("work")], &[])).await
        }));
    }
    fixture.requests_at_least(2).await;
    assert_eq!(provider.shared.state.lock().unwrap().busy.len(), 2);
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE - 2);
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    assert!(provider.shared.state.lock().unwrap().busy.is_empty());
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE);
    fixture.directories(0).await;
}

#[tokio::test]
async fn continuation_cancellation_owns_parked_actor_before_semaphore_wait() {
    let definitions = tools();
    let fixture = Fixture::new(
        tool_frames(&definitions, &["call_a"]),
        text_frames("continued"),
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    items.push(result("call_a"));
    let permits = provider
        .active
        .acquire_many(MAX_ACTIVE as u32)
        .await
        .unwrap();
    let (tx, _rx) = event::channel();
    let mut future = Box::pin(provider.stream(request(Some("a"), &items, &definitions), &tx));
    assert!(
        timeout(Duration::from_millis(30), &mut future)
            .await
            .is_err()
    );
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    assert!(provider.shared.state.lock().unwrap().busy.contains("a"));
    // A queued continuation must not retain its removed actor outside either
    // the active-request bound or the parked-cache bound.
    fixture.directories(0).await;
    drop(future);
    assert!(provider.shared.state.lock().unwrap().busy.is_empty());
    drop(permits);
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE);
    assert_eq!(fixture.requests().len(), 1);
    fixture.directories(0).await;
}

#[tokio::test]
async fn saturated_continuation_reconstructs_after_capacity_returns() {
    let definitions = tools();
    let fixture = Fixture::new(
        tool_frames(&definitions, &["call_a"]),
        text_frames("must not resume"),
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    items.push(result("call_a"));
    let permits = provider
        .active
        .acquire_many(MAX_ACTIVE as u32)
        .await
        .unwrap();
    let (tx, _rx) = event::channel();
    let mut future = Box::pin(provider.stream(request(Some("a"), &items, &definitions), &tx));
    assert!(
        timeout(Duration::from_millis(30), &mut future)
            .await
            .is_err()
    );
    fixture.directories(0).await;
    drop(permits);
    timeout(TEST_TIMEOUT, future).await.unwrap().unwrap();
    let commands = fixture.requests();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1]["op"], "start");
    drop(provider);
    fixture.directories(0).await;
}

#[tokio::test]
async fn continuation_cancellation_owns_parked_actor_before_catalog_wait() {
    let definitions = tools();
    let fixture = Fixture::new(
        tool_frames(&definitions, &["call_a"]),
        text_frames("continued"),
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    items.push(result("call_a"));
    let catalog = provider.catalog.lock().await;
    let (tx, _rx) = event::channel();
    let mut future = Box::pin(provider.stream(request(Some("a"), &items, &definitions), &tx));
    assert!(
        timeout(Duration::from_millis(30), &mut future)
            .await
            .is_err()
    );
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE - 1);
    drop(future);
    drop(catalog);
    assert!(provider.shared.state.lock().unwrap().busy.is_empty());
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE);
    fixture.directories(0).await;
}

#[tokio::test]
async fn authentication_failure_discards_parked_actor_and_user_retry_rebuilds_history() {
    let definitions = tools();
    let diagnostic = "Claude Code reported an assistant error (error=authentication_failed). \
        The Claude Code login is missing, invalid or expired. Run `claude auth login` \
        (using this provider's CLAUDE_CONFIG_DIR if configured), then retry.";
    let fixture = Fixture::new(
        tool_frames(&definitions, &["call_a"]),
        vec![json!({"v":1,"id":FRAME_ID,"type":"error","message":diagnostic})],
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    items.push(result("call_a"));
    let error = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.to_string(),
        format!("claude-code-sdk: {diagnostic} (model=resolved, message=unknown)")
    );
    assert_eq!(fixture.requests().len(), 2, "must not retry automatically");
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    assert!(provider.shared.state.lock().unwrap().busy.is_empty());
    fixture.directories(0).await;

    write_frames(
        &fixture.directory.path().join("start.jsonl"),
        &text_frames("recovered"),
    );
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "recovered"));
    let commands = fixture.requests();
    assert_eq!(commands.len(), 3);
    assert_eq!(commands[1]["op"], "continue");
    assert_eq!(commands[2]["op"], "start");
    assert_eq!(
        commands[2]["messages"],
        json!(
            wire::encode(&request(Some("a"), &items, &definitions), "resolved")
                .unwrap()
                .start_messages()
        )
    );
    fixture.directories(0).await;
}

#[tokio::test]
async fn measured_bridge_errors_and_inactivity_failures_keep_usage() {
    let mut frames = frames(vec![raw_start()], None);
    frames.push(json!({"v":1,"id":FRAME_ID,"type":"error","message":"SDK query failed safely"}));
    for frames in [frames, self::frames(vec![raw_start()], None)] {
        let fixture = Fixture::new(frames, vec![]);
        let mut provider = fixture.provider();
        // The timer also covers the shell bridge's first frame (a fork and
        // exec of sed), so it must be long against scheduling delay on a
        // loaded machine, or the usage frame is never read.
        provider.inactivity_timeout = Duration::from_secs(2);
        let error = stream(&provider, request(Some("a"), &[Item::user("hello")], &[]))
            .await
            .err()
            .unwrap();
        let failure = error
            .downcast_ref::<ResponseFailure>()
            .expect("discarded measured usage");
        assert_eq!(failure.usage().input, 10);
        assert_eq!(failure.usage().output, 1);
        assert!(
            error.to_string().contains("SDK query failed safely")
                || error.to_string().contains("inactivity timeout")
        );
        assert_eq!(error.to_string().matches("claude-code-sdk").count(), 1);
        assert!(provider.shared.state.lock().unwrap().busy.is_empty());
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn invalid_protocol_frames_and_boundary_mismatches_fail_closed() {
    let complete = raw_response(
        vec![json!({"type":"text", "text":"not committed"})],
        "end_turn",
    );
    let mut after_complete = frames(complete.clone(), None);
    after_complete.push(json!({"v":1,"id":FRAME_ID,"type":"event","event":raw_start()}));
    for frames in [
        vec![json!({"v":2,"id":FRAME_ID,"type":"boundary","kind":"final"})],
        vec![json!({"v":1,"id":"wrong-id","type":"boundary","kind":"final"})],
        vec![json!({"v":1,"id":FRAME_ID,"type":"boundary","kind":"final"})],
        vec![json!({"v":1,"id":FRAME_ID,"type":"unknown"})],
        vec![json!({"v":1,"id":FRAME_ID,"type":"error","message":"invalid\ndiagnostic"})],
        frames(complete, Some("tools")),
        after_complete,
    ] {
        let fixture = Fixture::new(frames, vec![]);
        let provider = fixture.provider();
        assert!(
            stream(&provider, request(Some("a"), &[Item::user("hello")], &[]))
                .await
                .is_err()
        );
        assert!(provider.shared.state.lock().unwrap().parked.is_empty());
        assert!(provider.shared.state.lock().unwrap().busy.is_empty());
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn tool_choice_none_rejects_native_calls_even_if_definition_was_supplied() {
    let definitions = tools();
    let fixture = Fixture::new(tool_frames(&definitions, &["call_a"]), vec![]);
    let provider = fixture.provider();
    let items = [Item::user("answer only")];
    let mut req = request(Some("a"), &items, &definitions);
    req.output.tool_choice = ToolChoice::None;
    let error = stream(&provider, req).await.err().unwrap();
    assert!(error.to_string().contains("unadvertised tool"));
    assert_eq!(fixture.requests()[0]["config"]["tools"], json!([]));
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    fixture.directories(0).await;
}

#[tokio::test]
async fn a_call_to_a_tool_only_history_names_returns_to_core_and_is_not_parked() {
    let retired = vec![ToolSpec {
        name: "bash".into(),
        ..tools().remove(0)
    }];
    let mut output = tool_frames(&retired, &["call_new"]);
    output.last_mut().unwrap()["reusable"] = json!(false);
    let fixture = Fixture::new(output, vec![]);
    fixture.write_start(2, &text_frames("done"));
    let provider = fixture.provider();
    let definitions = tools();
    let mut items = vec![
        Item::user("run"),
        Item::ToolCall {
            id: "call_old".into(),
            name: "bash".into(),
            args: "{}".into(),
            opaque: None,
        },
        result("call_old"),
    ];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert!(matches!(
        &response.items[..],
        [Item::ToolCall { id, name, .. }] if id == "call_new" && name == "bash"
    ));
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    items.extend(response.items);
    items.push(result("call_new"));
    stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(fixture.ops(), ["start", "start"]);
    fixture.directories(0).await;
}

#[tokio::test]
async fn invalid_history_drops_prior_actor_without_starting_or_continuing() {
    let definitions = tools();
    let fixture = Fixture::new(tool_frames(&definitions, &["call_a"]), text_frames("wrong"));
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    assert!(
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .is_err()
    );
    assert_eq!(fixture.requests().len(), 1);
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    fixture.directories(0).await;
}

#[tokio::test]
async fn cache_evicts_oldest_and_begin_sweeps_expired_actors() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    let items = [Item::user("unused")];
    for index in 0..=MAX_PARKED {
        provider.park(
            index.to_string(),
            Parked {
                session: None,
                actor: provider.spawn(None).await.unwrap(),
                snapshot: snapshot(&request(None, &items, &[])),
                history: items.to_vec(),
                pending: HashSet::new(),
                at: Instant::now() - Duration::from_secs((MAX_PARKED - index) as u64),
            },
        );
    }
    assert_eq!(
        provider.shared.state.lock().unwrap().parked.len(),
        MAX_PARKED
    );
    assert!(
        !provider
            .shared
            .state
            .lock()
            .unwrap()
            .parked
            .contains_key("0")
    );
    fixture.directories(MAX_PARKED).await;
    {
        let mut state = provider.shared.state.lock().unwrap();
        state.parked.get_mut("1").unwrap().at = Instant::now() - IDLE - Duration::from_secs(1);
    }
    let (_busy, taken, _id) = provider.begin(Some("new"), Some("new")).unwrap();
    assert!(taken.is_none());
    assert!(
        !provider
            .shared
            .state
            .lock()
            .unwrap()
            .parked
            .contains_key("1")
    );
    fixture.directories(MAX_PARKED - 1).await;
    drop(_busy);
    provider.start_reaper();
    drop(provider);
    fixture.directories(0).await;
}

#[tokio::test]
async fn dead_parked_process_is_reconstructed_from_authoritative_history() {
    let definitions = tools();
    let fixture = Fixture::scripted(
        tool_frames(&definitions, &["call_a"]),
        text_frames("stale"),
        "while [ ! -f \"$directory/exit\" ]; do sleep 0.01; done; exit 0",
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    items.push(result("call_a"));
    std::fs::write(fixture.directory.path().join("exit"), "").unwrap();
    fixture.directories(0).await;
    stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    let commands = fixture.requests();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1]["op"], "start");
    assert!(
        commands[1]["messages"]
            .to_string()
            .contains("result for call_a")
    );
    drop(provider);
    fixture.directories(0).await;
}

#[tokio::test]
async fn stale_query_error_queued_in_a_live_bridge_is_a_safe_cache_miss() {
    let definitions = tools();
    let fixture = Fixture::scripted(
        tool_frames(&definitions, &["call_a"]),
        text_frames("stale"),
        "sed \"s/__REQUEST_ID__/$id/g\" \"$directory/stale.jsonl\"",
    );
    write_frames(
        &fixture.directory.path().join("stale.jsonl"),
        &[json!({"v":1,"id":FRAME_ID,"type":"error","message":"SDK query ended while parked"})],
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    items.push(result("call_a"));
    assert!(
        provider.shared.state.lock().unwrap().parked[&history_key("a", SYSTEM)]
            .actor
            .is_alive()
    );
    stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    let commands = fixture.requests();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1]["op"], "start");
    // The queued failure can be read immediately after sending the probe; the
    // old bridge may be killed before its shell reads/logs that probe.
    drop(provider);
    fixture.directories(0).await;
}

#[tokio::test]
async fn health_handshake_rejects_wrong_identity_kind_pending_set_and_timeout() {
    let definitions = tools();
    let ready = json!({"v":1,"id":FRAME_ID,"type":"ready","kind":"tools","pending":["call_a"]});
    let mut cases = Vec::new();
    for (key, value) in [
        ("v", json!(2)),
        ("id", json!("old-id")),
        ("type", json!("boundary")),
        ("kind", json!("final")),
        ("pending", json!([])),
        ("pending", json!(["other"])),
        ("pending", json!(["call_a", "call_a"])),
        ("pending", json!([1])),
    ] {
        let mut frame = ready.clone();
        frame[key] = value;
        cases.push(vec![frame]);
    }
    cases.push(vec![]); // A live bridge whose query cannot acknowledge health.
    for probe in cases {
        let fixture = Fixture::new(
            tool_frames(&definitions, &["call_a"]),
            text_frames("must not resume"),
        );
        let mut provider = fixture.provider();
        provider.setup_timeout = Duration::from_millis(100);
        let mut items = vec![Item::user("read")];
        let response = stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        items.extend(response.items);
        items.push(result("call_a"));
        write_frames(&fixture.directory.path().join("probe.jsonl"), &probe);
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        let commands = fixture.requests();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[1]["op"], "start");
        drop(provider);
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn health_pending_set_order_does_not_change_pairing() {
    let definitions = tools();
    let fixture = Fixture::new(
        tool_frames(&definitions, &["call_a", "call_b"]),
        text_frames("continued"),
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read both")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    items.extend([result("call_a"), result("call_b")]);
    write_frames(
        &fixture.directory.path().join("probe.jsonl"),
        &[json!({"v":1,"id":FRAME_ID,"type":"ready","kind":"tools","pending":["call_b","call_a"]})],
    );
    stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(fixture.requests()[1]["op"], "continue");
    fixture.directories(0).await;
}

#[tokio::test]
async fn large_tool_results_rebuild_before_the_sdk_can_clip_their_content() {
    let definitions = tools();
    for (is_error, bytes, reuse) in [
        (false, 500_000, true),
        (false, 500_001, false),
        (true, 10_000, true),
        (true, 10_001, false),
    ] {
        let fixture = Fixture::new(
            tool_frames(&definitions, &["call_a"]),
            text_frames("continued"),
        );
        let provider = fixture.provider();
        let mut items = vec![Item::user("read")];
        let response = stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        items.extend(response.items);
        let text = format!("{}END!", "x".repeat(bytes - 4));
        let mut answer = result("call_a");
        if let Item::ToolResult {
            output,
            is_error: error,
            ..
        } = &mut answer
        {
            *output = text.clone().into();
            *error = is_error;
        }
        items.push(answer);
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        let commands = fixture.requests();
        assert_eq!(commands[1]["op"], if reuse { "continue" } else { "start" });
        let last = commands[1]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["content"][0]["content"][0]["text"], text);
        assert_eq!(last["content"][0]["is_error"], is_error);
        drop(provider);
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn malformed_arguments_return_to_core_without_retaining_an_unmatchable_mcp_query() {
    let definitions = tools();
    for args in ["{", "[]"] {
        let events = vec![
            raw_start(),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_a","name":wire_name(&definitions),"input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":args}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ];
        let fixture = Fixture::new(
            frames(events, Some("tools")),
            text_frames("must not resume"),
        );
        let provider = fixture.provider();
        let mut items = vec![Item::user("read")];
        let response = stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        assert!(
            matches!(&response.items[0], Item::ToolCall { args: received, .. } if received == args)
        );
        assert!(provider.shared.state.lock().unwrap().parked.is_empty());
        fixture.directories(0).await;
        items.extend(response.items);
        let mut answer = result("call_a");
        if let Item::ToolResult { is_error, .. } = &mut answer {
            *is_error = true;
        }
        items.push(answer);
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        let commands = fixture.requests();
        assert_eq!(commands[1]["op"], "start");
        let assistant = &commands[1]["messages"][1]["content"];
        let call = assistant.as_array().unwrap().last().unwrap();
        assert_eq!(call["input"], json!({}));
        if !args.is_empty() {
            assert!(
                assistant[0]["text"]
                    .as_str()
                    .unwrap()
                    .ends_with(&format!("\n{args}"))
            );
        }
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn empty_argument_delta_is_a_valid_no_argument_call_and_retains_continuation() {
    let definitions = tools();
    let events = vec![
        raw_start(),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_a","name":wire_name(&definitions),"input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
        json!({"type":"message_stop"}),
    ];
    let fixture = Fixture::new(frames(events, Some("tools")), text_frames("continued"));
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert!(matches!(&response.items[0], Item::ToolCall { args, .. } if args.is_empty()));
    assert!(
        provider
            .shared
            .state
            .lock()
            .unwrap()
            .parked
            .contains_key(&history_key("a", SYSTEM))
    );
    items.extend(response.items);
    items.push(result("call_a"));
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(response.items, [Item::assistant("continued")]);
    let commands = fixture.requests();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1]["op"], "continue");
    let probes: Vec<Value> = std::fs::read_to_string(fixture.directory.path().join("probes.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0]["op"], "probe");
    fixture.directories(0).await;
}

#[tokio::test]
async fn retained_error_images_are_labeled_after_all_parallel_results() {
    let definitions = tools();
    let fixture = Fixture::new(
        tool_frames(&definitions, &["call_a", "call_b"]),
        text_frames("continued"),
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("look")];
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    items.extend(response.items);
    let mut answer = result("call_a");
    if let Item::ToolResult {
        is_error, images, ..
    } = &mut answer
    {
        *is_error = true;
        images.push(Image {
            media_type: "image/png".into(),
            data: "exact-png".into(),
        });
    }
    items.extend([answer, result("call_b")]);
    stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    let commands = fixture.requests();
    assert_eq!(commands[1]["op"], "continue");
    let content = commands[1]["messages"][0]["content"].as_array().unwrap();
    assert_eq!(
        content
            .iter()
            .map(|block| block["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["tool_result", "tool_result", "text", "image"]
    );
    assert_eq!(content[0]["is_error"], true);
    assert_eq!(content[0]["content"].as_array().unwrap().len(), 1);
    assert!(content[2]["text"].as_str().unwrap().contains("call_a"));
    assert_eq!(content[3]["source"]["data"], "exact-png");
    fixture.directories(0).await;
}

#[tokio::test]
async fn full_history_byte_bound_applies_before_spawn_and_to_retained_continuations() {
    for retained in [false, true] {
        let fixture = Fixture::new(vec![], vec![]);
        let provider = fixture.provider();
        let definitions = tools();
        let mut items = vec![
            Item::user("x".repeat(process::MAX_REQUEST_BYTES)),
            call("call_a"),
        ];
        if retained {
            // Simulate a parked response whose addition took the accumulated
            // history over the bound. The next wire command would contain only
            // a tiny result batch, but its authoritative full history is huge.
            provider.park(
                history_key("a", SYSTEM),
                Parked {
                    session: None,
                    actor: provider.spawn(None).await.unwrap(),
                    snapshot: snapshot(&request(Some("a"), &[], &definitions)),
                    history: items.clone(),
                    pending: HashSet::from(["call_a".into()]),
                    at: Instant::now(),
                },
            );
        }
        items.push(result("call_a"));
        let (tx, _rx) = event::channel();
        let error = timeout(
            Duration::from_secs(20),
            provider.stream(request(Some("a"), &items, &definitions), &tx),
        )
        .await
        .expect("history size check hung")
        .err()
        .expect("oversized history was accepted");
        assert!(
            error.to_string().contains("encoded history exceeds 32 MiB"),
            "{error}"
        );
        assert!(fixture.requests().is_empty());
        assert!(provider.shared.state.lock().unwrap().busy.is_empty());
        assert!(provider.shared.state.lock().unwrap().parked.is_empty());
        assert_eq!(provider.active.available_permits(), MAX_ACTIVE);
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn individually_bounded_frames_cannot_exceed_total_response_budget() {
    let fixture = Fixture::scripted(
        frames(vec![raw_start()], None),
        vec![],
        "i=0; while [ \"$i\" -lt 17 ]; do sed \"s/__REQUEST_ID__/$id/g\" \"$directory/ping.jsonl\"; i=$((i+1)); done",
    );
    // One 4 MiB file is streamed repeatedly rather than constructing a 68 MiB
    // fixture in memory. Ping payloads do not accumulate assistant text/events.
    // Unknown JSON fields still count against the protocol byte budget.
    write_frames(
        &fixture.directory.path().join("ping.jsonl"),
        &[
            json!({"v":1,"id":FRAME_ID,"type":"event","event":{"type":"ping","padding":"x".repeat(4 * 1024 * 1024)}}),
        ],
    );
    let provider = fixture.provider();
    let (tx, _rx) = event::channel();
    let items = [Item::user("hello")];
    let error = timeout(
        Duration::from_secs(30),
        provider.stream(request(Some("a"), &items, &[]), &tx),
    )
    .await
    .expect("response size check hung")
    .err()
    .expect("oversized response was accepted");
    assert!(
        error.to_string().contains("SDK response exceeds 64 MiB"),
        "{error}"
    );
    assert_eq!(
        error
            .downcast_ref::<ResponseFailure>()
            .unwrap()
            .usage()
            .input,
        10
    );
    assert!(provider.shared.state.lock().unwrap().busy.is_empty());
    assert!(provider.shared.state.lock().unwrap().parked.is_empty());
    assert_eq!(provider.active.available_permits(), MAX_ACTIVE);
    fixture.directories(0).await;
}

#[tokio::test]
async fn request_id_exhaustion_cannot_leave_conversation_busy() {
    let provider = ClaudeCodeSdk::new();
    provider.shared.state.lock().unwrap().serial = u64::MAX;
    assert!(provider.begin(Some("a"), Some("a")).is_err());
    assert!(!provider.shared.state.lock().unwrap().busy.contains("a"));
}

#[tokio::test]
async fn model_display_names_match_advertised_values_and_preserve_labels() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    provider.catalog.lock().await.as_mut().unwrap().models = serde_json::from_value(json!([
        {
            "value": "default",
            "resolvedModel": "claude-sonnet-5-5",
            "displayName": "Default (recommended)"
        },
        {
            "value": "sonnet",
            "resolvedModel": "claude-sonnet-5-5",
            "displayName": "Sonnet"
        },
        {
            "value": "opus[1m]",
            "resolvedModel": "claude-opus-5-5",
            "displayName": " Opus (1M context) "
        }
    ]))
    .unwrap();

    assert_eq!(provider.models().await, ["default", "sonnet", "opus[1m]"]);
    assert_eq!(
        provider.model_display_name("default").await.as_deref(),
        Some("Default (recommended)")
    );
    assert_eq!(
        provider.model_display_name("sonnet").await.as_deref(),
        Some("Sonnet")
    );
    assert_eq!(
        provider.model_display_name("opus[1m]").await.as_deref(),
        Some(" Opus (1M context) ")
    );
    assert_eq!(provider.model_display_name("claude-sonnet-5-5").await, None);
    assert_eq!(provider.model_display_name("claude-opus-5-5").await, None);
    assert_eq!(provider.model_display_name("Default").await, None);
    assert_eq!(provider.model_display_name("unknown").await, None);
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn model_display_names_require_nonblank_catalog_metadata() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    provider.catalog.lock().await.as_mut().unwrap().models = serde_json::from_value(json!([
        {"value": "missing"},
        {"value": "null", "displayName": null},
        {"value": "empty", "displayName": ""},
        {"value": "blank", "displayName": " \t\n "}
    ]))
    .unwrap();

    for model in ["missing", "null", "empty", "blank"] {
        assert_eq!(provider.model_display_name(model).await, None, "{model}");
    }
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn malformed_display_names_do_not_discard_models_or_capabilities() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    let models: Vec<Value> = [
        ("number", json!(42)),
        ("object", json!({"label": "not a string"})),
        ("array", json!(["not a string"])),
        ("boolean", json!(true)),
    ]
    .into_iter()
    .map(|(value, display_name)| {
        json!({
            "value": value,
            "displayName": display_name,
            "resolvedModel": "resolved",
            "supportedEffortLevels": ["low", "high"]
        })
    })
    .collect();
    provider.catalog.lock().await.as_mut().unwrap().models =
        serde_json::from_value(json!(models)).unwrap();

    assert_eq!(
        provider.models().await,
        ["number", "object", "array", "boolean"]
    );
    for model in provider.catalog().await.unwrap() {
        assert_eq!(model.resolved_model.as_deref(), Some("resolved"));
        assert_eq!(provider.model_display_name(&model.value).await, None);
        assert_eq!(
            provider.effort_options(&model.value).await.levels,
            ["low", "high"]
        );
    }
    assert_eq!(
        provider.effort_options("resolved").await.levels,
        ["low", "high"]
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn catalog_context_windows_match_exact_selectors_before_inference() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    provider.catalog.lock().await.as_mut().unwrap().models = serde_json::from_value(json!([
        {"value":"default","resolvedModel":"resolved","contextWindow":200000},
        {"value":"alias","resolvedModel":"resolved","contextWindow":200000},
        {"value":"alias[1m]","resolvedModel":"resolved","contextWindow":1000000}
    ]))
    .unwrap();

    for (model, capacity) in [
        ("default", 200000),
        ("alias", 200000),
        ("alias[1m]", 1000000),
    ] {
        assert_eq!(
            provider.context_window(model).await,
            Some(capacity),
            "{model}"
        );
    }
    for model in ["resolved", "Alias", "unknown"] {
        assert_eq!(provider.context_window(model).await, None, "{model}");
    }
    assert!(provider.shared.state.lock().unwrap().windows.is_empty());
    assert!(fixture.requests().is_empty());
    assert!(
        !fixture.root.exists(),
        "a catalog cache hit spawned an actor"
    );
}

#[test]
fn context_window_metadata_accepts_positive_javascript_safe_integers() {
    for capacity in [1_u64, 200000, 9_007_199_254_740_991] {
        let model: Model = serde_json::from_value(json!({
            "value":"alias","contextWindow":capacity
        }))
        .unwrap();
        assert_eq!(model.context_window, Some(capacity));
    }
}

#[tokio::test]
async fn malformed_context_windows_preserve_models_and_other_metadata() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    let models: Vec<Value> = [
        ("null", json!(null)),
        ("zero", json!(0)),
        ("negative", json!(-1)),
        ("fraction", json!(200000.5)),
        ("string", json!("200000")),
        ("array", json!([200000])),
        ("object", json!({"tokens":200000})),
        ("boolean", json!(true)),
        ("unsafe", json!(9_007_199_254_740_992_u64)),
    ]
    .into_iter()
    .map(|(value, context_window)| {
        json!({
            "value":value,
            "displayName":" Still available ",
            "resolvedModel":"resolved",
            "supportedEffortLevels":["low","high"],
            "contextWindow":context_window
        })
    })
    .collect();
    let selectors: Vec<_> = models
        .iter()
        .map(|model| model["value"].as_str().unwrap().to_owned())
        .collect();
    provider.catalog.lock().await.as_mut().unwrap().models =
        serde_json::from_value(json!(models)).unwrap();

    assert_eq!(provider.models().await, selectors);
    for model in provider.catalog().await.unwrap() {
        assert_eq!(model.context_window, None, "{}", model.value);
        assert_eq!(model.resolved_model.as_deref(), Some("resolved"));
        assert_eq!(model.display_name.as_deref(), Some(" Still available "));
        assert_eq!(model.supported_effort_levels, ["low", "high"]);
        assert_eq!(provider.context_window(&model.value).await, None);
        assert_eq!(
            provider.model_display_name(&model.value).await.as_deref(),
            Some(" Still available ")
        );
        assert_eq!(
            provider.effort_options(&model.value).await.levels,
            ["low", "high"]
        );
    }
    assert!(fixture.requests().is_empty());
    assert!(!fixture.root.exists());
}

#[tokio::test]
async fn configured_provider_context_windows_are_instance_scoped() {
    let mut output = text_frames("done");
    output.last_mut().unwrap()["context_windows"] = json!({"resolved":123456});
    let first = Fixture::new(output, vec![]);
    let second = Fixture::new(vec![], vec![]);
    let first_provider = first.provider_with_settings(Settings {
        config_dir: Some(first.directory.path().join("native account one")),
        ..Settings::default()
    });
    let second_provider = second.provider_with_settings(Settings {
        config_dir: Some(second.directory.path().join("native account two")),
        ..Settings::default()
    });
    for (provider, capacity) in [(&first_provider, 200000), (&second_provider, 1000000)] {
        provider.catalog.lock().await.as_mut().unwrap().models[0].context_window = Some(capacity);
    }

    assert_eq!(first_provider.context_window("alias").await, Some(200000));
    assert_eq!(second_provider.context_window("alias").await, Some(1000000));
    assert_eq!(first_provider.context_window("resolved").await, None);
    assert_eq!(second_provider.context_window("resolved").await, None);
    stream(&first_provider, request(None, &[Item::user("hello")], &[]))
        .await
        .unwrap();
    assert_eq!(first_provider.context_window("alias").await, Some(200000));
    assert_eq!(second_provider.context_window("alias").await, Some(1000000));
    assert_eq!(
        first_provider.context_window("resolved").await,
        Some(123456)
    );
    assert_eq!(second_provider.context_window("resolved").await, None);
    assert_eq!(first.requests().len(), 1);
    assert!(second.requests().is_empty());
    assert!(!second.root.exists());
    first.directories(0).await;
}

#[tokio::test]
async fn catalog_context_windows_round_trip_and_refresh_without_stale_discovery() {
    let mut output = text_frames("done");
    output.last_mut().unwrap()["context_windows"] = json!({"resolved":123456});
    let fixture = Fixture::new(output, vec![]);
    fixture.write_catalog(json!([
        {"value":"alias","resolvedModel":"resolved","contextWindow":200000},
        {"value":"alias[1m]","resolvedModel":"resolved","contextWindow":1000000}
    ]));
    let provider = fixture.provider();
    *provider.catalog.lock().await = None;

    assert_eq!(provider.context_window("alias").await, Some(200000));
    assert_eq!(provider.context_window("alias[1m]").await, Some(1000000));
    assert_eq!(provider.context_window("resolved").await, None);
    assert_eq!(
        fixture.requests(),
        [json!({"v":1,"id":"catalog","op":"catalog"})]
    );
    fixture.directories(0).await;

    stream(&provider, request(None, &[Item::user("hello")], &[]))
        .await
        .unwrap();
    assert_eq!(provider.context_window("alias").await, Some(200000));
    assert_eq!(provider.context_window("alias[1m]").await, Some(1000000));
    assert_eq!(provider.context_window("resolved").await, Some(123456));

    fixture.write_catalog(json!([
        {"value":"alias","resolvedModel":"resolved"},
        {"value":"alias[1m]","resolvedModel":"resolved"}
    ]));
    provider.catalog.lock().await.as_mut().unwrap().at = Instant::now() - CATALOG_TTL;
    assert_eq!(provider.context_window("alias").await, Some(123456));
    assert_eq!(provider.context_window("alias[1m]").await, None);
    assert_eq!(provider.context_window("resolved").await, Some(123456));
    let operations: Vec<_> = fixture
        .requests()
        .into_iter()
        .map(|request| request["op"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(operations, ["catalog", "start", "catalog"]);
    fixture.directories(0).await;
}

#[tokio::test]
async fn catalog_failure_is_reported_until_the_next_successful_load() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    *provider.catalog.lock().await = None;
    assert_eq!(provider.catalog_error(), None);
    fixture.write_catalog_frames(&[
        json!({"v":1,"id":FRAME_ID,"type":"error","message":"catalog unavailable"}),
    ]);
    assert_eq!(provider.models().await, ["default"]);
    assert_eq!(
        provider.catalog_error().as_deref(),
        Some("claude-code-sdk: catalog unavailable")
    );
    fixture.write_catalog(json!([{"value":"alias"}]));
    assert_eq!(provider.models().await, ["alias"]);
    assert_eq!(provider.catalog_error(), None);
    assert_eq!(fixture.ops(), ["catalog", "catalog"]);
}

#[tokio::test]
async fn observed_context_window_survives_failed_or_stalled_catalog_refresh() {
    for outcome in ["error", "stall"] {
        let mut output = text_frames("done");
        output.last_mut().unwrap()["context_windows"] = json!({"resolved":123456});
        let fixture = Fixture::scripted(
            output,
            vec![],
            "if [ \"$response\" = catalog ]; then sleep 60; fi",
        );
        let frames = if outcome == "error" {
            vec![json!({"v":1,"id":FRAME_ID,"type":"error","message":"catalog unavailable"})]
        } else {
            vec![]
        };
        fixture.write_catalog_frames(&frames);
        let provider = fixture.provider();
        provider.catalog.lock().await.as_mut().unwrap().models[0].context_window = Some(200000);
        stream(&provider, request(None, &[Item::user("hello")], &[]))
            .await
            .unwrap();
        assert_eq!(provider.context_window("alias").await, Some(200000));
        provider.catalog.lock().await.as_mut().unwrap().at = Instant::now() - CATALOG_TTL;

        assert_eq!(
            timeout(TEST_TIMEOUT, provider.context_window("alias"))
                .await
                .expect("context lookup hung after a failed catalog refresh"),
            Some(123456),
            "{outcome} refresh reused stale discovery instead of observed capacity"
        );
        let operations: Vec<_> = fixture
            .requests()
            .into_iter()
            .map(|request| request["op"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(operations, ["start", "catalog"], "{outcome}");
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn catalog_ready_preserves_full_catalog_across_optional_discovery_outcomes() {
    let models = json!([
        {"value":"default","resolvedModel":"resolved"},
        {
            "value":"alias","resolvedModel":"resolved","displayName":"Alias",
            "supportedEffortLevels":["low","high"],"contextWindow":999999
        },
        {"value":"alias[1m]","resolvedModel":"resolved"},
        {"value":"other","resolvedModel":"other-resolved"}
    ]);
    let ready = json!({"v":1,"id":FRAME_ID,"type":"catalog_ready","models":models});
    let mut enriched = models.clone();
    enriched[1]["contextWindow"] = json!(200000);
    enriched[2]["contextWindow"] = json!(1000000);
    for (outcome, optional_frame) in [
        ("missing-final", None),
        (
            "error",
            Some(json!({"v":1,"id":FRAME_ID,"type":"error","message":"discovery unavailable"})),
        ),
        ("malformed-frame", None),
        (
            "malformed-models",
            Some(json!({"v":1,"id":FRAME_ID,"type":"catalog","models":{"not":"a list"}})),
        ),
        (
            "success",
            Some(json!({"v":1,"id":FRAME_ID,"type":"catalog","models":enriched})),
        ),
    ] {
        let after_emit = match outcome {
            "missing-final" => "if [ \"$response\" = catalog ]; then sleep 60; fi",
            "malformed-frame" => {
                "if [ \"$response\" = catalog ]; then printf 'not-json\\n'; sleep 60; fi"
            }
            _ => "",
        };
        let fixture = Fixture::scripted(text_frames("done"), vec![], after_emit);
        let mut frames = vec![ready.clone()];
        frames.extend(optional_frame);
        fixture.write_catalog_frames(&frames);
        let provider = fixture.provider();
        *provider.catalog.lock().await = None;

        assert_eq!(
            timeout(TEST_TIMEOUT, provider.models())
                .await
                .expect("catalog lookup hung after optional discovery failed"),
            ["default", "alias", "alias[1m]", "other"],
            "{outcome}"
        );
        for (selector, capacity) in [
            ("default", None),
            ("alias", (outcome == "success").then_some(200000)),
            ("alias[1m]", (outcome == "success").then_some(1000000)),
            ("other", None),
        ] {
            assert_eq!(
                provider.context_window(selector).await,
                capacity,
                "{outcome}: {selector}"
            );
        }
        assert_eq!(
            provider.model_display_name("alias").await.as_deref(),
            Some("Alias")
        );
        assert_eq!(
            provider.effort_options("alias").await.levels,
            ["low", "high"]
        );
        assert_eq!(
            fixture.requests(),
            [json!({"v":1,"id":"catalog","op":"catalog"})],
            "{outcome} started inference or did not cache the preliminary catalog"
        );
        fixture.directories(0).await;

        let response = stream(&provider, request(None, &[Item::user("hello")], &[]))
            .await
            .unwrap();
        assert_eq!(response.items, [Item::assistant("done")], "{outcome}");
        let operations: Vec<_> = fixture
            .requests()
            .into_iter()
            .map(|request| request["op"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(operations, ["catalog", "start"], "{outcome}");
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn slow_catalog_initialization_keeps_ready_models_at_the_original_deadline() {
    let fixture = Fixture::scripted(
        text_frames("done"),
        vec![],
        r#"if [ "$response" = catalog ]; then
  sleep 3
  sed "s/__REQUEST_ID__/$id/g" "$directory/delayed-catalog.jsonl"
  touch "$directory/catalog-ready"
  sleep 60
fi"#,
    );
    fixture.write_catalog_frames(&[]);
    write_frames(
        &fixture.directory.path().join("delayed-catalog.jsonl"),
        &[json!({"v":1,"id":FRAME_ID,"type":"catalog_ready","models":[
            {"value":"default","resolvedModel":"resolved"},
            {"value":"alias","resolvedModel":"resolved"},
            {"value":"alias[1m]","resolvedModel":"resolved"}
        ]})],
    );
    let mut provider = fixture.provider();
    provider.setup_timeout = Duration::from_secs(6);
    *provider.catalog.lock().await = None;
    let (models, ()) = tokio::join!(
        timeout(Duration::from_secs(8), provider.models()),
        fixture.file_written("catalog-ready"),
    );
    assert_eq!(
        models.expect("optional discovery restarted the original setup deadline"),
        ["default", "alias", "alias[1m]"]
    );
    for selector in ["default", "alias", "alias[1m]"] {
        assert_eq!(provider.context_window(selector).await, None, "{selector}");
    }
    assert_eq!(
        fixture.requests(),
        [json!({"v":1,"id":"catalog","op":"catalog"})]
    );
    fixture.directories(0).await;

    assert_eq!(
        stream(&provider, request(None, &[Item::user("hello")], &[]))
            .await
            .unwrap()
            .items,
        [Item::assistant("done")]
    );
    assert_eq!(fixture.requests().len(), 2);
    assert_eq!(fixture.requests()[1]["op"], "start");
    fixture.directories(0).await;
}

#[tokio::test]
async fn model_catalog_metadata_is_not_guessed() {
    let fixture = Fixture::new(vec![], vec![]);
    let provider = fixture.provider();
    assert_eq!(provider.models().await, ["alias"]);
    assert_eq!(
        provider.effort_options("alias").await.levels,
        ["low", "high"]
    );
    assert_eq!(
        provider.effort_options("resolved").await.levels,
        ["low", "high"]
    );
    assert!(provider.effort_options("unknown").await.levels.is_empty());
    assert_eq!(provider.context_window("alias").await, None);
    assert!(!provider.is_retryable(&anyhow::anyhow!("timeout")));
    assert!(fixture.requests().is_empty());
}

fn native_at(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

/// Mark a boundary as the runtime's native checkpoint `n`.
fn native(mut frames: Vec<Value>, n: u32) -> Vec<Value> {
    frames.last_mut().unwrap()["native"] =
        json!({"session":SESSION_MARK, "at":native_at(n), "message":"msg_test"});
    frames
}

impl Fixture {
    /// Frames for the `n`th start command instead of the default ones.
    fn write_start(&self, n: usize, frames: &[Value]) {
        write_frames(
            &self.directory.path().join(format!("start.{n}.jsonl")),
            frames,
        );
    }

    fn ops(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|frame| frame["op"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn expire(provider: &ClaudeCodeSdk, key: &str, age: Duration) {
    provider
        .shared
        .state
        .lock()
        .unwrap()
        .parked
        .get_mut(&history_key(key, SYSTEM))
        .unwrap()
        .at = Instant::now() - age;
}

#[tokio::test]
async fn only_identified_conversations_persist_a_native_session() {
    let fixture = Fixture::new(text_frames("answer"), vec![]);
    let provider = fixture.provider();
    let items = [Item::user("hello")];
    stream(&provider, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    stream(&provider, request(None, &items, &[])).await.unwrap();
    let commands = fixture.requests();
    let native = commands[0]["native"].as_object().unwrap();
    assert_eq!(native.len(), 1);
    assert!(native::is_session_id(native["session"].as_str().unwrap()));
    assert_eq!(commands[1]["native"], Value::Null);
    fixture.directories(0).await;
}

#[tokio::test]
async fn an_expired_final_runtime_resumes_its_checkpoint_with_only_the_new_input() {
    let fixture = Fixture::new(native(reusable_text_frames("first"), 1), vec![]);
    fixture.write_start(2, &text_frames("second"));
    let provider = fixture.provider();
    let mut items = vec![Item::user("hello")];
    items.extend(
        stream(&provider, request(Some("a"), &items, &[]))
            .await
            .unwrap()
            .items,
    );
    expire(&provider, "a", IDLE);
    items.extend([Item::user("next"), Item::user("and more")]);
    let response = stream(&provider, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    assert_eq!(response.items, [Item::assistant("second")]);
    let commands = fixture.requests();
    assert_eq!(fixture.ops(), ["start", "start"]);
    assert_eq!(
        commands[1]["native"],
        json!({"session":commands[0]["native"]["session"], "at":native_at(1), "message":"msg_test"})
    );
    assert_eq!(commands[1]["config"], commands[0]["config"]);
    assert_eq!(
        commands[1]["messages"],
        json!([{"role":"user","content":[
            {"type":"text","text":"next"}, {"type":"text","text":"and more"}
        ]}])
    );
    fixture.directories(0).await;
}

#[tokio::test]
async fn tool_runtimes_outlive_the_final_idle_period() {
    let definitions = tools();
    let fixture = Fixture::new(
        native(tool_frames(&definitions, &["call_a"]), 1),
        text_frames("done"),
    );
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    items.extend(
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap()
            .items,
    );
    expire(&provider, "a", IDLE);
    items.push(result("call_a"));
    stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(fixture.ops(), ["start", "continue"]);
    fixture.directories(0).await;
}

#[tokio::test]
async fn a_lost_tool_runtime_resumes_with_its_result_batch_and_steering() {
    let definitions = tools();
    let fixture = Fixture::new(
        native(tool_frames(&definitions, &["call_a", "call_b"]), 2),
        vec![],
    );
    fixture.write_start(2, &text_frames("done"));
    let provider = fixture.provider();
    let mut items = vec![Item::user("read")];
    items.extend(
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap()
            .items,
    );
    expire(&provider, "a", TOOL_IDLE);
    items.extend([result("call_b"), result("call_a"), Item::user("steer")]);
    stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    let command = &fixture.requests()[1];
    assert_eq!(fixture.ops(), ["start", "start"]);
    assert_eq!(command["native"]["at"], native_at(2));
    let results = command["native"]["results"].as_array().unwrap();
    assert_eq!(
        results
            .iter()
            .map(|block| (
                block["type"].as_str().unwrap(),
                block["tool_use_id"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("tool_result", "call_b"), ("tool_result", "call_a")]
    );
    assert_eq!(results[0]["content"][0]["text"], "result for call_b");
    assert_eq!(
        command["messages"],
        json!([{"role":"user","content":[{"type":"text","text":"steer"}]}])
    );
    fixture.directories(0).await;
}

#[tokio::test]
async fn oversized_results_stop_the_live_runtime_and_resume_natively() {
    let definitions = tools();
    let fixture = Fixture::new(
        native(tool_frames(&definitions, &["call_a"]), 1),
        text_frames("must not continue"),
    );
    fixture.write_start(2, &text_frames("done"));
    let mut provider = fixture.provider();
    // The shell bridge reads the 600 kB command a byte at a time, which takes
    // about a second idle and far longer on a loaded machine. Neither timeout
    // is what this test is about.
    provider.setup_timeout = Duration::from_secs(60);
    provider.inactivity_timeout = Duration::from_secs(60);
    let mut items = vec![Item::user("read")];
    items.extend(
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap()
            .items,
    );
    let mut large = result("call_a");
    if let Item::ToolResult { output, .. } = &mut large {
        *output = "x".repeat(600_000).into();
    }
    items.push(large);
    let response = stream(&provider, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    assert_eq!(response.items, [Item::assistant("done")]);
    assert_eq!(fixture.ops(), ["start", "start"]);
    let command = &fixture.requests()[1];
    assert_eq!(
        command["native"]["results"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .len(),
        600_000
    );
    assert_eq!(command["messages"], json!([]));
    fixture.directories(0).await;
}

#[tokio::test]
async fn naming_leaves_the_main_actor_and_its_persisted_checkpoint_intact() {
    let fixture = Fixture::new(native(reusable_text_frames("first"), 1), vec![]);
    fixture.write_start(2, &native(text_frames("title"), 2));
    fixture.write_start(3, &text_frames("main"));
    let provider = fixture.provider();
    let definitions = tools();
    let mut items = vec![Item::user("hello")];
    items.extend(
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap()
            .items,
    );
    let excerpt = [Item::user("Name this conversation: hello")];
    let mut naming = request(Some("a"), &excerpt, &[]);
    naming.system = "You title saved conversations for a list of sessions.";
    stream(&provider, naming).await.unwrap();
    assert!(
        provider
            .shared
            .state
            .lock()
            .unwrap()
            .parked
            .contains_key(&history_key("a", SYSTEM))
    );
    drop(provider);
    let restarted = fixture.provider();
    items.push(Item::user("next"));
    stream(&restarted, request(Some("a"), &items, &definitions))
        .await
        .unwrap();
    let commands = fixture.requests();
    assert_eq!(fixture.ops(), ["start", "start", "start"]);
    assert_eq!(
        commands[2]["native"]["session"],
        commands[0]["native"]["session"]
    );
    assert_eq!(commands[2]["native"]["at"], native_at(1));
}

#[tokio::test]
async fn an_auxiliary_branch_does_not_cost_the_main_history_its_checkpoint() {
    let fixture = Fixture::new(
        native(reusable_text_frames("first"), 1),
        native(reusable_text_frames("{\"name\":\"x\"}"), 2),
    );
    fixture.write_start(2, &text_frames("main"));
    let provider = fixture.provider();
    let mut items = vec![Item::user("hello")];
    items.extend(
        stream(&provider, request(Some("a"), &items, &[]))
            .await
            .unwrap()
            .items,
    );
    let mut naming = items.clone();
    naming.push(Item::user("name this conversation"));
    stream(&provider, request(Some("a"), &naming, &[]))
        .await
        .unwrap();
    items.push(Item::user("next"));
    let response = stream(&provider, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    assert_eq!(response.items, [Item::assistant("main")]);
    let commands = fixture.requests();
    assert_eq!(fixture.ops(), ["start", "continue", "start"]);
    assert_eq!(commands[2]["native"]["at"], native_at(1));
    assert_eq!(
        commands[2]["messages"],
        json!([{"role":"user","content":[{"type":"text","text":"next"}]}])
    );
    fixture.directories(0).await;
}

#[tokio::test]
async fn an_unresumable_checkpoint_rebuilds_full_history_into_a_new_session() {
    let fixture = Fixture::new(native(reusable_text_frames("first"), 1), vec![]);
    fixture.write_start(
        2,
        &[json!({"v":1,"id":FRAME_ID,"type":"error","message":"Native session checkpoint is unavailable","recoverable":true})],
    );
    fixture.write_start(3, &native(text_frames("rebuilt"), 3));
    fixture.write_start(4, &text_frames("again"));
    let provider = fixture.provider();
    let mut items = vec![Item::user("hello")];
    items.extend(
        stream(&provider, request(Some("a"), &items, &[]))
            .await
            .unwrap()
            .items,
    );
    expire(&provider, "a", IDLE);
    items.push(Item::user("next"));
    let response = stream(&provider, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    assert_eq!(response.items, [Item::assistant("rebuilt")]);
    let commands = fixture.requests();
    assert_eq!(fixture.ops(), ["start", "start", "start"]);
    let first = commands[0]["native"]["session"].as_str().unwrap();
    let rebuilt = commands[2]["native"]["session"].as_str().unwrap();
    assert!(native::is_session_id(rebuilt) && rebuilt != first);
    assert_eq!(commands[2]["native"].as_object().unwrap().len(), 1);
    assert_eq!(commands[2]["messages"].as_array().unwrap().len(), 3);
    // The rebuilt session's checkpoint is the next resume point.
    items.extend(response.items);
    items.push(Item::user("after"));
    stream(&provider, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    let commands = fixture.requests();
    assert_eq!(commands[3]["native"]["session"], rebuilt);
    assert_eq!(commands[3]["native"]["at"], native_at(3));
    fixture.directories(0).await;
}

#[tokio::test]
async fn recoverable_errors_only_retry_a_resume_before_any_output() {
    for after_output in [false, true] {
        let fixture = Fixture::new(native(reusable_text_frames("first"), 1), vec![]);
        let mut failure = vec![];
        if after_output {
            failure.push(json!({"v":1,"id":FRAME_ID,"type":"event","event":raw_start()}));
        }
        failure
            .push(json!({"v":1,"id":FRAME_ID,"type":"error","message":"lost","recoverable":true}));
        fixture.write_start(2, &failure);
        fixture.write_start(3, &text_frames("rebuilt"));
        let provider = fixture.provider();
        let mut items = vec![Item::user("hello")];
        items.extend(
            stream(&provider, request(Some("a"), &items, &[]))
                .await
                .unwrap()
                .items,
        );
        expire(&provider, "a", IDLE);
        items.push(Item::user("next"));
        let outcome = stream(&provider, request(Some("a"), &items, &[])).await;
        assert_eq!(outcome.is_err(), after_output);
        assert_eq!(fixture.ops().len(), if after_output { 2 } else { 3 });
        drop(provider);
        fixture.directories(0).await;
    }
    // A rebuild itself is never retried.
    let fixture = Fixture::new(
        vec![json!({"v":1,"id":FRAME_ID,"type":"error","message":"lost","recoverable":true})],
        vec![],
    );
    let provider = fixture.provider();
    assert!(
        stream(&provider, request(Some("a"), &[Item::user("hello")], &[]))
            .await
            .is_err()
    );
    assert_eq!(fixture.ops(), ["start"]);
}

#[tokio::test]
async fn checkpoints_must_name_the_runtime_session_and_replayable_calls() {
    let definitions = tools();
    for case in ["session", "arguments"] {
        let mut frames = if case == "session" {
            reusable_text_frames("first")
        } else {
            let name = wire_name(&definitions);
            let mut frames = frames(
                raw_response(
                    vec![json!({"type":"tool_use","id":"call_a","name":name,"input":{}})],
                    "tool_use",
                ),
                Some("tools"),
            );
            frames.insert(
                2,
                json!({"v":1,"id":FRAME_ID,"type":"event","event":{"type":"content_block_delta","index":0,
                    "delta":{"type":"input_json_delta","partial_json":"not json"}}}),
            );
            frames
        };
        let session = if case == "session" {
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        } else {
            SESSION_MARK
        };
        frames.last_mut().unwrap()["native"] =
            json!({"session":session, "at":native_at(1), "message":"msg_test"});
        let fixture = Fixture::new(frames, vec![]);
        fixture.write_start(2, &text_frames("rebuilt"));
        let provider = fixture.provider();
        let mut items = vec![Item::user("hello")];
        items.extend(
            stream(&provider, request(Some("a"), &items, &definitions))
                .await
                .unwrap()
                .items,
        );
        if let Some(parked) = provider
            .shared
            .state
            .lock()
            .unwrap()
            .parked
            .get_mut(&history_key("a", SYSTEM))
        {
            parked.at = Instant::now() - TOOL_IDLE;
        }
        items.push(if case == "session" {
            Item::user("next")
        } else {
            result("call_a")
        });
        stream(&provider, request(Some("a"), &items, &definitions))
            .await
            .unwrap();
        let commands = fixture.requests();
        assert_eq!(
            commands[1]["native"].as_object().unwrap().len(),
            1,
            "{case}"
        );
        drop(provider);
        fixture.directories(0).await;
    }
}

#[tokio::test]
async fn superseded_native_transcripts_are_deleted() {
    let config = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(native(reusable_text_frames("first"), 1), vec![]);
    fixture.write_start(2, &native(text_frames("changed"), 2));
    let provider = fixture.provider_with_settings(Settings {
        config_dir: Some(config.path().into()),
        ..Settings::default()
    });
    let mut items = vec![Item::user("hello")];
    items.extend(
        stream(&provider, request(Some("a"), &items, &[]))
            .await
            .unwrap()
            .items,
    );
    let first = fixture.requests()[0]["native"]["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let project = config.path().join("projects").join("-workspace");
    std::fs::create_dir_all(&project).unwrap();
    let transcript = project.join(format!("{first}.jsonl"));
    std::fs::write(&transcript, "{}\n").unwrap();
    items.push(Item::user("next"));
    let mut req = request(Some("a"), &items, &[]);
    req.effort = Some("low");
    stream(&provider, req).await.unwrap();
    assert_eq!(
        fixture.requests()[1]["native"].as_object().unwrap().len(),
        1
    );
    timeout(TEST_TIMEOUT, async {
        while transcript.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("superseded transcript was kept");
    let state = provider.shared.state.lock().unwrap();
    let record = &state.native[&history_key("a", SYSTEM)];
    assert_eq!(record.checkpoints.len(), 1);
    assert_ne!(record.checkpoints[0].session, first);
}

#[tokio::test]
async fn a_restarted_provider_resumes_the_native_checkpoint_from_disk() {
    let fixture = Fixture::new(native(reusable_text_frames("first"), 1), vec![]);
    fixture.write_start(2, &text_frames("after restart"));
    let mut items = vec![Item::user("hello")];
    let provider = fixture.provider();
    items.extend(
        stream(&provider, request(Some("a"), &items, &[]))
            .await
            .unwrap()
            .items,
    );
    drop(provider);
    fixture.directories(0).await;
    let restarted = fixture.provider();
    items.push(Item::user("next"));
    stream(&restarted, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    let commands = fixture.requests();
    assert_eq!(
        commands[1]["native"]["session"],
        commands[0]["native"]["session"]
    );
    assert_eq!(commands[1]["native"]["at"], native_at(1));
    // Another configured account never resumes this account's transcripts.
    let config = tempfile::tempdir().unwrap();
    let other = fixture.provider_with_settings(Settings {
        config_dir: Some(config.path().into()),
        ..Settings::default()
    });
    stream(&other, request(Some("a"), &items, &[]))
        .await
        .unwrap();
    assert_eq!(
        fixture.requests()[2]["native"].as_object().unwrap().len(),
        1
    );
}
