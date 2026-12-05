use super::*;
use bruh_core::provider::ProviderLogin;
use futures_util::future::BoxFuture;
use tokio::sync::oneshot;

struct Login;

impl ProviderLogin for Login {
    fn supports(&self, id: &ProviderId) -> bool {
        *id == ProviderId::default_instance("mock")
    }

    fn notice(&self, _: &ProviderId) -> Option<String> {
        Some("Provider guidance".into())
    }

    fn login(
        &self,
        _: &ProviderId,
        url: oneshot::Sender<String>,
        manual: oneshot::Receiver<String>,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        Box::pin(async move {
            url.send("https://identity.example/authorize?state=private".into())
                .unwrap();
            anyhow::ensure!(manual.await? == "callback-code", "bad code");
            Ok(())
        })
    }
}

fn request(origin: &str, cookie: Option<&str>, provider: Value) -> http::Request<Body> {
    let message = json!({"provider": provider}).to_string();
    let mut framed = vec![0u8];
    framed.extend((message.len() as u32).to_be_bytes());
    framed.extend(message.as_bytes());
    let mut builder = http::Request::builder()
        .method("POST")
        .uri("/rpc/bruh.web.v1.BruhService/StartProviderLogin")
        .header("host", "127.0.0.1:7777")
        .header("origin", origin)
        .header("content-type", "application/connect+json");
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    builder.body(Body::from(framed)).unwrap()
}

async fn next_message(body: &mut Body, buffer: &mut Vec<u8>) -> (u8, Value) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if buffer.len() >= 5 {
                let size = u32::from_be_bytes(buffer[1..5].try_into().unwrap()) as usize;
                if buffer.len() >= 5 + size {
                    let flags = buffer[0];
                    let message = serde_json::from_slice(&buffer[5..5 + size]).unwrap();
                    buffer.drain(..5 + size);
                    return (flags, message);
                }
            }
            let data = body.frame().await.unwrap().unwrap().into_data().unwrap();
            buffer.extend_from_slice(&data);
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn web_login_requires_same_origin_and_exposes_only_its_own_stream() {
    let (_dir, server, factory) = fixture();
    *factory.login.lock().unwrap() = Some(Arc::new(Login));
    let providers = http(&server, "ListProviders", json!({})).await.unwrap();
    assert_eq!(providers["providers"][0]["interactiveLogin"], true);
    assert_eq!(
        providers["providers"][0]["loginNotice"],
        "Provider guidance"
    );
    let cookie = format!("bruh-session={TOKEN}");
    let provider = json!({"type": "mock", "name": "default"});
    let origin = "http://127.0.0.1:7777";
    for (origin, cookie, status) in [
        ("https://elsewhere.example", Some(cookie.as_str()), 403),
        (origin, None, 401),
    ] {
        let response = server
            .router()
            .oneshot(request(origin, cookie, provider.clone()))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
    }
    let response = server
        .router()
        .oneshot(request(
            origin,
            Some(&cookie),
            json!({"type": "mock", "name": "unknown"}),
        ))
        .await
        .unwrap();
    let (_, error) = next_message(&mut response.into_body(), &mut vec![]).await;
    assert_eq!(error["error"]["code"], "not_found");

    let response = server
        .router()
        .oneshot(request(origin, Some(&cookie), provider.clone()))
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let mut body = response.into_body();
    let mut buffer = vec![];
    let (_, started) = next_message(&mut body, &mut buffer).await;
    assert_eq!(
        started["authorization"]["url"],
        "https://identity.example/authorize?state=private"
    );
    let handle = started["authorization"]["inputHandle"].as_str().unwrap();
    drop(body);
    let input = |handle: &str| json!({"inputHandle": handle, "value": "callback-code"});
    assert_eq!(
        http(&server, "SubmitProviderLogin", input(handle))
            .await
            .unwrap_err(),
        "not_found"
    );

    let response = server
        .router()
        .oneshot(request(origin, Some(&cookie), provider))
        .await
        .unwrap();
    let mut body = response.into_body();
    let mut buffer = vec![];
    let (_, started) = next_message(&mut body, &mut buffer).await;
    let current = started["authorization"]["inputHandle"].as_str().unwrap();
    assert_ne!(handle, current);
    assert_eq!(
        http(&server, "SubmitProviderLogin", input(handle))
            .await
            .unwrap_err(),
        "not_found"
    );
    assert!(
        http(&server, "SubmitProviderLogin", input(current))
            .await
            .is_ok()
    );
    let (flags, completed) = next_message(&mut body, &mut buffer).await;
    assert_eq!(flags, 0);
    assert_eq!(completed, json!({"completed": {}}));
    assert_eq!(factory.builds.load(Ordering::SeqCst), 0);
}
