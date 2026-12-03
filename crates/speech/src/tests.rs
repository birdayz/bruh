use super::*;
use std::sync::Mutex;

/// Hears "wort" for every 100 ms of audio, slowly enough to queue.
struct Counting(Arc<Mutex<Vec<Option<String>>>>);

impl Recognizer for Counting {
    fn detect(&mut self, _: &[f32], candidates: &[String]) -> Result<Option<String>> {
        Ok(candidates.first().cloned())
    }
    fn transcribe(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
        _: &str,
        _: bool,
    ) -> Result<Vec<Segment>> {
        self.0.lock().unwrap().push(language.map(str::to_string));
        std::thread::sleep(Duration::from_millis(5));
        let words = vec!["wort"; audio.len() / (RATE / 10)];
        Ok(vec![Segment {
            start: 0,
            end: audio.len(),
            text: words.join(" "),
        }])
    }
}

/// Settings with a server, as a scripted recognizer stands in for it.
fn served() -> Settings {
    Settings {
        server: Some(Server {
            url: "http://speech.invalid/v1/audio/transcriptions".into(),
            model: "whisper-1".into(),
            api_key: None,
            key_source: None,
        }),
        ..Settings::default()
    }
}

fn engine(loader: Loader) -> Engine {
    Engine::with_loader(Arc::new(served), loader)
}

fn speech(ms: usize) -> Vec<i16> {
    (0..ms * RATE / 1000)
        .map(|i| ((i as f32 * 0.05).sin() * 10_000.0) as i16)
        .collect()
}

#[tokio::test]
async fn a_dictation_streams_text_then_finishes() {
    let languages = Arc::new(Mutex::new(vec![]));
    let seen = languages.clone();
    let engine = engine(Box::new(move |_| {
        Ok(Box::new(Counting(seen.clone())) as Box<dyn Recognizer>)
    }));
    let mut dictation = engine.dictate();
    for _ in 0..20 {
        dictation.push(&speech(100));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    dictation.finish();
    let mut texts = vec![];
    let done = loop {
        match dictation.next().await.expect("an event") {
            Event::Text(text) => texts.push(text),
            Event::Done(text) => break text,
            Event::Failed(error) => panic!("{error}"),
        }
    };
    assert!(!texts.is_empty());
    assert_eq!(done.split_whitespace().count(), 20);
    assert!(dictation.next().await.is_none());
    // Detected once enough was heard, then fixed.
    assert!(
        languages
            .lock()
            .unwrap()
            .iter()
            .all(|l| l.as_deref() == Some("de"))
    );
}

/// Each call: the language it was given, and whether "de" was a candidate.
type Calls = Arc<Mutex<Vec<(Option<String>, bool)>>>;

/// Detects only through `transcribe_auto`, as a speech server does.
struct Server2(Calls);

impl Recognizer for Server2 {
    fn detect(&mut self, _: &[f32], _: &[String]) -> Result<Option<String>> {
        Ok(None)
    }
    fn transcribe(&mut self, _: &[f32], _: Option<&str>, _: &str, _: bool) -> Result<Vec<Segment>> {
        unreachable!("a server transcribes and detects in one request")
    }
    fn transcribe_auto(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
        candidates: &[String],
        _: &str,
        _: bool,
    ) -> Result<(Vec<Segment>, Option<String>)> {
        self.0.lock().unwrap().push((
            language.map(str::to_string),
            candidates.contains(&"de".to_string()),
        ));
        let segments = vec![Segment {
            start: 0,
            end: audio.len(),
            text: " Hallo Welt wie geht es".into(),
        }];
        Ok((segments, Some(language.unwrap_or("de").to_string())))
    }
}

#[tokio::test]
async fn live_passes_detect_through_the_server_and_then_fix_the_language() {
    let calls = Arc::new(Mutex::new(vec![]));
    let seen = calls.clone();
    let engine = engine(Box::new(move |_| {
        Ok(Box::new(Server2(seen.clone())) as Box<dyn Recognizer>)
    }));
    let mut dictation = engine.dictate();
    for _ in 0..30 {
        dictation.push(&speech(100));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    dictation.finish();
    while dictation.next().await.is_some() {}
    let calls = calls.lock().unwrap();
    assert!(calls.iter().all(|(_, candidates)| *candidates), "{calls:?}");
    assert!(
        calls.first().unwrap().0.is_none(),
        "the first pass detects: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(language, _)| language.as_deref() == Some("de")),
        "later live passes are fixed to it: {calls:?}"
    );
}

#[tokio::test]
async fn without_a_server_a_dictation_says_how_to_configure_one() {
    let engine = Engine::new(Arc::new(Settings::default));
    let mut dictation = engine.dictate();
    dictation.push(&speech(1000));
    dictation.finish();
    match dictation.next().await {
        Some(Event::Failed(error)) => assert!(error.contains("speech.server"), "{error}"),
        other => panic!("{other:?}"),
    }
    let status = engine.status(true).await;
    assert!(!status.configured);
    assert!(status.check.is_none());
    assert_eq!(status.recent.failures, 1);
    assert!(status.recent.last_error.unwrap().contains("speech.server"));
}

#[tokio::test]
async fn status_checks_the_server_and_counts_dictations() {
    let engine = engine(Box::new(|_| {
        Ok(Box::new(Counting(Default::default())) as Box<dyn Recognizer>)
    }));
    let mut dictation = engine.dictate();
    dictation.push(&speech(1000));
    dictation.finish();
    while dictation.next().await.is_some() {}
    let status = engine.status(true).await;
    assert!(status.configured);
    assert!(status.check.as_ref().unwrap().ok, "{status:?}");
    assert_eq!((status.recent.dictations, status.recent.failures), (1, 0));
    assert!(status.key.unwrap().contains("none configured"));

    let failing = engine_failing();
    let status = failing.status(true).await;
    let check = status.check.unwrap();
    assert!(!check.ok && check.error.unwrap().contains("connection refused"));
}

fn engine_failing() -> Engine {
    struct Down;
    impl Recognizer for Down {
        fn detect(&mut self, _: &[f32], _: &[String]) -> Result<Option<String>> {
            Ok(None)
        }
        fn transcribe(
            &mut self,
            _: &[f32],
            _: Option<&str>,
            _: &str,
            _: bool,
        ) -> Result<Vec<Segment>> {
            Err(anyhow!("connection refused"))
        }
    }
    engine(Box::new(|_| Ok(Box::new(Down) as Box<dyn Recognizer>)))
}

#[tokio::test]
async fn silence_finishes_empty_without_loading_anything_slow() {
    let engine = engine(Box::new(|_| {
        Ok(Box::new(Counting(Default::default())) as Box<dyn Recognizer>)
    }));
    let mut dictation = engine.dictate();
    dictation.push(&vec![0; RATE * 3]);
    dictation.finish();
    assert_eq!(dictation.next().await, Some(Event::Done(String::new())));
}

#[test]
fn home_relative_paths() {
    let home = std::env::var("HOME").unwrap();
    assert_eq!(
        expand(Path::new("~/.bruh/speech-key")),
        PathBuf::from(home).join(".bruh/speech-key")
    );
    assert_eq!(expand(Path::new("/m/x.bin")), PathBuf::from("/m/x.bin"));
}
