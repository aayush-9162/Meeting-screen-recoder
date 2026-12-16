//! Voice clean-up for the microphone.
//!
//! A meeting app never sends a raw microphone to the other side: it removes
//! rumble and background noise and evens out the level first. A recorder that
//! taps the microphone directly gets none of that, which is why an untreated
//! laptop microphone sounds hissy, boomy and uneven next to the call itself.
//! This module applies the same three steps to the microphone before mixing:
//!
//! 1. A high-pass filter removes rumble below the voice (desk thumps, fan
//!    drone, breath pops).
//! 2. A neural noise suppressor (RNNoise) removes hiss, fans and room noise.
//! 3. Automatic gain rides the level so quiet and loud speech end up alike.
//!
//! Works on 10 ms mono blocks at 48 kHz, the mixer's native block.

use nnnoiseless::DenoiseState;

use crate::clock::{CHUNK_FRAMES, SAMPLE_RATE};

pub const BLOCK: usize = CHUNK_FRAMES as usize;

/// Everything below this is rolled off steeply (24 dB per octave): desk thumps,
/// fan drone, 50/60 Hz mains hum, and the boom a laptop microphone adds to a
/// voice. Speech stays intelligible and natural well above this; telephones
/// cut at 300 Hz.
const HIGH_PASS_HZ: f32 = 100.0;
/// Share of the unprocessed signal kept under the denoised one. Removing every
/// trace of room tone makes far-field speech sound gated and artificial, so the
/// noise is turned down by about 20 dB instead of to nothing.
const DRY_MIX: f32 = 0.1;
/// Where the loud parts of speech are steered to, in dBFS RMS per block.
const TARGET_LEVEL_DB: f32 = -19.0;
const MAX_BOOST_DB: f32 = 18.0;
const MAX_CUT_DB: f32 = -9.0;
/// A block must be at least this likely to be speech to steer the gain.
const SPEECH_PROBABILITY: f32 = 0.6;
/// ...and at least this loud after noise removal. Speech into a working
/// microphone is far above this; what is left of background noise is below it.
const SPEECH_FLOOR_DB: f32 = -45.0;
/// Peaks are held under this after gain, leaving room to mix with other sources.
const PEAK_CEILING: f32 = 0.7;
/// Samples over which an emergency gain reduction is applied (about 1.3 ms).
const FAST_RAMP: usize = 64;

/// One second-order high-pass section (RBJ cookbook).
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn high_pass(cutoff_hz: f32, q: f32) -> Self {
        let w0 = 2.0 * std::f32::consts::PI * cutoff_hz / SAMPLE_RATE as f32;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 + cos) / 2.0 / a0,
            b1: -(1.0 + cos) / a0,
            b2: (1.0 + cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, block: &mut [f32]) {
        for x in block {
            let y = self.b0 * *x + self.z1;
            self.z1 = self.b1 * *x - self.a1 * y + self.z2;
            self.z2 = self.b2 * *x - self.a2 * y;
            *x = y;
        }
    }
}

/// Fourth-order Butterworth high-pass: two sections whose Q values combine to
/// a flat passband.
struct HighPass([Biquad; 2]);

impl HighPass {
    fn new(cutoff_hz: f32) -> Self {
        Self([Biquad::high_pass(cutoff_hz, 0.541_196_1), Biquad::high_pass(cutoff_hz, 1.306_563)])
    }

    fn process(&mut self, block: &mut [f32]) {
        for section in &mut self.0 {
            section.process(block);
        }
    }
}

fn rms_db(block: &[f32]) -> f32 {
    let mean_square = block.iter().map(|s| s * s).sum::<f32>() / block.len().max(1) as f32;
    10.0 * mean_square.max(1e-12).log10()
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Slow automatic gain, steered only by blocks that contain speech so that
/// pauses are never pumped up.
struct AutoGain {
    /// Running estimate of how loud this person's speech is, dBFS.
    speech_level_db: Option<f32>,
    gain_db: f32,
    /// Gain actually applied at the end of the previous block.
    applied: f32,
    /// Speech probability smoothed over about 50 ms.
    speech: f32,
}

impl AutoGain {
    fn new() -> Self {
        Self { speech_level_db: None, gain_db: 0.0, applied: 1.0, speech: 0.0 }
    }

    /// `hold` freezes the gain where it is (peaks are still protected).
    fn process(&mut self, block: &mut [f32], speech_probability: f32, hold: bool) {
        let level = rms_db(block);
        // The detector occasionally fires on a single block of plain noise.
        // Requiring it to stay high, and the block to be clearly above the
        // noise floor, keeps the gain from creeping up between sentences and
        // undoing the noise removal.
        self.speech += (speech_probability - self.speech) * 0.3;
        if !hold && self.speech >= SPEECH_PROBABILITY && level > SPEECH_FLOOR_DB {
            // Follow rising speech quickly and falling speech slowly, so the
            // estimate sits near the louder syllables rather than the average.
            let estimate = self.speech_level_db.get_or_insert(level);
            let rate = if level > *estimate { 0.25 } else { 0.02 };
            *estimate += (level - *estimate) * rate;

            let wanted = (TARGET_LEVEL_DB - *estimate).clamp(MAX_CUT_DB, MAX_BOOST_DB);
            // 4 dB/s up, 12 dB/s down: slow enough to be inaudible as "pumping".
            self.gain_db += (wanted - self.gain_db).clamp(-0.12, 0.04);
        }

        let mut gain = db_to_gain(self.gain_db);
        let peak = block.iter().fold(0f32, |m, s| m.max(s.abs()));
        // Normal changes glide across the whole block so they never click.
        let mut ramp = block.len();
        if peak * gain > PEAK_CEILING {
            // A sudden loud sound after a quiet stretch: the gain has to come
            // down now, not over 10 ms, or the start of it would be blasted.
            gain = PEAK_CEILING / peak;
            self.gain_db = 20.0 * gain.log10();
            ramp = FAST_RAMP;
        }

        let step = (gain - self.applied) / ramp as f32;
        let mut current = self.applied;
        for (i, sample) in block.iter_mut().enumerate() {
            current = if i < ramp { current + step } else { gain };
            // The ceiling is absolute, even during the short ramp.
            *sample = (*sample * current).clamp(-PEAK_CEILING, PEAK_CEILING);
        }
        self.applied = gain;
    }
}

pub struct VoiceProcessor {
    high_pass: HighPass,
    denoiser: Box<DenoiseState<'static>>,
    auto_gain: AutoGain,
    /// The previous filtered block: the denoiser's output lags its input by one
    /// block, and the dry signal mixed under it has to lag by the same amount.
    previous: [f32; BLOCK],
    primed: bool,
}

impl Default for VoiceProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceProcessor {
    pub fn new() -> Self {
        Self {
            high_pass: HighPass::new(HIGH_PASS_HZ),
            denoiser: DenoiseState::new(),
            auto_gain: AutoGain::new(),
            previous: [0.0; BLOCK],
            primed: false,
        }
    }

    /// Delay this processor adds to the signal, in frames.
    pub const LATENCY_FRAMES: i64 = BLOCK as i64;

    /// Cleans one 10 ms block of mono samples (-1.0..=1.0) in place.
    ///
    /// `others_talking` should be true while the call's own audio is playing.
    /// Without headphones the microphone hears the other participants faintly
    /// through the speakers; the level control must not mistake that for a
    /// quiet local speaker and turn it up, so it holds still meanwhile.
    pub fn process(&mut self, block: &mut [f32; BLOCK], others_talking: bool) {
        self.high_pass.process(block);

        // The denoiser works on samples scaled like 16-bit integers.
        let mut input = [0f32; BLOCK];
        for (scaled, sample) in input.iter_mut().zip(block.iter()) {
            *scaled = sample * 32768.0;
        }
        let mut output = [0f32; BLOCK];
        let speech_probability = self.denoiser.process_frame(&mut output, &input);

        let dry = std::mem::replace(&mut self.previous, *block);
        if !self.primed {
            // The very first output block is a fade-in artifact.
            self.primed = true;
            block.fill(0.0);
            return;
        }
        for ((out, wet), dry) in block.iter_mut().zip(output.iter()).zip(dry.iter()) {
            *out = (wet / 32768.0) * (1.0 - DRY_MIX) + dry * DRY_MIX;
        }

        self.auto_gain.process(block, speech_probability, others_talking);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, amplitude: f32, blocks: usize) -> Vec<f32> {
        (0..blocks * BLOCK)
            .map(|n| (2.0 * std::f32::consts::PI * freq * n as f32 / SAMPLE_RATE as f32).sin() * amplitude)
            .collect()
    }

    /// Deterministic white noise in -1..1.
    fn noise(amplitude: f32, blocks: usize) -> Vec<f32> {
        let mut state = 0x2545_F491u32;
        (0..blocks * BLOCK)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32 * 2.0 - 1.0) * amplitude
            })
            .collect()
    }

    #[test]
    fn high_pass_removes_rumble_and_keeps_voice() {
        // Change in level of a steady tone after the filter has settled, in dB.
        let change = |freq: f32| {
            let mut tone = sine(freq, 0.5, 60);
            HighPass::new(HIGH_PASS_HZ).process(&mut tone);
            rms_db(&tone[BLOCK * 20..]) - rms_db(&sine(freq, 0.5, 40))
        };
        assert!(change(30.0) < -35.0, "30 Hz rumble: {:.1} dB", change(30.0));
        assert!(change(50.0) < -20.0, "50 Hz mains hum: {:.1} dB", change(50.0));
        assert!((change(100.0) + 3.0).abs() < 0.5, "the corner is -3 dB: {:.1} dB", change(100.0));
        assert!(change(150.0).abs() < 1.0, "150 Hz, a low voice: {:.1} dB", change(150.0));
        assert!(change(300.0).abs() < 0.2, "300 Hz must pass untouched: {:.1} dB", change(300.0));
    }

    /// Noise shaped like a fan or room tone: strongest at the bottom, falling
    /// with frequency. (Mathematically flat white noise is not something a
    /// microphone produces, and the suppressor is not trained on it.)
    fn room_noise(amplitude: f32, blocks: usize) -> Vec<f32> {
        let mut low = 0f32;
        noise(1.0, blocks)
            .into_iter()
            .map(|white| {
                low += (white - low) * 0.08;
                (low * 3.0 + white * 0.15) * amplitude
            })
            .collect()
    }

    #[test]
    fn steady_background_noise_is_turned_down() {
        let input = room_noise(0.02, 400); // 4 seconds of steady room noise
        let mut processor = VoiceProcessor::new();
        let mut output = Vec::new();
        for chunk in input.chunks_exact(BLOCK) {
            let mut block: [f32; BLOCK] = chunk.try_into().unwrap();
            processor.process(&mut block, false);
            output.extend_from_slice(&block);
        }
        // Compare after the high-pass on both sides, so this measures the noise
        // suppressor and not the rumble filter.
        let mut reference = input.clone();
        HighPass::new(HIGH_PASS_HZ).process(&mut reference);
        let before = rms_db(&reference[BLOCK * 150..]);
        let after = rms_db(&output[BLOCK * 150..]);
        assert!(after < before - 10.0, "noise went from {before:.1} dB to {after:.1} dB");
    }

    #[test]
    fn auto_gain_lifts_quiet_speech_and_holds_peaks() {
        let mut agc = AutoGain::new();
        let quiet = sine(220.0, 0.02, 600); // about -37 dBFS, 6 seconds, flagged as speech
        let mut last = [0f32; BLOCK];
        for chunk in quiet.chunks_exact(BLOCK) {
            last = chunk.try_into().unwrap();
            agc.process(&mut last, 1.0, false);
        }
        let lifted = rms_db(&last);
        assert!(lifted > -37.0 + 12.0, "quiet speech was lifted only to {lifted:.1} dB");
        assert!(lifted < TARGET_LEVEL_DB + 1.0);

        // A sudden shout right after the quiet stretch, while the gain is still
        // high, must not exceed the ceiling anywhere in the block.
        let mut shout: [f32; BLOCK] = sine(220.0, 0.9, 1).try_into().unwrap();
        agc.process(&mut shout, 1.0, false);
        let peak = shout.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(peak <= PEAK_CEILING + 0.001, "peak {peak}");
        // ...and after the first millisecond it is scaled, not flattened.
        let tail = &shout[FAST_RAMP..];
        let flattened = tail.iter().filter(|s| s.abs() >= PEAK_CEILING - 1e-4).count();
        assert!(flattened < tail.len() / 20, "{flattened} of {} samples sit on the ceiling", tail.len());
    }

    #[test]
    fn auto_gain_ignores_pauses() {
        let mut agc = AutoGain::new();
        for chunk in noise(0.003, 300).chunks_exact(BLOCK) {
            let mut block: [f32; BLOCK] = chunk.try_into().unwrap();
            agc.process(&mut block, 0.05, false); // not speech
        }
        assert_eq!(agc.gain_db, 0.0, "background between sentences must not be pumped up");
    }

    #[test]
    fn auto_gain_holds_while_others_are_talking() {
        // Faint speech, as a microphone hears the other participants through
        // the laptop speakers. Normally this would be lifted...
        let faint = sine(220.0, 0.02, 400);
        let mut free = AutoGain::new();
        let mut held = AutoGain::new();
        for chunk in faint.chunks_exact(BLOCK) {
            let mut block: [f32; BLOCK] = chunk.try_into().unwrap();
            free.process(&mut block, 1.0, false);
            let mut block: [f32; BLOCK] = chunk.try_into().unwrap();
            held.process(&mut block, 1.0, true);
        }
        assert!(free.gain_db > 10.0, "sanity: unheld gain rose to {:.1} dB", free.gain_db);
        // ...but not while the call audio is playing.
        assert_eq!(held.gain_db, 0.0);

        // Peaks stay protected even while held.
        let mut shout: [f32; BLOCK] = sine(220.0, 0.95, 1).try_into().unwrap();
        held.process(&mut shout, 1.0, true);
        assert!(shout.iter().all(|s| s.abs() <= PEAK_CEILING + 0.001));
    }

    #[test]
    fn auto_gain_is_not_fooled_by_false_speech_detections() {
        // Quiet residual noise that the detector wrongly calls speech throughout.
        let mut agc = AutoGain::new();
        for chunk in noise(0.004, 500).chunks_exact(BLOCK) {
            let mut block: [f32; BLOCK] = chunk.try_into().unwrap();
            agc.process(&mut block, 1.0, false);
        }
        assert_eq!(agc.gain_db, 0.0, "noise below the speech floor must never be boosted");

        // A single stray detection in otherwise quiet audio changes nothing either.
        let mut agc = AutoGain::new();
        for (i, chunk) in noise(0.05, 200).chunks_exact(BLOCK).enumerate() {
            let mut block: [f32; BLOCK] = chunk.try_into().unwrap();
            agc.process(&mut block, if i % 20 == 0 { 1.0 } else { 0.0 }, false);
        }
        assert_eq!(agc.gain_db, 0.0, "isolated detections must not steer the gain");
    }

    #[test]
    fn output_is_always_finite_and_bounded() {
        let mut processor = VoiceProcessor::new();
        for chunk in noise(1.0, 60).chunks_exact(BLOCK) {
            let mut block: [f32; BLOCK] = chunk.try_into().unwrap();
            processor.process(&mut block, false);
            assert!(block.iter().all(|s| s.is_finite() && s.abs() <= 1.5));
        }
        let mut silence = [0f32; BLOCK];
        processor.process(&mut silence, false);
        assert!(silence.iter().all(|s| s.is_finite()));
    }
}
