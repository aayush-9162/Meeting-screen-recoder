//! Desktop app for MeetRec.
#![windows_subsystem = "windows"]

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use meetrec::audio::{self, AudioDeviceInfo, AudioKind};
use meetrec::recorder::{Recorder, RecorderConfig, Stats, Summary, default_output_dir, timestamped_file_name};
use meetrec::sources::{self, MonitorEntry, Source, WindowEntry};
use meetrec::util::{format_size, format_time, level_fraction, shorten};

const RED: Color32 = Color32::from_rgb(229, 72, 77);
const GREEN: Color32 = Color32::from_rgb(70, 167, 88);
const AMBER: Color32 = Color32::from_rgb(226, 150, 30);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Quality {
    Low,
    Standard,
    High,
}

impl Quality {
    const ALL: [Quality; 3] = [Quality::Low, Quality::Standard, Quality::High];

    /// Multiplier on the recorder's automatic bitrate.
    fn scale(self) -> f32 {
        match self {
            Quality::Low => 0.6,
            Quality::Standard => 1.0,
            Quality::High => 1.7,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Quality::Low => "Smaller file",
            Quality::Standard => "Standard",
            Quality::High => "Sharper",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Quality::Low => "low",
            Quality::Standard => "standard",
            Quality::High => "high",
        }
    }
}

/// Everything the user can set, remembered between runs.
#[derive(Clone, PartialEq, Debug)]
struct Settings {
    system_audio: bool,
    system_device: Option<String>,
    system_gain: f32,
    mic: bool,
    mic_device: Option<String>,
    mic_gain: f32,
    voice_cleanup: bool,
    echo_cancel: bool,
    fps: u32,
    max_height: u32,
    quality: Quality,
    cursor: bool,
    out_dir: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            system_audio: true,
            system_device: None,
            system_gain: 1.0,
            mic: true,
            mic_device: None,
            mic_gain: 1.0,
            voice_cleanup: true,
            echo_cancel: false,
            fps: 30,
            max_height: 1080,
            quality: Quality::Standard,
            cursor: true,
            out_dir: default_output_dir(),
        }
    }
}

impl Settings {
    fn file() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("MeetRec").join("settings.ini"))
    }

    fn load() -> Self {
        Self::file().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    fn save(&self) {
        if let Some(path) = Self::file() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, self.serialize());
        }
    }

    /// Unknown keys and unreadable values are ignored, keeping the default.
    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        let flag = |v: &str| v == "true";
        let device = |v: &str| if v.is_empty() { None } else { Some(v.to_string()) };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim() {
                "system_audio" => s.system_audio = flag(value),
                "system_device" => s.system_device = device(value),
                "system_gain" => s.system_gain = value.parse().map(|g: f32| g.clamp(0.0, 2.0)).unwrap_or(1.0),
                "mic" => s.mic = flag(value),
                "mic_device" => s.mic_device = device(value),
                "mic_gain" => s.mic_gain = value.parse().map(|g: f32| g.clamp(0.0, 2.0)).unwrap_or(1.0),
                "voice_cleanup" => s.voice_cleanup = flag(value),
                "echo_cancel" => s.echo_cancel = flag(value),
                "fps" => s.fps = value.parse().ok().filter(|f| FRAME_RATES.contains(f)).unwrap_or(30),
                "max_height" => {
                    s.max_height = value.parse().ok().filter(|h| SIZES.iter().any(|(v, _)| v == h)).unwrap_or(1080)
                }
                "quality" => s.quality = Quality::ALL.into_iter().find(|q| q.key() == value).unwrap_or(Quality::Standard),
                "cursor" => s.cursor = flag(value),
                "out_dir" if !value.is_empty() => s.out_dir = PathBuf::from(value),
                _ => {}
            }
        }
        s
    }

    fn serialize(&self) -> String {
        format!(
            "system_audio={}\nsystem_device={}\nsystem_gain={}\nmic={}\nmic_device={}\nmic_gain={}\n\
             voice_cleanup={}\necho_cancel={}\nfps={}\nmax_height={}\nquality={}\ncursor={}\nout_dir={}\n",
            self.system_audio,
            self.system_device.as_deref().unwrap_or(""),
            self.system_gain,
            self.mic,
            self.mic_device.as_deref().unwrap_or(""),
            self.mic_gain,
            self.voice_cleanup,
            self.echo_cancel,
            self.fps,
            self.max_height,
            self.quality.key(),
            self.cursor,
            self.out_dir.display(),
        )
    }
}

const AUTOMATIC: &str = "Automatic \u{2014} the call, and what I present";
const MEET_ONLY: &str = "Google Meet window only";
const SOUND_ONLY: &str = "Sound only \u{2014} no video";
const FRAME_RATES: [u32; 4] = [15, 24, 30, 60];
const SIZES: [(u32, &str); 4] = [(720, "720p"), (1080, "1080p"), (1440, "1440p"), (0, "Original")];

#[derive(Clone, PartialEq)]
enum SourceChoice {
    /// The Meet window while in the call, the screen when another window is in front.
    Auto,
    /// The Meet window only, whatever is in front.
    MeetOnly,
    /// No video at all: just the call's sound and the microphone.
    AudioOnly,
    Monitor(usize),
    Window { hwnd: isize, title: String },
}

enum State {
    Idle,
    Starting(Receiver<anyhow::Result<Recorder>>),
    Recording(Box<Recorder>),
    Stopping(Receiver<anyhow::Result<Summary>>),
}

enum Notice {
    Saved(Summary),
    Error(String),
}

enum Action {
    Start,
    Stop,
    TogglePause,
}

struct App {
    state: State,
    settings: Settings,
    saved_settings: Settings,
    source: SourceChoice,
    monitors: Vec<MonitorEntry>,
    windows: Vec<WindowEntry>,
    system_devices: Vec<AudioDeviceInfo>,
    mic_devices: Vec<AudioDeviceInfo>,
    last_refresh: Option<Instant>,
    stats: Option<Stats>,
    notice: Option<Notice>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.all_styles_mut(|style| {
            use egui::{FontId, TextStyle};
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.spacing.button_padding = egui::vec2(10.0, 5.0);
            style.spacing.interact_size.y = 26.0;
            style.text_styles.insert(TextStyle::Body, FontId::proportional(14.5));
            style.text_styles.insert(TextStyle::Button, FontId::proportional(14.5));
            style.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
            style.text_styles.insert(TextStyle::Heading, FontId::proportional(20.0));
        });
        let settings = Settings::load();
        let mut app = Self {
            state: State::Idle,
            saved_settings: settings.clone(),
            settings,
            // What to record is deliberately not remembered: the app always
            // opens on Automatic (video), and sound-only is chosen per session.
            source: SourceChoice::Auto,
            monitors: Vec::new(),
            windows: Vec::new(),
            system_devices: Vec::new(),
            mic_devices: Vec::new(),
            last_refresh: None,
            stats: None,
            notice: None,
        };
        app.refresh_lists();
        app
    }

    fn refresh_lists(&mut self) {
        self.monitors = sources::list_monitors();
        self.windows = sources::list_windows();
        self.system_devices = audio::list_devices(AudioKind::System).unwrap_or_default();
        self.mic_devices = audio::list_devices(AudioKind::Mic).unwrap_or_default();
        self.last_refresh = Some(Instant::now());
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.notice = None;
        self.stats = None;
        let s = &self.settings;
        let audio_only = self.source == SourceChoice::AudioOnly;
        let cfg = RecorderConfig {
            audio_only,
            source: match &self.source {
                SourceChoice::Auto | SourceChoice::AudioOnly => Source::Auto,
                SourceChoice::MeetOnly => Source::MeetWindow,
                SourceChoice::Monitor(index) => Source::Monitor(*index),
                SourceChoice::Window { hwnd, .. } => Source::WindowHandle(*hwnd),
            },
            output: s.out_dir.join(timestamped_file_name(audio_only)),
            fps: s.fps,
            max_height: s.max_height,
            video_bitrate: None,
            bitrate_scale: s.quality.scale(),
            audio_bitrate: 160_000,
            system_audio: s.system_audio,
            system_device: s.system_device.clone(),
            system_gain: s.system_gain,
            mic: s.mic,
            mic_device: s.mic_device.clone(),
            mic_gain: s.mic_gain,
            voice_cleanup: s.voice_cleanup,
            echo_cancel: s.echo_cancel,
            cursor: s.cursor,
            crash_safe: true,
        };
        // Opening devices and the encoder takes a moment; keep the window responsive.
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = tx.send(Recorder::start(cfg));
            ctx.request_repaint();
        });
        self.state = State::Starting(rx);
    }

    fn stop(&mut self, ctx: &egui::Context) {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Recording(recorder) => {
                let (tx, rx) = mpsc::channel();
                let ctx = ctx.clone();
                thread::spawn(move || {
                    let _ = tx.send(recorder.stop());
                    ctx.request_repaint();
                });
                self.state = State::Stopping(rx);
            }
            other => self.state = other,
        }
    }

    /// Advances the state machine; called once per frame before drawing.
    fn poll(&mut self, ctx: &egui::Context) {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Idle => {
                if self.last_refresh.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                    self.refresh_lists(); // keeps the "Meet window found" hint live
                }
                ctx.request_repaint_after(Duration::from_secs(1));
            }
            State::Starting(rx) => match rx.try_recv() {
                Ok(Ok(recorder)) => self.state = State::Recording(Box::new(recorder)),
                Ok(Err(e)) => self.notice = Some(Notice::Error(format!("{e:#}"))),
                Err(TryRecvError::Empty) => {
                    self.state = State::Starting(rx);
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                Err(TryRecvError::Disconnected) => {
                    self.notice = Some(Notice::Error("The recorder stopped unexpectedly while starting.".into()))
                }
            },
            State::Recording(recorder) => {
                let stats = recorder.stats();
                let must_stop = stats.error.is_some() || stats.source_closed;
                self.stats = Some(stats);
                self.state = State::Recording(recorder);
                if must_stop {
                    self.stop(ctx);
                }
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            State::Stopping(rx) => match rx.try_recv() {
                Ok(Ok(summary)) => {
                    self.notice = Some(Notice::Saved(summary));
                    self.stats = None;
                }
                Ok(Err(e)) => {
                    self.notice = Some(Notice::Error(format!("{e:#}")));
                    self.stats = None;
                }
                Err(TryRecvError::Empty) => {
                    self.state = State::Stopping(rx);
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                Err(TryRecvError::Disconnected) => {
                    self.notice = Some(Notice::Error("The recorder stopped unexpectedly while saving.".into()));
                    self.stats = None;
                }
            },
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        let weak = ui.visuals().weak_text_color();
        let time = self.stats.as_ref().map(|s| s.elapsed).unwrap_or_default();
        let paused = self.stats.as_ref().is_some_and(|s| s.paused);
        let blink = ui.input(|i| i.time) % 1.2 < 0.8;

        let (dot, status) = match &self.state {
            State::Idle => (weak, "Ready".to_string()),
            State::Starting(_) => (AMBER, "Starting\u{2026}".to_string()),
            State::Recording(_) if paused => (AMBER, "Paused".to_string()),
            State::Recording(_) => (if blink { RED } else { RED.gamma_multiply(0.25) }, "Recording".to_string()),
            State::Stopping(_) => (AMBER, "Saving\u{2026}".to_string()),
        };

        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 36.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 6.0, dot);
            ui.label(RichText::new(format_time(time)).monospace().size(34.0).strong());
            ui.add_space(4.0);
            ui.label(RichText::new(status).size(16.0).color(weak));
        });

        if let State::Recording(recorder) = &self.state {
            let (w, h) = recorder.video_size();
            let size = self.stats.as_ref().map(|s| format_size(s.file_size)).unwrap_or_default();
            let facts = if recorder.is_audio_only() {
                format!("{size}  \u{00b7}  ")
            } else {
                format!("{size}  \u{00b7}  {w}\u{00d7}{h}  \u{00b7}  {} fps  \u{00b7}  ", recorder.fps())
            };
            let room = ((ui.available_width() / 7.6) as usize).saturating_sub(facts.chars().count()).max(8);
            ui.label(RichText::new(format!("{facts}{}", shorten(recorder.description(), room))).color(weak))
                .on_hover_text(recorder.output_path().display().to_string());
            if let Some(stats) = &self.stats {
                for source in stats.audio.iter().filter(|a| a.error.is_some()) {
                    ui.colored_label(AMBER, format!("{} is unavailable \u{2014} reconnecting\u{2026}", capitalise(source.kind.label())));
                }
                if stats.skipped_frames > 30 {
                    ui.colored_label(AMBER, format!("{} frames skipped \u{2014} the PC is struggling to keep up", stats.skipped_frames));
                }
            }
        }
        ui.add_space(2.0);

        const HEIGHT: f32 = 42.0;
        let width = ui.available_width();
        let big = |text: &str, color: Color32| RichText::new(text).size(16.0).strong().color(color);
        match &self.state {
            State::Idle => {
                let button = egui::Button::new(big("Start recording", Color32::WHITE)).fill(RED);
                if ui.add_sized([width, HEIGHT], button).clicked() {
                    action = Some(Action::Start);
                }
            }
            State::Starting(_) => {
                ui.add_enabled_ui(false, |ui| ui.add_sized([width, HEIGHT], egui::Button::new(big("Starting\u{2026}", weak))));
            }
            State::Recording(_) => {
                ui.horizontal(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let stop = egui::Button::new(big("Stop and save", Color32::WHITE)).fill(RED);
                    if ui.add_sized([(width - gap) * 0.66, HEIGHT], stop).clicked() {
                        action = Some(Action::Stop);
                    }
                    let label = if paused { "Resume" } else { "Pause" };
                    let pause = egui::Button::new(RichText::new(label).size(16.0));
                    if ui.add_sized([(width - gap) * 0.34, HEIGHT], pause).clicked() {
                        action = Some(Action::TogglePause);
                    }
                });
            }
            State::Stopping(_) => {
                ui.add_enabled_ui(false, |ui| ui.add_sized([width, HEIGHT], egui::Button::new(big("Saving\u{2026}", weak))));
            }
        }
        action
    }

    fn notice_card(&mut self, ui: &mut egui::Ui) {
        let Some(notice) = &self.notice else { return };
        let mut dismiss = false;
        let tint = match notice {
            Notice::Saved(_) => GREEN,
            Notice::Error(_) => RED,
        };
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(tint.gamma_multiply(0.14))
            .stroke(egui::Stroke::new(1.0, tint.gamma_multiply(0.55)))
            .corner_radius(8)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                match notice {
                    Notice::Saved(summary) => {
                        let name = summary.path.file_name().unwrap_or_default().to_string_lossy();
                        ui.label(RichText::new("Recording saved").strong());
                        ui.label(format!(
                            "{}  \u{00b7}  {}  \u{00b7}  {}",
                            shorten(&name, 34),
                            format_time(summary.duration),
                            format_size(summary.file_size)
                        ));
                        ui.horizontal(|ui| {
                            if ui.button("Play").clicked() {
                                open(&summary.path);
                            }
                            if ui.button("Show in folder").clicked() {
                                reveal(&summary.path);
                            }
                            if ui.button("Dismiss").clicked() {
                                dismiss = true;
                            }
                        });
                    }
                    Notice::Error(message) => {
                        ui.label(RichText::new("Recording problem").strong());
                        ui.label(message);
                        if ui.button("Dismiss").clicked() {
                            dismiss = true;
                        }
                    }
                }
            });
        if dismiss {
            self.notice = None;
        }
    }

    fn source_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "What to record");
        let selected = match &self.source {
            SourceChoice::Auto => AUTOMATIC.to_string(),
            SourceChoice::MeetOnly => MEET_ONLY.to_string(),
            SourceChoice::AudioOnly => SOUND_ONLY.to_string(),
            SourceChoice::Monitor(index) => monitor_label(self.monitors.iter().find(|m| m.index == *index), *index),
            SourceChoice::Window { title, .. } => shorten(title, 46),
        };
        egui::ComboBox::from_id_salt("source").selected_text(selected).width(ui.available_width()).height(340.0).show_ui(
            ui,
            |ui| {
                ui.selectable_value(&mut self.source, SourceChoice::Auto, AUTOMATIC);
                ui.selectable_value(&mut self.source, SourceChoice::MeetOnly, MEET_ONLY);
                ui.selectable_value(&mut self.source, SourceChoice::AudioOnly, SOUND_ONLY);
                ui.separator();
                for m in &self.monitors {
                    ui.selectable_value(&mut self.source, SourceChoice::Monitor(m.index), monitor_label(Some(m), m.index));
                }
                ui.separator();
                for w in self.windows.iter().filter(|w| !w.minimized) {
                    let choice = SourceChoice::Window { hwnd: w.hwnd, title: w.title.clone() };
                    ui.selectable_value(&mut self.source, choice, shorten(&w.title, 56));
                }
            },
        );

        let weak = ui.visuals().weak_text_color();
        match &self.source {
            SourceChoice::MeetOnly => {
                let meets: Vec<&WindowEntry> = self.windows.iter().filter(|w| w.is_meet).collect();
                match (meets.iter().find(|w| !w.minimized), meets.first()) {
                    (Some(meet), _) => {
                        ui.colored_label(GREEN, format!("Found: {}", shorten(&meet.title, 48)))
                            .on_hover_text("Only this window is recorded, even while you work in another one.");
                    }
                    (None, Some(_)) => {
                        ui.colored_label(AMBER, "The Meet window is minimized. Restore it before you start.");
                    }
                    (None, None) => {
                        ui.colored_label(AMBER, "No Meet window is open. Open the call first.");
                    }
                }
            }
            SourceChoice::Auto => {
                let meets: Vec<&WindowEntry> = self.windows.iter().filter(|w| w.is_meet).collect();
                match (meets.iter().find(|w| !w.minimized), meets.first()) {
                    (Some(meet), _) => {
                        ui.colored_label(GREEN, format!("Found: {}", shorten(&meet.title, 48))).on_hover_text(
                            "While you are in the call, the Meet window is recorded. When you switch to another window, your screen is recorded instead, so what you present is captured.",
                        );
                    }
                    (None, Some(_)) => {
                        ui.colored_label(AMBER, "The Meet window is minimized. Restore it, or the whole screen is recorded.");
                    }
                    (None, None) => {
                        ui.label(RichText::new("No Meet window is open, so the whole screen will be recorded.").color(weak))
                            .on_hover_text("To record only the call, open it in its own browser window with the Meet tab in front.");
                    }
                }
            }
            SourceChoice::AudioOnly => {
                ui.label(RichText::new("Only sound is recorded, as an .m4a audio file.").color(weak));
            }
            SourceChoice::Window { hwnd, .. } if !self.windows.iter().any(|w| w.hwnd == *hwnd && !w.minimized) => {
                ui.colored_label(AMBER, "That window is closed or minimized. Pick another, or restore it.");
            }
            _ => {}
        }
    }

    fn audio_row(&mut self, ui: &mut egui::Ui, kind: AudioKind, idle: bool) {
        let (title, id) = match kind {
            AudioKind::System => ("Other participants (everything you hear)", "system-device"),
            AudioKind::Mic => ("My microphone", "mic-device"),
        };
        let live = self.stats.as_ref().and_then(|s| s.audio.iter().find(|a| a.kind == kind)).cloned();
        let (enabled, device, gain, devices) = match kind {
            AudioKind::System => (
                &mut self.settings.system_audio,
                &mut self.settings.system_device,
                &mut self.settings.system_gain,
                &self.system_devices,
            ),
            AudioKind::Mic => {
                (&mut self.settings.mic, &mut self.settings.mic_device, &mut self.settings.mic_gain, &self.mic_devices)
            }
        };

        ui.horizontal(|ui| {
            ui.add_enabled_ui(idle, |ui| ui.checkbox(enabled, title));
            if let Some(source) = live.as_ref().filter(|_| *enabled) {
                // Live level at the right edge of the row while recording.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    level_meter(ui, source.level, source.connected);
                });
            }
        });
        if !*enabled {
            return;
        }
        ui.indent(id, |ui| {
            ui.horizontal(|ui| {
                const VOLUME_WIDTH: f32 = 128.0;
                let combo_width = (ui.available_width() - VOLUME_WIDTH).max(120.0);
                ui.add_enabled_ui(idle, |ui| device_combo(ui, id, devices, device, combo_width));
                // Volume stays adjustable while recording.
                ui.spacing_mut().slider_width = 72.0;
                let slider = ui
                    .add(egui::Slider::new(gain, 0.0..=2.0).show_value(false))
                    .on_hover_text("Volume of this source in the recording");
                ui.label(format!("{:.0}%", *gain * 100.0));
                if slider.changed()
                    && let State::Recording(recorder) = &self.state
                {
                    recorder.set_gain(kind, *gain);
                }
            });
        });
    }

    fn audio_section(&mut self, ui: &mut egui::Ui, idle: bool) {
        section(ui, "Sound");
        self.audio_row(ui, AudioKind::System, idle);
        self.audio_row(ui, AudioKind::Mic, idle);
        if self.settings.mic {
            ui.indent("echo", |ui| {
                ui.add_enabled_ui(idle, |ui| {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.settings.voice_cleanup, "Clean up my voice")
                            .on_hover_text("Removes background noise and rumble from your microphone and evens out the volume, like the meeting itself does. Turn off to record the microphone untouched.");
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.settings.echo_cancel, "Reduce speaker echo")
                            .on_hover_text("Turn this on if you are not wearing headphones, so your microphone does not record the other participants a second time.");
                    });
                });
            });
        }
        if !self.settings.system_audio && !self.settings.mic {
            ui.colored_label(AMBER, "Both are off: the recording will have no sound.");
        }
    }

    fn video_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Picture");
        let s = &mut self.settings;
        ui.horizontal(|ui| {
            ui.label("Frame rate");
            egui::ComboBox::from_id_salt("fps").selected_text(format!("{} fps", s.fps)).width(76.0).show_ui(ui, |ui| {
                for fps in FRAME_RATES {
                    ui.selectable_value(&mut s.fps, fps, format!("{fps} fps"));
                }
            });
            ui.add_space(6.0);
            ui.label("Size");
            let current = SIZES.iter().find(|(h, _)| *h == s.max_height).map(|(_, l)| *l).unwrap_or("1080p");
            egui::ComboBox::from_id_salt("size").selected_text(current).width(84.0).show_ui(ui, |ui| {
                for (height, label) in SIZES {
                    ui.selectable_value(&mut s.max_height, height, label);
                }
            });
        });
        ui.horizontal(|ui| {
            ui.label("Quality");
            egui::ComboBox::from_id_salt("quality").selected_text(s.quality.label()).width(120.0).show_ui(ui, |ui| {
                for quality in Quality::ALL {
                    ui.selectable_value(&mut s.quality, quality, quality.label());
                }
            });
            ui.add_space(6.0);
            ui.checkbox(&mut s.cursor, "Show mouse pointer");
        });
    }

    fn output_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Save to");
        ui.horizontal(|ui| {
            if ui.button("Change\u{2026}").clicked()
                && let Some(dir) = rfd::FileDialog::new().set_directory(&self.settings.out_dir).pick_folder()
            {
                self.settings.out_dir = dir;
            }
            if ui.button("Open").clicked() {
                let _ = std::fs::create_dir_all(&self.settings.out_dir);
                open(&self.settings.out_dir);
            }
            let path = self.settings.out_dir.display().to_string();
            let max_chars = (ui.available_width() / 7.5) as usize;
            ui.label(RichText::new(shorten_start(&path, max_chars)).color(ui.visuals().weak_text_color()))
                .on_hover_text(path);
        });
    }
}

/// Shortens a path from the left, keeping the end (the folder that matters).
fn shorten_start(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        text.to_string()
    } else {
        let tail: String = text.chars().skip(count - max.saturating_sub(1)).collect();
        format!("\u{2026}{tail}")
    }
}

fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn monitor_label(monitor: Option<&MonitorEntry>, index: usize) -> String {
    match monitor {
        Some(m) => format!(
            "Whole screen {}  ({}\u{00d7}{}{})",
            m.index,
            m.width,
            m.height,
            if m.primary { ", main" } else { "" }
        ),
        None => format!("Whole screen {index}  (disconnected)"),
    }
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(7.0);
    ui.label(RichText::new(title.to_uppercase()).small().strong().color(ui.visuals().weak_text_color()));
}

fn device_combo(ui: &mut egui::Ui, id: &str, devices: &[AudioDeviceInfo], selected: &mut Option<String>, width: f32) {
    let default_name = devices.iter().find(|d| d.is_default).map(|d| d.name.as_str()).unwrap_or("none found");
    let default_label = format!("Windows default \u{2014} {default_name}");
    let text = match selected.as_deref() {
        // The closed box is narrow, so it shows just the device name.
        None => format!("Default \u{2014} {default_name}"),
        Some(id) => devices.iter().find(|d| d.id == id).map(|d| d.name.clone()).unwrap_or_else(|| "Device not connected".into()),
    };
    let max_chars = (width / 8.5) as usize;
    egui::ComboBox::from_id_salt(id).selected_text(shorten(&text, max_chars)).width(width).show_ui(ui, |ui| {
        ui.selectable_value(selected, None, default_label);
        for device in devices {
            ui.selectable_value(selected, Some(device.id.clone()), &device.name);
        }
    });
}

/// Peak meter over a 54 dB range; turns amber near full scale and red at clipping.
fn level_meter(ui: &mut egui::Ui, level: f32, connected: bool) {
    let width = ui.available_width().clamp(40.0, 110.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 8.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
    if !connected {
        return;
    }
    let fraction = level_fraction(level, 54.0);
    let color = if level >= 0.89 {
        RED
    } else if level >= 0.5 {
        AMBER
    } else {
        GREEN
    };
    let mut fill = rect;
    fill.set_width(rect.width() * fraction);
    ui.painter().rect_filled(fill, 4.0, color);
}

fn open(path: &Path) {
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

fn reveal(path: &Path) {
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        let idle = matches!(self.state, State::Idle);

        let mut action = None;
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                action = self.header(ui);
                self.notice_card(ui);
                ui.add_enabled_ui(idle, |ui| self.source_section(ui));
                self.audio_section(ui, idle);
                let audio_only = self.source == SourceChoice::AudioOnly;
                // Picture settings mean nothing for a sound-only recording.
                ui.add_enabled_ui(idle && !audio_only, |ui| self.video_section(ui));
                ui.add_enabled_ui(idle, |ui| self.output_section(ui));
                ui.add_space(6.0);
                let follows = self.source == SourceChoice::Auto;
                let tip = if audio_only {
                    "Let the people in the call know they are being recorded."
                } else if follows && idle {
                    "The recording follows you: the Meet window while you are in the call, your whole screen when you switch to another window. Let the people in the call know they are being recorded."
                } else if follows {
                    "Following you: other windows you switch to are recorded too."
                } else if idle {
                    "Keep the recorded window visible: browsers stop drawing a window that is minimized or fully covered. Let the people in the call know they are being recorded."
                } else {
                    "Keep the recorded window visible: browsers stop drawing hidden windows."
                };
                ui.label(RichText::new(tip).small().color(ui.visuals().weak_text_color()));
            });
        });

        match action {
            Some(Action::Start) => self.start(&ctx),
            Some(Action::Stop) => self.stop(&ctx),
            Some(Action::TogglePause) => {
                if let State::Recording(recorder) = &self.state {
                    recorder.set_paused(!recorder.is_paused());
                }
            }
            None => {}
        }

        // Remember settings, but not on every step of a slider drag.
        if self.settings != self.saved_settings && !ctx.input(|i| i.pointer.any_down()) {
            self.settings.save();
            self.saved_settings = self.settings.clone();
        }
    }
}

/// Where to open the window, in points: against the right edge of the primary
/// monitor's work area (so it sits beside the call, not on top of it), shrunk
/// if needed so it never extends under the taskbar or off the screen.
fn window_placement(work_area: [f32; 4], wanted: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    const MARGIN: f32 = 16.0;
    const TITLE_BAR: f32 = 34.0;
    let [left, top, right, bottom] = work_area;
    let width = wanted[0].min(right - left - 2.0 * MARGIN).max(200.0);
    let height = wanted[1].min(bottom - top - TITLE_BAR - 2.0 * MARGIN).max(200.0);
    let x = (right - width - MARGIN).max(left);
    let y = top + MARGIN;
    ([x, y], [width, height])
}

/// The primary monitor's work area (the screen minus the taskbar) in points.
fn primary_work_area() -> Option<[f32; 4]> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::{SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW};

    let mut rect = RECT::default();
    unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut rect as *mut RECT as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
            .ok()?;
        // Whatever DPI awareness the process has at this point, the rectangle and
        // this DPI are reported in the same units, so the ratio gives points.
        let scale = GetDpiForSystem().max(96) as f32 / 96.0;
        Some([rect.left as f32 / scale, rect.top as f32 / scale, rect.right as f32 / scale, rect.bottom as f32 / scale])
    }
}

fn main() -> eframe::Result {
    // Sized to fit a 1080p laptop at 150% scaling (about 640 usable points of height).
    let wanted = [440.0, 610.0];
    let mut viewport =
        egui::ViewportBuilder::default().with_title("MeetRec").with_inner_size(wanted).with_min_inner_size([400.0, 360.0]);
    if let Some(work_area) = primary_work_area() {
        let (position, size) = window_placement(work_area, wanted);
        viewport = viewport.with_position(position).with_inner_size(size);
    }
    // The same icon the executable carries, for the title bar and taskbar.
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("MeetRec", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_round_trip() {
        let settings = Settings {
            system_audio: false,
            system_device: Some("{0.0.0.00000000}.{abc}".into()),
            system_gain: 0.5,
            mic: true,
            mic_device: None,
            mic_gain: 1.5,
            voice_cleanup: false,
            echo_cancel: true,
            fps: 60,
            max_height: 0,
            quality: Quality::High,
            cursor: false,
            out_dir: PathBuf::from(r"D:\Calls = recorded"),
        };
        assert_eq!(Settings::parse(&settings.serialize()), settings);
    }

    #[test]
    fn window_opens_fully_inside_the_work_area() {
        // 1080p at 150% scaling: 1280x720 points, 48-point taskbar.
        let (pos, size) = window_placement([0.0, 0.0, 1280.0, 672.0], [440.0, 610.0]);
        assert_eq!(size, [440.0, 606.0]);
        assert_eq!(pos, [824.0, 16.0]);
        assert!(pos[1] + 34.0 + size[1] <= 672.0, "bottom edge stays above the taskbar");

        // A big desktop keeps the wanted size.
        let (pos, size) = window_placement([0.0, 0.0, 2560.0, 1392.0], [440.0, 610.0]);
        assert_eq!(size, [440.0, 610.0]);
        assert_eq!(pos, [2104.0, 16.0]);

        // Taskbar docked on the left: the origin is not zero.
        let (pos, _) = window_placement([64.0, 0.0, 1280.0, 720.0], [440.0, 610.0]);
        assert_eq!(pos, [824.0, 16.0]);
    }

    #[test]
    fn damaged_settings_fall_back_to_defaults() {
        let parsed = Settings::parse("fps=999\nmax_height=banana\nquality=ultra\nmic_gain=50\nnonsense\nunknown=1\n");
        let defaults = Settings::default();
        assert_eq!(parsed.fps, defaults.fps);
        assert_eq!(parsed.max_height, defaults.max_height);
        assert_eq!(parsed.quality, defaults.quality);
        assert_eq!(parsed.mic_gain, 2.0, "out-of-range volume is clamped");
    }
}
