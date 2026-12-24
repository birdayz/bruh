//! Dictation over a WebSocket (`docs/specs/speech.md`): PCM from the
//! browser's microphone in, the dictation's text out.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{FromRequest, Multipart, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use tokio::sync::OwnedSemaphorePermit;

use crate::Server;
use crate::proto::bruh::web::v1 as pb;
use futures_util::StreamExt;
use pb::__buffa::oneof::{dictate_request::Input as Up, dictate_response::Event as Down};

/// An attached terminal's dictation (`Dictate` RPC): its audio into this
/// host's engine, the dictation's events back. The request stream ending
/// without `finish` cancels, as a closed WebSocket does.
pub(crate) fn relay(
    server: Arc<crate::Server>,
    engine: Arc<bruh_speech::Engine>,
    mut requests: connectrpc::InboundStream<pb::DictateRequest>,
    slot: OwnedSemaphorePermit,
) -> connectrpc::ServiceStream<pb::DictateResponse> {
    let dictation = engine.dictate();
    let feeder = dictation.feeder();
    let mut log = Log::default();
    log.client.push("attached terminal".into());
    // Counted by the reader, read for the log line: (first audio in ms + 1, samples).
    let heard = Arc::new((
        std::sync::atomic::AtomicU64::new(0),
        std::sync::atomic::AtomicU64::new(0),
    ));
    log.heard = Some(heard.clone());
    let opened = log.opened;
    let reader = tokio::spawn(async move {
        use std::sync::atomic::Ordering::Relaxed;
        let mut finished = false;
        while let Some(Ok(message)) = requests.next().await {
            match message.to_owned_message().input {
                Some(Up::Audio(bytes)) if bytes.len() % 2 == 0 && !finished => {
                    let _ = heard.0.compare_exchange(
                        0,
                        opened.elapsed().as_millis() as u64 + 1,
                        Relaxed,
                        Relaxed,
                    );
                    heard.1.fetch_add(bytes.len() as u64 / 2, Relaxed);
                    feeder.push_le_bytes(&bytes);
                }
                Some(Up::Finish(true)) => {
                    finished = true;
                    feeder.finish();
                }
                _ => {}
            }
        }
        finished
    });
    let state = (dictation, Some(reader), slot, log, false, server);
    Box::pin(futures_util::stream::unfold(
        state,
        |(mut dictation, mut reader, slot, mut log, ended, server)| async move {
            if ended {
                return None;
            }
            loop {
                tokio::select! {
                    // The terminal hung up without finishing: cancelled.
                    finished = async { reader.as_mut().expect("guarded").await }, if reader.is_some() => {
                        reader = None;
                        if !finished.unwrap_or(false) {
                            server.speech_log(log.line("cancelled by the terminal"));
                            return None;
                        }
                        log.stopped = Some(log.opened.elapsed());
                    }
                    event = dictation.next() => {
                        let (event, last) = match event {
                            Some(bruh_speech::Event::Text(text)) => {
                                if !text.committed.is_empty() || !text.tentative.is_empty() {
                                    log.text.get_or_insert_with(|| log.opened.elapsed());
                                }
                                (Down::Text(Box::new(pb::DictationText { committed: text.committed, tentative: text.tentative, ..Default::default() })), false)
                            }
                            Some(bruh_speech::Event::Done(text)) => (Down::Done(text), true),
                            Some(bruh_speech::Event::Failed(message)) => {
                                log.failed = Some(message.clone());
                                (Down::Error(message), true)
                            }
                            None => (Down::Error("dictation stopped".into()), true),
                        };
                        if last {
                            server.speech_log(log.line(if log.failed.is_some() { "failed" } else { "done" }));
                        }
                        let response = pb::DictateResponse { event: Some(event), ..Default::default() };
                        return Some((Ok(response), (dictation, reader, slot, log, last, server)));
                    }
                }
            }
        },
    ))
}

/// `POST /v1/audio/transcriptions` in OpenAI's shape, so a bruh elsewhere
/// (`speech.server`), or any client of that API, can use this host's GPU.
/// Fields: `file` (16 kHz 16-bit PCM WAV), `language`, `prompt`,
/// `response_format` (`json`, `verbose_json`, `text`), `temperature_inc`
/// (`0`: no fallback, as live passes ask), and bruh's own `languages`
/// (detect among these, comma-separated). `model` is accepted and ignored.
pub(crate) async fn transcriptions(
    State(server): State<Arc<Server>>,
    request: axum::extract::Request,
) -> Response {
    let headers = request.headers();
    let Some(engine) = server.speech.get().cloned() else {
        // Refusals read the upload first, as `protect` does (see `crate::drain`).
        crate::drain(request.into_body()).await;
        return (
            StatusCode::NOT_FOUND,
            "Speech recognition is not available on this server",
        )
            .into_response();
    };
    let settings = engine.settings();
    // This host passes the request on to its own speech server. Bruh hosts
    // configured to forward to each other would do so forever: count hops.
    let hops = headers
        .get(bruh_speech::remote::HOPS_HEADER)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.parse::<u32>().ok())
        .unwrap_or(0)
        + 1;
    if hops > bruh_speech::MAX_HOPS {
        crate::drain(request.into_body()).await;
        return (
            StatusCode::LOOP_DETECTED,
            "Speech requests are going round between bruh hosts: check speech.server on each",
        )
            .into_response();
    }
    let mut form = match Multipart::from_request(request, &()).await {
        Ok(form) => form,
        Err(rejection) => return rejection.into_response(),
    };
    let (mut audio, mut language, mut languages, mut prompt, mut format, mut careful) =
        (None, None, None, String::new(), "json".to_string(), true);
    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        };
        let name = field.name().unwrap_or_default().to_string();
        if name == "file" {
            match field.bytes().await {
                Ok(bytes) => audio = Some(bytes),
                Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
            }
            continue;
        }
        let Ok(value) = field.text().await else {
            return (StatusCode::BAD_REQUEST, format!("{name} is not text")).into_response();
        };
        match name.as_str() {
            "language" if !value.trim().is_empty() => language = Some(value.trim().to_lowercase()),
            "languages" => {
                languages = Some(
                    value
                        .split(',')
                        .map(|l| l.trim().to_lowercase())
                        .filter(|l| !l.is_empty())
                        .collect::<Vec<_>>(),
                )
            }
            "prompt" => prompt = value,
            "response_format" => format = value,
            "temperature_inc" => careful = value.trim().parse::<f32>().map_or(true, |v| v > 0.0),
            _ => {}
        }
    }
    let Some(bytes) = audio else {
        return (StatusCode::BAD_REQUEST, "file is missing").into_response();
    };
    let samples = match bruh_speech::wav::decode(&bytes) {
        Ok(samples) => samples,
        Err(error) => return (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(),
    };
    let duration = samples.len() as f64 / bruh_speech::RATE as f64;
    let candidates = languages.unwrap_or(settings.languages);
    let transcript = match engine
        .transcribe(samples, language, candidates, prompt, careful, hops)
        .await
    {
        Ok(transcript) => transcript,
        Err(error) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")).into_response();
        }
    };
    let text = transcript
        .segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<String>()
        .trim()
        .to_string();
    let seconds = |samples: usize| samples as f64 / bruh_speech::RATE as f64;
    match format.as_str() {
        "text" => text.into_response(),
        "verbose_json" => axum::Json(json!({
            "task": "transcribe",
            "language": transcript.language,
            "duration": duration,
            "text": text,
            "segments": transcript.segments.iter().enumerate().map(|(id, s)| json!({
                "id": id, "start": seconds(s.start), "end": seconds(s.end), "text": s.text,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        _ => axum::Json(json!({"text": text})).into_response(),
    }
}

/// Dictations at once, across every browser.
pub(crate) const SLOTS: usize = 4;
/// One frame of audio: a browser sends about 100 ms, 3.2 kB.
pub(crate) const MAX_FRAME: usize = 256 * 1024;
/// A socket outlives its dictation's own limit by this at most.
const GRACE: Duration = Duration::from_secs(60);

pub(crate) async fn serve(
    mut socket: WebSocket,
    engine: Arc<bruh_speech::Engine>,
    _slot: OwnedSemaphorePermit,
) {
    let deadline = tokio::time::sleep(bruh_speech::MAX_DURATION + GRACE);
    tokio::pin!(deadline);
    let mut dictation = engine.dictate();
    let feeder = dictation.feeder();
    let mut stopped = false;
    // One line per dictation in the server's log, so a dictation that did not
    // work on someone's phone can be told apart: no audio, or no text.
    let mut log = Log::default();
    let end = 'run: loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Binary(bytes))) if !stopped && bytes.len() % 2 == 0 => {
                    log.audio.get_or_insert_with(|| log.opened.elapsed());
                    log.samples += bytes.len() / 2;
                    log.level(&bytes);
                    feeder.push_le_bytes(&bytes);
                }
                Some(Ok(Message::Text(text))) if text.trim() == "stop" => {
                    log.stopped = Some(log.opened.elapsed());
                    stopped = true;
                    feeder.finish();
                }
                // Enough for the whole no-audio ladder (docs/specs/speech.md).
                Some(Ok(Message::Text(text))) if text.starts_with('{') && log.client.len() < 16 => {
                    log.client.push(format!("+{}ms {}", log.opened.elapsed().as_millis(), text.chars().take(600).collect::<String>()));
                }
                // Closed or broken: cancelled, no final pass.
                Some(Ok(Message::Close(_)) | Err(_)) | None => break 'run "closed by the browser",
                Some(Ok(_)) => {}
            },
            event = dictation.next() => {
                if matches!(&event, Some(bruh_speech::Event::Text(t)) if !t.committed.is_empty() || !t.tentative.is_empty()) {
                    log.text.get_or_insert_with(|| log.opened.elapsed());
                }
                let failed = match &event {
                    Some(bruh_speech::Event::Failed(message)) => Some(message.clone()),
                    _ => None,
                };
                let (reply, last) = match event {
                    Some(bruh_speech::Event::Text(text)) => (
                        json!({"type": "text", "committed": text.committed, "tentative": text.tentative}),
                        false,
                    ),
                    Some(bruh_speech::Event::Done(text)) => (json!({"type": "done", "text": text}), true),
                    Some(bruh_speech::Event::Failed(message)) => {
                        (json!({"type": "error", "message": message}), true)
                    }
                    None => (json!({"type": "error", "message": "dictation stopped"}), true),
                };
                if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
                    break 'run "the browser went away";
                }
                if last {
                    let _ = socket.send(Message::Close(None)).await;
                    if let Some(message) = failed {
                        log.failed = Some(message);
                        break 'run "failed";
                    }
                    break 'run "done";
                }
            }
            _ = &mut deadline => break 'run "too long",
        }
    };
    eprintln!("speech: {}", log.line(end));
}

struct Log {
    opened: std::time::Instant,
    audio: Option<Duration>,
    samples: usize,
    text: Option<Duration>,
    stopped: Option<Duration>,
    client: Vec<String>,
    failed: Option<String>,
    /// Audio counted on another task: first audio (ms + 1, 0 for none) and samples.
    heard: Option<Arc<(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64)>>,
    /// The loudest sample, and per 100 ms block the RMS level in dBFS: how
    /// loud what arrived was, for telling a silent microphone from bad recognition.
    peak: i32,
    blocks: Vec<f32>,
    block: (f64, usize),
}

impl Default for Log {
    fn default() -> Self {
        Self {
            opened: std::time::Instant::now(),
            audio: None,
            samples: 0,
            text: None,
            stopped: None,
            client: vec![],
            failed: None,
            heard: None,
            peak: 0,
            blocks: vec![],
            block: (0.0, 0),
        }
    }
}

impl Log {
    /// Account for 16-bit little-endian PCM that arrived.
    fn level(&mut self, bytes: &[u8]) {
        for pair in bytes.as_chunks::<2>().0 {
            let sample = i16::from_le_bytes(*pair) as i32;
            self.peak = self.peak.max(sample.abs());
            let value = sample as f64 / 32768.0;
            self.block.0 += value * value;
            self.block.1 += 1;
            if self.block.1 == 1600 {
                let rms = (self.block.0 / 1600.0).sqrt().max(1e-9);
                self.blocks.push(20.0 * rms.log10() as f32);
                self.block = (0.0, 0);
            }
        }
    }

    fn levels(&self) -> String {
        if self.blocks.is_empty() {
            return String::new();
        }
        let mut sorted = self.blocks.clone();
        sorted.sort_by(f32::total_cmp);
        let at = |q: f32| sorted[((sorted.len() - 1) as f32 * q) as usize];
        let peak = 20.0 * ((self.peak.max(1) as f32) / 32768.0).log10();
        format!(
            ", level peak {peak:.0} dBFS, RMS per 100 ms min {:.0} / median {:.0} / max {:.0} dBFS, above -50 dBFS {} of {} blocks",
            sorted[0],
            at(0.5),
            sorted[sorted.len() - 1],
            sorted.iter().filter(|b| **b > -50.0).count(),
            sorted.len()
        )
    }

    fn line(&self, end: &str) -> String {
        let (audio, samples) = match &self.heard {
            Some(heard) => {
                use std::sync::atomic::Ordering::Relaxed;
                let first = heard.0.load(Relaxed);
                (
                    (first > 0).then(|| Duration::from_millis(first - 1)),
                    heard.1.load(Relaxed) as usize,
                )
            }
            None => (self.audio, self.samples),
        };
        let at = |d: Option<Duration>| {
            d.map_or("never".to_string(), |d| format!("+{}ms", d.as_millis()))
        };
        format!(
            "dictation {end} after {}ms: first audio {}, {}ms of audio{}, first text {}, stop {}{}; client: {}",
            self.opened.elapsed().as_millis(),
            at(audio),
            samples / 16,
            self.levels(),
            at(self.text),
            at(self.stopped),
            self.failed
                .as_deref()
                .map(|f| format!(", error: {f}"))
                .unwrap_or_default(),
            if self.client.is_empty() {
                "nothing".into()
            } else {
                self.client.join(" | ")
            },
        )
    }
}
