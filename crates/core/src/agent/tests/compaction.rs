use super::*;
use crate::compaction::{
    CheckpointSettings, Config, Enabled, Engine, StrategyName, StrategySettings, SummarySettings,
    TailSettings,
};
use crate::plugin::{SessionCx, SessionPlugin};
use crate::provider::ToolChoice;

fn settings_for(engine: Engine, settings: SummarySettings) -> StrategySettings {
    match engine {
        Engine::Default => StrategySettings {
            summary: Some(settings),
            ..Default::default()
        },
        Engine::Chunked => StrategySettings {
            chunked: Some(settings),
            ..Default::default()
        },
    }
}

struct GeneratedContext;
impl SessionPlugin for GeneratedContext {
    fn on_record(&mut self, _: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()> {
        cx.set_user_context([("fixture".into(), "generated skill instructions".into())])
    }
}

#[derive(Clone, Copy)]
struct Captures;

#[async_trait]
impl Tool for Captures {
    async fn run(&self, args: serde_json::Value, _: &ToolCtx) -> ToolOut {
        use base64::Engine;
        let count = args["count"].as_u64().unwrap() as u8;
        let images = (0..count)
            .map(|n| {
                let pixels = image::RgbImage::from_pixel(1, 1, image::Rgb([n, 0, 0]));
                let mut png = std::io::Cursor::new(Vec::new());
                pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
                crate::item::Image {
                    media_type: "image/png".into(),
                    data: base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
                }
            })
            .collect();
        ToolOut::Done(Done::ok("read screenshot files").with_images(images))
    }
}

fn install_captures(a: &Agent) {
    a.tools
        .register(
            Arc::new(Captures),
            ToolDef {
                name: "captures".into(),
                description: "read screenshots".into(),
                parameters: serde_json::json!({"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        )
        .unwrap();
}

fn captures(id: &str, count: usize) -> Item {
    call(id, "captures", &format!(r#"{{"count":{count}}}"#))
}

fn carried(items: &[Item]) -> usize {
    items
        .iter()
        .filter_map(|i| match i {
            Item::ToolResult { images, .. } => Some(images.len()),
            _ => None,
        })
        .sum()
}

fn assert_request_caps(p: &Script) {
    for (i, request) in p.seen.lock().unwrap().iter().enumerate() {
        let limit = if p.outputs.lock().unwrap()[i].tool_choice == ToolChoice::None {
            28
        } else {
            30
        };
        assert!(carried(request) <= limit, "request {i} exceeded {limit}");
    }
}

#[tokio::test]
async fn irreducible_image_exchange_obeys_the_hard_bound_without_changing_history() {
    for (count, limit, sent) in [
        (33, None, 33), // Control: the fixture actually produces the rejected load.
        (29, Some(30), 29),
        (30, Some(30), 30),
        (31, Some(30), 24),
        (33, Some(30), 26),
    ] {
        let p = Script::new(vec![
            vec![captures("many", count)],
            vec![Item::assistant("done")],
        ]);
        p.request_limits.lock().unwrap().images = limit;
        let mut a = agent(p.clone())
            .with_plugin("compaction", crate::compaction::install)
            .unwrap();
        install_captures(&a);
        let (tx, rx) = crate::event::channel();
        a.run("look at the batch", &tx).await.unwrap();
        assert_eq!(p.requests(), 2);
        let req = p.request(1);
        assert_eq!(carried(&req), sent);
        assert_eq!(kinds(&req), ["user", "call", "result"]);
        assert!(matches!(&req[2], Item::ToolResult { id, output, .. }
            if id == "many" && output.starts_with("read screenshot files")
                && output.contains("images omitted:") == (sent < count)));
        assert_eq!(carried(a.items()), count);
        assert!(
            matches!(&a.items()[2], Item::ToolResult { output, .. } if output == "read screenshot files")
        );
        assert_eq!(drain(rx).iter().any(|e| matches!(e, Event::Notice { message, .. } if message.contains("Omitted 7 tool images"))), sent < count);
        if limit.is_some() {
            assert_request_caps(&p);
        }
    }
}

#[tokio::test]
async fn image_backstop_runs_after_every_compaction_strategy() {
    for (strategy, mask, changed, summary) in [
        (StrategyName::Summary, None, true, true),
        (StrategyName::Chunked, None, true, true),
        (
            StrategyName::Mask,
            Some(crate::compaction::MaskSettings {
                min_freed_percent: 100,
                ..Default::default()
            }),
            true,
            true,
        ),
        (
            StrategyName::Mask,
            Some(crate::compaction::MaskSettings {
                min_freed_percent: 100,
                fallback: None,
            }),
            false,
            false,
        ),
        (
            StrategyName::Mask,
            Some(crate::compaction::MaskSettings {
                min_freed_percent: 1,
                fallback: None,
            }),
            true,
            false,
        ),
    ] {
        // 27 old images and 6 new images are in separate results in one
        // parallel exchange. Compaction must keep that whole exchange.
        let mut steps = vec![vec![captures("prior", 27), captures("new", 6)]];
        if summary {
            steps.push(vec![Item::assistant("checkpoint")]);
        }
        steps.push(vec![Item::assistant("done")]);
        let p = Script::new(steps);
        p.request_limits.lock().unwrap().images = Some(30);
        let mut a = agent(p.clone())
            .with_plugin("compaction", |host| {
                crate::compaction::install_with_config(
                    host,
                    Config {
                        strategy,
                        strategies: StrategySettings {
                            mask,
                            ..Default::default()
                        },
                        checkpoint: CheckpointSettings {
                            tail: Some(Some(TailSettings {
                                items: 4,
                                ..Default::default()
                            })),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        install_captures(&a);
        let prior = Item::ToolResult {
            id: "old".into(),
            output: "old output ".repeat(4_000).into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        };
        a.seed_history(vec![Item::user("earlier work"), captures("old", 0), prior]);
        let (tx, _rx) = crate::event::channel();
        a.run("look at more screenshots", &tx).await.unwrap();
        assert_request_caps(&p);
        assert_eq!(p.requests(), 2 + usize::from(summary), "{strategy:?}");
        if strategy == StrategyName::Summary {
            assert_eq!(carried(&p.request(1)), 28);
        }
        let sent = p.request(p.requests() - 1);
        assert_eq!(carried(&sent), 26);
        assert!(
            matches!(&sent[sent.len() - 2], Item::ToolResult { id, images, output, .. } if id == "prior" && images.len() == 20 && output.contains("images omitted: 7"))
        );
        assert!(
            matches!(&sent[sent.len() - 1], Item::ToolResult { id, images, output, .. } if id == "new" && images.len() == 6 && output == "read screenshot files")
        );
        let prior_images = |items: &[Item]| {
            items
                .iter()
                .find_map(|i| match i {
                    Item::ToolResult { id, images, .. } if id == "prior" => Some(images.clone()),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(prior_images(&sent), prior_images(a.items())[7..]);
        assert_eq!(carried(a.items()), 33);
        assert_eq!(
            a.records()
                .iter()
                .any(|r| matches!(r, SessionRecord::Compacted(_))),
            changed
        );
    }
}

#[tokio::test]
async fn provider_switch_and_replay_use_the_images_that_are_actually_available() {
    let limited = Script::new(vec![
        vec![captures("many", 33)],
        vec![Item::assistant("done")],
    ]);
    limited.request_limits.lock().unwrap().images = Some(30);
    let mut a = agent(limited.clone());
    install_captures(&a);
    let (tx, _rx) = crate::event::channel();
    a.run("look at these", &tx).await.unwrap();
    assert_request_caps(&limited);
    assert_eq!(carried(a.items()), 33);

    let unlimited = Script::new(vec![vec![Item::assistant("done")]]);
    a.switch_provider(unlimited.clone()).unwrap();
    a.run("look again", &tx).await.unwrap();
    assert_eq!(carried(&unlimited.request(0)), 33);

    let replay_provider = Script::new(vec![vec![Item::assistant("done")]]);
    replay_provider.request_limits.lock().unwrap().images = Some(30);
    let mut replayed = agent(replay_provider.clone());
    let records = a
        .records()
        .iter()
        .cloned()
        .map(|record| match record {
            SessionRecord::Item(item) => {
                // Storage serializes each Item, whose image array is transient.
                let persisted = serde_json::to_string(&item).unwrap();
                assert!(!persisted.contains("images omitted:"));
                SessionRecord::Item(serde_json::from_str(&persisted).unwrap())
            }
            other => other,
        })
        .collect();
    replayed.resume(records).unwrap();
    replayed.run("look after replay", &tx).await.unwrap();
    assert_eq!(carried(&replay_provider.request(0)), 0);
    assert_request_caps(&replay_provider);
}

#[tokio::test]
async fn manual_compaction_fits_its_summary_and_keeps_original_exchange() {
    let p = Script::new(vec![
        vec![call("preliminary", "ping", "{}")],
        vec![captures("many", 33)],
        vec![Item::assistant("done")],
        vec![Item::assistant("checkpoint")],
    ]);
    p.request_limits.lock().unwrap().images = Some(30);
    let mut a = agent(p.clone())
        .with_plugin("compaction", |host| {
            crate::compaction::install_with_config(
                host,
                Config {
                    checkpoint: CheckpointSettings {
                        tail: Some(Some(TailSettings {
                            items: 4,
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
        })
        .unwrap();
    install_captures(&a);
    let (tx, _rx) = crate::event::channel();
    a.run("check the screenshots", &tx).await.unwrap();
    assert_eq!(carried(&p.request(2)), 26);
    a.compact(&tx).await.unwrap();
    assert_eq!(p.requests(), 4);
    assert_request_caps(&p);
    let summary = p.request(3);
    assert_eq!(carried(&summary), 28);
    assert!(summary.iter().any(
        |i| matches!(i, Item::ToolResult { output, .. } if output.contains("an image was here"))
    ));
    assert_eq!(carried(a.items()), 33);
}

#[tokio::test]
async fn mixed_limits_defer_byte_rejection_until_the_fitted_send() {
    for (escaped, sends) in [("", true), ("\\", false)] {
        let p = Script::new(vec![vec![Item::assistant("done")]]);
        *p.request_limits.lock().unwrap() = crate::provider::RequestLimits {
            images: Some(30),
            bytes: Some(105_000),
            ..Default::default()
        };
        let mut a = agent(p.clone())
            .with_system(escaped.repeat(14_000))
            .with_plugin("compaction", |host| {
                crate::compaction::install_with_config(
                    host,
                    Config {
                        strategy: StrategyName::Mask,
                        strategies: StrategySettings {
                            mask: Some(crate::compaction::MaskSettings {
                                min_freed_percent: 100,
                                fallback: None,
                            }),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        a.seed_history(vec![
            Item::user("old instruction"),
            captures("many", 33),
            Item::ToolResult {
                id: "many".into(),
                output: "read screenshots".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: vec![
                    crate::item::Image {
                        media_type: "image/png".into(),
                        data: "A".repeat(3300)
                    };
                    33
                ],
            },
        ]);
        let (tx, _rx) = crate::event::channel();
        let result = a.run("look at the whole batch", &tx).await;
        if sends {
            result.unwrap();
            assert_eq!(carried(&p.request(0)), 26);
        } else {
            assert!(format!("{:#}", result.unwrap_err()).contains("request size limit"));
            assert_eq!(p.requests(), 0);
        }
        assert_eq!(carried(a.items()), 33);
    }
}

#[tokio::test]
async fn changed_compaction_still_over_the_byte_limit_stops_before_the_provider() {
    struct DropOldInstruction;

    #[async_trait]
    impl Compactor for DropOldInstruction {
        async fn compact(
            &mut self,
            history: &[Item],
            _: &mut dyn crate::interceptor::InterceptorCx,
        ) -> Result<Option<Vec<Item>>> {
            assert_eq!(history.first(), Some(&Item::user("old instruction")));
            Ok(Some(history[1..].to_vec()))
        }
    }

    let p = Script::new(vec![vec![Item::assistant("unexpected send")]]);
    *p.request_limits.lock().unwrap() = crate::provider::RequestLimits {
        images: Some(30),
        bytes: Some(45_000),
        ..Default::default()
    };
    let mut a = agent(p.clone())
        .with_plugin("compaction", |host| host.compactor(DropOldInstruction))
        .unwrap();
    // Scaled-down video replay: below the count trigger, over the body cap.
    a.seed_history(vec![
        Item::user("old instruction"),
        captures("frames", 18),
        Item::ToolResult {
            id: "frames".into(),
            output: "read frames".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: vec![
                crate::item::Image {
                    media_type: "image/png".into(),
                    data: "A".repeat(3_000),
                };
                18
            ],
        },
    ]);
    let (tx, _rx) = crate::event::channel();

    let err = a.run("check frames", &tx).await.unwrap_err();

    assert!(format!("{err:#}").contains("request size limit"), "{err:#}");
    assert!(
        a.records()
            .iter()
            .any(|r| matches!(r, SessionRecord::Compacted(_)))
    );
    assert_eq!(carried(a.items()), 18, "compaction retained the images");
    assert_eq!(p.requests(), 0, "oversized request never reached provider");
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
                            strategy: engine.into(),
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
            output: format!("drawn {n}").into(),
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
    let left_out: Vec<&str> = summary
        .iter()
        .filter_map(|i| match i {
            Item::ToolResult { output, images, .. } if images.is_empty() => Some(output.as_str()),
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
                        strategy: engine.into(),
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
                        strategy: engine.into(),
                        strategies: settings_for(
                            engine,
                            SummarySettings {
                                structured_output: true,
                                ..Default::default()
                            },
                        ),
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
                    strategy: engine.into(),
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
                        strategy: engine.into(),
                        trigger_tokens: Some(50),
                        checkpoint: CheckpointSettings {
                            tail: Some(Some(TailSettings {
                                items: 1,
                                ..Default::default()
                            })),
                            ..Default::default()
                        },
                        overrides: vec![Override {
                            provider: ProviderMatch {
                                kind: "script".into(),
                                name: None,
                            },
                            model: Some("test-model".into()),
                            strategies: settings_for(
                                engine,
                                SummarySettings {
                                    prompt: Prompt::Checkpoint,
                                    ..Default::default()
                                },
                            ),
                            checkpoint: CheckpointSettings {
                                file_ledger: Some(Some(Enabled {})),
                                transcript: Some(Some(Enabled {})),
                                ..Default::default()
                            },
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

/// The installed manual and automatic paths share one agent's engine. After
/// the first fragment finishes, change either the trigger or the prompt before
/// the automatic path retries. A matching prompt override applies to the retry
/// without losing the completed fragment (#105).
#[tokio::test]
async fn automatic_compaction_resumes_a_manual_attempt_after_a_live_edit() {
    use crate::compaction::{Override, Prompt, ProviderMatch, build};

    for prompt_edit in [false, true] {
        let mut steps = vec![vec![Item::assistant("retained first fragment")], vec![]];
        steps.extend((0..10).map(|_| vec![Item::assistant("next checkpoint")]));
        let provider = Script::new(steps);
        let mut config = Config {
            strategy: StrategyName::Chunked,
            trigger_tokens: Some(if prompt_edit { 50 } else { 80 }),
            ..Default::default()
        };
        let (generations, publisher) = crate::managed::channel(build(config.clone()));
        let mut agent = agent(provider.clone())
            .with_plugin("compaction", |host| host.managed_compactor(generations))
            .unwrap();
        let history = vec![
            Item::user("earlier question"),
            Item::assistant("earlier work ".repeat(18_000)),
            Item::user("latest question"),
            Item::assistant("latest answer"),
        ];
        agent.seed_history(history.clone());
        let (tx, _rx) = crate::event::channel();
        let error = agent.compact(&tx).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("retry to resume"),
            "{error:#}"
        );
        assert_eq!(agent.items(), history);
        assert_eq!(provider.requests(), 2);

        if prompt_edit {
            config.overrides.push(Override {
                provider: ProviderMatch {
                    kind: "script".into(),
                    name: None,
                },
                model: Some("test-model".into()),
                strategies: settings_for(
                    Engine::Chunked,
                    SummarySettings {
                        prompt: Prompt::Checkpoint,
                        ..Default::default()
                    },
                ),
                ..Default::default()
            });
        } else {
            config.trigger_tokens = Some(50);
        }
        config.validate().unwrap();
        publisher.replace(build(config));
        agent = agent.seed_usage([Usage {
            input: 50,
            ..Default::default()
        }]);
        agent.run("continue the work", &tx).await.unwrap();

        let resumed = provider.request(2);
        assert_eq!(
            resumed[..2],
            provider.request(1)[..2],
            "the retry sends the same preserved checkpoint and unfinished fragment"
        );
        assert!(matches!(
            &resumed[0],
            Item::Message { text, .. } if text.ends_with("retained first fragment")
        ));
        if prompt_edit {
            assert!(
                provider
                    .system(2)
                    .starts_with("Write a checkpoint of the earlier conversation")
            );
            assert_ne!(provider.system(1), provider.system(2));
        } else {
            assert_eq!(provider.system(1), provider.system(2));
        }
    }
}

/// A provider whose first request waits for a release, like a long summary.
struct HeldSummary {
    script: Arc<Script>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl Provider for HeldSummary {
    fn name(&self) -> &str {
        "held"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        if self.script.requests() == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.script.stream(req, tx).await
    }
}

fn compactable(agent: &mut Agent) {
    agent.seed_history(vec![
        Item::user("first question"),
        Item::assistant("first answer"),
        Item::user("latest question"),
        Item::assistant("latest answer"),
    ]);
}

/// Agents of one conversation share the managed `compaction` value, as the
/// frontends hand it to the root and every child's factory, but each owns its
/// engine: one agent's compaction does not wait for another's (#105).
#[tokio::test(flavor = "multi_thread")]
async fn agents_sharing_the_compaction_section_compact_independently() {
    for engine in [Engine::Default, Engine::Chunked] {
        let shared = crate::managed::Managed::fixed(crate::compaction::build(Config {
            strategy: engine.into(),
            ..Default::default()
        }));
        let held = Arc::new(HeldSummary {
            script: Script::new(vec![vec![Item::assistant("root checkpoint")]]),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let handle = shared.clone();
        let mut root = Agent::new(
            held.clone(),
            Registry::new(),
            ToolCtx { cwd: "/tmp".into() },
        )
        .with_plugin("compaction", move |host| host.managed_compactor(handle))
        .unwrap();
        compactable(&mut root);
        let handle = shared.clone();
        let mut child = agent(Script::new(vec![vec![Item::assistant("child checkpoint")]]))
            .with_plugin("compaction", move |host| host.managed_compactor(handle))
            .unwrap();
        compactable(&mut child);

        let timeout = std::time::Duration::from_secs(5);
        let (tx, _rx) = crate::event::channel();
        let mut root_compaction = Box::pin(root.compact(&tx));
        tokio::time::timeout(timeout, async {
            tokio::select! {
                _ = held.entered.notified() => {},
                result = &mut root_compaction => panic!("root completed before its first summary: {result:?}"),
            }
        })
        .await
        .expect("root started its first summary");

        let outcome = tokio::time::timeout(timeout, child.compact(&tx))
            .await
            .unwrap_or_else(|_| panic!("{engine:?}: the child waited for the root's compaction"))
            .unwrap();
        assert!(
            matches!(outcome, CompactionOutcome::Compacted { .. }),
            "{engine:?}: {outcome:?}"
        );

        held.release.notify_one();
        let outcome = tokio::time::timeout(timeout, root_compaction)
            .await
            .expect("root completes after release")
            .unwrap();
        assert!(
            matches!(outcome, CompactionOutcome::Compacted { .. }),
            "{engine:?}: {outcome:?}"
        );
    }
}

struct Stub;
#[async_trait]
impl Tool for Stub {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::ok("ok")
    }
}

/// A coordinator named `script`, which carries the other tools in script mode.
struct ScriptStub;
#[async_trait]
impl crate::execution::Coordinator for ScriptStub {
    async fn execute(
        &self,
        _: serde_json::Value,
        _: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        Ok(serde_json::Value::Null)
    }
}
#[async_trait]
impl Tool for ScriptStub {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::err("coordinators are admitted with a host")
    }
}

fn stub_def(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: name.into(),
        parameters: serde_json::json!({"type": "object"}),
        asyncness: crate::tool::Async::Never,
        concurrency: crate::tool::Concurrency::Exclusive,
    }
}

/// While armed, reading the pinned policy publishes another generation, as a
/// reload could do between two consecutive snapshots.
struct Flipping {
    exposure: crate::tool::ExposurePolicy,
    other: crate::tool::ExposurePolicy,
    publisher: std::sync::Weak<std::sync::OnceLock<crate::managed::Publisher<Flipping>>>,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

impl crate::tool::ToolPolicy for Flipping {
    fn exposure(&self) -> &crate::tool::ExposurePolicy {
        if self.armed.load(std::sync::atomic::Ordering::SeqCst)
            && let Some(cell) = self.publisher.upgrade()
            && let Some(publisher) = cell.get()
        {
            publisher.replace(Flipping {
                exposure: self.other.clone(),
                other: self.exposure.clone(),
                publisher: self.publisher.clone(),
                armed: self.armed.clone(),
            });
        }
        &self.exposure
    }
}

/// The system prompt and tool names of one summary request prefix.
type Prefix = (String, Vec<String>);

/// Records each summary request prefix.
struct Capture(Arc<std::sync::Mutex<Vec<Prefix>>>);
#[async_trait]
impl Compactor for Capture {
    async fn compact(
        &mut self,
        _history: &[Item],
        cx: &mut dyn crate::interceptor::InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        let prefix = cx.conversation().expect("the summary request prefix");
        let mut tools: Vec<String> = prefix.tools.iter().map(|tool| tool.name.clone()).collect();
        tools.sort();
        self.0.lock().unwrap().push((prefix.system.clone(), tools));
        Ok(None)
    }
}

/// A reload between building the summary request's system prompt and its
/// tool list does not tear it: both come from one catalog snapshot (#105).
#[tokio::test]
async fn a_reload_during_a_summary_request_does_not_tear_its_prefix() {
    let registry = Registry::new();
    registry
        .register(Arc::new(ScriptStub), stub_def("script"))
        .unwrap();
    registry.register(Arc::new(Stub), stub_def("bash")).unwrap();
    let standard = crate::tool::ExposurePolicy::Source;
    let script_mode = crate::tool::ExposurePolicy::DirectOnly(["script".to_string()].into());
    let cell = Arc::new(std::sync::OnceLock::new());
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (policy, publisher) = crate::managed::channel(Flipping {
        exposure: standard.clone(),
        other: script_mode.clone(),
        publisher: Arc::downgrade(&cell),
        armed: armed.clone(),
    });
    cell.set(publisher).ok().unwrap();
    registry.set_exposure_policy(policy);

    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = captured.clone();
    let mut agent = Agent::new(
        Script::new(vec![]),
        registry.clone(),
        ToolCtx { cwd: "/tmp".into() },
    )
    .with_system("BASE")
    .with_tool_guidance()
    .with_plugin("compaction", move |host| host.compactor(Capture(seen)))
    .unwrap();
    let (tx, _rx) = crate::event::channel();

    // The two consistent prefixes, with no reload in flight.
    agent.compact(&tx).await.unwrap();
    cell.get().unwrap().replace(Flipping {
        exposure: script_mode.clone(),
        other: standard.clone(),
        publisher: Arc::downgrade(&cell),
        armed: armed.clone(),
    });
    agent.compact(&tx).await.unwrap();
    let (standard_prefix, script_prefix) = {
        let seen = captured.lock().unwrap();
        (seen[0].clone(), seen[1].clone())
    };
    assert!(standard_prefix.1.contains(&"bash".to_string()));
    assert_eq!(script_prefix.1, ["script"]);
    assert_ne!(
        standard_prefix.0, script_prefix.0,
        "each mode has its own system prompt"
    );

    // A reload lands right after the request's catalog snapshot.
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    agent.compact(&tx).await.unwrap();
    armed.store(false, std::sync::atomic::Ordering::SeqCst);
    let prefix = captured.lock().unwrap()[2].clone();
    assert!(
        prefix == script_prefix || prefix == standard_prefix,
        "system prompt and tools of one mode: {prefix:?}"
    );
}
