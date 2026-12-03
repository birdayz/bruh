//! Energy voice-activity detection over 20 ms frames.
//!
//! Not a speech model: it only has to tell the recognizer when there is
//! nothing worth transcribing and when a phrase has ended. Whisper decides what
//! was said.

/// Samples per frame: 20 ms at 16 kHz.
pub const FRAME: usize = 320;

/// The quietest level ever taken for speech, in dBFS.
const MIN_SPEECH_DB: f32 = -50.0;
/// How far above the noise floor speech must be, in dB.
const ABOVE_FLOOR_DB: f32 = 10.0;
/// The floor never assumed lower than this: digital silence is not a room.
const FLOOR_LIMIT_DB: f32 = -70.0;
/// How fast the floor follows a louder room, per frame (1 dB/s).
const FLOOR_RISE_DB: f32 = 0.02;
/// Frames still counted as speech after the last loud one.
const HANGOVER: usize = 10;

pub struct Vad {
    floor: f32,
    hangover: usize,
}

impl Default for Vad {
    fn default() -> Self {
        Self {
            floor: -60.0,
            hangover: 0,
        }
    }
}

impl Vad {
    /// Whether this frame is speech. Frames shorter than [`FRAME`] are fine.
    pub fn frame(&mut self, samples: &[f32]) -> bool {
        let db = level(samples);
        if db < self.floor {
            self.floor = db.max(FLOOR_LIMIT_DB);
        } else {
            self.floor += FLOOR_RISE_DB;
        }
        if db > MIN_SPEECH_DB && db > self.floor + ABOVE_FLOOR_DB {
            self.hangover = HANGOVER;
            true
        } else if self.hangover > 0 {
            self.hangover -= 1;
            true
        } else {
            false
        }
    }
}

/// RMS level in dBFS.
pub fn level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return -120.0;
    }
    let power = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
    10.0 * power.max(1e-12).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(amplitude: f32) -> Vec<f32> {
        (0..FRAME)
            .map(|i| amplitude * (i as f32 * 0.3).sin())
            .collect()
    }

    #[test]
    fn speech_against_silence_and_a_noisy_room() {
        let mut vad = Vad::default();
        assert!(!vad.frame(&[0.0; FRAME]));
        assert!(vad.frame(&tone(0.3)));
        // The hangover bridges the gap between words...
        for _ in 0..HANGOVER {
            assert!(vad.frame(&[0.0; FRAME]));
        }
        // ...then silence is silence again.
        assert!(!vad.frame(&[0.0; FRAME]));

        // A steady hum is learned as the floor, so it stops counting as speech.
        let hum = tone(0.01);
        let mut speech = 0;
        for _ in 0..3000 {
            speech += vad.frame(&hum) as usize;
        }
        assert!(!vad.frame(&hum));
        assert!(speech < 3000);
        assert!(vad.frame(&tone(0.3)));
    }
}
