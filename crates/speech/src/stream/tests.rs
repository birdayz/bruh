use super::*;

/// A word spoken from `start` to `end` milliseconds into the dictation.
struct Word(&'static str, u32, u32);

fn at(ms: u32) -> usize {
    super::ms(ms)
}

/// Loud where a word is spoken, silent elsewhere.
fn audio(script: &[Word], total_ms: u32) -> Vec<f32> {
    let mut audio = vec![0.0; at(total_ms)];
    for Word(_, start, end) in script {
        let range = at(*start).min(audio.len())..at(*end).min(audio.len());
        for (i, sample) in audio[range].iter_mut().enumerate() {
            *sample = 0.3 * (i as f32 * 0.05).sin();
        }
    }
    audio
}

/// A recognizer that hears exactly the words wholly inside a pass, and half of
/// a word still being spoken at its end.
fn transcribe(script: &[Word], pass: &Pass) -> Transcript {
    let start = pass.offset;
    let end = pass.offset + pass.audio.len();
    let mut segments = vec![];
    for Word(text, s, e) in script {
        let (s, e) = (at(*s), at(*e));
        if s < start {
            continue;
        }
        if e <= end {
            segments.push(Segment {
                start: s - start,
                end: e - start,
                text: format!(" {text}"),
            });
        } else if s + at(100) < end {
            segments.push(Segment {
                start: s - start,
                end: end - start,
                text: format!(
                    " {}",
                    text.chars()
                        .take(text.chars().count() / 2)
                        .collect::<String>()
                ),
            });
        }
    }
    Transcript {
        segments,
        language: Some("de".into()),
    }
}

struct Run {
    texts: Vec<Text>,
    passes: Vec<Kind>,
}

/// Stream `audio` in 100 ms chunks; each pass takes `latency` chunks.
fn run(script: &[Word], audio: &[f32], tuning: Tuning, latency: usize) -> Run {
    let mut stream = Stream::new(tuning);
    let mut texts = vec![];
    let mut passes = vec![];
    let mut pending: Option<(Pass, usize)> = None;
    let mut chunks = audio.chunks(at(100));
    loop {
        let more = match chunks.next() {
            Some(chunk) => {
                stream.push(chunk);
                true
            }
            None => {
                stream.finish();
                false
            }
        };
        if let Some((pass, wait)) = pending.take() {
            if wait == 0 || !more {
                texts.push(stream.accept(transcribe(script, &pass)));
            } else {
                pending = Some((pass, wait - 1));
            }
        }
        while pending.is_none() {
            let Some(pass) = stream.next_pass() else {
                break;
            };
            passes.push(pass.kind);
            if latency == 0 || !more {
                texts.push(stream.accept(transcribe(script, &pass)));
            } else {
                pending = Some((pass, latency - 1));
            }
        }
        if !more && pending.is_none() && stream.is_done() {
            texts.push(stream.text());
            break;
        }
    }
    Run { texts, passes }
}

/// Settled words are not taken back. (Their punctuation may still change,
/// as a held period turns into a comma.)
fn assert_grows(texts: &[Text]) {
    let words = |t: &Text| {
        t.committed
            .split_whitespace()
            .map(normalize)
            .collect::<Vec<_>>()
    };
    for pair in texts.windows(2) {
        assert!(
            words(&pair[1]).starts_with(&words(&pair[0])),
            "committed text shrank: {:?} -> {:?}",
            pair[0].committed,
            pair[1].committed
        );
    }
}

const SENTENCE: &[Word] = &[
    Word("Bitte", 500, 800),
    Word("führe", 850, 1200),
    Word("cargo", 1250, 1600),
    Word("test", 1650, 1900),
    Word("aus.", 1950, 2300),
];

#[test]
fn live_text_settles_into_the_whole_sentence() {
    let audio = audio(SENTENCE, 3000);
    for latency in [0, 1, 3, 8] {
        let run = run(SENTENCE, &audio, Tuning::default(), latency);
        assert_grows(&run.texts);
        let last = run.texts.last().unwrap();
        assert_eq!(
            last.committed, "Bitte führe cargo test aus.",
            "latency {latency}"
        );
        assert_eq!(last.tentative, "");
        // Words appeared before the end, not only in the final pass.
        assert!(run.passes.contains(&Kind::Live), "latency {latency}");
    }
}

#[test]
fn half_heard_words_stay_tentative() {
    let audio = audio(SENTENCE, 3000);
    let run = run(SENTENCE, &audio, Tuning::default(), 0);
    for text in &run.texts {
        for word in text.committed.split_whitespace() {
            assert!(
                SENTENCE.iter().any(|w| normalize(w.0) == normalize(word)),
                "committed a half-heard word: {word:?} in {:?}",
                text.committed
            );
        }
    }
    assert!(run.texts.iter().any(|t| !t.tentative.is_empty()));
}

#[test]
fn silence_never_runs_a_pass() {
    let run = run(&[], &vec![0.0; at(5000)], Tuning::default(), 0);
    assert!(run.passes.is_empty());
    assert_eq!(run.texts, [Text::default()]);
}

#[test]
fn a_click_is_not_a_phrase() {
    let script = [Word("click", 1000, 1060)];
    let run = run(&script, &audio(&script, 4000), Tuning::default(), 0);
    assert!(run.passes.is_empty(), "{:?}", run.passes);
}

#[test]
fn a_pause_cuts_the_phrase_and_the_next_one_continues() {
    let script = [
        Word("Erster", 300, 700),
        Word("Satz.", 750, 1100),
        Word("Second", 2500, 2900),
        Word("sentence.", 2950, 3400),
    ];
    let run = run(&script, &audio(&script, 4000), Tuning::default(), 1);
    assert!(
        run.passes.iter().any(|k| matches!(k, Kind::Cut(_))),
        "{:?}",
        run.passes
    );
    assert_grows(&run.texts);
    assert_eq!(
        run.texts.last().unwrap().committed,
        "Erster Satz. Second sentence."
    );
}

#[test]
fn a_long_phrase_is_cut_between_words_without_losing_any() {
    // Thirty seconds of words with no pause long enough to cut at.
    let names = [
        "eins", "zwei", "drei", "vier", "fünf", "sechs", "sieben", "acht", "neun", "zehn",
    ];
    let script: Vec<Word> = (0..60)
        .map(|i| {
            Word(
                names[i % names.len()],
                200 + i as u32 * 500,
                600 + i as u32 * 500,
            )
        })
        .collect();
    let tuning = Tuning {
        max_window_ms: 8_000,
        ..Tuning::default()
    };
    let run = run(&script, &audio(&script, 31_000), tuning, 2);
    // No pause long enough, so these cuts are the long phrase's.
    assert!(
        run.passes
            .iter()
            .filter(|k| matches!(k, Kind::Cut(_)))
            .count()
            >= 3,
        "{:?}",
        run.passes
    );
    assert_grows(&run.texts);
    let expected: Vec<&str> = script.iter().map(|w| w.0).collect();
    assert_eq!(run.texts.last().unwrap().committed, expected.join(" "));
}

#[test]
fn finishing_mid_word_keeps_what_was_heard() {
    let audio = audio(SENTENCE, 1700);
    let run = run(SENTENCE, &audio, Tuning::default(), 2);
    assert_eq!(run.passes.last(), Some(&Kind::Final));
    assert_eq!(run.texts.last().unwrap().committed, "Bitte führe cargo");
}

#[test]
fn the_language_is_fixed_once_a_phrase_has_enough_speech() {
    let mut stream = Stream::new(Tuning::default());
    stream.push(&audio(SENTENCE, 1000));
    let pass = stream.next_pass().unwrap();
    assert_eq!(pass.language, None);
    stream.accept(transcribe(SENTENCE, &pass));
    stream.push(&audio(SENTENCE, 3000)[at(1000)..at(2300)]);
    let pass = stream.next_pass().unwrap();
    assert_eq!(pass.language, None, "only 0.5 s of speech before");
    stream.accept(transcribe(SENTENCE, &pass));
    let pass = stream.next_pass();
    assert!(pass.is_none());
    stream.push(&vec![0.0; at(400)]);
    let pass = stream.next_pass().unwrap();
    assert_eq!(pass.language.as_deref(), Some("de"));
}

#[test]
fn a_phrase_is_never_prompted_with_its_own_words() {
    let script = [
        Word("Erster", 300, 700),
        Word("Satz.", 750, 1100),
        Word("Zweiter", 2500, 2900),
        Word("Satz.", 2950, 3400),
    ];
    let audio = audio(&script, 4000);
    let mut stream = Stream::new(Tuning::default());
    let mut prompts = vec![];
    for chunk in audio.chunks(at(100)) {
        stream.push(chunk);
        while let Some(pass) = stream.next_pass() {
            prompts.push((pass.offset, pass.prompt.clone()));
            stream.accept(transcribe(&script, &pass));
        }
    }
    // The first phrase's passes have no context, however much they committed.
    assert!(
        prompts
            .iter()
            .filter(|(o, _)| *o < at(2000))
            .all(|(_, p)| p.is_empty()),
        "{prompts:?}"
    );
    // The second phrase's passes have exactly the first phrase.
    assert!(
        prompts
            .iter()
            .filter(|(o, _)| *o >= at(1500))
            .all(|(_, p)| p == "Erster Satz."),
        "{prompts:?}"
    );
}

#[test]
fn prompts_carry_the_end_of_the_committed_text() {
    let long = "wort ".repeat(100);
    let t = tail(long.trim_end(), 200);
    assert!(t.len() <= 200 && t.starts_with("wort"));
    assert_eq!(tail("kurz", 200), "kurz");
}

#[test]
fn a_pause_mid_sentence_becomes_a_comma() {
    let script = [
        Word("Das", 300, 600),
        Word("passt.", 650, 1000),
        Word("aber", 2400, 2800),
        Word("bitte", 2850, 3200),
        Word("testen.", 3250, 3700),
        Word("Danke.", 5200, 5700),
    ];
    let run = run(&script, &audio(&script, 6500), Tuning::default(), 1);
    assert_grows(&run.texts);
    assert_eq!(
        run.texts.last().unwrap().committed,
        "Das passt, aber bitte testen. Danke."
    );
    // Shown all along, never taken back.
    assert!(run.texts.iter().any(|t| t.joined() == "Das passt."));
}

#[test]
fn committed_words_line_up_by_their_letters() {
    let w = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
    // Re-split, recased and repunctuated: still the same words.
    assert_eq!(
        align(
            &w("Refactor the WebSocket"),
            &w("refactor the web socket handler")
        ),
        (4, 0)
    );
    assert_eq!(
        align(&w("the web socket"), &w("The WebSocket handler,")),
        (2, 0)
    );
    // A cut pass that ends before the committed words do.
    assert_eq!(align(&w("eins zwei drei vier"), &w("eins zwei")), (2, 2));
    // A changed or shortened word.
    assert_eq!(
        align(&w("Der Bild ist"), &w("Der Build ist kaputt")),
        (3, 0)
    );
    assert_eq!(align(&w("Okay,"), &w("Ok, weiter.")), (1, 0));
    // A filler the pass now hears before them.
    assert_eq!(
        align(&w("Also ich glaube,"), &w("Ähm, also ich glaube, der")),
        (4, 0)
    );
    assert_eq!(align(&[], &w("neu")), (0, 0));
}

#[test]
fn markers_are_not_words() {
    let seg = |text: &str| Segment {
        text: text.into(),
        ..Segment::default()
    };
    assert_eq!(
        words(&[
            seg(" [Musik]"),
            seg(" (Lachen)"),
            seg(" ..."),
            seg(" Hallo Welt.")
        ]),
        ["Hallo", "Welt."]
    );
    assert_eq!(normalize("Welt."), normalize("welt"));
    // A segment that ends inside a word does not split it.
    assert_eq!(
        words(&[seg(" Die Spracherkenn"), seg("ung läuft.")]),
        ["Die", "Spracherkennung", "läuft."]
    );
}
