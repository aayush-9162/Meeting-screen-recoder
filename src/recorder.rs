//! Ties capture, mixing and encoding together into one recording session.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use windows::Win32::Media::timeBeginPeriod;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::ErrorSlot;
use crate::audio::{AudioKind, AudioSourceConfig, SourceStatus, spawn_capture};
use crate::capture::Capture;
use crate::clock::{RecClock, frames_to_hns, qpc_hns};
use crate::encoder::{self, Encoder, EncoderConfig, VideoConfig};
use crate::mixer::{Corrections, Mixer, SourceSpec, run_mixer};
use crate::sources::{self, Source, Target};
use crate::video::{TickerContext, VideoShared, run_ticker};

#[derive(Clone, Debug)]
pub struct RecorderConfig {
    /// Record sound only: no screen capture, and the file is an `.m4a`.
    /// `source` and the video settings are ignored.
    pub audio_only: bool,
    pub source: Source,
    pub output: PathBuf,
    pub fps: u32,
    /// Frames taller than this are scaled down. 0 keeps the source size.
    pub max_height: u32,
    /// Bits per second; `None` picks a value from the resolution and frame rate.
    pub video_bitrate: Option<u32>,
    /// Multiplier on the automatic bitrate (ignored when `video_bitrate` is set).
    pub bitrate_scale: f32,
    pub audio_bitrate: u32,
    pub system_audio: bool,
    /// Playback device id to record; `None` follows the default device.
    pub system_device: Option<String>,
    pub system_gain: f32,
    pub mic: bool,
    /// Recording device id; `None` follows the default device.
    pub mic_device: Option<String>,
    pub mic_gain: f32,
    /// Clean the microphone the way a meeting app does: remove rumble and
    /// background noise and even out the level.
    pub voice_cleanup: bool,
    pub echo_cancel: bool,
    pub cursor: bool,
    /// Write fragmented MP4, which is saved to disk continuously: if the PC
    /// crashes or loses power, everything up to the last second still plays.
    /// A classic MP4 (`false`) is unreadable unless it is finished properly.
    pub crash_safe: bool,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            audio_only: false,
            source: Source::Auto,
            output: default_output_path(),
            fps: 30,
            max_height: 1080,
            video_bitrate: None,
            bitrate_scale: 1.0,
            audio_bitrate: 160_000,
            system_audio: true,
            system_device: None,
            system_gain: 1.0,
            mic: true,
            mic_device: None,
            mic_gain: 1.0,
            voice_cleanup: true,
            echo_cancel: false,
            cursor: true,
            crash_safe: true,
        }
    }
}

/// File extension for a recording: `m4a` for sound only, `mp4` with video.
/// Both are the same container; the extension tells players what to expect.
pub fn file_extension(audio_only: bool) -> &'static str {
    if audio_only { "m4a" } else { "mp4" }
}

/// `Meet_2026-01-31_14-05-09.mp4` (or `.m4a`), from the local time.
pub fn timestamped_file_name(audio_only: bool) -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "Meet_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.{}",
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond,
        file_extension(audio_only)
    )
}

/// `%USERPROFILE%\Videos\MeetRec\Meet_2026-01-31_14-05-09.mp4`
pub fn default_output_path() -> PathBuf {
    default_output_dir().join(timestamped_file_name(false))
}

pub fn default_output_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join("Videos").join("MeetRec")
}

/// Returns `path` (with `default_extension` added if it has none), or if that
/// file already exists, the first free "name (2).mp4", "name (3).mp4", ...
pub fn free_output_path(path: &Path, default_extension: &str) -> PathBuf {
    let mut path = path.to_path_buf();
    if path.extension().is_none() {
        path.set_extension(default_extension);
    }
    if !path.exists() {
        return path;
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let extension = path.extension().unwrap_or_default().to_string_lossy().into_owned();
    (2..)
        .map(|n| path.with_file_name(format!("{stem} ({n}).{extension}")))
        .find(|candidate| !candidate.exists())
        .expect("an unused file name exists")
}

/// Output size for a source: scaled to `max_height` if taller, capped at the
/// 4096-pixel width hardware H.264 encoders accept, and even in both dimensions.
pub fn output_size(src_w: u32, src_h: u32, max_height: u32) -> (u32, u32) {
    let (mut w, mut h) = (src_w.max(2) as u64, src_h.max(2) as u64);
    if max_height > 0 && h > max_height as u64 {
        w = w * max_height as u64 / h;
        h = max_height as u64;
    }
    if w > 4096 {
        h = h * 4096 / w;
        w = 4096;
    }
    (((w as u32) & !1).max(2), ((h as u32) & !1).max(2))
}

/// A bitrate that keeps faces and shared slides clear at this size and rate:
/// about 3.1 Mbit/s for 1080p30, an upper bound of roughly 1.4 GB per hour.
/// The encoder runs in variable bitrate mode, so a still screen uses far less.
pub fn default_video_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    let bits = width as u64 * height as u64 * fps as u64 * 5 / 100;
    bits.clamp(1_000_000, 20_000_000) as u32
}

#[derive(Clone, Debug)]
pub struct AudioSourceStats {
    pub kind: AudioKind,
    pub device: String,
    pub connected: bool,
    /// Recent peak, 0.0 (silent) to 1.0 (full scale).
    pub level: f32,
    /// Timing repairs made to this source's stream so far.
    pub corrections: Corrections,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Stats {
    /// Recorded time, excluding pauses.
    pub elapsed: Duration,
    pub paused: bool,
    pub frames: u64,
    pub skipped_frames: u64,
    pub file_size: u64,
    pub audio: Vec<AudioSourceStats>,
    /// The recorded window was closed.
    pub source_closed: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Summary {
    pub path: PathBuf,
    pub duration: Duration,
    pub frames: u64,
    pub skipped_frames: u64,
    pub file_size: u64,
    /// Final per-source state, including timing repairs.
    pub audio: Vec<AudioSourceStats>,
}


struct AudioSource {
    kind: AudioKind,
    status: Arc<SourceStatus>,
    thread: Option<JoinHandle<()>>,
}

pub struct Recorder {
    output: PathBuf,
    description: String,
    audio_only: bool,
    width: u32,
    height: u32,
    fps: u32,
    video_bitrate: u32,

    clock: Option<Arc<RecClock>>,
    shared: Arc<VideoShared>,
    errors: Arc<ErrorSlot>,
    encoder: Option<Arc<Encoder>>,
    mixer: Option<Arc<Mixer>>,
    capture: Option<Capture>,

    stop_video: Arc<AtomicBool>,
    stop_audio: Arc<AtomicBool>,
    mixer_stop_hns: Arc<AtomicI64>,
    ticker_thread: Option<JoinHandle<()>>,
    mixer_thread: Option<JoinHandle<()>>,
    audio_sources: Vec<AudioSource>,

    final_frames: i64,
    finished: bool,
}

fn init_process() -> Result<()> {
    unsafe {
        // Fails harmlessly if this thread already belongs to another apartment.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| {
        encoder::startup().map_err(|e| format!("{e:#}"))?;
        // 1 ms timer resolution so the frame ticker and mixer wake on time.
        unsafe {
            timeBeginPeriod(1);
        }
        Ok(())
    })
    .clone()
    .map_err(|e| anyhow!(e))
}

impl Recorder {
    /// Starts recording. Returns once the first frame has been captured and the
    /// encoder is running.
    ///
    /// An existing file is never overwritten: if `cfg.output` is taken, a
    /// numbered name next to it is used instead (see [`Recorder::output_path`]).
    pub fn start(mut cfg: RecorderConfig) -> Result<Recorder> {
        if cfg.audio_only {
            ensure!(cfg.system_audio || cfg.mic, "nothing to record: system audio and the microphone are both turned off");
        } else {
            ensure!((1..=60).contains(&cfg.fps), "frame rate must be between 1 and 60");
        }
        cfg.output = free_output_path(&cfg.output, file_extension(cfg.audio_only));
        let output = cfg.output.clone();
        let result = Self::start_inner(cfg);
        if result.is_err() {
            // Nothing was recorded; do not leave an empty file behind. The path
            // was free a moment ago, so this cannot delete an older recording.
            let _ = std::fs::remove_file(&output);
        }
        result
    }

    fn start_inner(cfg: RecorderConfig) -> Result<Recorder> {
        init_process()?;

        // Sound-only recordings never touch the screen.
        let resolved = if cfg.audio_only { None } else { Some(sources::resolve(&cfg.source)?) };
        if let Some(dir) = cfg.output.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create folder {}", dir.display()))?;
        }

        let mut rec = Recorder {
            output: cfg.output.clone(),
            description: resolved.as_ref().map(|r| r.description.clone()).unwrap_or_else(|| "sound only".into()),
            audio_only: cfg.audio_only,
            width: 0,
            height: 0,
            fps: cfg.fps,
            video_bitrate: 0,
            clock: None,
            shared: VideoShared::new(),
            errors: Arc::new(ErrorSlot::default()),
            encoder: None,
            mixer: None,
            capture: None,
            stop_video: Arc::new(AtomicBool::new(false)),
            stop_audio: Arc::new(AtomicBool::new(false)),
            mixer_stop_hns: Arc::new(AtomicI64::new(0)),
            ticker_thread: None,
            mixer_thread: None,
            audio_sources: Vec::new(),
            final_frames: 0,
            finished: false,
        };

        // Audio devices first: they need a moment to start delivering, and
        // anything captured before the clock starts is discarded by the mixer.
        let mut wanted: Vec<(AudioSourceConfig, SourceSpec)> = Vec::new();
        if cfg.system_audio {
            let source =
                AudioSourceConfig { kind: AudioKind::System, device_id: cfg.system_device.clone(), echo_cancel: false };
            // What the other participants sound like is already processed by
            // the meeting app; it is recorded exactly as played.
            wanted.push((source, SourceSpec { gain: cfg.system_gain, voice_cleanup: false }));
        }
        if cfg.mic {
            let source = AudioSourceConfig {
                kind: AudioKind::Mic,
                device_id: cfg.mic_device.clone(),
                echo_cancel: cfg.echo_cancel,
            };
            wanted.push((source, SourceSpec { gain: cfg.mic_gain, voice_cleanup: cfg.voice_cleanup }));
        }
        if !wanted.is_empty() {
            let specs: Vec<SourceSpec> = wanted.iter().map(|(_, spec)| *spec).collect();
            let mixer = Arc::new(Mixer::new(&specs));
            for (index, (source, _)) in wanted.into_iter().enumerate() {
                let status = Arc::new(SourceStatus::default());
                let kind = source.kind;
                let thread = spawn_capture(source, mixer.clone(), index, rec.stop_audio.clone(), status.clone());
                rec.audio_sources.push(AudioSource { kind, status, thread: Some(thread) });
            }
            rec.mixer = Some(mixer);
        }

        // Screen capture, unless this is a sound-only recording.
        let video = match &resolved {
            None => None,
            Some(resolved) => {
                rec.capture =
                    Some(Capture::start(&resolved.target, rec.shared.clone(), cfg.cursor, rec.errors.clone())?);

                let deadline = Instant::now() + Duration::from_secs(4);
                let (src_w, src_h) = loop {
                    if let Some(size) = rec.shared.frame_size() {
                        break size;
                    }
                    if rec.shared.closed.load(Ordering::Relaxed) {
                        bail!("the {} closed before recording could start", rec.description);
                    }
                    if Instant::now() > deadline {
                        bail!(
                            "no picture arrived from the {} (is it minimized or on a disconnected display?)",
                            rec.description
                        );
                    }
                    thread::sleep(Duration::from_millis(5));
                };
                let (device, context) =
                    rec.shared.device.lock().unwrap().clone().context("the capture device was not initialised")?;

                // A recording that follows the person alternates between the
                // meeting window and a whole screen. Sizing the video for the
                // screen keeps a presentation pixel-sharp; the (smaller) meeting
                // window is centred in that frame.
                let (src_w, src_h) = match &resolved.target {
                    Target::Follow(window) => window
                        .monitor()
                        .and_then(|m| Some((m.width().ok()?, m.height().ok()?)))
                        .filter(|(w, h)| *w > 0 && *h > 0)
                        .unwrap_or((src_w, src_h)),
                    _ => (src_w, src_h),
                };
                let (width, height) = output_size(src_w, src_h, cfg.max_height);
                let bitrate = cfg.video_bitrate.unwrap_or_else(|| {
                    let scaled =
                        default_video_bitrate(width, height, cfg.fps) as f64 * cfg.bitrate_scale.clamp(0.2, 5.0) as f64;
                    (scaled as u32).clamp(500_000, 40_000_000)
                });
                rec.width = width;
                rec.height = height;
                rec.video_bitrate = bitrate;
                Some((device, context, VideoConfig { width, height, fps: cfg.fps, bitrate }))
            }
        };

        let encoder = Arc::new(Encoder::new(
            &EncoderConfig {
                path: &cfg.output,
                video: video.as_ref().map(|(_, _, config)| *config),
                audio_bitrate: rec.mixer.as_ref().map(|_| cfg.audio_bitrate),
                fragmented: cfg.crash_safe,
            },
            video.as_ref().map(|(device, _, _)| device),
        )?);
        rec.encoder = Some(encoder.clone());

        // Recording starts here: this instant is time zero for audio and video.
        let clock = Arc::new(RecClock::new(qpc_hns()));
        rec.clock = Some(clock.clone());

        if let Some(mixer) = &rec.mixer {
            mixer.start(clock.clone());
            let (mixer, clock, encoder) = (mixer.clone(), clock.clone(), encoder.clone());
            let (stop, errors) = (rec.mixer_stop_hns.clone(), rec.errors.clone());
            rec.mixer_thread = Some(
                thread::Builder::new()
                    .name("meetrec-mixer".into())
                    .spawn(move || {
                        unsafe {
                            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                        }
                        run_mixer(mixer, clock, encoder, stop, errors)
                    })
                    .context("could not start the audio mixer thread")?,
            );
        }

        if let Some((device, context, config)) = video {
            let ticker = TickerContext {
                shared: rec.shared.clone(),
                encoder,
                clock,
                stop: rec.stop_video.clone(),
                errors: rec.errors.clone(),
                device,
                context,
                out_w: config.width,
                out_h: config.height,
                fps: config.fps,
            };
            rec.ticker_thread = Some(
                thread::Builder::new()
                    .name("meetrec-video".into())
                    .spawn(move || run_ticker(ticker))
                    .context("could not start the video thread")?,
            );
        }

        Ok(rec)
    }

    pub fn output_path(&self) -> &Path {
        &self.output
    }

    /// Human-readable name of what is being recorded.
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Whether this is a sound-only recording (no video stream).
    pub fn is_audio_only(&self) -> bool {
        self.audio_only
    }

    /// Encoded frame size; `(0, 0)` for a sound-only recording.
    pub fn video_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn video_bitrate(&self) -> u32 {
        self.video_bitrate
    }

    pub fn is_paused(&self) -> bool {
        self.clock.as_ref().is_some_and(|c| c.is_paused())
    }

    /// Pauses or resumes. Paused time is cut out of the file for both audio and video.
    pub fn set_paused(&self, paused: bool) {
        if let Some(clock) = &self.clock {
            clock.set_paused(paused);
        }
    }

    /// Changes a source's volume while recording (1.0 = unchanged, 0.0 = muted).
    pub fn set_gain(&self, kind: AudioKind, gain: f32) {
        if let (Some(mixer), Some(index)) = (&self.mixer, self.audio_sources.iter().position(|s| s.kind == kind)) {
            mixer.set_gain(index, gain);
        }
    }

    fn media_frames(&self) -> i64 {
        if self.finished {
            return self.final_frames;
        }
        self.clock.as_ref().map(|c| c.media_frames_clamped(c.now_frames())).unwrap_or(0)
    }

    pub fn stats(&self) -> Stats {
        let audio = self
            .audio_sources
            .iter()
            .enumerate()
            .map(|(i, s)| AudioSourceStats {
                kind: s.kind,
                device: s.status.device_name.lock().unwrap().clone(),
                connected: s.status.connected.load(Ordering::Relaxed),
                level: self.mixer.as_ref().map(|m| m.level(i)).unwrap_or(0.0),
                corrections: self.mixer.as_ref().map(|m| m.corrections(i)).unwrap_or_default(),
                error: s.status.last_error.lock().unwrap().clone(),
            })
            .collect();
        Stats {
            elapsed: Duration::from_micros((frames_to_hns(self.media_frames().max(0)) / 10) as u64),
            paused: self.is_paused(),
            frames: self.encoder.as_ref().map(|e| e.video_frames()).unwrap_or(0),
            skipped_frames: self.shared.skipped.load(Ordering::Relaxed),
            file_size: std::fs::metadata(&self.output).map(|m| m.len()).unwrap_or(0),
            audio,
            source_closed: self.shared.closed.load(Ordering::Relaxed),
            error: self.errors.get(),
        }
    }

    /// Stops recording and finishes the file.
    pub fn stop(mut self) -> Result<Summary> {
        self.shutdown()?;
        if let Some(error) = self.errors.get() {
            bail!("{error} (the part recorded before the failure was saved to {})", self.output.display());
        }
        let stats = self.stats();
        Ok(Summary {
            path: self.output.clone(),
            duration: stats.elapsed,
            frames: stats.frames,
            skipped_frames: stats.skipped_frames,
            file_size: stats.file_size,
            audio: stats.audio,
        })
    }

    fn shutdown(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.final_frames = self.media_frames();
        self.finished = true;

        // Video stops first; its last frame marks the end of the recording.
        self.stop_video.store(true, Ordering::Relaxed);
        if let Some(thread) = self.ticker_thread.take() {
            let _ = thread.join();
        }
        let stop_hns = qpc_hns();

        // Let the capture threads hand over audio up to that instant, then have
        // the mixer drain the timeline to exactly there.
        if let Some(thread) = self.mixer_thread.take() {
            thread::sleep(Duration::from_millis(120));
            self.mixer_stop_hns.store(stop_hns, Ordering::Relaxed);
            let _ = thread.join();
        }
        self.stop_audio.store(true, Ordering::Relaxed);
        for source in &mut self.audio_sources {
            if let Some(thread) = source.thread.take() {
                let _ = thread.join();
            }
        }

        drop(self.capture.take()); // stops the screen capture

        match &self.encoder {
            Some(encoder) => encoder.finalize(),
            None => Ok(()),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Dropped without `stop()` (an error path, or the app closing): still
        // stop the threads and leave a valid file behind.
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_size_keeps_small_sources_and_scales_large_ones() {
        assert_eq!(output_size(1920, 1080, 1080), (1920, 1080));
        assert_eq!(output_size(2560, 1440, 1080), (1920, 1080));
        assert_eq!(output_size(3840, 2160, 0), (3840, 2160));
        assert_eq!(output_size(5120, 1440, 0), (4096, 1152));
        assert_eq!(output_size(1283, 721, 1080), (1282, 720));
    }

    #[test]
    fn existing_recordings_are_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("meetrec-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wanted = dir.join("call.mp4");
        assert_eq!(free_output_path(&wanted, "mp4"), wanted);
        assert_eq!(free_output_path(&dir.join("call"), "mp4"), wanted, "extension is added");
        assert_eq!(free_output_path(&dir.join("call"), "m4a"), dir.join("call.m4a"), "sound-only extension");
        assert_eq!(free_output_path(&wanted, "m4a"), wanted, "a given extension is kept");
        std::fs::write(&wanted, b"x").unwrap();
        assert_eq!(free_output_path(&wanted, "mp4"), dir.join("call (2).mp4"));
        std::fs::write(dir.join("call (2).mp4"), b"x").unwrap();
        assert_eq!(free_output_path(&wanted, "mp4"), dir.join("call (3).mp4"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn default_bitrate_scales_with_resolution_and_is_bounded() {
        assert_eq!(default_video_bitrate(1920, 1080, 30), 3_110_400);
        assert_eq!(default_video_bitrate(320, 240, 5), 1_000_000);
        assert_eq!(default_video_bitrate(4096, 2304, 60), 20_000_000);
    }
}
