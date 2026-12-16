//! Timeline mixer for the audio sources (system loopback and microphone).
//!
//! Each source drops its packets onto a shared timeline using the packet's QPC
//! timestamp. That solves the two classic problems of meeting recorders:
//!
//! * WASAPI loopback delivers *nothing* while the system is silent. Because
//!   packets are placed by timestamp, the gap simply stays silent instead of the
//!   later audio sliding forward and drifting out of sync with the video.
//! * The two devices run on different crystals. Small drift against the clock is
//!   corrected by an occasional few-millisecond resync instead of accumulating.
//!
//! The mixer thread reads the timeline a fixed delay behind real time, so packets
//! have time to arrive, and emits contiguous 10 ms blocks of 16-bit stereo PCM.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};

use crate::ErrorSlot;
use crate::clock::{CHUNK_FRAMES, RecClock, SAMPLE_RATE, qpc_hns};
use crate::dsp::{BLOCK, VoiceProcessor};
use crate::encoder::Encoder;

/// A packet whose timestamp disagrees with the running position by more than
/// this is re-anchored (silence inserted or overlap dropped).
const RESYNC_FRAMES: i64 = SAMPLE_RATE * 40 / 1000;
/// How far behind real time the mixer reads the timeline.
const MIX_DELAY_FRAMES: i64 = SAMPLE_RATE * 200 / 1000;
/// Head room given to a source that turned out to be later than the mix delay.
const LATE_MARGIN_FRAMES: i64 = CHUNK_FRAMES;
/// Safety valve: never buffer more than this per source.
const MAX_BUFFER_FRAMES: usize = (SAMPLE_RATE * 30) as usize;

/// How one source is treated in the mix.
#[derive(Clone, Copy, Debug)]
pub struct SourceSpec {
    pub gain: f32,
    /// Run the voice clean-up chain (rumble filter, noise removal, automatic
    /// level) on this source. Meant for the microphone.
    pub voice_cleanup: bool,
}

/// Timing repairs made to a source's stream. A healthy continuous source such as
/// a microphone shows zeros; `gaps` is normal for system audio, which simply
/// stops arriving whenever nothing is playing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Corrections {
    /// Times silence was left because audio resumed later than expected.
    pub gaps: u64,
    /// Times overlapping samples were discarded.
    pub drops: u64,
    /// Times the source arrived after its slot had been mixed and was delayed.
    pub late: u64,
}

struct SourceBuf {
    /// Interleaved stereo samples.
    buf: VecDeque<f32>,
    /// Timeline position of `buf[0]`; once drained, the position after the last sample.
    start: i64,
    started: bool,
    /// Extra delay applied to a source that delivers later than the mix delay.
    offset: i64,
    voice: Option<VoiceProcessor>,
    corrections: Corrections,
}

struct Inner {
    sources: Vec<SourceBuf>,
    out_pos: i64,
    mix: Vec<f32>,
    /// Blocks remaining during which the call's audio counts as still audible.
    others_hold: u32,
}

/// Call audio above this peak (about -46 dBFS) means someone else is talking.
const OTHERS_AUDIBLE: f32 = 0.005;
/// How long that state lingers after the call audio stops: 400 ms.
const OTHERS_HOLD_BLOCKS: u32 = 40;

pub enum Chunk {
    /// The timeline has not reached the requested position yet.
    NotReady,
    /// A block was consumed but falls inside a pause; nothing to encode.
    Paused,
    /// `out` holds one block of PCM.
    Ready,
}

pub struct Mixer {
    clock: OnceLock<Arc<RecClock>>,
    inner: Mutex<Inner>,
    gains: Vec<AtomicU32>,
    levels: Vec<AtomicU32>,
}

impl Mixer {
    pub fn new(specs: &[SourceSpec]) -> Self {
        let sources = specs
            .iter()
            .map(|spec| SourceBuf {
                buf: VecDeque::new(),
                start: 0,
                started: false,
                offset: 0,
                voice: spec.voice_cleanup.then(VoiceProcessor::new),
                corrections: Corrections::default(),
            })
            .collect();
        Self {
            clock: OnceLock::new(),
            inner: Mutex::new(Inner { sources, out_pos: 0, mix: vec![0.0; CHUNK_FRAMES as usize * 2], others_hold: 0 }),
            gains: specs.iter().map(|s| AtomicU32::new(s.gain.to_bits())).collect(),
            levels: specs.iter().map(|_| AtomicU32::new(0)).collect(),
        }
    }

    /// Timing repairs made to a source so far.
    pub fn corrections(&self, source: usize) -> Corrections {
        self.inner.lock().unwrap().sources[source].corrections
    }

    /// Starts the timeline. Packets pushed before this are discarded, which lets
    /// the capture devices warm up before the recording begins.
    pub fn start(&self, clock: Arc<RecClock>) {
        let _ = self.clock.set(clock);
    }

    pub fn set_gain(&self, source: usize, gain: f32) {
        self.gains[source].store(gain.to_bits(), Ordering::Relaxed);
    }

    /// Recent peak level of a source after gain, 0.0..=1.0+.
    pub fn level(&self, source: usize) -> f32 {
        f32::from_bits(self.levels[source].load(Ordering::Relaxed))
    }

    /// Places a packet of interleaved stereo samples captured at `ts_hns`.
    pub fn push(&self, source: usize, ts_hns: i64, discontinuity: bool, samples: &[f32]) {
        let Some(clock) = self.clock.get() else { return };
        let mut samples = samples;
        let mut frames = (samples.len() / 2) as i64;
        let mut raw = clock.frames_at(ts_hns);
        if frames == 0 || raw + frames <= 0 {
            return; // captured before the recording started
        }
        if raw < 0 {
            let cut = (-raw) as usize;
            samples = &samples[cut * 2..];
            frames -= cut as i64;
            raw = 0;
        }

        let mut inner = self.inner.lock().unwrap();
        let out_pos = inner.out_pos;
        let s = &mut inner.sources[source];
        let cursor = s.start + (s.buf.len() / 2) as i64;
        let wanted = raw + s.offset;

        let mut place = cursor;
        let mut skip = 0usize;
        if !s.started {
            s.started = true;
            place = wanted;
        } else if discontinuity || (wanted - cursor).abs() > RESYNC_FRAMES {
            if wanted >= cursor {
                place = wanted; // a gap: leave it silent
                s.corrections.gaps += 1;
            } else {
                skip = (cursor - wanted).min(frames) as usize; // overlap: drop it
                s.corrections.drops += 1;
            }
        }

        if place < out_pos {
            // The mixer already passed this position. Rather than losing audio,
            // delay this source for good by the amount it was late.
            s.offset += out_pos - place + LATE_MARGIN_FRAMES;
            place = out_pos + LATE_MARGIN_FRAMES;
            s.corrections.late += 1;
        }

        if s.buf.is_empty() {
            s.start = place;
        } else if place > cursor {
            let pad = ((place - cursor) * 2) as usize;
            s.buf.extend(std::iter::repeat_n(0.0, pad));
        }
        s.buf.extend(samples[skip * 2..].iter().copied());

        if s.buf.len() > MAX_BUFFER_FRAMES * 2 {
            let excess = s.buf.len() - MAX_BUFFER_FRAMES * 2;
            s.buf.drain(..excess);
            s.start += (excess / 2) as i64;
        }
    }

    /// Mixes the next 10 ms block if the timeline has reached `target`.
    pub fn next_chunk(&self, target: i64, out: &mut [i16]) -> Chunk {
        let Some(clock) = self.clock.get() else { return Chunk::NotReady };
        let mut inner = self.inner.lock().unwrap();
        let chunk_start = inner.out_pos;
        if chunk_start + CHUNK_FRAMES > target {
            return Chunk::NotReady;
        }

        let Inner { sources, mix, out_pos, others_hold } = &mut *inner;
        mix.fill(0.0);

        // Plain sources (the call's audio) first, so that by the time a voice
        // source is processed we know whether other people are being heard.
        let plain = (0..sources.len()).filter(|&i| sources[i].voice.is_none());
        let voices = (0..sources.len()).filter(|&i| sources[i].voice.is_some());
        let order: Vec<usize> = plain.chain(voices).collect();
        let mut others_peak = 0f32;

        for i in order {
            let s = &mut sources[i];
            let gain = f32::from_bits(self.gains[i].load(Ordering::Relaxed));
            let mut peak = 0f32;

            if !s.buf.is_empty() && s.start < chunk_start {
                let stale = (((chunk_start - s.start) * 2) as usize).min(s.buf.len());
                s.buf.drain(..stale);
                s.start += (stale / 2) as i64;
            }
            // This source's part of the block; silent wherever it has no data.
            let mut block = [0f32; BLOCK * 2];
            let mut audible = false;
            if !s.buf.is_empty() && s.start >= chunk_start && s.start < chunk_start + CHUNK_FRAMES {
                let off = (s.start - chunk_start) as usize;
                let n = (BLOCK - off).min(s.buf.len() / 2);
                for (slot, v) in block[off * 2..].iter_mut().zip(s.buf.drain(..n * 2)) {
                    *slot = v;
                }
                s.start += n as i64;
                audible = true;
            }
            if let Some(voice) = &mut s.voice {
                // Other people count as talking from the moment the call's audio
                // is audible until a little after it stops: the sound takes time
                // to leave the speakers and the room keeps ringing briefly.
                if others_peak > OTHERS_AUDIBLE {
                    *others_hold = OTHERS_HOLD_BLOCKS;
                }
                let others_talking = *others_hold > 0;

                // Fed every block, gaps included, so the noise model and the
                // gain keep following the real signal. A voice source is mono
                // (the same signal on both channels).
                let mut mono = [0f32; BLOCK];
                for (m, frame) in mono.iter_mut().zip(block.chunks_exact(2)) {
                    *m = frame[0];
                }
                voice.process(&mut mono, others_talking);
                for (frame, m) in block.chunks_exact_mut(2).zip(mono.iter()) {
                    frame[0] = *m;
                    frame[1] = *m;
                }
                audible = true;
            }
            if audible {
                if s.voice.is_none() {
                    // Judged before the recording volume: what matters is what
                    // actually came out of the speakers.
                    others_peak = block.iter().fold(others_peak, |m, v| m.max(v.abs()));
                }
                for (out, v) in mix.iter_mut().zip(block.iter()) {
                    let v = v * gain;
                    peak = peak.max(v.abs());
                    *out += v;
                }
            }

            let old = f32::from_bits(self.levels[i].load(Ordering::Relaxed));
            self.levels[i].store(peak.max(old * 0.93).to_bits(), Ordering::Relaxed);
        }
        *others_hold = others_hold.saturating_sub(1);
        *out_pos += CHUNK_FRAMES;

        if clock.media_frames(chunk_start).is_none() {
            return Chunk::Paused;
        }
        for (o, &v) in out.iter_mut().zip(mix.iter()) {
            *o = (soft_limit(v) * 32767.0) as i16;
        }
        Chunk::Ready
    }
}

/// Transparent below the knee, smoothly saturating above it, so two loud sources
/// summing past full scale do not produce hard digital clipping.
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if !a.is_finite() {
        0.0
    } else if a <= KNEE {
        x
    } else {
        (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh()).copysign(x)
    }
}

/// Body of the mixer thread. Runs until `stop_hns` becomes non-zero, then mixes
/// everything up to that instant and returns.
pub fn run_mixer(
    mixer: Arc<Mixer>,
    clock: Arc<RecClock>,
    encoder: Arc<Encoder>,
    stop_hns: Arc<AtomicI64>,
    errors: Arc<ErrorSlot>,
) {
    crate::boost_audio_thread();
    // Keep the PC from going to sleep while recording. (The video thread also
    // keeps the display on; a sound-only recording has no video thread.)
    // Windows drops the request when this thread exits.
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
    }
    let mut pcm = vec![0i16; CHUNK_FRAMES as usize * 2];
    loop {
        let stop_at = stop_hns.load(Ordering::Relaxed);
        if stop_at == 0 {
            let before = Instant::now();
            thread::sleep(Duration::from_millis(10));
            if before.elapsed() > Duration::from_millis(80) {
                // The whole process was stalled. Let the capture threads hand over
                // their backlog before reading the timeline.
                thread::sleep(Duration::from_millis(40));
            }
        }
        let target = if stop_at != 0 {
            clock.frames_at(stop_at)
        } else {
            clock.frames_at(qpc_hns()) - MIX_DELAY_FRAMES
        };
        loop {
            match mixer.next_chunk(target, &mut pcm) {
                Chunk::NotReady => break,
                Chunk::Paused => {}
                Chunk::Ready => {
                    if let Err(e) = encoder.write_audio(&pcm) {
                        errors.set(format!("audio encoding failed: {e:#}"));
                        return;
                    }
                }
            }
        }
        if stop_at != 0 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::frames_to_hns;

    fn mixer(sources: usize) -> Mixer {
        let m = Mixer::new(&vec![SourceSpec { gain: 1.0, voice_cleanup: false }; sources]);
        m.start(Arc::new(RecClock::new(0)));
        m
    }

    #[test]
    fn corrections_are_counted_per_kind() {
        let m = mixer(1);
        m.push(0, frames_to_hns(0), false, &packet(480, 0.5));
        m.push(0, frames_to_hns(480), false, &packet(480, 0.5));
        assert_eq!(m.corrections(0), Corrections::default(), "a steady stream needs no repair");
        m.push(0, frames_to_hns(48_000), false, &packet(480, 0.5)); // resumed a second later
        assert_eq!(m.corrections(0), Corrections { gaps: 1, drops: 0, late: 0 });
        m.push(0, frames_to_hns(44_000), false, &packet(480, 0.5)); // stamped in the past
        assert_eq!(m.corrections(0), Corrections { gaps: 1, drops: 1, late: 0 });
    }

    #[test]
    fn voice_cleanup_keeps_the_stream_gapless_and_mono() {
        let m = Mixer::new(&[SourceSpec { gain: 1.0, voice_cleanup: true }]);
        m.start(Arc::new(RecClock::new(0)));
        // One second of a 200 Hz tone, left channel only as a worst case.
        for block in 0..100i64 {
            let samples: Vec<f32> = (0..480)
                .flat_map(|n| {
                    let t = (block * 480 + n) as f32 / 48_000.0;
                    [(2.0 * std::f32::consts::PI * 200.0 * t).sin() * 0.3, 0.3]
                })
                .collect();
            m.push(0, frames_to_hns(block * 480), false, &samples);
        }
        let out = pull(&m, 48_000);
        assert_eq!(out.len(), 48_000 * 2);
        assert!(out.chunks_exact(2).all(|f| f[0] == f[1]), "a voice source is centred");
        assert!(out[20_000..].iter().any(|&v| v != 0), "audio comes through the chain");
    }

    fn packet(frames: usize, value: f32) -> Vec<f32> {
        vec![value; frames * 2]
    }

    fn pull(m: &Mixer, target: i64) -> Vec<i16> {
        let mut all = Vec::new();
        let mut out = vec![0i16; CHUNK_FRAMES as usize * 2];
        while let Chunk::Ready = m.next_chunk(target, &mut out) {
            all.extend_from_slice(&out);
        }
        all
    }

    #[test]
    fn contiguous_packets_come_out_gapless() {
        let m = mixer(1);
        m.push(0, frames_to_hns(0), false, &packet(480, 0.5));
        m.push(0, frames_to_hns(480), false, &packet(480, 0.5));
        let out = pull(&m, 960);
        assert_eq!(out.len(), 960 * 2);
        assert!(out.iter().all(|&v| v == (0.5 * 32767.0) as i16));
    }

    #[test]
    fn silence_gap_in_loopback_stays_silent_and_in_place() {
        let m = mixer(1);
        m.push(0, frames_to_hns(0), false, &packet(480, 0.5));
        // Nothing for one second, then audio resumes.
        m.push(0, frames_to_hns(48_480), false, &packet(480, 0.25));
        let out = pull(&m, 48_960);
        assert_eq!(out.len(), 48_960 * 2);
        assert_eq!(out[0], (0.5 * 32767.0) as i16);
        assert!(out[480 * 2..48_480 * 2].iter().all(|&v| v == 0));
        assert_eq!(out[48_480 * 2], (0.25 * 32767.0) as i16);
    }

    #[test]
    fn two_sources_are_summed() {
        let m = mixer(2);
        m.push(0, 0, false, &packet(480, 0.25));
        m.push(1, 0, false, &packet(480, 0.25));
        let out = pull(&m, 480);
        assert!(out.iter().all(|&v| v == (0.5 * 32767.0) as i16));
    }

    #[test]
    fn small_timestamp_jitter_does_not_tear_the_stream() {
        let m = mixer(1);
        m.push(0, frames_to_hns(0), false, &packet(480, 0.5));
        // 3 ms late timestamp: still treated as contiguous.
        m.push(0, frames_to_hns(480 + 144), false, &packet(480, 0.5));
        let out = pull(&m, 960);
        assert!(out.iter().all(|&v| v == (0.5 * 32767.0) as i16));
    }

    #[test]
    fn late_source_is_delayed_not_dropped() {
        let m = mixer(1);
        // The mixer has already produced a second of output.
        assert!(pull(&m, 48_000).iter().all(|&v| v == 0));
        // A packet stamped half a second ago arrives.
        m.push(0, frames_to_hns(24_000), false, &packet(480, 0.5));
        m.push(0, frames_to_hns(24_480), false, &packet(480, 0.5));
        let out = pull(&m, 48_000 + 480 * 4);
        let loud = out.iter().filter(|&&v| v != 0).count();
        assert_eq!(loud, 960 * 2, "both packets must survive, contiguous");
    }

    #[test]
    fn audio_before_recording_start_is_discarded() {
        let m = mixer(1);
        m.push(0, frames_to_hns(-960), false, &packet(480, 0.5));
        m.push(0, frames_to_hns(-240), false, &packet(480, 0.5));
        let out = pull(&m, 480);
        assert_eq!(out[..240 * 2].iter().filter(|&&v| v != 0).count(), 240 * 2);
        assert!(out[240 * 2..].iter().all(|&v| v == 0));
    }

    #[test]
    fn limiter_never_exceeds_full_scale() {
        for x in [-4.0f32, -1.0, -0.8, 0.0, 0.5, 0.9, 1.5, 10.0] {
            assert!(soft_limit(x).abs() <= 1.0);
        }
        assert_eq!(soft_limit(0.5), 0.5);
        assert_eq!(soft_limit(f32::NAN), 0.0);
    }
}
