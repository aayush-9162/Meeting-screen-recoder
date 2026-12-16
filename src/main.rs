//! Command line front end for MeetRec.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use meetrec::audio::{self, AudioKind};
use meetrec::recorder::{Recorder, RecorderConfig, default_output_dir, timestamped_file_name};
use meetrec::sources::{self, Source};
use meetrec::util::{format_size, format_time, level_fraction};

#[derive(Parser)]
#[command(
    name = "meetrec",
    version,
    about = "Record a Google Meet call: the Meet window (or a screen), everything you hear, and your microphone.",
    after_help = "Run without a command to start recording with the defaults.\n\
                  While recording: Enter or Ctrl+C stops, p + Enter pauses and resumes."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start recording (the default command)
    Record(RecordArgs),
    /// Show the screens, windows and audio devices that can be recorded
    List,
}

#[derive(Args)]
struct RecordArgs {
    /// What to record: auto, meet, primary, monitor:N, window:TEXT (title contains TEXT),
    /// follow:TEXT or hwnd:0xHANDLE.
    /// "auto" follows you: the Google Meet window while you are in the call, and your screen
    /// when you switch to another window, for example to present. Without a Meet window it
    /// records the primary monitor. "meet" records the Meet window only, whatever is in front.
    /// "follow:TEXT" follows like "auto", anchored on the window whose title contains TEXT.
    #[arg(short, long, default_value = "auto")]
    source: String,

    /// Record sound only (system audio and microphone), with no video, as an .m4a file
    #[arg(short = 'a', long)]
    audio_only: bool,

    /// Output file [default: Videos\MeetRec\Meet_<date>_<time>.mp4, or .m4a with --audio-only]
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Frames per second (1-60)
    #[arg(long, default_value_t = 30)]
    fps: u32,

    /// Scale the video down to this height if the source is taller; 0 keeps the source size
    #[arg(long, default_value_t = 1080)]
    max_height: u32,

    /// Video bitrate in kbit/s [default: chosen from resolution and frame rate]
    #[arg(long)]
    bitrate: Option<u32>,

    /// Audio bitrate in kbit/s (96, 128, 160 or 192)
    #[arg(long, default_value_t = 160)]
    audio_bitrate: u32,

    /// Do not record system audio (the other participants)
    #[arg(long)]
    no_system_audio: bool,

    /// Do not record the microphone
    #[arg(long)]
    no_mic: bool,

    /// Playback device to record, by name [default: follow the Windows default device]
    #[arg(long, value_name = "NAME")]
    system_device: Option<String>,

    /// Microphone to record, by name [default: follow the Windows default device]
    #[arg(long, value_name = "NAME")]
    mic_device: Option<String>,

    /// System audio volume, 1.0 = unchanged
    #[arg(long, default_value_t = 1.0)]
    system_gain: f32,

    /// Microphone volume, 1.0 = unchanged
    #[arg(long, default_value_t = 1.0)]
    mic_gain: f32,

    /// Record the microphone exactly as it is, without removing rumble and background noise
    /// or evening out the level
    #[arg(long)]
    no_voice_cleanup: bool,

    /// Ask Windows to remove speaker echo from the microphone (useful without headphones)
    #[arg(long)]
    echo_cancel: bool,

    /// Print audio timing statistics when the recording ends
    #[arg(long)]
    stats: bool,

    /// Hide the mouse pointer
    #[arg(long)]
    no_cursor: bool,

    /// Write a classic MP4 instead of the default crash-safe (fragmented) one. A classic file
    /// suits some older editors, but is unreadable if the PC crashes before recording stops.
    #[arg(long)]
    classic_mp4: bool,

    /// Stop automatically after this many seconds
    #[arg(long, value_name = "SECONDS")]
    duration: Option<f64>,
}

fn parse_source(text: &str) -> Result<Source> {
    let lower = text.to_lowercase();
    if lower == "auto" {
        return Ok(Source::Auto);
    }
    if lower == "meet" {
        return Ok(Source::MeetWindow);
    }
    if lower == "primary" || lower == "screen" || lower == "monitor" {
        return Ok(Source::PrimaryMonitor);
    }
    if lower.starts_with("follow:") {
        let title = text["follow:".len()..].trim();
        if title.is_empty() {
            bail!("\"{text}\": expected follow:TEXT");
        }
        return Ok(Source::FollowWindow(title.to_string()));
    }
    if let Some(n) = lower.strip_prefix("monitor:") {
        return match n.trim().parse::<usize>() {
            Ok(n) if n >= 1 => Ok(Source::Monitor(n)),
            _ => bail!("\"{text}\": expected monitor:N with N starting at 1"),
        };
    }
    if lower.starts_with("window:") {
        let title = text["window:".len()..].trim();
        if title.is_empty() {
            bail!("\"{text}\": expected window:TEXT");
        }
        return Ok(Source::WindowTitle(title.to_string()));
    }
    if let Some(handle) = lower.strip_prefix("hwnd:") {
        let handle = handle.trim();
        let parsed = match handle.strip_prefix("0x") {
            Some(hex) => isize::from_str_radix(hex, 16),
            None => handle.parse::<isize>(),
        };
        return match parsed {
            Ok(h) => Ok(Source::WindowHandle(h)),
            Err(_) => bail!("\"{text}\": expected hwnd:0xHANDLE"),
        };
    }
    bail!("unknown source \"{text}\" (use auto, meet, primary, monitor:N, window:TEXT, follow:TEXT or hwnd:0xHANDLE)")
}

fn list() -> Result<()> {
    println!("Monitors  (--source monitor:N)");
    for m in sources::list_monitors() {
        let primary = if m.primary { "  [primary]" } else { "" };
        println!("  {}  {}  {}x{} @ {} Hz{primary}", m.index, m.name, m.width, m.height, m.refresh_rate);
    }

    println!("\nWindows  (--source window:TEXT or hwnd:0xHANDLE)");
    for w in sources::list_windows() {
        let mut tags = String::new();
        if w.is_meet {
            tags.push_str("  [Google Meet]");
        }
        if w.minimized {
            tags.push_str("  [minimized]");
        }
        println!("  {:#010x}  {}  ({}){tags}", w.hwnd, w.title, w.process);
    }

    for (kind, title, flag) in [
        (AudioKind::System, "Playback devices", "--system-device NAME"),
        (AudioKind::Mic, "Microphones", "--mic-device NAME"),
    ] {
        println!("\n{title}  ({flag})");
        match audio::list_devices(kind) {
            Ok(devices) if devices.is_empty() => println!("  (none)"),
            Ok(devices) => {
                for d in devices {
                    println!("  {}{}", d.name, if d.is_default { "  [default]" } else { "" });
                }
            }
            Err(e) => println!("  could not list devices: {e:#}"),
        }
    }
    Ok(())
}

fn level_bar(level: f32) -> String {
    const WIDTH: usize = 8;
    let filled = (level_fraction(level, 48.0) * WIDTH as f32).round() as usize;
    format!("{}{}", "#".repeat(filled), "-".repeat(WIDTH - filled))
}

fn record(args: RecordArgs) -> Result<()> {
    if args.no_system_audio && args.no_mic && !args.audio_only {
        eprintln!("Note: both audio sources are disabled; the recording will have no sound.");
    }

    let system_device = match &args.system_device {
        Some(name) => Some(audio::find_device(AudioKind::System, name)?),
        None => None,
    };
    let mic_device = match &args.mic_device {
        Some(name) => Some(audio::find_device(AudioKind::Mic, name)?),
        None => None,
    };

    let audio_only = args.audio_only;
    let cfg = RecorderConfig {
        audio_only,
        source: parse_source(&args.source)?,
        output: args.output.unwrap_or_else(|| default_output_dir().join(timestamped_file_name(audio_only))),
        fps: args.fps,
        max_height: args.max_height,
        video_bitrate: args.bitrate.map(|kbps| kbps.saturating_mul(1000)),
        bitrate_scale: 1.0,
        audio_bitrate: args.audio_bitrate.saturating_mul(1000),
        system_audio: !args.no_system_audio,
        system_device,
        system_gain: args.system_gain,
        mic: !args.no_mic,
        mic_device,
        mic_gain: args.mic_gain,
        voice_cleanup: !args.no_voice_cleanup,
        echo_cancel: args.echo_cancel,
        cursor: !args.no_cursor,
        crash_safe: !args.classic_mp4,
    };

    let auto_source = cfg.source == Source::Auto;
    let recorder = Recorder::start(cfg)?;

    if audio_only {
        println!("Recording sound only (no video)");
    } else {
        let (w, h) = recorder.video_size();
        println!("Recording {}", recorder.description());
        if auto_source && !recorder.description().starts_with("window") {
            println!("  (no Google Meet window found; open the call in its own browser window to record just that)");
        }
        println!("  video  {w}x{h} @ {} fps, H.264 ~{} kbit/s", recorder.fps(), recorder.video_bitrate() / 1000);
    }
    println!("  file   {}", recorder.output_path().display());

    let stop = Arc::new(AtomicBool::new(false));
    let toggle_pause = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || stop.store(true, Ordering::Relaxed));
    }
    // The live status line is only drawn on a real console, but commands are
    // accepted from a pipe too so the recorder can be driven by a script.
    // End of input (no console, or the pipe closing) is not a stop request.
    let interactive = std::io::stdout().is_terminal();
    println!("  Enter or Ctrl+C = stop, p + Enter = pause/resume\n");
    {
        let (stop, toggle_pause) = (stop.clone(), toggle_pause.clone());
        thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                // A script's pipe may start with a byte-order mark.
                match line.as_deref().map(|l| l.trim_start_matches('\u{feff}').trim()) {
                    Ok("p") | Ok("P") => toggle_pause.store(true, Ordering::Relaxed),
                    Ok(_) => {
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    Err(_) => break,
                }
            }
        });
    }

    let mut reported_audio_errors: Vec<Option<String>> = Vec::new();
    let mut ticks = 0u32;
    loop {
        thread::sleep(Duration::from_millis(100));
        ticks += 1;

        if toggle_pause.swap(false, Ordering::Relaxed) {
            recorder.set_paused(!recorder.is_paused());
        }

        let stats = recorder.stats();
        if stats.error.is_some() {
            break; // reported by stop()
        }
        if stats.source_closed {
            println!("\nThe recorded window was closed; finishing the recording.");
            break;
        }
        if stop.load(Ordering::Relaxed) {
            println!();
            break;
        }
        if args.duration.is_some_and(|limit| stats.elapsed.as_secs_f64() >= limit) {
            println!();
            break;
        }

        // Tell the user once when a device drops out, and once when it is back.
        reported_audio_errors.resize(stats.audio.len(), None);
        for (source, reported) in stats.audio.iter().zip(reported_audio_errors.iter_mut()) {
            if source.error != *reported {
                match &source.error {
                    Some(e) => println!("\n{} unavailable, retrying: {e}", source.kind.label()),
                    None if reported.is_some() => println!("\n{} is back: {}", source.kind.label(), source.device),
                    None => {}
                }
                *reported = source.error.clone();
            }
        }

        if ticks.is_multiple_of(5) && interactive {
            let mut line = format!(
                "\r{} {}  {}",
                if stats.paused { "PAUSED" } else { "REC   " },
                format_time(stats.elapsed),
                format_size(stats.file_size)
            );
            for source in &stats.audio {
                let name = if source.kind == AudioKind::System { "sys" } else { "mic" };
                let bar = if source.connected { level_bar(source.level) } else { "  off   ".to_string() };
                line.push_str(&format!("  {name} [{bar}]"));
            }
            if stats.skipped_frames > 0 {
                line.push_str(&format!("  skipped {}", stats.skipped_frames));
            }
            print!("{line}   ");
            let _ = std::io::stdout().flush();
        }
    }

    println!("Finishing the file...");
    let summary = recorder.stop()?;
    let frames = if audio_only {
        String::new()
    } else if summary.skipped_frames > 0 {
        format!(", {} frames, {} skipped", summary.frames, summary.skipped_frames)
    } else {
        format!(", {} frames", summary.frames)
    };
    println!(
        "Saved {}  ({}, {}{frames})",
        summary.path.display(),
        format_time(summary.duration),
        format_size(summary.file_size)
    );
    for source in &summary.audio {
        let c = source.corrections;
        // Gaps are how system audio normally behaves (nothing arrives while
        // nothing plays); for a microphone any repair means lost continuity.
        let trouble = c.drops + c.late + if source.kind == AudioKind::Mic { c.gaps } else { 0 };
        if args.stats || trouble > 0 {
            println!(
                "  {}: {} gaps, {} overlaps dropped, {} late arrivals{}",
                source.kind.label(),
                c.gaps,
                c.drops,
                c.late,
                if trouble > 0 { "  <- audio continuity was repaired" } else { "" }
            );
        }
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Some(Command::List) => list(),
        Some(Command::Record(args)) => record(args),
        None => {
            // No command: record with the defaults.
            let Cli { command: Some(Command::Record(args)) } = Cli::parse_from(["meetrec", "record"]) else {
                unreachable!()
            };
            record(args)
        }
    };
    if let Err(e) = result {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sources() {
        assert_eq!(parse_source("auto").unwrap(), Source::Auto);
        assert_eq!(parse_source("Primary").unwrap(), Source::PrimaryMonitor);
        assert_eq!(parse_source("meet").unwrap(), Source::MeetWindow);
        assert_eq!(parse_source("follow:Meet - abc").unwrap(), Source::FollowWindow("Meet - abc".into()));
        assert!(parse_source("follow:").is_err());
        assert_eq!(parse_source("monitor:2").unwrap(), Source::Monitor(2));
        assert_eq!(parse_source("window:Meet - abc").unwrap(), Source::WindowTitle("Meet - abc".into()));
        assert_eq!(parse_source("hwnd:0x1A2B").unwrap(), Source::WindowHandle(0x1A2B));
        assert!(parse_source("monitor:0").is_err());
        assert!(parse_source("window:").is_err());
        assert!(parse_source("banana").is_err());
    }

    #[test]
    fn level_bar_spans_silence_to_full_scale() {
        assert_eq!(level_bar(0.0), "--------");
        assert_eq!(level_bar(1.0), "########");
        assert_eq!(level_bar(0.0631), "####----"); // about -24 dB
    }
}
