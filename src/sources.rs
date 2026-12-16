//! Finding what to record: monitors, windows, and the Google Meet window.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use windows_capture::monitor::Monitor;
use windows_capture::window::Window;

/// What the user asked to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Follow the person: the Google Meet window while they are in the call,
    /// and their screen when they switch to another window (to present, say).
    /// The primary monitor if no Meet window is open.
    Auto,
    /// The Google Meet window and nothing else, whatever is in front.
    MeetWindow,
    /// Like `Auto`, anchored on the first window whose title contains this text.
    FollowWindow(String),
    PrimaryMonitor,
    /// One-based monitor number, as shown by `meetrec list`.
    Monitor(usize),
    /// First window whose title contains this text (case-insensitive).
    WindowTitle(String),
    /// A specific window handle.
    WindowHandle(isize),
}

#[derive(Clone, Debug)]
pub struct WindowEntry {
    pub hwnd: isize,
    pub title: String,
    pub process: String,
    pub minimized: bool,
    pub is_meet: bool,
}

#[derive(Clone, Debug)]
pub struct MonitorEntry {
    pub index: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
    pub primary: bool,
}

pub enum Target {
    Monitor(Monitor),
    Window(Window),
    /// This window while it is in front, otherwise the screen in use.
    Follow(Window),
}

pub struct ResolvedSource {
    pub target: Target,
    pub description: String,
}

const BROWSERS: &[&str] = &["chrome", "msedge", "brave", "firefox", "opera", "vivaldi", "arc", "chromium", "zen"];

/// Whether a window looks like a Google Meet call.
///
/// A browser shows the active tab's title, so a Meet tab reads
/// "Meet - abc-defg-hij - Google Chrome"; the installed Meet app reads
/// "Google Meet - ...".
pub fn is_meet_window(title: &str, process: &str) -> bool {
    let process = process.to_lowercase();
    if !BROWSERS.iter().any(|b| process.contains(b)) {
        return false;
    }
    let title = title.to_lowercase();
    let after_meet = title.strip_prefix("meet").map(str::trim_start);
    let tab_title = after_meet.is_some_and(|rest| rest.starts_with(['-', '\u{2013}', '\u{2014}', '|']));
    tab_title || title.contains("google meet") || title.contains("meet.google.com")
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let ok = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, size_of::<u32>() as u32)
    };
    ok.is_ok() && cloaked != 0
}

/// Top-level windows that can be recorded, Meet windows first.
pub fn list_windows() -> Vec<WindowEntry> {
    let own_pid = unsafe { GetCurrentProcessId() };
    let mut entries: Vec<WindowEntry> = Window::enumerate()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|w| {
            let title = w.title().ok().filter(|t| !t.trim().is_empty())?;
            if w.process_id().ok() == Some(own_pid) {
                return None;
            }
            let hwnd = HWND(w.as_raw_hwnd());
            if is_cloaked(hwnd) {
                return None; // suspended store apps and windows on other virtual desktops
            }
            let process = w.process_name().unwrap_or_default();
            if title == "Program Manager" {
                return None;
            }
            Some(WindowEntry {
                hwnd: w.as_raw_hwnd() as isize,
                is_meet: is_meet_window(&title, &process),
                minimized: unsafe { IsIconic(hwnd).as_bool() },
                title,
                process,
            })
        })
        .collect();
    entries.sort_by_key(|e| !e.is_meet);
    entries
}

pub fn list_monitors() -> Vec<MonitorEntry> {
    let primary = Monitor::primary().ok();
    Monitor::enumerate()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(i, m)| MonitorEntry {
            index: i + 1,
            name: [m.name().ok(), m.device_string().ok(), m.device_name().ok()]
                .into_iter()
                .flatten()
                .map(|n| n.trim().to_string())
                .find(|n| !n.is_empty())
                .unwrap_or_else(|| format!("Display {}", i + 1)),
            width: m.width().unwrap_or(0),
            height: m.height().unwrap_or(0),
            refresh_rate: m.refresh_rate().unwrap_or(0),
            primary: primary == Some(m),
        })
        .collect()
}

/// The open Google Meet window, if any. A window that is not minimized wins,
/// because a minimized window produces no picture.
pub fn find_meet_window() -> Option<WindowEntry> {
    let meets: Vec<WindowEntry> = list_windows().into_iter().filter(|w| w.is_meet).collect();
    meets.iter().find(|w| !w.minimized).or(meets.first()).cloned()
}

fn window_target(entry: &WindowEntry) -> Result<ResolvedSource> {
    if entry.minimized {
        bail!("the window \"{}\" is minimized; restore it so it can be recorded", entry.title);
    }
    Ok(ResolvedSource {
        target: Target::Window(Window::from_raw_hwnd(entry.hwnd as *mut _)),
        description: format!("window \"{}\"", entry.title),
    })
}

fn follow_target(entry: &WindowEntry) -> Result<ResolvedSource> {
    Ok(ResolvedSource {
        target: Target::Follow(Window::from_raw_hwnd(entry.hwnd as *mut _)),
        description: format!("window \"{}\", and your screen when you switch away", entry.title),
    })
}

fn monitor_target(monitor: Monitor, label: &str) -> ResolvedSource {
    let size = match (monitor.width(), monitor.height()) {
        (Ok(w), Ok(h)) => format!(" ({w}x{h})"),
        _ => String::new(),
    };
    ResolvedSource { target: Target::Monitor(monitor), description: format!("{label}{size}") }
}

pub fn resolve(source: &Source) -> Result<ResolvedSource> {
    match source {
        Source::Auto => match find_meet_window() {
            Some(entry) if !entry.minimized => follow_target(&entry),
            _ => resolve(&Source::PrimaryMonitor),
        },
        Source::MeetWindow => match find_meet_window() {
            Some(entry) => window_target(&entry),
            None => bail!("no Google Meet window is open; open the call with the Meet tab in front"),
        },
        Source::FollowWindow(needle) => {
            let needle_lower = needle.to_lowercase();
            let windows = list_windows();
            let entry = windows
                .iter()
                .filter(|w| w.title.to_lowercase().contains(&needle_lower))
                .min_by_key(|w| w.minimized)
                .with_context(|| format!("no open window has \"{needle}\" in its title (see `meetrec list`)"))?;
            if entry.minimized {
                bail!("the window \"{}\" is minimized; restore it so it can be recorded", entry.title);
            }
            follow_target(entry)
        }
        Source::PrimaryMonitor => {
            let monitor = Monitor::primary().context("no primary monitor found")?;
            Ok(monitor_target(monitor, "primary monitor"))
        }
        Source::Monitor(index) => {
            let monitor = Monitor::from_index(*index)
                .with_context(|| format!("monitor {index} does not exist (see `meetrec list`)"))?;
            Ok(monitor_target(monitor, &format!("monitor {index}")))
        }
        Source::WindowTitle(needle) => {
            let needle_lower = needle.to_lowercase();
            let windows = list_windows();
            let entry = windows
                .iter()
                .filter(|w| w.title.to_lowercase().contains(&needle_lower))
                .min_by_key(|w| w.minimized)
                .with_context(|| format!("no open window has \"{needle}\" in its title (see `meetrec list`)"))?;
            window_target(entry)
        }
        Source::WindowHandle(hwnd) => {
            let window = Window::from_raw_hwnd(*hwnd as *mut _);
            if !window.is_valid() {
                bail!("window handle {hwnd:#x} is not a visible top-level window");
            }
            let title = window.title().unwrap_or_default();
            if unsafe { IsIconic(HWND(*hwnd as *mut _)).as_bool() } {
                bail!("the window \"{title}\" is minimized; restore it so it can be recorded");
            }
            Ok(ResolvedSource { target: Target::Window(window), description: format!("window \"{title}\"") })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_meet_tabs_and_app() {
        assert!(is_meet_window("Meet - abc-defg-hij - Google Chrome", "chrome.exe"));
        assert!(is_meet_window("Meet \u{2013} Weekly sync - Personal - Microsoft Edge", "msedge.exe"));
        assert!(is_meet_window("Google Meet - Meet - abc-defg-hij", "chrome.exe"));
        assert!(is_meet_window("meet.google.com/abc-defg-hij - Brave", "brave.exe"));
    }

    #[test]
    fn ignores_lookalikes() {
        assert!(!is_meet_window("Meeting notes - Google Docs - Google Chrome", "chrome.exe"));
        assert!(!is_meet_window("Meet Recoding - Visual Studio Code", "Code.exe"));
        assert!(!is_meet_window("MeetRec", "meetrec-gui.exe"));
        assert!(!is_meet_window("Inbox - Gmail - Google Chrome", "chrome.exe"));
    }
}
