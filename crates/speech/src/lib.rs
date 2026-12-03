//! Dictation: speech into the prompt (`docs/specs/speech.md`).
//!
//! A frontend facility. Core hears nothing; the terminal and the browser each
//! capture 16 kHz mono PCM, feed a [`Dictation`] and put its text where the
//! caret was. Recognition is always a speech server's: whisper.cpp's
//! `whisper-server`, another bruh, or any server speaking OpenAI's
//! `/v1/audio/transcriptions` (`remote.rs`). Nothing here runs a model.

pub mod remote;
pub mod stream;
mod vad;
pub mod wav;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc as sync_mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

pub use remote::Remote;
pub use stream::{Kind, Pass, RATE, Segment, Stream, Text, Transcript, Tuning};

/// The longest dictation; audio after it ends the dictation.
pub const MAX_DURATION: Duration = Duration::from_secs(600);

/// How often a request may have been passed on between bruh hosts before it
/// is refused: a loop of hosts forwarding to each other ends here.
pub const MAX_HOPS: u32 = 3;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Candidate languages, as Whisper's codes; empty is any.
    pub languages: Vec<String>,
    /// Vocabulary put before every pass's context.
    pub prompt: String,
    /// The PipeWire source a terminal records from; empty is the default.
    pub source: String,
    pub tuning: Tuning,
    /// Where speech is recognised. Without one there is no dictation.
    pub server: Option<Server>,
    /// Bruh hosts this request already passed through (`MAX_HOPS`).
    pub hops: u32,
}

/// A server speaking OpenAI's `/v1/audio/transcriptions` (`remote.rs`).
#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    pub url: String,
    pub model: String,
    pub api_key: Option<String>,
    /// Where the key comes from, for status: never the key itself.
    pub key_source: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            languages: vec!["de".into(), "en".into()],
            prompt: String::new(),
            source: String::new(),
            tuning: Tuning::default(),
            server: None,
            hops: 0,
        }
    }
}

/// What dictation says when no server is configured.
pub const NOT_CONFIGURED: &str = "dictation has no speech server: set speech.server.url in ~/.bruh/config.yaml (see the bruh-speech skill)";

/// `path` with a leading `~/` in the home directory.
pub fn expand(path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home().join(rest),
        Err(_) => path.to_path_buf(),
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// What turns audio into words: [`Remote`] in the product; tests script one.
pub trait Recognizer: Send {
    /// The most likely of `candidates` (any, when empty) for `audio`.
    fn detect(&mut self, audio: &[f32], candidates: &[String]) -> Result<Option<String>>;
    /// Transcribe `audio` in `language` after the context `prompt`.
    /// `careful` passes decide final text and may take longer.
    fn transcribe(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
        prompt: &str,
        careful: bool,
    ) -> Result<Vec<Segment>>;
    /// Transcribe in `language`, or in the likeliest of `candidates` when
    /// none is given, and say which language that was.
    fn transcribe_auto(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
        candidates: &[String],
        prompt: &str,
        careful: bool,
    ) -> Result<(Vec<Segment>, Option<String>)> {
        let language = match language {
            Some(language) => Some(language.to_string()),
            None => self.detect(audio, candidates)?,
        };
        let segments = self.transcribe(audio, language.as_deref(), prompt, careful)?;
        Ok((segments, language))
    }
    /// How many bruh hosts the next requests already passed through.
    fn set_hops(&mut self, _hops: u32) {}
}

/// Builds the recognizer for some settings. Called on the engine's thread.
pub type Loader = Box<dyn Fn(&Settings) -> Result<Box<dyn Recognizer>> + Send>;

/// The settings a dictation starts with.
pub type SettingsSource = Arc<dyn Fn() -> Settings + Send + Sync>;

struct Job {
    settings: Arc<Settings>,
    work: Work,
}

enum Work {
    Pass(Pass, oneshot::Sender<Result<Transcript>>),
    Once(Once, oneshot::Sender<Result<Transcript>>),
}

struct Once {
    audio: Vec<f32>,
    language: Option<String>,
    candidates: Vec<String>,
    prompt: String,
    careful: bool,
}

/// How dictation has gone in this process, for status.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Recent {
    pub dictations: u64,
    pub failures: u64,
    /// Seconds since the Unix epoch.
    pub last_success_at: Option<u64>,
    pub last_failure_at: Option<u64>,
    pub last_error: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One live check of the configured server: a short silent clip, transcribed.
#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub ok: bool,
    pub ms: u64,
    pub error: Option<String>,
}

/// What `speech.status` reports: configuration, a live check, recent outcomes.
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub configured: bool,
    pub server_url: Option<String>,
    pub server_model: Option<String>,
    /// Where the Bearer key comes from, and whether it was found.
    pub key: Option<String>,
    pub languages: Vec<String>,
    pub prompt: String,
    pub check: Option<Check>,
    pub recent: Recent,
}

/// One per process: the recognizer, and the one thread that talks to it.
pub struct Engine {
    jobs: sync_mpsc::Sender<Job>,
    settings: SettingsSource,
    recent: Arc<Mutex<Recent>>,
}

impl Engine {
    /// The configured speech server.
    pub fn new(settings: SettingsSource) -> Self {
        Self::with_loader(
            settings,
            Box::new(|settings| match &settings.server {
                Some(server) => Ok(Box::new(Remote::new(server.clone())?) as Box<dyn Recognizer>),
                None => Err(anyhow!(NOT_CONFIGURED)),
            }),
        )
    }

    pub fn with_loader(settings: SettingsSource, loader: Loader) -> Self {
        let (jobs, rx) = sync_mpsc::channel();
        std::thread::Builder::new()
            .name("speech".into())
            .spawn(move || work(rx, loader))
            .expect("spawn the speech thread");
        Self {
            jobs,
            settings,
            recent: Arc::default(),
        }
    }

    pub fn settings(&self) -> Settings {
        (self.settings)()
    }

    /// One transcription of a whole clip, for a server endpoint: the language
    /// as given or detected among `candidates`. `hops`: bruh hosts the
    /// request already passed through.
    pub async fn transcribe(
        &self,
        audio: Vec<f32>,
        language: Option<String>,
        candidates: Vec<String>,
        prompt: String,
        careful: bool,
        hops: u32,
    ) -> Result<Transcript> {
        let (reply, rx) = oneshot::channel();
        self.jobs
            .send(Job {
                settings: Arc::new(Settings {
                    hops,
                    ..self.settings()
                }),
                work: Work::Once(
                    Once {
                        audio,
                        language,
                        candidates,
                        prompt,
                        careful,
                    },
                    reply,
                ),
            })
            .map_err(|_| anyhow!("speech recognition has stopped"))?;
        rx.await
            .map_err(|_| anyhow!("speech recognition has stopped"))?
    }

    /// Configuration, recent outcomes and, when `check`, a live request.
    pub async fn status(&self, check: bool) -> Status {
        let settings = self.settings();
        let server = settings.server.clone();
        let check = match (check, &server) {
            (true, Some(_)) => {
                let started = Instant::now();
                let result = self
                    .transcribe(
                        vec![0.0; RATE * 11 / 10],
                        Some("en".into()),
                        vec![],
                        String::new(),
                        false,
                        0,
                    )
                    .await;
                Some(Check {
                    ok: result.is_ok(),
                    ms: started.elapsed().as_millis() as u64,
                    error: result.err().map(|e| format!("{e:#}")),
                })
            }
            _ => None,
        };
        Status {
            configured: server.is_some(),
            server_url: server.as_ref().map(|s| s.url.clone()),
            server_model: server.as_ref().map(|s| s.model.clone()),
            key: server.as_ref().map(|s| match (&s.key_source, &s.api_key) {
                (Some(source), Some(_)) => format!("{source} (found)"),
                (Some(source), None) => format!("{source} (MISSING: requests go without a key)"),
                (None, _) => "none configured (fine for whisper-server on localhost)".into(),
            }),
            languages: settings.languages,
            prompt: settings.prompt,
            check,
            recent: self.recent.lock().unwrap().clone(),
        }
    }

    /// Start listening. Needs a Tokio runtime.
    pub fn dictate(&self) -> Dictation {
        let settings = Arc::new(self.settings());
        let (input, input_rx) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::unbounded_channel();
        tokio::spawn(run(
            self.jobs.clone(),
            settings,
            input_rx,
            events_tx,
            self.recent.clone(),
        ));
        Dictation {
            input: Feeder(input),
            events,
        }
    }
}

/// What a [`Feeder`] sends: audio, or the end of it.
pub enum Input {
    Audio(Vec<f32>),
    Finish,
}

/// What a dictation reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Text(Text),
    /// The final text; nothing follows.
    Done(String),
    Failed(String),
}

/// One dictation. Dropping it cancels: no final pass, no more events.
pub struct Dictation {
    input: Feeder,
    events: mpsc::UnboundedReceiver<Event>,
}

/// Where audio goes in, for whatever task reads the microphone. A dictation
/// whose handle is gone ignores it.
#[derive(Clone)]
pub struct Feeder(mpsc::UnboundedSender<Input>);

impl Feeder {
    /// 16 kHz mono signed 16-bit samples.
    pub fn push(&self, pcm: &[i16]) {
        let audio = pcm.iter().map(|s| *s as f32 / 32768.0).collect();
        let _ = self.0.send(Input::Audio(audio));
    }

    /// 16 kHz mono signed 16-bit little-endian bytes, an even number of them.
    pub fn push_le_bytes(&self, bytes: &[u8]) {
        let audio = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
            .collect();
        let _ = self.0.send(Input::Audio(audio));
    }

    /// Stop listening; the final text follows.
    pub fn finish(&self) {
        let _ = self.0.send(Input::Finish);
    }
}

/// The far end of a [`Dictation`] made with [`Dictation::channel`]: where its
/// audio arrives and its events go. A dictation recognised somewhere else
/// (an attached terminal's daemon) is driven through this.
pub struct Far {
    pub input: mpsc::UnboundedReceiver<Input>,
    pub events: mpsc::UnboundedSender<Event>,
}

/// Something that dictates: this process's [`Engine`], or a daemon that
/// recognises for an attached terminal. Frontends hold this, not the engine.
pub trait Dictate: Send + Sync {
    /// Start listening. Needs a Tokio runtime.
    fn dictate(&self) -> Dictation;
    /// The PipeWire source a terminal records from; empty is the default.
    fn source(&self) -> String;
}

impl Dictate for Engine {
    fn dictate(&self) -> Dictation {
        Engine::dictate(self)
    }
    fn source(&self) -> String {
        self.settings().source
    }
}

impl Dictation {
    /// A dictation whose recognition is driven by whoever holds [`Far`].
    pub fn channel() -> (Self, Far) {
        let (input, input_rx) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::unbounded_channel();
        (
            Self {
                input: Feeder(input),
                events,
            },
            Far {
                input: input_rx,
                events: events_tx,
            },
        )
    }

    pub fn feeder(&self) -> Feeder {
        self.input.clone()
    }

    pub fn push(&self, pcm: &[i16]) {
        self.input.push(pcm);
    }

    pub fn finish(&self) {
        self.input.finish();
    }

    pub async fn next(&mut self) -> Option<Event> {
        self.events.recv().await
    }
}

async fn run(
    jobs: sync_mpsc::Sender<Job>,
    settings: Arc<Settings>,
    mut input: mpsc::UnboundedReceiver<Input>,
    events: mpsc::UnboundedSender<Event>,
    recent: Arc<Mutex<Recent>>,
) {
    let succeeded = |recent: &Mutex<Recent>| {
        let mut recent = recent.lock().unwrap();
        recent.dictations += 1;
        recent.last_success_at = Some(now());
    };
    let failed = |recent: &Mutex<Recent>, error: &str| {
        let mut recent = recent.lock().unwrap();
        recent.dictations += 1;
        recent.failures += 1;
        recent.last_failure_at = Some(now());
        recent.last_error = Some(error.to_string());
    };
    if settings.server.is_none() {
        failed(&recent, NOT_CONFIGURED);
        let _ = events.send(Event::Failed(NOT_CONFIGURED.into()));
        return;
    }
    let mut stream = Stream::new(settings.tuning.clone());
    let mut heard = 0usize;
    let limit = MAX_DURATION.as_secs() as usize * RATE;
    let mut in_flight: Option<oneshot::Receiver<Result<Transcript>>> = None;
    let mut open = true;
    loop {
        if in_flight.is_none()
            && let Some(pass) = stream.next_pass()
        {
            let (reply, rx) = oneshot::channel();
            if jobs
                .send(Job {
                    settings: settings.clone(),
                    work: Work::Pass(pass, reply),
                })
                .is_err()
            {
                let _ = events.send(Event::Failed("speech recognition has stopped".into()));
                return;
            }
            in_flight = Some(rx);
        }
        if in_flight.is_none() && stream.is_done() {
            succeeded(&recent);
            let _ = events.send(Event::Done(stream.text().committed));
            return;
        }
        tokio::select! {
            message = input.recv(), if open => match message {
                Some(Input::Audio(audio)) => {
                    let room = limit.saturating_sub(heard);
                    heard += audio.len().min(room);
                    stream.push(&audio[..audio.len().min(room)]);
                    if heard >= limit {
                        stream.finish();
                        open = false;
                    }
                }
                Some(Input::Finish) => {
                    stream.finish();
                    open = false;
                }
                // Every sender gone without a finish: cancelled.
                None => return,
            },
            result = async { in_flight.as_mut().expect("guarded").await }, if in_flight.is_some() => {
                in_flight = None;
                match result.unwrap_or_else(|_| Err(anyhow!("speech recognition has stopped"))) {
                    Ok(transcript) => {
                        let text = stream.accept(transcript);
                        if !stream.is_done() && events.send(Event::Text(text)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        stream.abandon();
                        let error = format!("{error:#}");
                        failed(&recent, &error);
                        let _ = events.send(Event::Failed(error));
                        return;
                    }
                }
            }
            // Cancelled while finishing: the handle is gone.
            _ = events.closed() => return,
        }
    }
}

fn work(jobs: sync_mpsc::Receiver<Job>, loader: Loader) {
    let mut loaded: Option<(Option<Server>, Box<dyn Recognizer>)> = None;
    while let Ok(job) = jobs.recv() {
        let settings = job.settings;
        let reply = match &job.work {
            Work::Pass(_, reply) | Work::Once(_, reply) => reply,
        };
        if reply.is_closed() {
            continue;
        }
        if loaded
            .as_ref()
            .is_none_or(|(server, _)| *server != settings.server)
        {
            loaded = None;
            match loader(&settings) {
                Ok(recognizer) => loaded = Some((settings.server.clone(), recognizer)),
                Err(error) => {
                    let (Work::Pass(_, reply) | Work::Once(_, reply)) = job.work;
                    let _ = reply.send(Err(error));
                    continue;
                }
            }
        }
        let (_, recognizer) = loaded.as_mut().expect("loaded above");
        recognizer.set_hops(settings.hops);
        match job.work {
            Work::Pass(pass, reply) => {
                let _ = reply.send(transcribe(recognizer.as_mut(), &settings, &pass));
            }
            Work::Once(once, reply) => {
                let result = recognizer
                    .transcribe_auto(
                        &once.audio,
                        once.language.as_deref(),
                        &once.candidates,
                        &once.prompt,
                        once.careful,
                    )
                    .map(|(segments, language)| Transcript { segments, language });
                let _ = reply.send(result);
            }
        }
    }
}

fn transcribe(
    recognizer: &mut dyn Recognizer,
    settings: &Settings,
    pass: &Pass,
) -> Result<Transcript> {
    let prompt = match (settings.prompt.trim(), pass.prompt.as_str()) {
        ("", context) => context.to_string(),
        (vocabulary, "") => vocabulary.to_string(),
        (vocabulary, context) => format!("{vocabulary} {context}"),
    };
    // Detection, when the phrase's language is not fixed yet, comes with the
    // transcription and is restricted to the configured candidates.
    let (segments, language) = recognizer.transcribe_auto(
        &pass.audio,
        pass.language.as_deref(),
        &settings.languages,
        &prompt,
        pass.is_final(),
    )?;
    Ok(Transcript { segments, language })
}

#[cfg(test)]
mod tests;
