//! End-to-end stdio coverage for live catalogs, concurrent calls, and teardown.
#[cfg(unix)]
mod stdio {
    use crate::{ApplyState, Reconciler, StdioConnector};
    use bruh_config::{CatalogTtl, Config, ConfigHub, McpServer, MemoryLoader, StdioMcpServer};
    use bruh_core::{Registry, Tool, ToolCtx, ToolOut};
    use std::{
        collections::BTreeMap, io::Write, os::unix::fs::OpenOptionsExt, path::Path, sync::Arc,
        time::Duration,
    };

    async fn names(registry: &Registry, expected: &[&str]) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while registry.names() != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {expected:?}, got {:?}", registry.names()));
    }

    // Real subprocesses and FIFOs keep request admission separate from response
    // release. In particular, the server keeps reading stdin while either a
    // tools/call or tools/list response is gated. No network or elapsed-time
    // inference is involved in establishing that an operation is in flight.
    const GATED_SERVER: &str = r#"
trap 'trap "" TERM; wait; exit 0' TERM
echo $$ >> "$FIXTURE/starts"
if [ -f "$FIXTURE/first-pid" ]; then
    echo $$ > "$FIXTURE/retry-pid"
    : > "$FIXTURE/retry-started"
    read -r release < "$FIXTURE/gate-retry"
else
    echo $$ > "$FIXTURE/first-pid"
fi
sleep 1000 &
echo $! > "$FIXTURE/worker-pid"
reply() {
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}
read -r request || exit 1
id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
reply "$id" '{"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"gated","version":"1"}}'
read -r initialized || exit 1
(
    trap 'exit 0' TERM
    : > "$FIXTURE/notify-waiting"
    read -r release < "$FIXTURE/gate-notify"
    printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
) &
lists=0
while read -r request; do
    id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$request" in
        *'"method":"tools/list"'*)
            lists=$((lists + 1))
            case "$lists" in
                1) reply "$id" '{"tools":[{"name":"authenticate","inputSchema":{"type":"object"}},{"name":"query","inputSchema":{"type":"object"}}]}' ;;
                2) (
                    trap 'exit 0' TERM
                    : > "$FIXTURE/first-list"
                    read -r release < "$FIXTURE/gate-first"
                    reply "$id" '{"tools":[{"name":"added","inputSchema":{"type":"object"}}],"nextCursor":"more"}'
                    : > "$FIXTURE/first-replied"
                ) & ;;
                3) (
                    trap 'exit 0' TERM
                    : > "$FIXTURE/second-list"
                    read -r release < "$FIXTURE/gate-second"
                    if [ "$MODE" = malformed ]; then
                        reply "$id" '{"tools":"not an array"}'
                    else
                        reply "$id" '{"tools":[{"name":"authenticate","inputSchema":{"type":"object"}},{"name":"query","inputSchema":{"type":"object"}}]}'
                    fi
                    : > "$FIXTURE/second-replied"
                ) & ;;
                *) exit 4 ;;
            esac ;;
        *'"method":"tools/call"'*)
            echo call >> "$FIXTURE/calls"
            (
                trap 'exit 0' TERM
                : > "$FIXTURE/call-started"
                if [ "$MODE" = call ]; then
                    read -r release < "$FIXTURE/gate-call"
                fi
                reply "$id" '{"content":[{"type":"text","text":"live stdio result"}]}'
                : > "$FIXTURE/call-replied"
            ) & ;;
    esac
done
wait
"#;

    struct Gated {
        temp: tempfile::TempDir,
        loader: Arc<MemoryLoader<Config>>,
        hub: ConfigHub<Config>,
        registry: Registry,
        reconciler: Reconciler,
    }

    // Yield, rather than sleep: these waits also work with a paused Tokio clock
    // without auto-advancing discovery's deadline while an OS process runs.
    async fn observed(description: &str, mut check: impl FnMut() -> bool) {
        let began = std::time::Instant::now();
        while !check() {
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "timed out waiting for {description}"
            );
            tokio::task::yield_now().await;
        }
    }

    impl Gated {
        async fn start(mode: &str) -> Self {
            let temp = tempfile::tempdir().unwrap();
            for gate in ["notify", "first", "second", "call", "retry"] {
                let path = std::ffi::CString::new(
                    temp.path()
                        .join(format!("gate-{gate}"))
                        .as_os_str()
                        .as_encoded_bytes(),
                )
                .unwrap();
                // SAFETY: path is a valid, NUL-terminated path in our tempdir.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }
            let mut desired = Config {
                version: 1,
                ..Config::default()
            };
            desired.mcp.servers.insert(
                "live".into(),
                McpServer {
                    enabled: true,
                    catalog_ttl_seconds: None,
                    http: None,
                    stdio: Some(StdioMcpServer {
                        command: "/bin/sh".into(),
                        args: vec!["-c".into(), GATED_SERVER.into()],
                        cwd: None,
                        env: BTreeMap::from([
                            ("FIXTURE".into(), temp.path().to_string_lossy().into_owned()),
                            ("MODE".into(), mode.into()),
                        ]),
                    }),
                },
            );
            let loader = MemoryLoader::new(desired);
            let hub = ConfigHub::start(loader.clone()).await.unwrap();
            let registry = Registry::new();
            let reconciler =
                Reconciler::start(hub.handle(), registry.clone(), Arc::new(StdioConnector)).await;
            tokio::time::timeout(Duration::from_secs(5), reconciler.settle())
                .await
                .expect("gated stdio fixture did not initialize");
            assert_eq!(registry.names(), ["live.authenticate", "live.query"]);
            let fixture = Self {
                temp,
                loader,
                hub,
                registry,
                reconciler,
            };
            fixture.marker("notify-waiting").await;
            fixture
        }

        async fn marker(&self, name: &str) {
            observed(name, || self.temp.path().join(name).exists()).await;
        }

        async fn release(&self, gate: &str) {
            let path = self.temp.path().join(format!("gate-{gate}"));
            let mut writer = None;
            // O_NONBLOCK avoids ever hanging the test if the peer never reaches
            // this gate. ENXIO means its FIFO reader has not opened it yet.
            observed(gate, || {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path)
                {
                    Ok(file) => {
                        writer = Some(file);
                        true
                    }
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => false,
                    Err(error) => panic!("open {}: {error}", path.display()),
                }
            })
            .await;
            writer.unwrap().write_all(b"release\n").unwrap();
            std::fs::write(self.temp.path().join(format!("released-{gate}")), "").unwrap();
        }

        fn pid(&self, marker: &str) -> i32 {
            std::fs::read_to_string(self.temp.path().join(marker))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        }

        async fn refresh_second_page(&self) {
            self.release("notify").await;
            self.marker("first-list").await;
            self.release("first").await;
            self.marker("second-list").await;
        }

        async fn close(self) {
            tokio::time::timeout(Duration::from_secs(5), self.reconciler.close())
                .await
                .expect("stdio cleanup waited for a gated response");
            self.hub.close().await;
        }
    }

    async fn reaped(pid: i32) {
        observed("stdio process reaping", || {
            // A zombie still answers kill(0); ESRCH proves the direct child was
            // reaped, rather than merely stopped by revocation.
            (unsafe { libc::kill(pid, 0) }) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        })
        .await;
    }

    async fn group_reaped(pid: i32, worker: i32) {
        reaped(pid).await;
        reaped(worker).await;
        // All gate workers are shell children, reaped by the fixture's TERM
        // trap. A surviving group member must not retain a gated response.
        observed("stdio process group cleanup", || {
            (unsafe { libc::kill(-pid, 0) }) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        })
        .await;
    }

    async fn call(tool: Arc<dyn Tool>, path: &Path, revoked: bool) {
        let ToolOut::Done(done) = tokio::time::timeout(
            Duration::from_secs(5),
            tool.run(serde_json::json!({}), &ToolCtx { cwd: path.into() }),
        )
        .await
        .expect("stdio call waited behind catalog discovery") else {
            panic!("stdio call deferred")
        };
        assert_eq!(done.is_error, revoked, "{}", done.text);
        if revoked {
            assert!(
                done.text.contains("removed or reconfigured"),
                "{}",
                done.text
            );
        } else {
            assert_eq!(done.text, "live stdio result");
        }
    }

    #[tokio::test]
    async fn gated_stdio_call_does_not_hold_up_live_catalog_publication() {
        let fixture = Gated::start("call").await;
        let tool = fixture.registry.get("live.query").unwrap();
        let path = fixture.temp.path().to_owned();
        let pending = tokio::spawn(async move { call(tool, &path, false).await });
        fixture.marker("call-started").await;
        fixture.refresh_second_page().await;
        fixture.release("second").await;
        names(
            &fixture.registry,
            &["live.added", "live.authenticate", "live.query"],
        )
        .await;
        assert!(
            !pending.is_finished(),
            "call completed without its response"
        );
        assert!(!fixture.temp.path().join("call-replied").exists());
        assert_eq!(
            fixture.reconciler.runtime().current().servers[0].generation,
            1
        );
        fixture.release("call").await;
        pending.await.unwrap();
        fixture.close().await;
    }

    #[tokio::test]
    async fn gated_stdio_discovery_does_not_hold_up_an_unrelated_call_response() {
        let fixture = Gated::start("list").await;
        fixture.refresh_second_page().await;
        let before = fixture.registry.snapshot().revision();
        call(
            fixture.registry.get("live.query").unwrap(),
            fixture.temp.path(),
            false,
        )
        .await;
        assert!(!fixture.temp.path().join("second-replied").exists());
        assert_eq!(
            fixture.registry.names(),
            ["live.authenticate", "live.query"]
        );
        assert_eq!(fixture.registry.snapshot().revision(), before);
        fixture.release("second").await;
        names(
            &fixture.registry,
            &["live.added", "live.authenticate", "live.query"],
        )
        .await;
        fixture.close().await;
    }

    async fn degraded(
        statuses: &mut tokio::sync::broadcast::Receiver<crate::Status>,
    ) -> crate::Status {
        let mut failed = None;
        observed("stdio refresh failure", || match statuses.try_recv() {
            Ok(status) => {
                assert!(
                    !matches!(status.state, ApplyState::Ready { .. }),
                    "failed refresh published a partial READY catalog: {status:?}"
                );
                if matches!(status.state, ApplyState::Degraded { .. }) {
                    failed = Some(status);
                    true
                } else {
                    false
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => false,
            Err(error) => panic!("stdio status stream failed: {error}"),
        })
        .await;
        failed.unwrap()
    }

    async fn revoked_and_retried(fixture: &Gated, pinned: Arc<dyn Tool>) -> i32 {
        assert!(fixture.registry.is_empty());
        call(pinned, fixture.temp.path(), true).await;
        assert!(
            !fixture.temp.path().join("calls").exists(),
            "revoked pinned tool reached the subprocess"
        );
        group_reaped(fixture.pid("first-pid"), fixture.pid("worker-pid")).await;
        fixture.marker("retry-started").await;
        assert_eq!(
            std::fs::read_to_string(fixture.temp.path().join("starts"))
                .unwrap()
                .lines()
                .count(),
            2,
            "refresh failure did not retry exactly once"
        );
        let runtime = fixture.reconciler.runtime().current();
        assert_eq!(runtime.servers[0].generation, 1);
        assert_eq!(runtime.servers[0].state, ApplyState::Applying);
        assert!(fixture.registry.is_empty());
        fixture.pid("retry-pid")
    }

    #[tokio::test]
    async fn malformed_stdio_refresh_revokes_without_publishing_a_partial_catalog_and_retries() {
        let fixture = Gated::start("malformed").await;
        let pinned = fixture.registry.get("live.query").unwrap();
        let mut statuses = fixture.reconciler.statuses();
        let before = fixture.registry.snapshot().revision();
        fixture.refresh_second_page().await;
        assert_eq!(
            fixture.registry.names(),
            ["live.authenticate", "live.query"]
        );
        assert_eq!(fixture.registry.snapshot().revision(), before);
        fixture.release("second").await;
        let status = degraded(&mut statuses).await;
        assert_eq!(status.generation, 1);
        let ApplyState::Degraded { summary } = status.state else {
            unreachable!()
        };
        assert!(summary.contains("tools/list"), "{summary}");
        let retry = revoked_and_retried(&fixture, pinned).await;
        fixture.close().await;
        reaped(retry).await;
    }

    #[tokio::test]
    async fn stdio_refresh_deadline_covers_the_complete_pass_and_revokes_before_retry() {
        let fixture = Gated::start("timeout").await;
        let pinned = fixture.registry.get("live.query").unwrap();
        let mut statuses = fixture.reconciler.statuses();
        let before = fixture.registry.snapshot().revision();
        fixture.release("notify").await;
        fixture.marker("first-list").await;
        // Pause only after an actual tools/list request has reached the child.
        // Its first response consumes ten seconds of the *same* pass budget.
        tokio::time::pause();
        let began = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(10)).await;
        fixture.release("first").await;
        fixture.marker("second-list").await;
        tokio::time::advance(Duration::from_secs(9)).await;
        assert_eq!(
            fixture.registry.names(),
            ["live.authenticate", "live.query"]
        );
        assert_eq!(fixture.registry.snapshot().revision(), before);
        assert!(statuses.try_recv().is_err(), "refresh expired before 20s");
        tokio::time::advance(Duration::from_secs(2)).await;
        let status = degraded(&mut statuses).await;
        assert!(tokio::time::Instant::now().duration_since(began) < Duration::from_secs(30));
        tokio::time::resume();
        let ApplyState::Degraded { summary } = status.state else {
            unreachable!()
        };
        assert!(summary.contains("refresh timed out"), "{summary}");
        assert_eq!(status.generation, 1);
        assert!(!fixture.temp.path().join("released-second").exists());
        assert!(!fixture.temp.path().join("second-replied").exists());
        let retry = revoked_and_retried(&fixture, pinned).await;
        fixture.close().await;
        reaped(retry).await;
    }

    #[tokio::test]
    async fn removal_reaps_stdio_while_a_refresh_response_is_still_gated() {
        gated_stdio_cleanup("remove").await;
    }

    #[tokio::test]
    async fn reconfiguration_reaps_stdio_while_a_refresh_response_is_still_gated() {
        gated_stdio_cleanup("reconfigure").await;
    }

    #[tokio::test]
    async fn shutdown_reaps_stdio_while_a_refresh_response_is_still_gated() {
        gated_stdio_cleanup("shutdown").await;
    }

    async fn gated_stdio_cleanup(action: &str) {
        let fixture = Gated::start("cleanup").await;
        let pinned = fixture.registry.get("live.query").unwrap();
        fixture.refresh_second_page().await;
        assert_eq!(
            fixture.registry.names(),
            ["live.authenticate", "live.query"]
        );
        let pid = fixture.pid("first-pid");
        let worker = fixture.pid("worker-pid");
        let mut statuses = fixture.reconciler.statuses();
        if action != "shutdown" {
            let mut desired = (*fixture.hub.handle().current().value).clone();
            if action == "remove" {
                desired.mcp.servers.clear();
            } else {
                desired
                    .mcp
                    .servers
                    .get_mut("live")
                    .unwrap()
                    .stdio
                    .as_mut()
                    .unwrap()
                    .env
                    .insert("GENERATION".into(), "two".into());
            }
            fixture.loader.publish(desired);
            tokio::time::timeout(Duration::from_secs(5), fixture.hub.handle().settle())
                .await
                .expect("configuration did not settle")
                .unwrap();
            observed("stdio generation revocation", || {
                match statuses.try_recv() {
                    Ok(status) => {
                        assert!(
                            !matches!(status.state, ApplyState::Ready { .. }),
                            "gated old generation published after revocation: {status:?}"
                        );
                        status.state == ApplyState::Closed
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => false,
                    Err(error) => panic!("stdio status stream failed: {error}"),
                }
            })
            .await;
            assert!(fixture.registry.is_empty());
            call(pinned.clone(), fixture.temp.path(), true).await;
            group_reaped(pid, worker).await;
            if action == "reconfigure" {
                fixture.marker("retry-started").await;
                let runtime = fixture.reconciler.runtime().current();
                assert_eq!(runtime.servers[0].generation, 2);
                assert_eq!(runtime.servers[0].state, ApplyState::Applying);
            }
        }
        // Retain tempdir and registry through shutdown, so gates and late
        // publication remain observable after bounded cleanup has completed.
        let Gated {
            temp,
            hub,
            registry,
            reconciler,
            ..
        } = fixture;
        tokio::time::timeout(Duration::from_secs(5), reconciler.close())
            .await
            .expect("stdio cleanup waited for the gated refresh response");
        group_reaped(pid, worker).await;
        call(pinned, temp.path(), true).await;
        assert!(!temp.path().join("calls").exists());
        assert!(!temp.path().join("released-second").exists());
        assert!(!temp.path().join("second-replied").exists());
        assert!(
            registry.is_empty(),
            "late refresh resurrected removed tools"
        );
        while let Ok(status) = statuses.try_recv() {
            assert!(
                !matches!(status.state, ApplyState::Ready { .. }),
                "late READY after cleanup: {status:?}"
            );
        }
        let starts = std::fs::read_to_string(temp.path().join("starts")).unwrap();
        assert_eq!(
            starts.lines().count(),
            if action == "reconfigure" { 2 } else { 1 }
        );
        if action == "reconfigure" {
            let retry = std::fs::read_to_string(temp.path().join("retry-pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            reaped(retry).await;
        }
        hub.close().await;
    }

    #[tokio::test]
    async fn idle_stdio_notifications_expand_and_retract_the_live_catalog() {
        idle_stdio_catalog(false).await;
    }

    #[tokio::test]
    async fn modern_negotiated_stdio_peer_subscribes_and_uses_only_tagged_notifications() {
        // Conditional-branch coverage only: this fixture accepts Initialize
        // with modern peer_info, not the modern server/discover lifecycle.
        idle_stdio_catalog(true).await;
    }

    async fn idle_stdio_catalog(modern: bool) {
        let temp = tempfile::tempdir().unwrap();
        // File gates release the server while the client is idle. No call or
        // reconnect can be responsible for discovering either changed list.
        let script = r#"
echo started >> "$FIXTURE/starts"
reply() {
    read -r request || exit 1
    id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"
}
if [ "$MODERN" = 1 ]; then
    reply '{"protocolVersion":"2026-07-28","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"live","version":"1"}}'
else
    reply '{"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"live","version":"1"}}'
fi
read -r initialized
if [ "$MODERN" = 1 ]; then
    read -r request || exit 1
    case "$request" in *'"method":"subscriptions/listen"'*) ;; *) exit 2;; esac
    printf '%s' "$request" | grep -q '"toolsListChanged":true' || exit 3
    subscription=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '%s\n' "$subscription" > "$FIXTURE/subscription"
    printf '{"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{"_meta":{"io.modelcontextprotocol/subscriptionId":%s},"notifications":{"toolsListChanged":true}}}\n' "$subscription"
fi
notify() {
    if [ "$MODERN" = 1 ]; then
        printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{"_meta":{"io.modelcontextprotocol/subscriptionId":%s}}}\n' "$subscription"
    else
        printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
    fi
}
reply '{"tools":[{"name":"authenticate","inputSchema":{"type":"object"}}]}'
while [ ! -f "$FIXTURE/expand" ]; do sleep 0.01; done
notify
reply '{"tools":[{"name":"authenticate","inputSchema":{"type":"object"}}],"nextCursor":"more"}'
reply '{"tools":[{"name":"query","inputSchema":{"type":"object"}}]}'
reply '{"content":[{"type":"text","text":"live stdio result"}]}'
while [ ! -f "$FIXTURE/retract" ]; do sleep 0.01; done
notify
reply '{"tools":[{"name":"authenticate","inputSchema":{"type":"object"}}]}'
while read -r request; do :; done
"#;
        let mut desired = Config {
            version: 1,
            ..Config::default()
        };
        desired.mcp.servers.insert(
            "live".into(),
            McpServer {
                enabled: true,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(StdioMcpServer {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: None,
                    env: BTreeMap::from([
                        ("FIXTURE".into(), temp.path().to_string_lossy().into_owned()),
                        ("MODERN".into(), if modern { "1" } else { "0" }.into()),
                    ]),
                }),
            },
        );
        let hub = ConfigHub::start(MemoryLoader::new(desired)).await.unwrap();
        let registry = Registry::new();
        let reconciler =
            Reconciler::start(hub.handle(), registry.clone(), Arc::new(StdioConnector)).await;
        tokio::time::timeout(Duration::from_secs(5), reconciler.settle())
            .await
            .unwrap();
        assert_eq!(registry.names(), ["live.authenticate"]);
        assert_eq!(temp.path().join("subscription").exists(), modern);

        std::fs::write(temp.path().join("expand"), "").unwrap();
        names(&registry, &["live.authenticate", "live.query"]).await;
        let ToolOut::Done(done) = registry
            .get("live.query")
            .unwrap()
            .run(
                serde_json::json!({}),
                &ToolCtx {
                    cwd: temp.path().into(),
                },
            )
            .await
        else {
            panic!("stdio call deferred")
        };
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(done.text, "live stdio result");

        std::fs::write(temp.path().join("retract"), "").unwrap();
        names(&registry, &["live.authenticate"]).await;
        assert!(registry.get("live.query").is_none());
        let runtime = reconciler.runtime().current();
        assert_eq!(runtime.servers[0].generation, 1);
        assert!(matches!(
            &runtime.servers[0].state,
            ApplyState::Ready { tools: 1, authenticated: false, catalog }
                if catalog.len() == 1
        ));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("starts")).unwrap(),
            "started\n"
        );

        reconciler.close().await;
        hub.close().await;
    }

    /// A stdio server that never notifies: every tools/list reads the current
    /// catalog from a file, as a server restarted with new tools would answer.
    const SILENT_SERVER: &str = r#"
reply() {
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"
}
read -r request || exit 1
id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
reply "$id" '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"silent","version":"1"}}'
read -r initialized || exit 1
while read -r request; do
    id=$(printf '%s' "$request" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$request" in
        *'"method":"tools/list"'*)
            echo list >> "$FIXTURE/lists"
            reply "$id" "$(cat "$FIXTURE/catalog")" ;;
    esac
done
"#;

    #[tokio::test]
    async fn stdio_catalogs_are_rediscovered_at_turn_start_once_their_ttl_expires() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = |name: &str| {
            std::fs::write(
                temp.path().join("catalog"),
                format!(r#"{{"tools":[{{"name":"{name}","inputSchema":{{"type":"object"}}}}]}}"#),
            )
            .unwrap()
        };
        let lists = || {
            std::fs::read_to_string(temp.path().join("lists"))
                .unwrap()
                .lines()
                .count()
        };
        let configured = |ttl: Option<CatalogTtl>| {
            let mut desired = Config {
                version: 1,
                ..Config::default()
            };
            desired.mcp.servers.insert(
                "silent".into(),
                McpServer {
                    enabled: true,
                    catalog_ttl_seconds: ttl,
                    http: None,
                    stdio: Some(StdioMcpServer {
                        command: "/bin/sh".into(),
                        args: vec!["-c".into(), SILENT_SERVER.into()],
                        cwd: None,
                        env: BTreeMap::from([(
                            "FIXTURE".into(),
                            temp.path().to_string_lossy().into_owned(),
                        )]),
                    }),
                },
            );
            desired
        };
        catalog("one");
        let loader = MemoryLoader::new(configured(Some(CatalogTtl::Seconds(0))));
        let hub = ConfigHub::start(loader.clone()).await.unwrap();
        let registry = Registry::new();
        let reconciler =
            Reconciler::start(hub.handle(), registry.clone(), Arc::new(StdioConnector)).await;
        tokio::time::timeout(Duration::from_secs(5), reconciler.settle())
            .await
            .unwrap();
        assert_eq!(registry.names(), ["silent.one"]);
        assert_eq!(lists(), 1);

        // Visible as soon as the turn-start refresh returns: no notification,
        // no polling, no reconnect.
        catalog("two");
        assert!(registry.refresh().await.is_empty());
        assert_eq!(registry.names(), ["silent.two"]);
        assert_eq!(lists(), 2);

        loader.publish(configured(Some(CatalogTtl::Never)));
        hub.handle().settle().await.unwrap();
        catalog("three");
        assert!(registry.refresh().await.is_empty());
        assert_eq!(registry.names(), ["silent.two"]);
        assert_eq!(lists(), 2);
        assert_eq!(reconciler.runtime().current().servers[0].generation, 1);

        reconciler.close().await;
        hub.close().await;
    }
}
