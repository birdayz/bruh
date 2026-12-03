//! Streams recorded clips through a real engine, as a microphone would, and
//! writes what the human would have seen. Driven by `evals/speech/run.py`.
//!
//! eval <manifest.json> <out.jsonl> [--speed X] [--tuning JSON] [--server URL] [--prompt TEXT]
//!
//! Every transcription goes to the speech server (default whisper-server on
//! 127.0.0.1:8178); its key, if any, in SPEECH_KEY.
//!
//! The manifest is a JSON list of {"id", "wav"}; wavs are 16 kHz mono 16-bit.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bruh_speech::{Engine, Event, RATE, Recognizer, Settings, Tuning};
use serde::Deserialize;
use serde_json::json;

/// A recognizer, with every call it makes written down for the clip's record.
struct Logged(Box<dyn Recognizer>, Arc<Mutex<Vec<serde_json::Value>>>);

impl Recognizer for Logged {
    fn detect(&mut self, audio: &[f32], candidates: &[String]) -> Result<Option<String>> {
        let found = self.0.detect(audio, candidates)?;
        self.1
            .lock()
            .unwrap()
            .push(json!({"detect": found, "audio_ms": audio.len() / 16}));
        Ok(found)
    }
    fn transcribe_auto(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
        candidates: &[String],
        prompt: &str,
        careful: bool,
    ) -> Result<(Vec<bruh_speech::Segment>, Option<String>)> {
        let t = Instant::now();
        let (segments, detected) = self
            .0
            .transcribe_auto(audio, language, candidates, prompt, careful)?;
        self.1.lock().unwrap().push(json!({
            "audio_ms": audio.len() / 16,
            "language": detected,
            "prompt": prompt,
            "careful": careful,
            "ms": t.elapsed().as_millis() as u64,
            "text": segments.iter().map(|s| s.text.as_str()).collect::<String>(),
        }));
        Ok((segments, detected))
    }
    fn transcribe(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
        prompt: &str,
        careful: bool,
    ) -> Result<Vec<bruh_speech::Segment>> {
        let t = Instant::now();
        let segments = self.0.transcribe(audio, language, prompt, careful)?;
        self.1.lock().unwrap().push(json!({
            "audio_ms": audio.len() / 16,
            "language": language,
            "prompt": prompt,
            "careful": careful,
            "ms": t.elapsed().as_millis() as u64,
            "text": segments.iter().map(|s| s.text.as_str()).collect::<String>(),
        }));
        Ok(segments)
    }
}

#[derive(Deserialize)]
struct Clip {
    id: String,
    wav: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TuningOverride {
    step_ms: Option<u32>,
    pause_ms: Option<u32>,
    max_window_ms: Option<u32>,
    lead_ms: Option<u32>,
    min_speech_ms: Option<u32>,
    lock_language_ms: Option<u32>,
}

fn read(path: &str) -> Result<Vec<i16>> {
    let mut reader = hound::WavReader::open(path).with_context(|| path.to_string())?;
    let spec = reader.spec();
    anyhow::ensure!(
        spec.sample_rate == RATE as u32 && spec.channels == 1 && spec.bits_per_sample == 16,
        "{path}: need 16 kHz mono 16-bit"
    );
    Ok(reader.samples::<i16>().collect::<Result<_, _>>()?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let manifest: Vec<Clip> = serde_json::from_slice(&std::fs::read(&args[1])?)?;
    let out = &args[2];
    let mut speed = 1.0f64;
    let server = |url: String| bruh_speech::Server {
        url,
        model: "whisper-1".into(),
        api_key: std::env::var("SPEECH_KEY").ok(),
        key_source: None,
    };
    let mut settings = Settings {
        server: Some(server(
            "http://127.0.0.1:8178/v1/audio/transcriptions".into(),
        )),
        ..Settings::default()
    };
    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "--speed" => speed = args[i + 1].parse()?,
            "--prompt" => settings.prompt = args[i + 1].clone(),
            "--server" => settings.server = Some(server(args[i + 1].clone())),
            "--tuning" => {
                let o: TuningOverride = serde_json::from_str(&args[i + 1])?;
                let d = Tuning::default();
                settings.tuning = Tuning {
                    step_ms: o.step_ms.unwrap_or(d.step_ms),
                    pause_ms: o.pause_ms.unwrap_or(d.pause_ms),
                    max_window_ms: o.max_window_ms.unwrap_or(d.max_window_ms),
                    lead_ms: o.lead_ms.unwrap_or(d.lead_ms),
                    min_speech_ms: o.min_speech_ms.unwrap_or(d.min_speech_ms),
                    lock_language_ms: o.lock_language_ms.unwrap_or(d.lock_language_ms),
                };
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
        i += 2;
    }
    eprintln!("tuning {:?}", settings.tuning);
    let fixed = settings.clone();
    let log = Arc::new(Mutex::new(vec![]));
    let record = log.clone();
    let engine = Engine::with_loader(
        Arc::new(move || fixed.clone()),
        Box::new(move |settings| {
            let inner: Box<dyn Recognizer> = Box::new(bruh_speech::Remote::new(
                settings.server.clone().expect("a server"),
            )?);
            Ok(Box::new(Logged(inner, record.clone())) as Box<dyn Recognizer>)
        }),
    );
    // The comparison: one careful pass over the whole clip, on the same server.
    let mut offline = bruh_speech::Remote::new(settings.server.clone().expect("a server"))?;
    let mut lines = vec![];

    // Load and warm the engine's model the way a first dictation would.
    {
        let mut d = engine.dictate();
        d.push(&vec![0; RATE]);
        d.finish();
        while d.next().await.is_some() {}
    }

    for clip in &manifest {
        let pcm = read(&clip.wav)?;
        log.lock().unwrap().clear();
        let chunk = RATE / 10;
        let tick = Duration::from_secs_f64(0.1 / speed);
        let mut dictation = engine.dictate();
        let start = Instant::now();
        let mut timeline = vec![];
        let mut chunks = pcm.chunks(chunk);
        let mut interval = tokio::time::interval(tick);
        let mut finished_at = None;
        let mut fed = 0usize;
        let (done_ms, final_text, error) = loop {
            tokio::select! {
                _ = interval.tick(), if finished_at.is_none() => match chunks.next() {
                    Some(c) => {
                        dictation.push(c);
                        fed += c.len();
                    }
                    None => {
                        dictation.finish();
                        finished_at = Some(start.elapsed());
                    }
                },
                event = dictation.next() => {
                    let t = start.elapsed().as_secs_f64() * 1000.0 * speed;
                    match event {
                        Some(Event::Text(text)) => timeline.push(json!({
                            "t_ms": t,
                            "audio_ms": fed as f64 * 1000.0 / RATE as f64,
                            "committed": text.committed,
                            "tentative": text.tentative,
                        })),
                        Some(Event::Done(text)) => break (t, text, None),
                        Some(Event::Failed(e)) => break (t, String::new(), Some(e)),
                        None => break (t, String::new(), Some("closed".to_string())),
                    }
                }
            }
        };
        let audio: Vec<f32> = pcm.iter().map(|s| *s as f32 / 32768.0).collect();
        let t = Instant::now();
        let (segments, language) =
            offline.transcribe_auto(&audio, None, &settings.languages, &settings.prompt, true)?;
        let offline_ms = t.elapsed().as_secs_f64() * 1000.0;
        let offline_text = bruh_speech::stream::words(&segments).join(" ");
        let finish_ms = finished_at.map(|d| d.as_secs_f64() * 1000.0 * speed);
        eprintln!("{:<28} {}", clip.id, final_text);
        lines.push(
            json!({
                "id": clip.id,
                "duration_ms": pcm.len() as f64 * 1000.0 / RATE as f64,
                "finish_ms": finish_ms,
                "done_ms": done_ms,
                "final": final_text,
                "error": error,
                "timeline": timeline,
                "offline": offline_text,
                "offline_language": language,
                "offline_ms": offline_ms,
                "passes": std::mem::take(&mut *log.lock().unwrap()),
            })
            .to_string(),
        );
    }
    std::fs::write(out, lines.join("\n") + "\n")?;
    Ok(())
}
