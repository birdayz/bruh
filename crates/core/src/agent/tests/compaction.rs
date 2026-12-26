use super::*;
use crate::compaction::{Config, Engine};
use crate::plugin::{SessionCx, SessionPlugin};
use crate::provider::ToolChoice;

struct GeneratedContext;
impl SessionPlugin for GeneratedContext {
    fn on_record(&mut self, _: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()> {
        cx.set_user_context([("fixture".into(), "generated skill instructions".into())])
    }
}

/// The cap reaches a real run through the installed managed compactor: a
/// measurement below 80% of the window but at the cap compacts, one token
/// under it does not.
#[tokio::test]
async fn a_configured_token_cap_compacts_a_run_below_the_window_percentage() {
    for (used, compacts) in [(49, false), (50, true)] {
        let p = Script::new(vec![vec![Item::assistant("checkpoint")]; 4]);
        let mut a = agent(p.clone())
            .with_plugin("compaction", |host| {
                crate::compaction::install_with_config(
                    host,
                    Config {
                        trigger_tokens: Some(50),
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        a.seed_history(vec![
            Item::user("old instruction"),
            Item::assistant("old answer"),
        ]);
        a = a.seed_usage([Usage {
            input: used,
            ..Default::default()
        }]);
        let (tx, _rx) = crate::event::channel();
        a.run("latest instruction", &tx).await.unwrap();
        assert_eq!(p.requests(), 1 + usize::from(compacts), "measured {used}");
        assert_eq!(
            a.items().contains(&Item::user("old instruction")),
            !compacts,
            "measured {used}"
        );
    }
}

#[tokio::test]
async fn configured_engines_share_manual_and_automatic_compaction_and_commit() {
    for engine in [Engine::Default, Engine::Chunked] {
        for automatic in [false, true] {
            let p = Script::new(vec![vec![Item::assistant("checkpoint")]; 100]);
            let mut a = agent(p.clone())
                .with_system("the normal system prompt")
                .with_plugin("compaction", |host| {
                    crate::compaction::install_with_config(
                        host,
                        Config {
                            engine,
                            ..Default::default()
                        },
                    )
                })
                .unwrap()
                .with_plugin("context", |host| host.on_record(|| GeneratedContext))
                .unwrap();
            let mut history = vec![
                Item::user("old instruction"),
                Item::assistant("old text ".repeat(25000)),
                Item::Reasoning {
                    text: "private reasoning".into(),
                    opaque: Some(crate::Opaque::new(
                        "script",
                        "test-model",
                        serde_json::json!({"native":"replay"}),
                    )),
                },
                Item::assistant("old answer"),
            ];
            if !automatic {
                history.extend([
                    Item::user("latest instruction"),
                    Item::assistant("latest answer"),
                ]);
            }
            a.seed_history(history);
            a = a.seed_usage([Usage {
                input: 80,
                ..Default::default()
            }]);
            a.set_effort(Some("high".into())).unwrap();
            let mut expected = a.context_items().unwrap();
            if automatic {
                expected.push(Item::user("latest instruction"));
            }
            let tools = a.tools.snapshot().specs();
            let (tx, rx) = crate::event::channel();
            if automatic {
                a.run("latest instruction", &tx).await.unwrap();
            } else {
                a.compact(&tx).await.unwrap();
            }
            let summaries = p.requests() - usize::from(automatic);
            if engine == Engine::Default {
                assert_eq!(
                    summaries, 1,
                    "default never routes oversized histories to another engine"
                );
                let sent = p.request(0);
                assert_eq!(&sent[..sent.len() - 1], expected);
                assert!(
                    p.system(0)
                        .starts_with("the normal system prompt\n\nWorking directory: ")
                );
                let advertised = p.tools.lock().unwrap();
                assert_eq!(advertised[0].len(), tools.len());
                for (actual, expected) in advertised[0].iter().zip(&tools) {
                    assert_eq!(actual.name, expected.name);
                    assert_eq!(actual.description, expected.description);
                    assert_eq!(actual.parameters, expected.parameters);
                }
            } else {
                assert!(
                    summaries > 1,
                    "explicit chunked engine must still bound requests"
                );
                for request in p.seen.lock().unwrap().iter().take(summaries) {
                    assert!(serde_json::to_vec(request).unwrap().len() <= 64 * 1024);
                }
                assert!(p.tools.lock().unwrap()[0].is_empty());
            }
            for output in p.outputs.lock().unwrap().iter().take(summaries) {
                assert_eq!(output.tool_choice, ToolChoice::None);
                assert!(output.json_schema.is_none());
            }
            // The default engine resends the conversation, effort included, to
            // read its prompt cache; chunked requests are a different prompt.
            let effort = (engine == Engine::Default).then(|| "high".to_string());
            assert!(
                p.efforts.lock().unwrap()[..summaries]
                    .iter()
                    .all(|sent| *sent == effort)
            );
            assert!(a.items().contains(&Item::user("latest instruction")));
            assert!(
                !a.items()
                    .contains(&Item::user("generated skill instructions"))
            );
            assert_eq!(
                a.context_items()
                    .unwrap()
                    .iter()
                    .filter(|i| **i == Item::user("generated skill instructions"))
                    .count(),
                1
            );
            assert_eq!(
                a.records()
                    .iter()
                    .filter(|r| matches!(r, SessionRecord::Compacted(_)))
                    .count(),
                1
            );
            assert_eq!(a.cost().steps, 1 + p.requests() as u32);
            assert_eq!(
                drain(rx)
                    .iter()
                    .filter(|e| matches!(e, Event::AuxiliaryUsage { .. }))
                    .count(),
                summaries
            );
            let history = a.items().to_vec();
            a.resume(a.records().to_vec()).unwrap();
            assert_eq!(a.items(), history);
        }
    }
}

/// The image limits a provider declares reach the trigger through the agent:
/// history holding 80% of the allowed images compacts before the request goes
/// out, though its tokens are nowhere near the window. Seen live: 83 contact
/// sheets made every request a 413 at 467k of a 1M window.
#[tokio::test]
async fn images_near_the_providers_limit_compact_before_the_request() {
    let p = Script::new(vec![
        vec![Item::assistant("checkpoint")],
        vec![Item::assistant("done")],
    ]);
    *p.request_limits.lock().unwrap() = crate::provider::RequestLimits {
        images: Some(10),
        bytes: None,
        ..Default::default()
    };
    let mut a = agent(p.clone())
        .with_plugin("compaction", crate::compaction::install)
        .unwrap();
    let mut history = vec![Item::user("look at these")];
    for n in 0..8 {
        history.push(Item::ToolCall {
            id: format!("c{n}"),
            name: "draw".into(),
            args: "{}".into(),
            opaque: None,
        });
        history.push(Item::ToolResult {
            id: format!("c{n}"),
            output: "drawn".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: vec![crate::item::Image {
                media_type: "image/png".into(),
                data: "QUJD".into(),
            }],
        });
    }
    history.push(Item::assistant("seen them"));
    a.seed_history(history);
    a = a.seed_usage([Usage {
        input: 1,
        ..Default::default()
    }]);
    let (tx, _rx) = crate::event::channel();

    a.run("latest instruction", &tx).await.unwrap();

    assert_eq!(p.requests(), 2, "a summary, then the request itself");
    assert!(
        a.records()
            .iter()
            .any(|r| matches!(r, SessionRecord::Compacted(_)))
    );
    let images = |items: &[Item]| {
        items
            .iter()
            .map(|i| match i {
                Item::ToolResult { images, .. } => images.len(),
                _ => 0,
            })
            .sum::<usize>()
    };
    assert_eq!(images(&p.request(0)), 8, "the summary saw every image");
    assert_eq!(images(&p.request(1)), 0, "the request went out compacted");
}

/// One step can carry history past a limit — a model reading two dozen images
/// at once. The default engine summarizes by resending the conversation, so
/// unless its request is fitted it breaks the same limit on every retry, and
/// the session can neither continue nor compact.
#[tokio::test]
async fn a_summary_request_over_the_providers_limits_leaves_out_its_oldest_images() {
    let p = Script::new(vec![
        vec![Item::assistant("checkpoint")],
        vec![Item::assistant("done")],
    ]);
    *p.request_limits.lock().unwrap() = crate::provider::RequestLimits {
        images: Some(10),
        bytes: None,
        ..Default::default()
    };
    let mut a = agent(p.clone())
        .with_plugin("compaction", crate::compaction::install)
        .unwrap();
    let mut history = vec![Item::user("look at these")];
    for n in 0..12 {
        history.push(Item::ToolCall {
            id: format!("c{n}"),
            name: "draw".into(),
            args: "{}".into(),
            opaque: None,
        });
        history.push(Item::ToolResult {
            id: format!("c{n}"),
            output: format!("drawn {n}"),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: vec![crate::item::Image {
                media_type: "image/png".into(),
                data: "QUJD".into(),
            }],
        });
    }
    history.push(Item::assistant("seen them"));
    a.seed_history(history);
    let (tx, _rx) = crate::event::channel();

    a.run("latest instruction", &tx).await.unwrap();

    let summary = p.request(0);
    let carried: Vec<&Item> = summary
        .iter()
        .filter(|i| matches!(i, Item::ToolResult { images, .. } if !images.is_empty()))
        .collect();
    assert_eq!(carried.len(), 9, "95% of the limit of 10");
    let left_out: Vec<&String> = summary
        .iter()
        .filter_map(|i| match i {
            Item::ToolResult { output, images, .. } if images.is_empty() => Some(output),
            _ => None,
        })
        .collect();
    assert_eq!(left_out.len(), 3);
    assert!(
        left_out[0].starts_with("drawn 0\n[an image was here"),
        "{}",
        left_out[0]
    );
    assert!(
        matches!(carried[0], Item::ToolResult { output, .. } if output == "drawn 3"),
        "the oldest go first"
    );
    // The conversation itself kept every image; only the summary view lost some.
    assert!(
        a.records()
            .iter()
            .any(|r| matches!(r, SessionRecord::Compacted(_)))
    );
}

/// Compaction measures what is sent, not what history holds: images the
/// provider gets as small fitted copies do not fill its request.
#[tokio::test]
async fn the_request_size_is_measured_on_the_fitted_images() {
    use base64::Engine;
    let p = Script::new(vec![vec![Item::assistant("done")]]);
    let mut history = vec![Item::user("look at these")];
    let mut originals = 0;
    for n in 0..10u32 {
        let mut seed = 0x9e37_79b9_u32.wrapping_add(n);
        let noise = image::RgbImage::from_fn(240, 160, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            image::Rgb([seed as u8, (seed >> 8) as u8, (seed >> 16) as u8])
        });
        let mut jpeg = std::io::Cursor::new(Vec::new());
        noise.write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(jpeg.into_inner());
        originals += data.len() as u64;
        history.push(Item::ToolCall {
            id: format!("c{n}"),
            name: "draw".into(),
            args: "{}".into(),
            opaque: None,
        });
        history.push(Item::ToolResult {
            id: format!("c{n}"),
            output: "drawn".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: vec![crate::item::Image {
                media_type: "image/jpeg".into(),
                data,
            }],
        });
    }
    history.push(Item::assistant("seen them"));
    // The originals are past 80% of this; their fitted copies are far below it.
    *p.request_limits.lock().unwrap() = crate::provider::RequestLimits {
        bytes: Some(originals * 100 / 85),
        image_bytes: Some(8 * 1024),
        ..Default::default()
    };
    let mut a = agent(p.clone())
        .with_plugin("compaction", crate::compaction::install)
        .unwrap();
    a.seed_history(history);
    let (tx, _rx) = crate::event::channel();

    a.run("latest instruction", &tx).await.unwrap();

    assert_eq!(p.requests(), 1, "no summary request");
    assert!(
        !a.records()
            .iter()
            .any(|r| matches!(r, SessionRecord::Compacted(_)))
    );
}

#[tokio::test]
async fn both_engines_reject_invalid_summaries_without_a_compaction_record() {
    for engine in [Engine::Default, Engine::Chunked] {
        let p = Script::new(vec![vec![Item::assistant(" ")]]);
        let mut a = agent(p.clone())
            .with_plugin("compaction", |host| {
                crate::compaction::install_with_config(
                    host,
                    Config {
                        engine,
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        let history = vec![
            Item::user("old"),
            Item::assistant("answer"),
            Item::user("new"),
        ];
        a.seed_history(history.clone());
        let (tx, _) = crate::event::channel();
        assert!(a.compact(&tx).await.is_err());
        assert_eq!(p.requests(), 1);
        assert_eq!(a.items(), history);
        assert_eq!(
            a.cost().steps,
            1,
            "measured but invalid summaries still cost tokens"
        );
        assert!(
            !a.records()
                .iter()
                .any(|r| matches!(r, SessionRecord::Compacted(_)))
        );
    }
}

#[tokio::test]
async fn unsupported_structured_compaction_is_rejected_before_provider_io() {
    for engine in [Engine::Default, Engine::Chunked] {
        let p = Script::new(vec![]);
        let mut a = agent(p.clone())
            .with_plugin("compaction", |host| {
                crate::compaction::install_with_config(
                    host,
                    Config {
                        engine,
                        structured_output: true,
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        let history = vec![
            Item::user("old"),
            Item::assistant("answer"),
            Item::user("new"),
        ];
        a.seed_history(history.clone());
        let (tx, _) = crate::event::channel();
        let error = a.compact(&tx).await.unwrap_err();
        assert!(format!("{error:#}").contains("does not support structured compaction"));
        assert_eq!(p.requests(), 0);
        assert_eq!(a.cost().steps, 0);
        assert_eq!(a.items(), history);
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_either_engine_preserves_history_and_journals_one_failed_attempt() {
    for engine in [Engine::Default, Engine::Chunked] {
        let mut a = Agent::new(
            Arc::new(StalledAuxiliaryProvider),
            Registry::new(),
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
        .with_plugin("compaction", |host| {
            crate::compaction::install_with_config(
                host,
                Config {
                    engine,
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let history = vec![
            Item::user("old"),
            Item::assistant("answer"),
            Item::user("new"),
        ];
        a.seed_history(history.clone());
        let (tx, _) = crate::event::channel();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), a.compact(&tx))
                .await
                .is_err()
        );
        a.interrupt("cancelled").unwrap();
        a.interrupt("cancelled again").unwrap();
        assert_eq!(a.items(), history);
        assert!(
            !a.records()
                .iter()
                .any(|r| matches!(r, SessionRecord::Compacted(_)))
        );
        assert_eq!(
            a.records()
                .iter()
                .filter(|r| matches!(r, SessionRecord::Auxiliary(_)))
                .count(),
            1
        );
    }
}

/// A session whose scratchpad is a given directory.
struct Scratch(PathBuf);

impl SessionWriter for Scratch {
    fn path(&self) -> &Path {
        &self.0
    }
    fn scratchpad(&self) -> Result<Option<PathBuf>> {
        Ok(Some(self.0.clone()))
    }
    fn append_records(&mut self, _: &[SessionRecord]) -> Result<()> {
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Strategy settings reach both engines on the automatic path through a
/// per-model override, with the agent's file ledger and scratchpad; a
/// replayed session starts a new ledger.
#[tokio::test]
async fn an_override_shapes_automatic_compaction_with_the_agents_ledger_and_scratchpad() {
    use crate::compaction::{Override, Prompt, ProviderMatch};
    for engine in [Engine::Default, Engine::Chunked] {
        let p = Script::new(vec![
            vec![call("1", "read", r#"{"path":"notes.md"}"#)],
            vec![Item::assistant("done")],
            vec![Item::assistant("checkpoint")],
            vec![Item::assistant("next done")],
        ]);
        let dir = tempfile::tempdir().unwrap();
        let mut a = agent(p.clone())
            .with_plugin("compaction", |host| {
                crate::compaction::install_with_config(
                    host,
                    Config {
                        engine,
                        trigger_tokens: Some(50),
                        tail_items: Some(1),
                        overrides: vec![Override {
                            provider: ProviderMatch {
                                kind: "script".into(),
                                name: None,
                            },
                            model: Some("test-model".into()),
                            prompt: Some(Prompt::Checkpoint),
                            file_ledger: Some(true),
                            transcript: Some(true),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        a = a.with_session(Box::new(Scratch(dir.path().to_path_buf())));
        let (tx, _rx) = crate::event::channel();
        a.run("look at the notes", &tx).await.unwrap();
        a = a.seed_usage([Usage {
            input: 50,
            ..Default::default()
        }]);
        a.run("go on", &tx).await.unwrap();
        assert_eq!(p.requests(), 4, "{engine:?}: one summary, then the step");
        let instruction = "Write a checkpoint of the earlier conversation";
        match engine {
            Engine::Default => {
                let summary = p.request(2);
                let Some(Item::Message { text, .. }) = summary.last() else {
                    panic!("summary instruction")
                };
                assert!(text.starts_with(instruction), "{text}");
            }
            Engine::Chunked => assert!(p.system(2).starts_with(instruction)),
        }
        let Item::Message { text, .. } = &a.items()[0] else {
            panic!("checkpoint first")
        };
        let notes = std::env::temp_dir().join("notes.md");
        assert!(text.contains("## Files"), "{text}");
        assert!(text.contains(&notes.display().to_string()), "{text}");
        let transcript = dir.path().join("compaction");
        assert!(text.contains(&transcript.display().to_string()), "{text}");
        assert_eq!(std::fs::read_dir(&transcript).unwrap().count(), 1);
        assert!(a.grounding.0 > 0);
        a.install_replayed(PluginRuntime::default(), a.state.clone());
        assert_eq!(a.grounding.0, 0);
    }
}
