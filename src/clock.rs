//! The single clock every part of the recorder agrees on.
//!
//! Windows Graphics Capture and WASAPI both timestamp against
//! QueryPerformanceCounter, so we express everything in QPC time (100 ns units)
//! and convert to audio frames at 48 kHz when a sample position is needed.
//!
//! Pausing is modelled as a list of removed intervals on that timeline. Audio and
//! video both map "source time" to "media time" through the same list, so a pause
//! can never shift one stream against the other.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

pub const SAMPLE_RATE: i64 = 48_000;
/// The mixer works in 10 ms blocks.
pub const CHUNK_FRAMES: i64 = 480;
pub const HNS_PER_SEC: i64 = 10_000_000;

/// Current QPC time in 100 ns units.
pub fn qpc_hns() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    });
    let mut counter = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    ((counter as i128) * (HNS_PER_SEC as i128) / (freq as i128)) as i64
}

pub fn frames_to_hns(frames: i64) -> i64 {
    ((frames as i128) * (HNS_PER_SEC as i128) / (SAMPLE_RATE as i128)) as i64
}

pub struct RecClock {
    t0_hns: i64,
    /// Removed intervals in source frames, `[start, end)`. Boundaries are multiples
    /// of `CHUNK_FRAMES` so a mixer block is always wholly kept or wholly dropped.
    pauses: Mutex<Vec<(i64, Option<i64>)>>,
    paused: AtomicBool,
}

impl RecClock {
    pub fn new(t0_hns: i64) -> Self {
        Self { t0_hns, pauses: Mutex::new(Vec::new()), paused: AtomicBool::new(false) }
    }

    /// Source position (audio frames since recording start) of a QPC timestamp.
    pub fn frames_at(&self, hns: i64) -> i64 {
        (((hns - self.t0_hns) as i128) * (SAMPLE_RATE as i128) / (HNS_PER_SEC as i128)) as i64
    }

    pub fn now_frames(&self) -> i64 {
        self.frames_at(qpc_hns())
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        let now = self.now_frames().max(0);
        let pos = (now + CHUNK_FRAMES - 1) / CHUNK_FRAMES * CHUNK_FRAMES;
        let mut pauses = self.pauses.lock().unwrap();
        let open = matches!(pauses.last(), Some((_, None)));
        if paused && !open {
            pauses.push((pos, None));
        } else if !paused && open {
            let last = pauses.last_mut().unwrap();
            last.1 = Some(pos.max(last.0));
        }
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Media position for a source position, or `None` if that instant was paused.
    pub fn media_frames(&self, src: i64) -> Option<i64> {
        let pauses = self.pauses.lock().unwrap();
        let mut removed = 0;
        for &(start, end) in pauses.iter() {
            if src < start {
                break;
            }
            match end {
                Some(end) if src >= end => removed += end - start,
                _ => return None,
            }
        }
        Some(src - removed)
    }

    /// Like [`media_frames`], but a paused instant maps to where the pause began.
    pub fn media_frames_clamped(&self, src: i64) -> i64 {
        let pauses = self.pauses.lock().unwrap();
        let mut removed = 0;
        for &(start, end) in pauses.iter() {
            if src < start {
                break;
            }
            match end {
                Some(end) if src >= end => removed += end - start,
                _ => return start - removed,
            }
        }
        src - removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_intervals_remove_time() {
        let clock = RecClock::new(0);
        {
            let mut p = clock.pauses.lock().unwrap();
            p.push((480, Some(960)));
            p.push((4800, None));
        }
        assert_eq!(clock.media_frames(0), Some(0));
        assert_eq!(clock.media_frames(479), Some(479));
        assert_eq!(clock.media_frames(480), None);
        assert_eq!(clock.media_frames(959), None);
        assert_eq!(clock.media_frames(960), Some(480));
        assert_eq!(clock.media_frames(4799), Some(4319));
        assert_eq!(clock.media_frames(5000), None);
        assert_eq!(clock.media_frames_clamped(700), 480);
        assert_eq!(clock.media_frames_clamped(5000), 4320);
    }

    #[test]
    fn frame_conversions_round_trip() {
        assert_eq!(frames_to_hns(48_000), HNS_PER_SEC);
        let clock = RecClock::new(1_000);
        assert_eq!(clock.frames_at(1_000 + HNS_PER_SEC), 48_000);
    }
}
