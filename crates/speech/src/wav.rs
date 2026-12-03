//! 16 kHz mono 16-bit WAV, the format passes travel in to a speech server.

use anyhow::{Context, Result, bail};

use crate::RATE;

pub fn encode(audio: &[f32]) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::with_capacity(44 + audio.len() * 2));
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE as u32,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::new(&mut out, spec).expect("an in-memory WAV");
    for sample in audio {
        let s = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        writer.write_sample(s).expect("an in-memory WAV");
    }
    writer.finalize().expect("an in-memory WAV");
    out.into_inner()
}

/// 16 kHz PCM WAV, 16-bit, mono or stereo (averaged), as samples in [-1, 1].
pub fn decode(bytes: &[u8]) -> Result<Vec<f32>> {
    let mut reader =
        hound::WavReader::new(std::io::Cursor::new(bytes)).context("not a WAV file")?;
    let spec = reader.spec();
    if spec.sample_rate != RATE as u32
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        bail!(
            "need 16 kHz 16-bit PCM WAV, got {} Hz {}-bit {:?}",
            spec.sample_rate,
            spec.bits_per_sample,
            spec.sample_format
        );
    }
    let samples: Vec<i16> = reader
        .samples::<i16>()
        .collect::<Result<_, _>>()
        .context("reading the WAV")?;
    let channels = spec.channels.max(1) as usize;
    Ok(samples
        .chunks(channels)
        .map(|frame| frame.iter().map(|s| *s as f32 / 32768.0).sum::<f32>() / channels as f32)
        .collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip() {
        let audio: Vec<f32> = (0..1600).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        let back = super::decode(&super::encode(&audio)).unwrap();
        assert_eq!(back.len(), audio.len());
        assert!(audio.iter().zip(&back).all(|(a, b)| (a - b).abs() < 1e-3));
        assert!(super::decode(b"nope").is_err());
    }
}
