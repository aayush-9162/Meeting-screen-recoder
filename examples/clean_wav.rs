//! Runs the recorder's voice clean-up over a WAV file, for judging it by ear or
//! by measurement without making a new recording.
//!
//!     cargo run --release --example clean_wav -- in.wav out.wav
//!
//! Input: 48 kHz, 16-bit PCM, mono or stereo (stereo is folded to mono).
//! Output: 48 kHz, 16-bit PCM, mono. Make a suitable input from any recording
//! with: `ffmpeg -i recording.mp4 -vn -ar 48000 -c:a pcm_s16le in.wav`.

use std::fs;

use anyhow::{Context, Result, bail, ensure};
use meetrec::dsp::{BLOCK, VoiceProcessor};

/// Returns (channels, sample rate, samples as interleaved i16).
fn read_wav(path: &str) -> Result<(usize, u32, Vec<i16>)> {
    let bytes = fs::read(path).with_context(|| format!("cannot read {path}"))?;
    ensure!(bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE", "{path} is not a WAV file");
    let (mut format, mut data) = (None, None);
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let end = (pos + 8 + size).min(bytes.len());
        match id {
            b"fmt " => format = Some(&bytes[pos + 8..end]),
            b"data" => data = Some(&bytes[pos + 8..end]),
            _ => {}
        }
        pos = pos + 8 + size + (size & 1);
    }
    let format = format.context("WAV file has no format chunk")?;
    let data = data.context("WAV file has no audio data")?;
    let kind = u16::from_le_bytes([format[0], format[1]]);
    let channels = u16::from_le_bytes([format[2], format[3]]) as usize;
    let rate = u32::from_le_bytes(format[4..8].try_into().unwrap());
    let bits = u16::from_le_bytes([format[14], format[15]]);
    if !(kind == 1 || kind == 0xFFFE) || bits != 16 || !(1..=2).contains(&channels) {
        bail!("need 16-bit PCM, mono or stereo (got format {kind}, {bits} bit, {channels} channels)");
    }
    let samples = data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    Ok((channels, rate, samples))
}

fn write_wav(path: &str, rate: u32, samples: &[i16]) -> Result<()> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, out).with_context(|| format!("cannot write {path}"))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [input, output] = args.as_slice() else { bail!("usage: clean_wav <in.wav> <out.wav>") };

    let (channels, rate, samples) = read_wav(input)?;
    ensure!(rate == 48_000, "need 48 kHz audio (got {rate} Hz); convert with ffmpeg -ar 48000");

    let mono: Vec<f32> =
        samples.chunks_exact(channels).map(|f| f.iter().map(|&s| s as f32).sum::<f32>() / channels as f32 / 32768.0).collect();

    let mut processor = VoiceProcessor::new();
    let mut cleaned: Vec<i16> = Vec::with_capacity(mono.len());
    for chunk in mono.chunks(BLOCK) {
        let mut block = [0f32; BLOCK];
        block[..chunk.len()].copy_from_slice(chunk);
        processor.process(&mut block, false);
        cleaned.extend(block[..chunk.len()].iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16));
    }
    write_wav(output, rate, &cleaned)?;
    println!("{} s cleaned -> {output}", mono.len() / rate as usize);
    Ok(())
}
