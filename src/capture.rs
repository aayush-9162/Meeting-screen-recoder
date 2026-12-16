//! Screen capture with Windows Graphics Capture, on one graphics device.
//!
//! Everything captured lands in the same "newest frame" slot, whatever it came
//! from, and the capture source can be swapped while a recording is running.
//! That is what lets a recording *follow* the person: the meeting window while
//! they are in the call, and their screen when they switch to another window
//! to present something. A recorder locked onto the meeting window would show
//! nothing but "You are presenting" for the whole presentation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOTOWNER, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindow,
};
use windows::core::{IInspectable, Interface};
use windows_capture::d3d11::{create_d3d_device, create_direct3d_device};
use windows_capture::graphics_capture_api::GraphicsCaptureApi;
use windows_capture::monitor::Monitor;
use windows_capture::settings::GraphicsCaptureItemType;
use windows_capture::window::Window;

use crate::ErrorSlot;
use crate::sources::Target;
use crate::video::{VideoShared, create_texture};

/// How long another window must stay in front before the picture follows it.
/// Long enough that flicking through Alt+Tab does not cut the recording about.
const SWITCH_DELAY: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Lets a Direct3D object be used from the capture callback's thread. The
/// device is free-threaded and the context is in multithread-protected mode.
struct Shareable<T>(T);
unsafe impl<T> Send for Shareable<T> {}
unsafe impl<T> Sync for Shareable<T> {}
impl<T> Shareable<T> {
    fn get(&self) -> &T {
        &self.0
    }
}

/// One running capture of a window or a monitor.
struct Session {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    frame_token: i64,
    closed_token: Option<i64>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        if let Some(token) = self.closed_token {
            let _ = self.item.RemoveClosed(token);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

struct Engine {
    shared: Arc<VideoShared>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    cursor: bool,
    session: Option<Session>,
}

fn item_for_window(hwnd: isize) -> Result<GraphicsCaptureItem> {
    let item: GraphicsCaptureItemType =
        Window::from_raw_hwnd(hwnd as *mut _).try_into().map_err(|e| anyhow!("that window cannot be captured: {e}"))?;
    Ok(unwrap_item(item))
}

fn item_for_monitor(monitor: isize) -> Result<GraphicsCaptureItem> {
    let item: GraphicsCaptureItemType = Monitor::from_raw_hmonitor(monitor as *mut _)
        .try_into()
        .map_err(|e| anyhow!("that screen cannot be captured: {e}"))?;
    Ok(unwrap_item(item))
}

fn unwrap_item(item: GraphicsCaptureItemType) -> GraphicsCaptureItem {
    match item {
        GraphicsCaptureItemType::Monitor((item, _)) => item,
        GraphicsCaptureItemType::Window((item, _)) => item,
        GraphicsCaptureItemType::Unknown((item, _)) => item,
    }
}

impl Engine {
    fn new(shared: Arc<VideoShared>, cursor: bool) -> Result<Self> {
        let (device, context) = create_d3d_device().map_err(|e| anyhow!("no usable graphics device: {e}"))?;
        // The context is used by the capture callbacks and by the video thread.
        let multithread: ID3D11Multithread = context.cast()?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
        let winrt_device = create_direct3d_device(&device).map_err(|e| anyhow!("no usable graphics device: {e}"))?;
        *shared.device.lock().unwrap() = Some((device.clone(), context.clone()));
        Ok(Self { shared, device, context, winrt_device, cursor, session: None })
    }

    /// Starts capturing `item` and, once that is running, retires whatever was
    /// being captured before. If the new capture cannot start, the old one
    /// keeps running. `closing_ends_recording`: the item is the thing being
    /// recorded, so its window closing should end the recording.
    fn show(&mut self, item: GraphicsCaptureItem, closing_ends_recording: bool) -> Result<()> {
        const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&self.winrt_device, FORMAT, 1, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        if GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false) {
            let _ = session.SetIsCursorCaptureEnabled(self.cursor);
        }
        // Without this Windows draws a yellow frame around whatever is recorded.
        if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
            let _ = session.SetIsBorderRequired(false);
        }

        // Frames are only accepted from the newest session, so a late frame from
        // the one being retired cannot overwrite the new picture.
        let generation = self.shared.generation.load(Ordering::Relaxed) + 1;
        let frame_token = pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new({
            let shared = self.shared.clone();
            let device = Shareable(self.device.clone());
            let context = Shareable(self.context.clone());
            let winrt_device = Shareable(self.winrt_device.clone());
            let last_size = Mutex::new((size.Width, size.Height));
            move |pool, _| {
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                let frame = pool.TryGetNextFrame()?;
                if shared.generation.load(Ordering::Relaxed) != generation {
                    return frame.Close();
                }

                // The window was resized: the pool has to be rebuilt at the new
                // size, and this frame (still the old size) is skipped.
                let content = frame.ContentSize()?;
                {
                    let mut last = last_size.lock().unwrap();
                    if (content.Width, content.Height) != *last {
                        *last = (content.Width, content.Height);
                        frame.Close()?;
                        if content.Width > 0 && content.Height > 0 {
                            pool.Recreate(winrt_device.get(), FORMAT, 1, content)?;
                        }
                        return Ok(());
                    }
                }

                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut desc) };
                {
                    let mut slot = shared.slot.lock().unwrap();
                    if slot.texture.is_none() || slot.width != desc.Width || slot.height != desc.Height {
                        slot.texture = Some(create_texture(device.get(), desc.Width, desc.Height, desc.Format)?);
                        slot.width = desc.Width;
                        slot.height = desc.Height;
                    }
                    unsafe { context.get().CopyResource(slot.texture.as_ref().unwrap(), &texture) };
                }
                shared.captured.fetch_add(1, Ordering::Relaxed);
                frame.Close()
            }
        }))?;

        let closed_token = if closing_ends_recording {
            let shared = self.shared.clone();
            Some(item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                shared.closed.store(true, Ordering::Relaxed);
                Ok(())
            }))?)
        } else {
            None
        };

        let new = Session { pool, session, item, frame_token, closed_token };
        // Accept the new session's frames from before it starts: Windows sends
        // one frame immediately, and on a screen where nothing is moving that
        // may be the only one for a long time. Losing it would leave the old
        // picture in place.
        self.shared.generation.store(generation, Ordering::Relaxed);
        if let Err(e) = new.session.StartCapture() {
            self.shared.generation.store(generation - 1, Ordering::Relaxed); // keep the old session live
            return Err(e.into());
        }
        self.session = Some(new); // drops, and so stops, the previous session
        Ok(())
    }
}

/// What the recording shows at one moment while following.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    /// The window the recording is anchored to (the meeting).
    Anchor,
    /// A whole screen, by monitor handle.
    Screen(isize),
}

/// The window currently in front, reduced to what the decision needs.
#[derive(Clone, Copy, Debug)]
struct Foreground {
    /// It is the anchor window, or a dialog belonging to it.
    is_anchor: bool,
    /// It belongs to the recorder itself.
    is_recorder: bool,
    /// Taskbar, Start menu, Alt+Tab switcher, desktop: not something being shown.
    is_shell: bool,
    monitor: isize,
}

/// Decides what the recording should show.
///
/// * In the meeting window: the meeting.
/// * In any other application: the screen that application is on, so that
///   whatever is being presented is what gets recorded.
/// * In the recorder's own window, or passing through the taskbar or the
///   window switcher: no change. Pressing Pause must not cut to the screen.
/// * The meeting can only be shown while its window is not minimized; a
///   minimized window produces no picture at all.
fn decide(current: View, foreground: Option<Foreground>, anchor_minimized: bool, anchor_monitor: isize) -> View {
    let wanted = match foreground {
        Some(fg) if fg.is_anchor => View::Anchor,
        Some(fg) if fg.is_recorder || fg.is_shell => current,
        Some(fg) => View::Screen(fg.monitor),
        None => current,
    };
    if wanted == View::Anchor && anchor_minimized { View::Screen(anchor_monitor) } else { wanted }
}

const SHELL_CLASSES: &[&str] = &[
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Progman",
    "WorkerW",
    "Windows.UI.Core.CoreWindow",
    "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame",
    "TaskSwitcherWnd",
    "ForegroundStaging",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
];

fn monitor_of(hwnd: HWND) -> isize {
    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize
}

fn foreground(anchor: HWND) -> Option<Foreground> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        let mut class = [0u16; 128];
        let len = GetClassNameW(fg, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..len]);
        Some(Foreground {
            is_anchor: fg == anchor || GetAncestor(fg, GA_ROOTOWNER) == anchor,
            is_recorder: pid == GetCurrentProcessId(),
            is_shell: SHELL_CLASSES.contains(&class.as_str()),
            monitor: monitor_of(fg),
        })
    }
}

/// Prints what the follower sees and does when the `MEETREC_TRACE` environment
/// variable is set; for diagnosing a recording that follows wrongly.
fn trace(message: impl FnOnce() -> String) {
    if std::env::var_os("MEETREC_TRACE").is_some() {
        eprintln!("[follow] {}", message());
    }
}

/// Follows the person between the anchor window and their screen.
struct Follower {
    anchor: HWND,
    current: View,
    /// A view that is wanted but has not been in front long enough yet.
    pending: Option<(View, Instant)>,
}

impl Follower {
    fn wanted(&self) -> View {
        let minimized = unsafe { IsIconic(self.anchor).as_bool() };
        decide(self.current, foreground(self.anchor), minimized, monitor_of(self.anchor))
    }

    fn show(&mut self, engine: &mut Engine, view: View) -> Result<()> {
        match view {
            View::Anchor => engine.show(item_for_window(self.anchor.0 as isize)?, true)?,
            View::Screen(monitor) => engine.show(item_for_monitor(monitor)?, false)?,
        }
        self.current = view;
        Ok(())
    }

    fn tick(&mut self, engine: &mut Engine) {
        if !unsafe { IsWindow(Some(self.anchor)).as_bool() } {
            engine.shared.closed.store(true, Ordering::Relaxed); // the meeting window is gone
            return;
        }
        let wanted = self.wanted();
        if wanted == self.current {
            self.pending = None;
            return;
        }
        match self.pending {
            Some((view, since)) if view == wanted => {
                if since.elapsed() >= SWITCH_DELAY {
                    // If the switch fails (say the other screen just went away)
                    // the current picture simply stays; it is tried again later.
                    let result = self.show(engine, wanted);
                    trace(|| format!("switch to {wanted:?}: {result:?}"));
                    self.pending = None;
                }
            }
            _ => {
                trace(|| format!("in front: {:?} -> want {wanted:?}", foreground(self.anchor)));
                self.pending = Some((wanted, Instant::now()));
            }
        }
    }
}

/// A running screen capture. Dropping it stops the capture.
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// Starts capturing `target` into `shared`. Returns once capture is running;
    /// the first frame arrives shortly after.
    pub fn start(target: &Target, shared: Arc<VideoShared>, cursor: bool, errors: Arc<ErrorSlot>) -> Result<Capture> {
        enum Plan {
            Monitor(isize),
            Window(isize),
            Follow(isize),
        }
        let plan = match target {
            Target::Monitor(monitor) => Plan::Monitor(monitor.as_raw_hmonitor() as isize),
            Target::Window(window) => Plan::Window(window.as_raw_hwnd() as isize),
            Target::Follow(window) => Plan::Follow(window.as_raw_hwnd() as isize),
        };

        let stop = Arc::new(AtomicBool::new(false));
        let (ready, started) = mpsc::channel::<Result<()>>();
        let thread = thread::Builder::new()
            .name("meetrec-capture".into())
            .spawn({
                let stop = stop.clone();
                move || {
                    unsafe {
                        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    }
                    let mut follower = None;
                    // A window that is recorded on its own; when it is gone the
                    // recording is over. Checked directly: the capture item's
                    // "closed" notification needs a message loop this thread
                    // does not run, so it cannot be relied on here.
                    let mut watched_window = None;
                    let setup = (|| -> Result<Engine> {
                        let mut engine = Engine::new(shared, cursor)?;
                        match plan {
                            Plan::Monitor(monitor) => engine.show(item_for_monitor(monitor)?, false)?,
                            Plan::Window(hwnd) => {
                                engine.show(item_for_window(hwnd)?, true)?;
                                watched_window = Some(HWND(hwnd as *mut _));
                            }
                            Plan::Follow(hwnd) => {
                                let anchor = HWND(hwnd as *mut _);
                                let mut f = Follower { anchor, current: View::Anchor, pending: None };
                                let first = f.wanted();
                                f.show(&mut engine, first)?;
                                follower = Some(f);
                            }
                        }
                        Ok(engine)
                    })();
                    let mut engine = match setup {
                        Ok(engine) => {
                            let _ = ready.send(Ok(()));
                            engine
                        }
                        Err(e) => {
                            let _ = ready.send(Err(e));
                            return;
                        }
                    };
                    while !stop.load(Ordering::Relaxed) {
                        thread::sleep(POLL_INTERVAL);
                        if let Some(follower) = &mut follower {
                            follower.tick(&mut engine);
                        }
                        if let Some(window) = watched_window
                            && !unsafe { IsWindow(Some(window)).as_bool() }
                        {
                            engine.shared.closed.store(true, Ordering::Relaxed);
                        }
                    }
                    drop(engine); // stops the capture session
                    let _ = &errors;
                }
            })
            .context("could not start the capture thread")?;

        match started.recv() {
            Ok(Ok(())) => Ok(Capture { stop, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e.context("screen capture could not start"))
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("screen capture could not start"))
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP: isize = 1;
    const SECOND_SCREEN: isize = 2;

    fn fg(is_anchor: bool, is_recorder: bool, is_shell: bool, monitor: isize) -> Option<Foreground> {
        Some(Foreground { is_anchor, is_recorder, is_shell, monitor })
    }

    #[test]
    fn switching_to_another_app_shows_the_screen_it_is_on() {
        // In the call, then over to a browser to present a website.
        assert_eq!(decide(View::Anchor, fg(false, false, false, LAPTOP), false, LAPTOP), View::Screen(LAPTOP));
        // The website is on the second screen.
        assert_eq!(decide(View::Anchor, fg(false, false, false, SECOND_SCREEN), false, LAPTOP), View::Screen(SECOND_SCREEN));
        // Dragged from one screen to the other while presenting.
        assert_eq!(
            decide(View::Screen(LAPTOP), fg(false, false, false, SECOND_SCREEN), false, LAPTOP),
            View::Screen(SECOND_SCREEN)
        );
    }

    #[test]
    fn coming_back_to_the_call_shows_the_meeting_again() {
        assert_eq!(decide(View::Screen(LAPTOP), fg(true, false, false, LAPTOP), false, LAPTOP), View::Anchor);
        assert_eq!(decide(View::Anchor, fg(true, false, false, LAPTOP), false, LAPTOP), View::Anchor);
    }

    #[test]
    fn the_recorder_and_the_taskbar_do_not_change_the_picture() {
        for current in [View::Anchor, View::Screen(SECOND_SCREEN)] {
            // Clicking Pause in the recorder.
            assert_eq!(decide(current, fg(false, true, false, LAPTOP), false, LAPTOP), current);
            // Passing through the taskbar or Alt+Tab.
            assert_eq!(decide(current, fg(false, false, true, LAPTOP), false, LAPTOP), current);
            // Nothing in front for a moment.
            assert_eq!(decide(current, None, false, LAPTOP), current);
        }
    }

    #[test]
    fn a_minimized_meeting_is_never_shown() {
        // Minimized while it was being recorded: show the screen instead of a frozen picture.
        assert_eq!(decide(View::Anchor, fg(false, true, false, LAPTOP), true, LAPTOP), View::Screen(LAPTOP));
        assert_eq!(decide(View::Anchor, None, true, SECOND_SCREEN), View::Screen(SECOND_SCREEN));
        // Still "in front" for an instant while minimizing.
        assert_eq!(decide(View::Anchor, fg(true, false, false, LAPTOP), true, LAPTOP), View::Screen(LAPTOP));
        // Already on a screen: stay there.
        assert_eq!(decide(View::Screen(LAPTOP), fg(false, false, true, LAPTOP), true, LAPTOP), View::Screen(LAPTOP));
    }
}
