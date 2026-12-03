//! The Watch stream's HTTP compression: negotiated, flushed per frame, and
//! decoding to exactly what an uncompressed stream carries.
use super::*;
use crate::compress::{Coding, negotiate};
use axum::http::{HeaderMap, header};
use std::io::Write;

/// A streaming decoder fed chunk by chunk, as a browser's fetch would be.
enum Decoder {
    Br(Box<brotli::DecompressorWriter<Vec<u8>>>),
    Zstd(zstd::stream::write::Decoder<'static, Vec<u8>>),
    Gzip(Box<flate2::write::GzDecoder<Vec<u8>>>),
}

impl Decoder {
    fn new(coding: &str) -> Self {
        match coding {
            "br" => Decoder::Br(Box::new(brotli::DecompressorWriter::new(Vec::new(), 4096))),
            "zstd" => Decoder::Zstd(zstd::stream::write::Decoder::new(Vec::new()).unwrap()),
            "gzip" => Decoder::Gzip(Box::new(flate2::write::GzDecoder::new(Vec::new()))),
            other => panic!("{other}"),
        }
    }
    /// Everything decoded so far.
    fn feed(&mut self, data: &[u8]) -> &[u8] {
        match self {
            Decoder::Br(d) => {
                d.write_all(data).unwrap();
                d.flush().unwrap();
                d.get_ref()
            }
            Decoder::Zstd(d) => {
                d.write_all(data).unwrap();
                d.flush().unwrap();
                d.get_ref()
            }
            Decoder::Gzip(d) => {
                d.write_all(data).unwrap();
                d.flush().unwrap();
                d.get_ref()
            }
        }
    }
}

fn watch_request(id: &str, accept: Option<&str>) -> Request<Body> {
    let mut req = request("POST", &format!("{SERVICE}/Watch"));
    req.headers_mut()
        .insert("content-type", "application/connect+json".parse().unwrap());
    if let Some(accept) = accept {
        req.headers_mut()
            .insert("accept-encoding", accept.parse().unwrap());
    }
    let message = json!({"conversationId": id}).to_string().into_bytes();
    let mut framed = vec![0u8];
    framed.extend((message.len() as u32).to_be_bytes());
    framed.extend(message);
    *req.body_mut() = Body::from(framed);
    req
}

/// The first complete Connect envelope in `bytes`, if there is one.
fn first_envelope(bytes: &[u8]) -> Option<Value> {
    let len = u32::from_be_bytes(bytes.get(1..5)?.try_into().unwrap()) as usize;
    serde_json::from_slice(bytes.get(5..5 + len)?).ok()
}

/// The open stream's first message, decoded from only the bytes sent so far.
async fn snapshot(server: &Arc<Server>, id: &str, accept: Option<&str>) -> (Value, Response) {
    let response = call(server, watch_request(id, accept)).await;
    assert!(response.status().is_success(), "{}", response.status());
    let coding = response
        .headers()
        .get(header::CONTENT_ENCODING)
        .map(|v| v.to_str().unwrap().to_string());
    let mut decoder = coding.as_deref().map(Decoder::new);
    let (parts, mut body) = response.into_parts();
    let mut raw = Vec::new();
    loop {
        // The stream never ends while the conversation is open: everything
        // needed must already have been flushed.
        let frame = tokio::time::timeout(Duration::from_secs(10), body.frame())
            .await
            .expect("the snapshot was not flushed")
            .expect("stream ended")
            .unwrap();
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let plain = match &mut decoder {
            Some(decoder) => decoder.feed(&data).to_vec(),
            None => {
                raw.extend_from_slice(&data);
                raw.clone()
            }
        };
        if let Some(value) = first_envelope(&plain) {
            return (value, Response::from_parts(parts, body));
        }
    }
}

#[tokio::test]
async fn the_watch_stream_is_compressed_as_accepted_and_flushed_per_frame() {
    let (_dir, server, _) = fixture(json!([]));
    let id = create(&server).await;
    let (plain, response) = snapshot(&server, &id, None).await;
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(plain["snapshot"]["conversationId"], id);
    drop(response);
    for (accept, expected) in [
        ("br", "br"),
        ("zstd", "zstd"),
        ("gzip", "gzip"),
        ("gzip, deflate, br, zstd", "br"),
        ("br;q=0, zstd, gzip", "zstd"),
    ] {
        let (value, response) = snapshot(&server, &id, Some(accept)).await;
        let headers = response.headers();
        assert_eq!(headers[header::CONTENT_ENCODING], expected, "{accept}");
        assert!(headers.get(header::CONTENT_LENGTH).is_none());
        assert!(
            headers
                .get_all(header::VARY)
                .iter()
                .any(|v| v.to_str().unwrap().eq_ignore_ascii_case("accept-encoding"))
        );
        assert_eq!(value, plain, "{accept}");
    }
    let (_, response) = snapshot(&server, &id, Some("identity")).await;
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
}

/// A stream that ends (here with an error) decodes, tail included, to the same
/// bytes as the uncompressed stream.
#[tokio::test]
async fn a_finished_stream_decodes_to_the_uncompressed_frames() {
    let (_dir, server, _) = fixture(json!([]));
    // Immediate validation is deterministic: a cold missing-session lookup
    // may emit heartbeats before failing, depending on blocking I/O timing.
    let invalid = "../invalid".to_string();
    let collect = |accept: Option<&'static str>| {
        let server = server.clone();
        let invalid = invalid.clone();
        async move {
            let response = call(&server, watch_request(&invalid, accept)).await;
            let coding = response
                .headers()
                .get(header::CONTENT_ENCODING)
                .map(|v| v.to_str().unwrap().to_string());
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (coding, bytes)
        }
    };
    let (none, plain) = collect(None).await;
    assert_eq!(none, None);
    assert!(!plain.is_empty());
    for coding in ["br", "zstd", "gzip"] {
        let (got, compressed) = collect(Some(coding)).await;
        assert_eq!(got.as_deref(), Some(coding));
        let mut decoder = Decoder::new(coding);
        decoder.feed(&compressed);
        let decoded = match decoder {
            Decoder::Br(d) => d.into_inner().unwrap(),
            Decoder::Zstd(d) => d.into_inner(),
            Decoder::Gzip(d) => d.finish().unwrap(),
        };
        assert_eq!(decoded, plain, "{coding}");
    }
}

#[tokio::test]
async fn unary_responses_are_left_to_connect() {
    let (_dir, server, _) = fixture(json!([]));
    let mut req = request("POST", &format!("{SERVICE}/CreateConversation"));
    req.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    req.headers_mut()
        .insert("accept-encoding", "br, zstd".parse().unwrap());
    *req.body_mut() = Body::from("{}");
    let response = call(&server, req).await;
    assert!(response.status().is_success());
    // Connect offers gzip only; it is not asked for, so the body is plain JSON.
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
    assert!(body(response).await["id"].is_string());
}

#[test]
fn accept_encoding_prefers_brotli_then_zstd_then_gzip() {
    let pick = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, value.parse().unwrap());
        negotiate(&headers)
    };
    assert_eq!(negotiate(&HeaderMap::new()), None);
    assert_eq!(pick("gzip, deflate, br, zstd"), Some(Coding::Br));
    assert_eq!(pick("gzip, zstd"), Some(Coding::Zstd));
    assert_eq!(pick("gzip;q=0.5"), Some(Coding::Gzip));
    assert_eq!(pick("br;q=0, gzip"), Some(Coding::Gzip));
    assert_eq!(pick("BR ; Q=0.0, Zstd;q=0.1"), Some(Coding::Zstd));
    assert_eq!(pick("identity"), None);
    assert_eq!(pick("deflate"), None);
    assert_eq!(pick("*"), Some(Coding::Br));
    assert_eq!(pick("br;q=0, *"), Some(Coding::Zstd));
    assert_eq!(pick("*;q=0, gzip"), Some(Coding::Gzip));
    assert_eq!(pick("gzip;q=0"), None);
}

/// The largest embedded script, whatever the build named it.
fn largest_script() -> &'static include_dir::File<'static> {
    fn files<'a>(dir: &'a include_dir::Dir<'a>, out: &mut Vec<&'a include_dir::File<'a>>) {
        out.extend(dir.files());
        for sub in dir.dirs() {
            files(sub, out);
        }
    }
    let mut all = Vec::new();
    files(&crate::ASSETS, &mut all);
    all.into_iter()
        .filter(|f| f.path().extension().is_some_and(|e| e == "js"))
        .max_by_key(|f| f.contents().len())
        .expect("the UI build has scripts")
}

async fn asset(
    server: &Arc<Server>,
    path: &str,
    accept: Option<&str>,
) -> (Option<String>, Vec<u8>) {
    let mut req = request("GET", path);
    if let Some(accept) = accept {
        req.headers_mut()
            .insert("accept-encoding", accept.parse().unwrap());
    }
    let response = call(server, req).await;
    assert!(response.status().is_success(), "{}", response.status());
    let coding = response
        .headers()
        .get(header::CONTENT_ENCODING)
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (coding, bytes.to_vec())
}

#[tokio::test]
async fn embedded_scripts_are_compressed_once_and_decode_to_the_file() {
    let (_dir, server, _) = fixture(json!([]));
    let file = largest_script();
    let path = format!("/{}", file.path().display());
    let (none, plain) = asset(&server, &path, None).await;
    assert_eq!(none, None);
    assert_eq!(plain, file.contents());
    for (accept, expected) in [("gzip, deflate, br, zstd", "br"), ("gzip, deflate", "gzip")] {
        let (coding, first) = asset(&server, &path, Some(accept)).await;
        assert_eq!(coding.as_deref(), Some(expected), "{accept}");
        assert!(
            first.len() < plain.len() / 2,
            "{expected}: {} of {}",
            first.len(),
            plain.len()
        );
        let mut decoder = Decoder::new(expected);
        decoder.feed(&first);
        let decoded = match decoder {
            Decoder::Br(d) => d.into_inner().unwrap(),
            Decoder::Gzip(d) => d.finish().unwrap(),
            Decoder::Zstd(_) => unreachable!(),
        };
        assert_eq!(decoded, plain, "{expected}");
        // The second request is served from the copy made by the first.
        let (_, again) = asset(&server, &path, Some(accept)).await;
        assert_eq!(again, first);
    }
}
