use super::*;
use std::sync::{Arc, Mutex};

struct Templates {
    base: Vec<u8>,
    saved: Mutex<Option<Vec<u8>>>,
    calls: Mutex<Vec<&'static str>>,
    collision: bool,
    corrupt: bool,
}
#[async_trait::async_trait]
impl rpc::Rpc for Templates {
    async fn call(&self, method: &'static str, payload: Vec<u8>) -> Result<Vec<u8>> {
        self.calls.lock().unwrap().push(method);
        match method {
            "GetActorTemplate" => {
                let request = RefRequest::decode(payload.as_slice())?.object.unwrap();
                if request.name == "dev" {
                    return Ok(self.base.clone());
                }
                self.saved
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| tonic::Status::not_found("fixture").into())
            }
            "CreateActorTemplate" => {
                let body = RawEnvelope::decode(payload.as_slice())?.body;
                let mut meta = Shape::decode(body.as_slice())?.metadata.unwrap();
                assert!(meta.uid.is_empty());
                assert_eq!(meta.version, 0);
                assert!(meta.name.starts_with("bruh-9f86d081884c-size-"));
                meta.uid = "sized-uid".into();
                meta.version = 1;
                let mut created = strip(&body, &[1])?;
                append_message(&mut created, 1, meta);
                if self.corrupt {
                    created.extend([0xfa, 0x01, 0x00]);
                }
                *self.saved.lock().unwrap() = Some(created.clone());
                if self.collision {
                    return Err(tonic::Status::already_exists("fixture").into());
                }
                Ok(created)
            }
            _ => panic!("unexpected RPC {method}"),
        }
    }
}
fn fixture(collision: bool, corrupt: bool) -> (Substrate, Arc<Templates>) {
    let mut base = crate::tests::golden("sizing_template");
    // Future top-level fields survive; nested container bytes are opaque too.
    base.extend([0xf2, 0x01, 0x03, b'x', b'y', b'z']);
    let rpc = Arc::new(Templates {
        base,
        saved: Mutex::new(None),
        calls: Mutex::new(Vec::new()),
        collision,
        corrupt,
    });
    let config = serde_json::from_value(serde_json::json!({
        "api_url":"https://api.example.test", "gateway_url":"https://actors.example.test",
        "atespace":"bruh", "template":"dev", "api_token_file":"/private/api",
        "sandbox_token_file":"/private/exec"
    }))
    .unwrap();
    let mut p = Substrate::new("test".into(), config).unwrap();
    p.rpc = rpc.clone();
    (p, rpc)
}

#[tokio::test]
async fn derives_and_reuses_a_template_preserving_untouched_wire_fields() {
    let (p, f) = fixture(false, false);
    let selected = p
        .clone()
        .with_resources(Some(1000), Some(1024 * 1024 * 1024))
        .await
        .unwrap();
    let retry = p
        .with_resources(Some(1000), Some(1024 * 1024 * 1024))
        .await
        .unwrap();
    assert_eq!(selected.config, retry.config);
    let saved = f.saved.lock().unwrap().clone().unwrap();
    assert_eq!(
        strip(&saved, &[1, 7, 8]).unwrap(),
        strip(&f.base, &[1, 7, 8]).unwrap()
    );
    let shape = Shape::decode(saved.as_slice()).unwrap();
    assert_eq!(
        shape.resources.unwrap().limits,
        vec![
            Limits {
                name: "cpu".into(),
                quantity: "1000m".into()
            },
            Limits {
                name: "memory".into(),
                quantity: "1073741824".into()
            },
        ]
    );
    assert_eq!(
        f.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|m| **m == "CreateActorTemplate")
            .count(),
        1
    );
    // A retained creation spec never nests size templates or re-resolves defaults.
    let before = f.calls.lock().unwrap().len();
    selected.with_resources(Some(1000), None).await.unwrap();
    assert_eq!(f.calls.lock().unwrap().len(), before);
}

#[tokio::test]
async fn omitted_limit_preserves_the_base_and_collision_is_identity_checked() {
    let (p, f) = fixture(true, false);
    p.with_resources(Some(1000), None).await.unwrap();
    let saved = f.saved.lock().unwrap().clone().unwrap();
    let limits = Shape::decode(saved.as_slice())
        .unwrap()
        .resources
        .unwrap()
        .limits;
    assert!(
        limits
            .iter()
            .any(|l| l.name == "memory" && l.quantity == "2Gi")
    );
    assert_eq!(f.calls.lock().unwrap().last(), Some(&"GetActorTemplate"));
    let (p, _) = fixture(false, true);
    assert!(
        p.with_resources(Some(1000), None)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("refusing to adopt")
    );
}

#[tokio::test]
async fn bad_limits_and_memory_snapshot_resize_do_not_create_templates() {
    for (cpu, memory) in [
        (Some(0), None),
        (Some(1_000_000), None),
        (None, Some(0)),
        (Some(500), None),
        (None, Some(1025)),
    ] {
        let (p, f) = fixture(false, false);
        assert!(p.with_resources(cpu, memory).await.is_err());
        assert!(!f.calls.lock().unwrap().contains(&"CreateActorTemplate"));
    }
    let (p, f) = fixture(false, false);
    let id = format!("substrate:bruh:{}base:abcdef", p.prefix);
    assert!(
        p.with_snapshot(Some(id))
            .unwrap()
            .with_resources(Some(1000), None)
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("cannot resize")
    );
    assert!(!f.calls.lock().unwrap().contains(&"CreateActorTemplate"));
}

#[test]
fn wire_copy_rejects_truncated_fields_and_preserves_unknown_values() {
    assert!(strip(&[0x1a, 0x08, b'a'], &[]).is_err());
    let bytes = [0x10, 0x01, 0x0a, 0x01, b'x', 0x1a, 0x02, b'y', b'z'];
    assert_eq!(
        strip(&bytes, &[1]).unwrap(),
        [0x10, 0x01, 0x1a, 0x02, b'y', b'z']
    );
}
