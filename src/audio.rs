//! WASAPI capture threads: one for system audio (loopback of a playback device)
//! and one for the microphone.
//!
//! Each thread asks Windows for 48 kHz float audio (the shared-mode engine
//! resamples for us), converts to stereo, and hands packets to the mixer with
//! their QPC timestamp. A thread survives its device disappearing: it reopens the
//! device, and when it follows the system default it also notices the default
//! changing, e.g. headphones being plugged in halfway through a meeting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use wasapi::{
    AudioClientProperties, DeviceEnumerator, Direction, SampleType, StreamCategory, StreamMode, WaveFormat,
    initialize_mta,
};

use crate::clock::{HNS_PER_SEC, SAMPLE_RATE, qpc_hns};
use crate::mixer::Mixer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioKind {
    /// Everything played through a playback device ("what you hear").
    System,
    /// A recording device.
    Mic,
}

impl AudioKind {
    fn direction(self) -> Direction {
        match self {
            AudioKind::System => Direction::Render,
            AudioKind::Mic => Direction::Capture,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AudioKind::System => "system audio",
            AudioKind::Mic => "microphone",
        }
    }
}

#[derive(Clone, Debug)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Lists the active playback devices (`System`) or recording devices (`Mic`).
pub fn list_devices(kind: AudioKind) -> Result<Vec<AudioDeviceInfo>> {
    let _ = initialize_mta();
    let enumerator = DeviceEnumerator::new().map_err(|e| anyhow!("{e}"))?;
    let default_id = enumerator.get_default_device(kind.direction()).ok().and_then(|d| d.get_id().ok());
    let collection = enumerator.get_device_collection(kind.direction()).map_err(|e| anyhow!("{e}"))?;
    let mut devices = Vec::new();
    for device in &collection {
        let Ok(device) = device else { continue };
        let Ok(id) = device.get_id() else { continue };
        let name = device.get_friendlyname().unwrap_or_else(|_| "Unknown device".into());
        let is_default = default_id.as_deref() == Some(id.as_str());
        devices.push(AudioDeviceInfo { id, name, is_default });
    }
    Ok(devices)
}

/// Finds a device whose name contains `needle` (case-insensitive) and returns its id.
pub fn find_device(kind: AudioKind, needle: &str) -> Result<String> {
    let needle_lower = needle.to_lowercase();
    let devices = list_devices(kind)?;
    devices
        .iter()
        .find(|d| d.name.to_lowercase() == needle_lower)
        .or_else(|| devices.iter().find(|d| d.name.to_lowercase().contains(&needle_lower)))
        .map(|d| d.id.clone())
        .with_context(|| format!("no {} device matches \"{needle}\"", kind.label()))
}

#[derive(Clone, Debug)]
pub struct AudioSourceConfig {
    pub kind: AudioKind,
    /// Endpoint id, or `None` to follow the system default device.
    pub device_id: Option<String>,
    /// Ask Windows for its communications processing (echo cancellation) on the mic.
    pub echo_cancel: bool,
}

/// What a capture thread is currently doing, for display.
#[derive(Default)]
pub struct SourceStatus {
    pub device_name: Mutex<String>,
    pub connected: AtomicBool,
    pub last_error: Mutex<Option<String>>,
}

pub fn spawn_capture(
    cfg: AudioSourceConfig,
    mixer: Arc<Mixer>,
    source_index: usize,
    stop: Arc<AtomicBool>,
    status: Arc<SourceStatus>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(format!("meetrec-{}", if cfg.kind == AudioKind::System { "loopback" } else { "mic" }))
        .spawn(move || {
            let _ = initialize_mta();
            crate::boost_audio_thread();
            while !stop.load(Ordering::Relaxed) {
                match run_session(&cfg, &mixer, source_index, &stop, &status) {
                    Ok(SessionEnd::Stopped) => break,
                    Ok(SessionEnd::DeviceChanged) => {}
                    Err(e) => {
                        status.connected.store(false, Ordering::Relaxed);
                        *status.last_error.lock().unwrap() = Some(format!("{e:#}"));
                        // Device unplugged or busy: retry until it comes back.
                        let retry_at = Instant::now() + Duration::from_millis(750);
                        while Instant::now() < retry_at && !stop.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            }
            status.connected.store(false, Ordering::Relaxed);
        })
        .expect("failed to spawn audio capture thread")
}

enum SessionEnd {
    Stopped,
    DeviceChanged,
}

fn run_session(
    cfg: &AudioSourceConfig,
    mixer: &Mixer,
    source_index: usize,
    stop: &AtomicBool,
    status: &SourceStatus,
) -> Result<SessionEnd> {
    let direction = cfg.kind.direction();
    let enumerator = DeviceEnumerator::new().map_err(|e| anyhow!("{e}"))?;
    let device = match &cfg.device_id {
        Some(id) => enumerator.get_device(id).map_err(|e| anyhow!("device not available: {e}"))?,
        None => enumerator
            .get_default_device(direction)
            .map_err(|e| anyhow!("no default {} device: {e}", cfg.kind.label()))?,
    };
    let device_id = device.get_id().map_err(|e| anyhow!("{e}"))?;
    let device_name = device.get_friendlyname().unwrap_or_else(|_| "Unknown device".into());

    let mut client = device.get_iaudioclient().map_err(|e| anyhow!("{e}"))?;

    // System audio: let Windows fold whatever the device plays (stereo, 5.1, ...)
    // down to stereo. Microphone: take the device's own channels and fold them to
    // mono ourselves, so a mono mic never ends up in the left ear only.
    let channels = match cfg.kind {
        AudioKind::System => 2usize,
        AudioKind::Mic => {
            let native = client.get_mixformat().map(|f| f.get_nchannels() as usize).unwrap_or(2);
            native.clamp(1, 8)
        }
    };
    let format = WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, channels, None);

    if cfg.kind == AudioKind::Mic && cfg.echo_cancel {
        let properties = AudioClientProperties::new().set_category(StreamCategory::Communications);
        let _ = client.set_properties(properties);
    }

    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: HNS_PER_SEC };
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .map_err(|e| anyhow!("could not open \"{device_name}\": {e}"))?;

    if cfg.kind == AudioKind::Mic && cfg.echo_cancel && client.is_aec_supported().unwrap_or(false) {
        // Use what the speakers play as the echo reference.
        if let (Ok(control), Ok(render)) = (client.get_aec_control(), enumerator.get_default_device(Direction::Render))
            && let Ok(render_id) = render.get_id()
        {
            let _ = control.set_echo_cancellation_render_endpoint(Some(render_id));
        }
    }

    let event = client.set_get_eventhandle().map_err(|e| anyhow!("{e}"))?;
    let buffer_frames = client.get_buffer_size().map_err(|e| anyhow!("{e}"))? as usize;
    let capture = client.get_audiocaptureclient().map_err(|e| anyhow!("{e}"))?;
    client.start_stream().map_err(|e| anyhow!("{e}"))?;

    *status.device_name.lock().unwrap() = device_name;
    *status.last_error.lock().unwrap() = None;
    status.connected.store(true, Ordering::Relaxed);

    let frame_bytes = channels * 4;
    let mut bytes = vec![0u8; buffer_frames.max(4800) * frame_bytes];
    let mut stereo: Vec<f32> = Vec::with_capacity(buffer_frames.max(4800) * 2);
    let mut last_default_check = Instant::now();

    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = client.stop_stream();
            return Ok(SessionEnd::Stopped);
        }

        // A loopback stream raises no events while nothing is playing, so a
        // timeout here is normal and not an error.
        let _ = event.wait_for_event(50);

        loop {
            match capture.get_next_packet_size().map_err(|e| anyhow!("{e}"))? {
                Some(n) if n > 0 => {}
                _ => break,
            }
            let (frames, info) = capture.read_from_device(&mut bytes).map_err(|e| anyhow!("{e}"))?;
            if frames == 0 {
                break;
            }
            let frames = frames as usize;
            let now = qpc_hns();
            let duration = frames as i64 * HNS_PER_SEC / SAMPLE_RATE;
            let stamp = info.timestamp as i64;
            let stamp_ok = !info.flags.timestamp_error && stamp > 0 && (now - stamp).abs() < 2 * HNS_PER_SEC;
            let ts = if stamp_ok { stamp } else { now - duration };

            to_stereo(&bytes[..frames * frame_bytes], channels, cfg.kind, &mut stereo);
            mixer.push(source_index, ts, info.flags.data_discontinuity, &stereo);
        }

        if cfg.device_id.is_none() && last_default_check.elapsed() > Duration::from_secs(1) {
            last_default_check = Instant::now();
            if let Ok(current) = enumerator.get_default_device(direction).and_then(|d| d.get_id())
                && current != device_id
            {
                let _ = client.stop_stream();
                return Ok(SessionEnd::DeviceChanged);
            }
        }
    }
}

/// Converts little-endian f32 frames with `channels` channels to interleaved stereo.
fn to_stereo(bytes: &[u8], channels: usize, kind: AudioKind, out: &mut Vec<f32>) {
    out.clear();
    for frame in bytes.chunks_exact(channels * 4) {
        let sample = |c: usize| {
            let v = f32::from_le_bytes([frame[c * 4], frame[c * 4 + 1], frame[c * 4 + 2], frame[c * 4 + 3]]);
            if v.is_finite() { v } else { 0.0 }
        };
        let (left, right) = match (kind, channels) {
            (_, 1) => (sample(0), sample(0)),
            (AudioKind::System, _) => (sample(0), sample(1)),
            (AudioKind::Mic, n) => {
                let mono = (0..n).map(sample).sum::<f32>() / n as f32;
                (mono, mono)
            }
        };
        out.push(left);
        out.push(right);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn mono_mic_goes_to_both_ears() {
        let mut out = Vec::new();
        to_stereo(&bytes(&[0.5, -0.25]), 1, AudioKind::Mic, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -0.25, -0.25]);
    }

    #[test]
    fn stereo_mic_is_folded_to_centre() {
        let mut out = Vec::new();
        to_stereo(&bytes(&[1.0, 0.0]), 2, AudioKind::Mic, &mut out);
        assert_eq!(out, vec![0.5, 0.5]);
    }

    #[test]
    fn system_audio_keeps_its_stereo_image() {
        let mut out = Vec::new();
        to_stereo(&bytes(&[0.25, -0.5, f32::NAN, 0.1]), 2, AudioKind::System, &mut out);
        assert_eq!(out, vec![0.25, -0.5, 0.0, 0.1]);
    }
}
