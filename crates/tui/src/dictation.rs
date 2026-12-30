//! Dictation into the prompt (`docs/specs/speech.md`): the microphone of the
//! machine this terminal runs on, recorded by `pw-record`, recognised by the
//! process's [`bruh_speech::Engine`].

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use crate::input::Input;

/// An editor dictation writes into: the inline prompt, or another
/// frontend's composer.
pub trait Editor {
    fn text(&self) -> &str;
    /// Byte offset of the caret.
    fn cursor(&self) -> usize;
    /// Replace `range` with `text`, leaving the caret after it.
    fn replace_range(&mut self, range: std::ops::Range<usize>, text: &str);
}

impl Editor for Input {
    fn text(&self) -> &str {
        Input::text(self)
    }

    fn cursor(&self) -> usize {
        Input::cursor(self)
    }

    fn replace_range(&mut self, range: std::ops::Range<usize>, text: &str) {
        Input::replace_range(self, range, text)
    }
}

/// What the editor shows of a dictation, and where.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Splice {
    /// Byte offset in the editor where the dictated text starts.
    anchor: usize,
    /// Bytes of the editor now holding dictated text, separator included.
    len: usize,
    /// Bytes at the end of that range that are still tentative.
    tentative: usize,
    /// Put before the text, when the caret was right after a word.
    separator: bool,
}

impl Splice {
    pub fn at(input: &impl Editor) -> Self {
        let anchor = input.cursor();
        let before = &input.text()[..anchor];
        Self {
            anchor,
            len: 0,
            tentative: 0,
            separator: !before.is_empty() && !before.ends_with(char::is_whitespace),
        }
    }

    /// Replace what this dictation put in the editor with `committed` and
    /// `tentative`, leaving the caret after it.
    pub fn show(&mut self, input: &mut impl Editor, committed: &str, tentative: &str) {
        let mut text = String::new();
        for part in [committed, tentative] {
            if part.is_empty() {
                continue;
            }
            if !text.is_empty() || self.separator {
                text.push(' ');
            }
            text.push_str(part);
        }
        let range = self.anchor..self.anchor + self.len;
        input.replace_range(range, &text);
        self.len = text.len();
        self.tentative = if tentative.is_empty() {
            0
        } else {
            tentative.len()
        };
    }

    /// Take the dictated text back out.
    pub fn remove(&mut self, input: &mut impl Editor) {
        self.show(input, "", "");
    }

    /// Bytes of the editor to draw dim: the tentative tail.
    pub fn dim(&self) -> Option<std::ops::Range<usize>> {
        let end = self.anchor + self.len;
        (self.tentative > 0).then(|| end - self.tentative..end)
    }
}

/// What a running dictation reports to the terminal's loop.
pub enum News {
    Speech(bruh_speech::Event),
    /// The recorder failed before the human stopped it.
    Recorder(String),
}

pub struct Dictating {
    session: bruh_speech::Dictation,
    recorder: Option<Recorder>,
    pub splice: Splice,
    started: Instant,
    /// Stopped by the human; the final text is on its way.
    pub finishing: bool,
    /// Send the prompt once the final text is in.
    pub send: bool,
}

impl Dictating {
    /// Start listening on `source` (empty: PipeWire's default).
    pub fn start(engine: &dyn bruh_speech::Dictate, input: &impl Editor) -> Result<Self, String> {
        let session = engine.dictate();
        let source = engine.source();
        let recorder = Recorder::spawn(&source, session.feeder())?;
        Ok(Self::with(session, Some(recorder), input))
    }

    pub fn with(
        session: bruh_speech::Dictation,
        recorder: Option<Recorder>,
        input: &impl Editor,
    ) -> Self {
        Self {
            session,
            recorder,
            splice: Splice::at(input),
            started: Instant::now(),
            finishing: false,
            send: false,
        }
    }

    /// Stop listening; the final text follows as news.
    pub fn stop(&mut self) {
        if self.finishing {
            return;
        }
        self.finishing = true;
        match &mut self.recorder {
            // Its end of stream finishes the dictation, after the last audio.
            Some(recorder) => recorder.stop(),
            None => self.session.finish(),
        }
    }

    pub async fn next(&mut self) -> Option<News> {
        let failed = async {
            match &mut self.recorder {
                Some(recorder) => recorder.failed.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            event = self.session.next() => event.map(News::Speech),
            Some(error) = failed => Some(News::Recorder(error)),
        }
    }

    /// The command line while it runs.
    pub fn status(&self) -> String {
        if self.finishing {
            return "● transcribing…".into();
        }
        let secs = self.started.elapsed().as_secs();
        format!(
            "● listening {}:{:02} · Esc or Ctrl-Space stops · Enter stops and sends · Ctrl-C discards",
            secs / 60,
            secs % 60
        )
    }

    /// Until the next whole second, for the clock in [`Self::status`].
    pub fn tick(&self) -> Duration {
        Duration::from_millis(1000 - (self.started.elapsed().as_millis() % 1000) as u64)
    }
}

/// `pw-record` writing raw 16 kHz mono PCM to a pipe we read.
pub struct Recorder {
    child: tokio::process::Child,
    stopping: Arc<AtomicBool>,
    failed: mpsc::UnboundedReceiver<String>,
}

impl Recorder {
    fn spawn(source: &str, feeder: bruh_speech::Feeder) -> Result<Self, String> {
        if !cfg!(target_os = "linux") {
            return Err(
                "the terminal records with PipeWire, so dictation here is Linux-only \
                        for now; dictate in the browser UI instead \
                        (github.com/birdayz/bruh/issues/29)"
                    .to_string(),
            );
        }
        let mut command = tokio::process::Command::new("pw-record");
        command.args([
            "--rate",
            "16000",
            "--channels",
            "1",
            "--format",
            "s16",
            "--raw",
        ]);
        if !source.is_empty() {
            command.args(["--target", source]);
        }
        command
            .arg("-")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot record with pw-record: {e}"))?;
        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let stopping = Arc::new(AtomicBool::new(false));
        let (tx, failed) = mpsc::unbounded_channel();
        let stopped = stopping.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 3200];
            let mut odd: Option<u8> = None;
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut bytes = Vec::with_capacity(n + 1);
                        bytes.extend(odd.take());
                        bytes.extend_from_slice(&buf[..n]);
                        if bytes.len() % 2 == 1 {
                            odd = bytes.pop();
                        }
                        feeder.push_le_bytes(&bytes);
                    }
                }
            }
            if stopped.load(Ordering::SeqCst) {
                feeder.finish();
            } else {
                let mut message = String::new();
                let _ = stderr.read_to_string(&mut message).await;
                let message = message.trim();
                let _ = tx.send(if message.is_empty() {
                    "pw-record stopped recording".to_string()
                } else {
                    format!("pw-record: {message}")
                });
            }
        });
        Ok(Self {
            child,
            stopping,
            failed,
        })
    }

    fn stop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        // SIGTERM lets it hand over what it has; its end of stream follows.
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
            return;
        }
        let _ = self.child.start_kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(text: &str) -> Input {
        let mut input = Input::new();
        input.insert_str(text);
        input
    }

    #[test]
    fn dictated_text_replaces_itself_at_the_caret() {
        let mut input = input("fix this please");
        // The caret after "fix this".
        for _ in 0.." please".len() {
            input.left();
        }
        let mut splice = Splice::at(&input);
        splice.show(&mut input, "", "und");
        assert_eq!(input.text(), "fix this und please");
        splice.show(&mut input, "und dann", "den Test");
        assert_eq!(input.text(), "fix this und dann den Test please");
        assert_eq!(&input.text()[splice.dim().unwrap()], "den Test");
        splice.show(&mut input, "und dann den Test.", "");
        assert_eq!(input.text(), "fix this und dann den Test. please");
        assert_eq!(splice.dim(), None);
        assert_eq!(input.cursor(), "fix this und dann den Test.".len());
        splice.remove(&mut input);
        assert_eq!(input.text(), "fix this please");
    }

    #[test]
    fn no_separator_after_whitespace_or_at_the_start() {
        let mut empty = Input::new();
        let mut splice = Splice::at(&empty);
        splice.show(&mut empty, "Hallo.", "");
        assert_eq!(empty.text(), "Hallo.");

        let mut spaced = input("Bitte ");
        let mut splice = Splice::at(&spaced);
        splice.show(&mut spaced, "jetzt.", "");
        assert_eq!(spaced.text(), "Bitte jetzt.");
    }

    #[tokio::test]
    async fn a_dictation_without_a_recorder_finishes_with_its_text() {
        struct Says;
        impl bruh_speech::Recognizer for Says {
            fn detect(&mut self, _: &[f32], _: &[String]) -> anyhow::Result<Option<String>> {
                Ok(Some("de".into()))
            }
            fn transcribe(
                &mut self,
                _: &[f32],
                _: Option<&str>,
                _: &str,
                _: bool,
            ) -> anyhow::Result<Vec<bruh_speech::Segment>> {
                Ok(vec![bruh_speech::Segment {
                    start: 0,
                    end: 16_000,
                    text: " Hallo Welt.".into(),
                }])
            }
        }
        let engine = bruh_speech::Engine::with_loader(
            Arc::new(|| bruh_speech::Settings {
                server: Some(bruh_speech::Server {
                    url: "http://speech.invalid/v1/audio/transcriptions".into(),
                    model: "whisper-1".into(),
                    api_key: None,
                    key_source: None,
                }),
                ..bruh_speech::Settings::default()
            }),
            Box::new(|_| Ok(Box::new(Says) as Box<dyn bruh_speech::Recognizer>)),
        );
        let mut input = input("Sag");
        let session = engine.dictate();
        let tone: Vec<i16> = (0..16_000)
            .map(|i| ((i as f32 * 0.05).sin() * 9000.0) as i16)
            .collect();
        session.push(&tone);
        let mut dictating = Dictating::with(session, None, &input);
        dictating.stop();
        loop {
            match dictating.next().await {
                Some(News::Speech(bruh_speech::Event::Text(t))) => {
                    dictating
                        .splice
                        .show(&mut input, &t.committed, &t.tentative)
                }
                Some(News::Speech(bruh_speech::Event::Done(text))) => {
                    dictating.splice.show(&mut input, &text, "");
                    break;
                }
                _ => panic!("unexpected news"),
            }
        }
        assert_eq!(input.text(), "Sag Hallo Welt.");
    }
}
