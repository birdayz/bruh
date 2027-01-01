//! Validate replayable blobs without rewriting them.
//!
//! Shapes follow `openai/codex` protocol `ResponseItem`/`ContentItem` at
//! 9f3d25588b3f0bdf452d4eda919f2c2365a89bba (`codex-rs/protocol/src/models.rs`).
//! IDs and status are optional strings, not locally invented prefix enums.
//! Reasoning has optional encrypted content, not an Anthropic-style signature.
//! Unknown fields are left intact: validation returns the original value.

use super::PROVIDER;
use bruh_core::item::Item;
use serde_json::Value;

pub(super) fn validated_own<'a>(item: &'a Item, model: &str, expect: &str) -> Option<&'a Value> {
    // Do not even inspect the shape of content from another provider/model.
    let raw = item.own_opaque(PROVIDER, model)?;
    let object = raw.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some(expect) {
        return None;
    }
    let valid = match expect {
        "message" => valid_message(raw),
        "reasoning" => valid_reasoning(raw),
        "function_call" => {
            valid_function_opaque(raw)
                && matches!(item, Item::ToolCall { id, args, .. }
                    if raw.get("call_id").and_then(Value::as_str) == Some(id.as_str())
                        && raw.get("arguments").and_then(Value::as_str) == Some(args.as_str()))
        }
        _ => false,
    };
    valid.then_some(raw)
}

fn optional_string(raw: &Value, key: &str) -> bool {
    raw.get(key)
        .is_none_or(|value| value.is_null() || value.is_string())
}

fn optional_array(raw: &Value, key: &str, valid: impl Fn(&Value) -> bool) -> bool {
    raw.get(key).is_none_or(|value| {
        value.is_null()
            || value
                .as_array()
                .is_some_and(|parts| parts.iter().all(&valid))
    })
}

fn valid_metadata(raw: &Value) -> bool {
    raw.get("internal_chat_message_metadata_passthrough")
        .is_none_or(|metadata| {
            metadata.is_null()
                || (metadata.is_object()
                    && optional_string(metadata, "turn_id")
                    && metadata
                        .get("create_time")
                        .is_none_or(|value| value.is_null() || value.is_number()))
        })
}

fn valid_message(raw: &Value) -> bool {
    // The neutral item being replayed is assistant text; a saved blob must not
    // silently turn it into a user/developer instruction.
    raw.get("role").and_then(Value::as_str) == Some("assistant")
        && optional_string(raw, "id")
        && optional_string(raw, "status")
        && optional_string(raw, "encrypted_content")
        && valid_metadata(raw)
        && raw.get("phase").is_none_or(|phase| {
            phase.is_null()
                || matches!(
                    phase.as_str(),
                    Some("commentary" | "partial_answer" | "final_answer")
                )
        })
        && raw
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().all(valid_message_content))
}

fn valid_message_content(raw: &Value) -> bool {
    match raw.get("type").and_then(Value::as_str) {
        Some("input_text") => raw.get("text").is_some_and(Value::is_string),
        Some("output_text") => {
            raw.get("text").is_some_and(Value::is_string)
                && optional_array(raw, "annotations", |_| true)
                && optional_array(raw, "logprobs", |_| true)
        }
        // Refusals are Responses assistant content too; they must survive
        // replay even though the CLI's ContentItem enum does not expose them.
        Some("refusal") => raw.get("refusal").is_some_and(Value::is_string),
        Some("input_image") => {
            (raw.get("image_url").is_some_and(Value::is_string)
                || raw.get("file_id").is_some_and(Value::is_string))
                && raw.get("detail").is_none_or(|detail| {
                    detail.is_null()
                        || matches!(detail.as_str(), Some("auto" | "low" | "high" | "original"))
                })
        }
        Some("input_audio") => raw.get("audio_url").is_some_and(Value::is_string),
        _ => false,
    }
}

fn valid_reasoning(raw: &Value) -> bool {
    optional_string(raw, "id")
        && optional_string(raw, "encrypted_content")
        && valid_metadata(raw)
        && raw
            .get("summary")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().all(|part| {
                    part.get("type").and_then(Value::as_str) == Some("summary_text")
                        && part.get("text").is_some_and(Value::is_string)
                })
            })
        && optional_array(raw, "content", |part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("text" | "reasoning_text")
            ) && part.get("text").is_some_and(Value::is_string)
        })
}

pub(super) fn valid_function_opaque(raw: &Value) -> bool {
    raw.get("type").and_then(Value::as_str) == Some("function_call")
        && ["call_id", "name"].iter().all(|key| {
            raw.get(key)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty())
        })
        && raw.get("arguments").is_some_and(Value::is_string)
        && ["id", "status", "encrypted_content", "namespace"]
            .iter()
            .all(|key| optional_string(raw, key))
        && optional_array(raw, "encrypted_function_args", Value::is_string)
        && valid_metadata(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::item::{Opaque, Role};
    use bruh_core::provider::Request;
    use serde_json::json;

    const MODEL: &str = "gpt-opaque-test";

    fn item(kind: &str, raw: Value) -> Item {
        let opaque = Some(Opaque::new(PROVIDER, MODEL, raw));
        if kind == "reasoning" {
            Item::Reasoning {
                text: "neutral fallback".into(),
                opaque,
            }
        } else {
            Item::Message {
                role: Role::Assistant,
                text: "neutral fallback".into(),
                origin: None,
                opaque,
            }
        }
    }

    fn message() -> Value {
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"exact text  \n"}]})
    }

    fn reasoning() -> Value {
        json!({"type":"reasoning","summary":[{"type":"summary_text","text":"exact summary  \n"}]})
    }

    #[test]
    fn optional_nullable_fields_and_unknown_extras_preserve_the_original_value() {
        for (kind, mut raw) in [("message", message()), ("reasoning", reasoning())] {
            raw["id"] = json!("legacy-unprefixed-id");
            raw["encrypted_content"] = Value::Null;
            raw["future_field"] = json!({"nested":[17,"unchanged"]});
            if kind == "message" {
                raw["status"] = json!("future_status");
                raw["phase"] = json!("partial_answer");
                raw["content"][0]["annotations"] = json!([]);
                raw["content"][0]["logprobs"] = json!([{ "token":"exact" }]);
            } else {
                raw["content"] = json!([{"type":"reasoning_text","text":"unchanged"}]);
                raw["signature"] = json!({"unknown_to_codex":true});
            }
            let item = item(kind, raw.clone());
            let got = validated_own(&item, MODEL, kind).unwrap();
            assert_eq!(got, &raw);
            assert!(std::ptr::eq(got, &item.opaque().unwrap().value));
            let body = super::super::request_body(
                &Request {
                    conversation_id: None,
                    output: Default::default(),
                    model: MODEL,
                    effort: None,
                    system: "",
                    items: &[item],
                    tools: &[],
                },
                "medium",
            );
            assert_eq!(body["input"][0], raw);
        }
        assert!(validated_own(&item("message", message()), MODEL, "message").is_some());
        assert!(validated_own(&item("reasoning", reasoning()), MODEL, "reasoning").is_some());
    }

    #[test]
    fn malformed_own_messages_are_demoted_to_neutral_text() {
        let variants = [
            json!({"type":"message"}),
            json!({"type":"message","role":"assistant","content":17}),
            json!({"type":"message","role":"user","content":[]}),
            json!({"type":"message","role":17,"content":[]}),
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":17}]}),
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"x","annotations":{}}]}),
            json!({"type":"message","role":"assistant","content":[{"type":"refusal","refusal":null}]}),
        ];
        for raw in variants
            .into_iter()
            .chain(["id", "status", "encrypted_content", "phase"].map(|key| {
                let mut raw = message();
                raw[key] = json!(17);
                raw
            }))
            .chain([{
                let mut raw = message();
                raw["phase"] = json!("unknown_phase");
                raw
            }])
        {
            assert_demoted("message", raw);
        }
    }

    #[test]
    fn malformed_own_reasoning_is_demoted_to_neutral_text() {
        for raw in [
            json!({"type":"reasoning"}),
            json!({"type":"reasoning","summary":null}),
            json!({"type":"reasoning","summary":[{"type":"text","text":"x"}]}),
            json!({"type":"reasoning","summary":[{"type":"summary_text","text":17}]}),
            json!({"type":"reasoning","summary":[],"encrypted_content":17}),
            json!({"type":"reasoning","summary":[],"id":{}}),
            json!({"type":"reasoning","summary":[],"content":[{"type":"text","text":false}]}),
            json!({"type":"reasoning","summary":[],"content":{}}),
            json!({"type":"reasoning","summary":[],"internal_chat_message_metadata_passthrough":{"turn_id":17}}),
        ] {
            assert_demoted("reasoning", raw);
        }
    }

    fn assert_demoted(kind: &str, raw: Value) {
        let item = item(kind, raw);
        assert!(validated_own(&item, MODEL, kind).is_none());
        let body = super::super::request_body(
            &Request {
                conversation_id: None,
                output: Default::default(),
                model: MODEL,
                effort: None,
                system: "",
                items: &[item],
                tools: &[],
            },
            "medium",
        );
        assert_eq!(
            body["input"][0],
            json!({
                "type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"neutral fallback"}],
            })
        );
    }

    #[test]
    fn foreign_provenance_is_rejected_before_shape_validation() {
        for (provider, model, raw) in [
            ("anthropic", MODEL, message()),
            (PROVIDER, "other-model", reasoning()),
            ("foreign", "foreign", json!(17)),
        ] {
            let item = Item::Reasoning {
                text: "context".into(),
                opaque: Some(Opaque::new(provider, model, raw)),
            };
            assert!(validated_own(&item, MODEL, "reasoning").is_none());
        }
    }

    #[test]
    fn function_metadata_is_validated_and_retained_without_guessing_neutral_names() {
        let raw = json!({"type":"function_call","call_id":"native-unprefixed","name":"wire_encoded_name",
            "arguments":"{}","id":"fc_native","status":"completed","encrypted_content":"exact  \n",
            "namespace":"functions","encrypted_function_args":["opaque-argument"],"future":{"keep":true}});
        let call = Item::ToolCall {
            id: "native-unprefixed".into(),
            name: "neutral.tool".into(),
            args: "{}".into(),
            opaque: Some(Opaque::new(PROVIDER, MODEL, raw.clone())),
        };
        let kept = validated_own(&call, MODEL, "function_call").unwrap();
        assert_eq!(kept, &raw);
        assert!(std::ptr::eq(kept, &call.opaque().unwrap().value));
        for key in [
            "call_id",
            "name",
            "arguments",
            "id",
            "status",
            "encrypted_content",
            "namespace",
            "encrypted_function_args",
        ] {
            let mut bad = raw.clone();
            bad[key] = json!(17);
            assert!(!valid_function_opaque(&bad), "accepted malformed {key}");
        }
        for key in ["call_id", "arguments"] {
            let mut stale = raw.clone();
            stale[key] = json!("changed");
            let call = Item::ToolCall {
                id: "native-unprefixed".into(),
                name: "neutral.tool".into(),
                args: "{}".into(),
                opaque: Some(Opaque::new(PROVIDER, MODEL, stale)),
            };
            assert!(validated_own(&call, MODEL, "function_call").is_none());
        }
        let minimal = json!({"type":"function_call","call_id":"c","name":"n","arguments":""});
        assert!(valid_function_opaque(&minimal));
    }

    #[test]
    fn opaque_type_must_match_and_refusal_is_valid_assistant_content() {
        assert!(validated_own(&item("message", reasoning()), MODEL, "message").is_none());
        let raw = json!({"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"No."}]});
        assert_eq!(
            validated_own(&item("message", raw.clone()), MODEL, "message"),
            Some(&raw)
        );
    }
}
