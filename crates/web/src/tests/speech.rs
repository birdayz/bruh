//! Dictation over `/api/speech` (docs/specs/speech.md): the socket's checks
//! and its protocol, against a scripted recognizer on a real listener.

use super::*;
use crate::proto::bruh::web::v1 as pb;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

/// Hears "Hallo Welt." in anything.
struct Hears;

impl bruh_speech::Recognizer for Hears {
    fn detect(&mut self, _: &[f32], _: &[String]) -> Result<Option<String>> {
        Ok(Some("de".into()))
    }
    fn transcribe(
        &mut self,
        audio: &[f32],
        _: Option<&str>,
        _: &str,
        _: bool,
    ) -> Result<Vec<bruh_speech::Segment>> {
        Ok(vec![bruh_speech::Segment {
            start: 0,
            end: audio.len(),
            text: " Hallo Welt.".into(),
        }])
    }
}

async fn serving(speech: bool) -> (tempfile::TempDir, std::net::SocketAddr, CancellationToken) {
    let (dir, server, _) = fixture(json!([]));
    if speech {
        server.set_speech(Arc::new(hears()));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let token = stop.clone();
    tokio::spawn(async move {
        let _ = server
            .serve(listener, async move { token.cancelled().await })
            .await;
    });
    (dir, address, stop)
}

fn upgrade(
    address: std::net::SocketAddr,
    cookie: bool,
    origin: &str,
) -> tungstenite::handshake::client::Request {
    let mut request = format!("ws://{address}/api/speech")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    // The fixture's listen address is what the host check allows.
    headers.insert("host", "127.0.0.1:7777".parse().unwrap());
    headers.insert("origin", origin.parse().unwrap());
    if cookie {
        headers.insert("cookie", format!("bruh-session={TOKEN}").parse().unwrap());
    }
    request
}

fn refused(result: Result<impl Sized, tungstenite::Error>) -> u16 {
    match result {
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        Err(other) => panic!("not an HTTP refusal: {other}"),
        Ok(_) => panic!("the socket was opened"),
    }
}

/// A server on a port of its own, so a real HTTP client's Host matches it.
async fn listening(
    engine: Option<bruh_speech::Engine>,
) -> (tempfile::TempDir, String, CancellationToken) {
    let (dir, _, _, factory) = fixture_with_browser_factory(json!([]), false, None, None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let options = Options::new(
        address,
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let server = Server::new(factory, store, options);
    if let Some(engine) = engine {
        server.set_speech(Arc::new(engine));
    }
    let stop = CancellationToken::new();
    let token = stop.clone();
    tokio::spawn(async move {
        let _ = server
            .serve(listener, async move { token.cancelled().await })
            .await;
    });
    (
        dir,
        format!("http://{address}/v1/audio/transcriptions"),
        stop,
    )
}

fn hears() -> bruh_speech::Engine {
    bruh_speech::Engine::with_loader(
        // A server is configured; this recognizer stands in for it.
        Arc::new(|| bruh_speech::Settings {
            server: Some(remote(
                "http://speech.invalid/v1/audio/transcriptions",
                "unused",
            )),
            ..bruh_speech::Settings::default()
        }),
        Box::new(|_| Ok(Box::new(Hears) as Box<dyn bruh_speech::Recognizer>)),
    )
}

fn remote(url: &str, key: &str) -> bruh_speech::Server {
    bruh_speech::Server {
        url: url.into(),
        model: "whisper-1".into(),
        api_key: Some(key.into()),
        key_source: None,
    }
}

/// The client bruh uses for `speech.server`, on a blocking thread as the engine runs it.
async fn ask(server: bruh_speech::Server) -> Result<(Vec<bruh_speech::Segment>, Option<String>)> {
    tokio::task::spawn_blocking(move || {
        use bruh_speech::Recognizer;
        bruh_speech::Remote::new(server)?.transcribe_auto(
            &[0.2; 16_000],
            None,
            &["de".into(), "en".into()],
            "",
            true,
        )
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn the_transcription_api_answers_bruhs_own_client_with_a_bearer_key_only() {
    let (_dir, url, stop) = listening(Some(hears())).await;
    let (segments, language) = ask(remote(&url, TOKEN)).await.unwrap();
    assert_eq!(language.as_deref(), Some("de"));
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].text, " Hallo Welt.");
    assert_eq!(segments[0].end, 16_000);
    let refused = format!("{:#}", ask(remote(&url, "wrong")).await.unwrap_err());
    // Not merely "401": the URL's port may contain that.
    assert!(refused.contains("answered 401"), "{refused}");
    stop.cancel();
}

#[tokio::test]
async fn a_dictation_can_run_on_another_bruh() {
    let (_dir, url, stop) = listening(Some(hears())).await;
    let settings = bruh_speech::Settings {
        server: Some(remote(&url, TOKEN)),
        ..bruh_speech::Settings::default()
    };
    let engine = bruh_speech::Engine::new(Arc::new(move || settings.clone()));
    let mut dictation = engine.dictate();
    let tone: Vec<i16> = (0..16_000)
        .map(|i| ((i as f32 * 0.05).sin() * 9000.0) as i16)
        .collect();
    dictation.push(&tone);
    dictation.finish();
    let done = loop {
        match tokio::time::timeout(Duration::from_secs(20), dictation.next())
            .await
            .unwrap()
        {
            Some(bruh_speech::Event::Done(text)) => break text,
            Some(bruh_speech::Event::Failed(error)) => panic!("{error}"),
            Some(_) => {}
            None => panic!("ended without text"),
        }
    };
    assert_eq!(done, "Hallo Welt.");
    stop.cancel();
}

#[tokio::test]
async fn a_host_forwards_to_its_own_server_and_a_loop_of_hosts_ends() {
    // Behind: a bruh that recognises. In front: a bruh forwarding to it.
    let (_behind, behind, stop_behind) = listening(Some(hears())).await;
    let forwarding = bruh_speech::Settings {
        server: Some(remote(&behind, TOKEN)),
        ..bruh_speech::Settings::default()
    };
    let engine = bruh_speech::Engine::new(Arc::new(move || forwarding.clone()));
    let (_front, front, stop_front) = listening(Some(engine)).await;
    let (segments, _) = ask(remote(&front, TOKEN)).await.unwrap();
    assert_eq!(segments[0].text, " Hallo Welt.");

    // A request that already went round too many hosts is refused.
    let looped = tokio::task::spawn_blocking(move || {
        reqwest::blocking::Client::new()
            .post(&front)
            .bearer_auth(TOKEN)
            .header(
                bruh_speech::remote::HOPS_HEADER,
                bruh_speech::MAX_HOPS.to_string(),
            )
            .multipart(
                reqwest::blocking::multipart::Form::new().part(
                    "file",
                    reqwest::blocking::multipart::Part::bytes(bruh_speech::wav::encode(
                        &[0.0; 16_000],
                    ))
                    .file_name("a.wav"),
                ),
            )
            .send()
            .unwrap()
            .status()
    })
    .await
    .unwrap();
    assert_eq!(looped.as_u16(), 508);
    stop_behind.cancel();
    stop_front.cancel();
}

/// The daemon on a real Unix socket, as an attached terminal reaches it.
async fn daemon(
    engine: Option<bruh_speech::Engine>,
) -> (tempfile::TempDir, crate::socket::Channel, CancellationToken) {
    let (dir, server, _) = fixture(json!([]));
    if let Some(engine) = engine {
        server.set_speech(Arc::new(engine));
    }
    let path = dir.path().join("daemon.sock");
    let listener = crate::socket::bind(&path).unwrap();
    let stop = CancellationToken::new();
    let token = stop.clone();
    tokio::spawn(async move {
        let _ = server
            .serve_all(None, Some(listener), async move { token.cancelled().await })
            .await;
    });
    (dir, crate::socket::Channel::unix(path), stop)
}

fn tone_bytes(ms: usize) -> Vec<u8> {
    (0..ms * 16)
        .flat_map(|i| (((i as f32 * 0.05).sin() * 9000.0) as i16).to_le_bytes())
        .collect()
}

#[tokio::test]
async fn an_attached_terminal_dictates_through_the_daemons_engine() {
    use pb::__buffa::oneof::{dictate_request::Input as Up, dictate_response::Event as Down};
    let (_dir, channel, stop) = daemon(Some(hears())).await;
    let (mut send, mut recv) = channel.client().dictate().await.unwrap().into_split();
    for _ in 0..10 {
        send.send(pb::DictateRequest {
            input: Some(Up::Audio(tone_bytes(100))),
            ..Default::default()
        })
        .await
        .unwrap();
    }
    send.send(pb::DictateRequest {
        input: Some(Up::Finish(true)),
        ..Default::default()
    })
    .await
    .unwrap();
    send.close_send();
    let mut events = vec![];
    while let Some(message) = tokio::time::timeout(
        Duration::from_secs(10),
        recv.message::<pb::DictateResponse>(),
    )
    .await
    .expect("an answer in time")
    .unwrap()
    {
        events.push(message.to_owned_message().event.expect("an event"));
    }
    match events.last() {
        Some(Down::Done(text)) => assert_eq!(text, "Hallo Welt."),
        other => panic!("{other:?} in {events:?}"),
    }
    assert!(
        events[..events.len() - 1]
            .iter()
            .all(|e| matches!(e, Down::Text(_))),
        "{events:?}"
    );
    stop.cancel();
}

#[tokio::test]
async fn a_daemon_without_speech_says_so_to_the_terminal() {
    let (_dir, channel, stop) = daemon(None).await;
    let (mut send, mut recv) = channel.client().dictate().await.unwrap().into_split();
    send.close_send();
    let error = recv.message::<pb::DictateResponse>().await.unwrap_err();
    assert_eq!(
        error.code,
        connectrpc::ErrorCode::Unimplemented,
        "{error:?}"
    );
    stop.cancel();
}

#[tokio::test]
async fn the_socket_needs_a_session_the_same_origin_and_an_engine() {
    let (_dir, address, stop) = serving(true).await;
    let origin = "http://127.0.0.1:7777";
    let anonymous = tokio_tungstenite::connect_async(upgrade(address, false, origin)).await;
    assert_eq!(refused(anonymous), 401);
    let elsewhere =
        tokio_tungstenite::connect_async(upgrade(address, true, "https://evil.example")).await;
    assert_eq!(refused(elsewhere), 403);
    stop.cancel();

    let (_dir, address, stop) = serving(false).await;
    let deaf = tokio_tungstenite::connect_async(upgrade(address, true, origin)).await;
    assert_eq!(refused(deaf), 404);
    stop.cancel();
}

#[tokio::test]
async fn pcm_in_text_out_then_done_on_stop() {
    let (_dir, address, stop) = serving(true).await;
    let (mut socket, _) =
        tokio_tungstenite::connect_async(upgrade(address, true, "http://127.0.0.1:7777"))
            .await
            .unwrap();
    // A second of loud tone, 100 ms at a time, as a browser sends it.
    for chunk in 0..10 {
        let bytes: Vec<u8> = (0..1600)
            .flat_map(|i| {
                let t = (chunk * 1600 + i) as f32;
                (((t * 0.05).sin() * 9000.0) as i16).to_le_bytes()
            })
            .collect();
        socket.send(Message::Binary(bytes.into())).await.unwrap();
    }
    socket.send(Message::Text("stop".into())).await.unwrap();
    let mut seen = vec![];
    while let Some(message) = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("an answer in time")
    {
        match message.unwrap() {
            Message::Text(text) => seen.push(serde_json::from_str::<Value>(&text).unwrap()),
            Message::Close(_) => break,
            _ => {}
        }
    }
    let done = seen.last().expect("a reply");
    assert_eq!(done["type"], "done", "{seen:?}");
    assert_eq!(done["text"], "Hallo Welt.");
    assert!(
        seen[..seen.len() - 1].iter().all(|m| m["type"] == "text"),
        "{seen:?}"
    );
    stop.cancel();
}
