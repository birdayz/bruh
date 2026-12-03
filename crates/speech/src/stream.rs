//! Live text from a model that is not streaming (see `docs/specs/speech.md`).
//!
//! Pure bookkeeping: audio goes in, passes come out, transcripts go back in.
//! Running a pass is the caller's business, so the policy is tested without
//! a model and tuned by `evals/speech` with one.

use crate::vad::{FRAME, Vad};

/// Samples per second of everything that enters a stream.
pub const RATE: usize = 16_000;

/// The knobs of live recognition, in milliseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Tuning {
    /// New audio between live passes.
    pub step_ms: u32,
    /// Silence after speech that ends a phrase.
    pub pause_ms: u32,
    /// The longest phrase before it is cut at its quietest moment.
    pub max_window_ms: u32,
    /// Audio kept before the first speech of a phrase.
    pub lead_ms: u32,
    /// Speech a phrase needs before it is transcribed; shorter noises are dropped.
    pub min_speech_ms: u32,
    /// Speech after which a phrase's detected language is fixed.
    pub lock_language_ms: u32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            step_ms: 400,
            pause_ms: 600,
            max_window_ms: 20_000,
            lead_ms: 400,
            min_speech_ms: 300,
            lock_language_ms: 1_500,
        }
    }
}

const fn ms(ms: u32) -> usize {
    ms as usize * RATE / 1000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The phrase so far, for tentative text.
    Live,
    /// The phrase up to a pause, or up to its quietest moment when it grew
    /// too long without one; its words are all final.
    Cut(usize),
    /// What is left when the human stops.
    Final,
}

/// One transcription to run.
#[derive(Clone, Debug)]
pub struct Pass {
    pub audio: Vec<f32>,
    pub kind: Kind,
    /// Where `audio` starts in the whole dictation, in samples.
    pub offset: usize,
    /// The phrase's language once fixed; otherwise the pass detects one.
    pub language: Option<String>,
    /// The end of the committed text, as context.
    pub prompt: String,
}

impl Pass {
    /// Live passes may be fast and rough; the others decide final text.
    pub fn is_final(&self) -> bool {
        self.kind != Kind::Live
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Segment {
    /// Sample offsets within the pass's audio.
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transcript {
    pub segments: Vec<Segment>,
    /// The language the pass used or detected.
    pub language: Option<String>,
}

/// What the dictation reads as now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Text {
    /// Final; only ever grows.
    pub committed: String,
    /// The newest guess at the rest; may change on every pass.
    pub tentative: String,
}

impl Text {
    pub fn joined(&self) -> String {
        join(&self.committed, &self.tentative)
    }
}

/// Committed and tentative text as one: a space between them, unless the
/// tentative part starts with punctuation that belongs to the last word.
pub fn join(committed: &str, tentative: &str) -> String {
    let attached = tentative.starts_with(['.', ',', '!', '?', ';', ':']);
    match (committed.is_empty(), tentative.is_empty()) {
        (_, true) => committed.to_string(),
        (true, false) => tentative
            .trim_start_matches(['.', ','])
            .trim_start()
            .to_string(),
        (false, false) if attached => format!("{committed}{tentative}"),
        (false, false) => format!("{committed} {tentative}"),
    }
}

pub struct Stream {
    tuning: Tuning,
    vad: Vad,
    /// The phrase: audio since the last cut.
    audio: Vec<f32>,
    /// Speech or not, per complete frame of `audio`.
    frames: Vec<bool>,
    /// Each frame's level in dBFS, to find the gaps between words.
    levels: Vec<f32>,
    offset: usize,
    /// `audio.len()` when the last live pass was taken.
    passed: usize,
    /// The final text of every finished phrase. Also the context a pass is
    /// prompted with: the phrase's own words are still in its audio, and a
    /// prompt that says them makes Whisper skip them.
    done_text: String,
    /// The language of the last finished phrase, if it had words.
    done_language: Option<String>,
    /// The period that ended the last phrase, until the next word says whether
    /// the sentence ended there: Whisper ends every phrase cut at a pause with
    /// one, also where the speaker only took a breath.
    held_period: bool,
    /// The phrase's words that two live passes agreed on, as the newest
    /// spells them. The phrase's final pass may still correct them.
    settled: Vec<String>,
    previous: Vec<String>,
    tentative: Vec<String>,
    language: Option<String>,
    /// The pass being run, and how much audio it took.
    in_flight: Option<(Kind, usize)>,
    finishing: bool,
    done: bool,
}

impl Stream {
    pub fn new(tuning: Tuning) -> Self {
        Self {
            tuning,
            vad: Vad::default(),
            audio: Vec::new(),
            frames: Vec::new(),
            levels: Vec::new(),
            offset: 0,
            passed: 0,
            done_text: String::new(),
            done_language: None,
            held_period: false,
            settled: Vec::new(),
            previous: Vec::new(),
            tentative: Vec::new(),
            language: None,
            in_flight: None,
            finishing: false,
            done: false,
        }
    }

    pub fn push(&mut self, samples: &[f32]) {
        if self.finishing {
            return;
        }
        self.audio.extend_from_slice(samples);
        while (self.frames.len() + 1) * FRAME <= self.audio.len() {
            let start = self.frames.len() * FRAME;
            let frame = &self.audio[start..start + FRAME];
            self.levels.push(crate::vad::level(frame));
            self.frames.push(self.vad.frame(frame));
        }
        // Silence before anyone speaks is not kept, except a lead-in.
        if self.in_flight.is_none() && !self.frames.contains(&true) {
            let keep = ms(self.tuning.lead_ms).div_ceil(FRAME);
            if self.frames.len() > keep {
                self.drain_frames(self.frames.len() - keep);
            }
        }
    }

    /// No more audio: what remains gets one final pass.
    pub fn finish(&mut self) {
        self.finishing = true;
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn text(&self) -> Text {
        let visible: Vec<&String> = self.settled.iter().chain(&self.tentative).collect();
        let mut committed = self.done_text.clone();
        let mut tentative = String::new();
        if self.held_period {
            committed.push(visible.first().map_or('.', |next| period_before(next)));
        }
        for word in &self.settled {
            push_word(&mut committed, word);
        }
        for word in &self.tentative {
            push_word(&mut tentative, word);
        }
        Text {
            committed,
            tentative: tentative.trim_start().to_string(),
        }
    }

    fn speech_samples(&self) -> usize {
        self.frames.iter().filter(|s| **s).count() * FRAME
    }

    /// The sample after the phrase's last speech frame.
    fn speech_end(&self) -> Option<usize> {
        self.frames
            .iter()
            .rposition(|s| *s)
            .map(|i| (i + 1) * FRAME)
    }

    /// The next pass to run, if one is due. At most one is in flight.
    pub fn next_pass(&mut self) -> Option<Pass> {
        if self.done || self.in_flight.is_some() {
            return None;
        }
        let len = self.audio.len();
        let speech = self.speech_samples();
        let enough = speech >= ms(self.tuning.min_speech_ms);
        if self.finishing {
            if speech == 0 {
                self.tentative.clear();
                self.settled.clear();
                self.release_period();
                self.done = true;
                return None;
            }
            return Some(self.pass(Kind::Final, len));
        }
        if let Some(end) = self.speech_end()
            && len - end >= ms(self.tuning.pause_ms)
        {
            let cut = (end + ms(self.tuning.pause_ms) / 2) / FRAME * FRAME;
            if !enough {
                // A cough or a click: not a phrase.
                self.drain_frames(cut / FRAME);
                return None;
            }
            return Some(self.pass(Kind::Cut(cut), cut));
        }
        if !enough {
            return None;
        }
        if len >= ms(self.tuning.max_window_ms) {
            let cut = self.quietest();
            return Some(self.pass(Kind::Cut(cut), cut));
        }
        if len - self.passed >= ms(self.tuning.step_ms) {
            self.passed = len;
            return Some(self.pass(Kind::Live, len));
        }
        None
    }

    /// What a pass of this phrase is told came before: the end of the text so
    /// far, punctuated as it will be. Nothing when the phrase is known to
    /// speak another language: German context pulls English towards German.
    fn context(&self) -> String {
        if self.language.is_some() && self.language != self.done_language {
            return String::new();
        }
        let mut context = tail(&self.done_text, 200).to_string();
        if self.held_period && !context.is_empty() {
            context.push('.');
        }
        context
    }

    /// The middle of the quietest 100 ms in the phrase's second half, short
    /// of its last second: most likely a gap between words.
    fn quietest(&self) -> usize {
        const SPAN: usize = 5;
        let frames = self.levels.len();
        let from = frames / 2;
        let to = frames.saturating_sub(RATE / FRAME).max(from + SPAN);
        let mut best = (f32::INFINITY, from);
        for i in from..to.saturating_sub(SPAN) {
            let level = self.levels[i..i + SPAN].iter().sum::<f32>();
            if level < best.0 {
                best = (level, i);
            }
        }
        (best.1 + SPAN / 2) * FRAME
    }

    fn pass(&mut self, kind: Kind, len: usize) -> Pass {
        self.in_flight = Some((kind, len));
        Pass {
            audio: self.audio[..len].to_vec(),
            kind,
            offset: self.offset,
            // Final passes hear the whole phrase, enough to tell its language.
            language: if kind == Kind::Live {
                self.language.clone()
            } else {
                None
            },
            prompt: self.context(),
        }
    }

    /// The result of the pass in flight.
    pub fn accept(&mut self, transcript: Transcript) -> Text {
        let (kind, _) = self.in_flight.take().expect("a pass in flight");
        if self.language.is_none()
            && (kind != Kind::Live || self.speech_samples() >= ms(self.tuning.lock_language_ms))
        {
            self.language = transcript.language.clone();
        }
        let words = words(&transcript.segments);
        match kind {
            Kind::Live => {
                // Settled words stay settled while the newest pass still says
                // them, however it splits or spells them now.
                let (kept, _) = align(&self.settled, &words);
                let agreed = common_prefix(&self.previous, &words);
                let settled = agreed.max(kept).min(words.len());
                self.settled = words[..settled].to_vec();
                self.tentative = words[settled..].to_vec();
                self.previous = words;
            }
            Kind::Cut(at) => {
                // Settled words past a cut inside a long phrase belong to the
                // next phrase; they stay settled there.
                let (_, beyond) = align(&self.settled, &words);
                let carried = self.settled.split_off(self.settled.len() - beyond);
                if !words.is_empty() {
                    self.done_language = transcript.language.clone();
                }
                self.finish_phrase(&words);
                self.restart(at);
                self.settled = carried;
            }
            Kind::Final => {
                self.finish_phrase(&words);
                self.release_period();
                self.restart(self.audio.len());
                self.done = true;
            }
        }
        self.text()
    }

    /// A pass failed: forget it, so the next one can run.
    pub fn abandon(&mut self) {
        self.in_flight = None;
    }

    /// The phrase's final pass: its words are the phrase's text.
    fn finish_phrase(&mut self, words: &[String]) {
        for word in words {
            if std::mem::take(&mut self.held_period) {
                self.done_text.push(period_before(word));
            }
            push_word(&mut self.done_text, word);
        }
        // Held until the next word: a plain word and a full stop, not "z.B.".
        if let Some(last) = words.last()
            && let Some(bare) = last.strip_suffix('.')
            && !bare.is_empty()
            && !bare.contains('.')
        {
            self.done_text.pop();
            self.held_period = true;
        }
    }

    fn release_period(&mut self) {
        if std::mem::take(&mut self.held_period) {
            self.done_text.push('.');
        }
    }

    /// A new phrase starts `at` samples into the current one.
    fn restart(&mut self, at: usize) {
        if at >= self.audio.len() {
            self.offset += self.audio.len();
            self.audio.clear();
            self.frames.clear();
            self.levels.clear();
        } else {
            self.drain_frames(at.div_ceil(FRAME));
        }
        self.passed = 0;
        self.settled.clear();
        self.previous.clear();
        self.tentative.clear();
        self.language = None;
    }

    fn drain_frames(&mut self, frames: usize) {
        let n = (frames * FRAME).min(self.audio.len());
        self.audio.drain(..n);
        self.frames.drain(..frames.min(self.frames.len()));
        self.levels.drain(..frames.min(self.levels.len()));
        self.offset += n;
        self.passed = self.passed.saturating_sub(n);
    }
}

/// The held period becomes a comma before a word that carries the sentence on.
fn period_before(next: &str) -> char {
    if next.chars().next().is_some_and(char::is_lowercase) {
        ','
    } else {
        '.'
    }
}

fn push_word(text: &mut String, word: &str) {
    if !text.is_empty() {
        text.push(' ');
    }
    text.push_str(word);
}

/// The words of a transcript, without markers for non-speech like "[Musik]".
///
/// Segments are joined before splitting: a segment may end inside a word
/// (whisper-server's do: "Spracherkenn" + "ung"), and a word starts only
/// where the text has a space.
pub fn words(segments: &[Segment]) -> Vec<String> {
    segments
        .iter()
        .filter(|s| !is_marker(s.text.trim()))
        .map(|s| s.text.as_str())
        .collect::<String>()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn is_marker(text: &str) -> bool {
    let wrapped = |open: char, close: char| text.starts_with(open) && text.ends_with(close);
    text.is_empty()
        || wrapped('[', ']')
        || wrapped('(', ')')
        || wrapped('*', '*')
        || text.chars().all(|c| !c.is_alphanumeric())
}

/// A word as compared between passes: case and punctuation do not count.
pub fn normalize(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Line up the phrase's committed words with a new pass by their letters,
/// not their count: Whisper may write "WebSocket" once and "web socket" the
/// next, "Okay" once and "Ok" the next. Returns how many of `pass`'s words
/// the committed ones cover, and how many committed words lie beyond the end
/// of `pass` (a cut pass may end before what live passes committed).
///
/// Edit distance between the letters of the committed words and those of
/// each prefix of the pass, measured at word boundaries; and between each
/// prefix of the committed words and the whole pass.
fn align(committed: &[String], pass: &[String]) -> (usize, usize) {
    if committed.is_empty() {
        return (0, 0);
    }
    let letters = |words: &[String]| -> (Vec<char>, Vec<usize>) {
        let mut chars = vec![];
        let mut bounds = vec![0];
        for word in words {
            chars.extend(normalize(word).chars());
            bounds.push(chars.len());
        }
        (chars, bounds)
    };
    let (done, done_bounds) = letters(committed);
    let (heard, heard_bounds) = letters(pass);
    let (n, m) = (done.len(), heard.len());
    let width = m + 1;
    let mut cost = vec![0usize; (n + 1) * width];
    for (j, cell) in cost.iter_mut().take(width).enumerate() {
        *cell = j;
    }
    for i in 1..=n {
        cost[i * width] = i;
        for j in 1..=m {
            let substitute =
                cost[(i - 1) * width + j - 1] + usize::from(done[i - 1] != heard[j - 1]);
            let skip = cost[(i - 1) * width + j].min(cost[i * width + j - 1]) + 1;
            cost[i * width + j] = substitute.min(skip);
        }
    }
    // Every committed word against some words of the pass; ties go to the
    // prefix of most similar length.
    let (whole, covered) = (0..=pass.len())
        .map(|k| {
            (
                cost[n * width + heard_bounds[k]],
                heard_bounds[k].abs_diff(n),
                k,
            )
        })
        .min()
        .map(|(c, _, k)| (c, k))
        .expect("at least the empty prefix");
    // The whole pass against some committed words; ties go to more of them.
    let (part, inside) = (0..=committed.len())
        .map(|j| (cost[done_bounds[j] * width + m], committed.len() - j))
        .min()
        .map(|(c, beyond)| (c, committed.len() - beyond))
        .expect("at least the empty prefix");
    if inside < committed.len() && part < whole {
        (pass.len(), committed.len() - inside)
    } else {
        (covered, 0)
    }
}

fn common_prefix(a: &[String], b: &[String]) -> usize {
    a.iter()
        .zip(b)
        .take_while(|(a, b)| normalize(a) == normalize(b))
        .count()
}

/// At most `max` bytes from the end of `text`, starting at a word.
fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    match text[start..].find(' ') {
        Some(space) => &text[start + space + 1..],
        None => &text[start..],
    }
}

#[cfg(test)]
mod tests;
