//! MeetRec: record a Google Meet call (or any window / monitor) on Windows.
//!
//! Pipeline
//! --------
//! * Video: Windows Graphics Capture -> GPU colour conversion/scaling (D3D11 video
//!   processor) -> hardware H.264 through a Media Foundation sink writer.
//! * Audio: WASAPI loopback (what you hear) + WASAPI capture (your microphone),
//!   placed on a shared timeline by their QPC timestamps, mixed, encoded to AAC.
//! * Everything is timed against one clock (QueryPerformanceCounter), which is
//!   what keeps audio and video in sync over long meetings.

pub mod audio;
pub mod capture;
pub mod clock;
pub mod dsp;
pub mod encoder;
pub mod mixer;
pub mod recorder;
pub mod sources;
pub mod util;
pub mod video;

use std::sync::Mutex;

use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::core::w;

/// Registers the calling thread with the Windows multimedia scheduler, so audio
/// keeps flowing when the browser and the encoder are competing for the CPU.
pub(crate) fn boost_audio_thread() {
    let mut task_index = 0u32;
    unsafe {
        let _ = AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task_index);
    }
}

/// Lets the frame ticker wake on time under load.
pub(crate) fn boost_video_thread() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

/// Holds the first fatal error raised by any worker thread.
#[derive(Default)]
pub struct ErrorSlot(Mutex<Option<String>>);

impl ErrorSlot {
    pub fn set(&self, msg: impl Into<String>) {
        let mut slot = self.0.lock().unwrap();
        if slot.is_none() {
            *slot = Some(msg.into());
        }
    }

    pub fn get(&self) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}
