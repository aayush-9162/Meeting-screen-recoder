//! Video path: Windows Graphics Capture -> latest-frame slot -> fixed-rate ticker
//! -> GPU scale + colour conversion -> encoder.
//!
//! Windows Graphics Capture only delivers a frame when the picture changes, and
//! then at the display's refresh rate. Feeding that straight to an encoder gives
//! a variable frame rate file whose muxer stalls on a still screen. Instead the
//! capture callback just keeps the newest frame, and a ticker thread samples it
//! at exactly the requested frame rate. The result is a constant frame rate file
//! that every player and editor handles, and a still screen costs almost nothing
//! because the encoder emits near-empty frames for it.

use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::core::Interface;

use crate::ErrorSlot;
use crate::clock::{HNS_PER_SEC, RecClock, frames_to_hns, qpc_hns};
use crate::encoder::Encoder;


/// The newest captured frame, copied into a texture we own.
pub struct FrameSlot {
    pub texture: Option<ID3D11Texture2D>,
    pub width: u32,
    pub height: u32,
}

pub struct VideoShared {
    pub slot: Mutex<FrameSlot>,
    pub device: Mutex<Option<(ID3D11Device, ID3D11DeviceContext)>>,
    /// Set when the captured window was closed.
    pub closed: AtomicBool,
    /// Number of the capture session whose frames are accepted. Raised each
    /// time the capture source is switched, so the retired session's last
    /// frames cannot overwrite the new picture.
    pub generation: AtomicU64,
    pub captured: AtomicU64,
    pub skipped: AtomicU64,
}

// The D3D11 device is free-threaded and the immediate context is switched to
// multithread-protected mode before it is shared (see `capture::Engine::new`).
unsafe impl Send for VideoShared {}
unsafe impl Sync for VideoShared {}

impl VideoShared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::new(FrameSlot { texture: None, width: 0, height: 0 }),
            device: Mutex::new(None),
            closed: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            captured: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
        })
    }

    /// Size of the newest frame, once one has arrived.
    pub fn frame_size(&self) -> Option<(u32, u32)> {
        let slot = self.slot.lock().unwrap();
        slot.texture.as_ref().map(|_| (slot.width, slot.height))
    }
}

/// A texture the newest frame is copied into: same size and format as the source.
pub(crate) fn create_texture(device: &ID3D11Device, width: u32, height: u32, format: DXGI_FORMAT) -> windows::core::Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}

/// Largest rectangle with the source's aspect ratio that fits the output,
/// centred, on even coordinates (NV12 chroma is subsampled 2x2).
pub fn fit_rect(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> RECT {
    let (sw, sh, ow, oh) = (src_w.max(1) as u64, src_h.max(1) as u64, out_w as u64, out_h as u64);
    let (mut w, mut h) = if sw * oh >= sh * ow { (ow, (sh * ow / sw).max(2)) } else { ((sw * oh / sh).max(2), oh) };
    w = (w & !1).min(ow);
    h = (h & !1).min(oh);
    let left = ((ow - w) / 2) & !1;
    let top = ((oh - h) / 2) & !1;
    RECT { left: left as i32, top: top as i32, right: (left + w) as i32, bottom: (top + h) as i32 }
}

/// Scales a BGRA frame into an NV12 texture on the GPU, letterboxing if the
/// source's shape differs from the output's.
struct Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    out_w: u32,
    out_h: u32,
    fps: u32,
    in_size: (u32, u32),
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    input_view: Option<(usize, ID3D11VideoProcessorInputView)>,
    output_views: HashMap<(usize, u32), ID3D11VideoProcessorOutputView>,
}

impl Converter {
    fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, out_w: u32, out_h: u32, fps: u32) -> Result<Self> {
        Ok(Self {
            video_device: device.cast().context("this GPU driver has no video processor")?,
            video_context: context.cast().context("this GPU driver has no video processor")?,
            out_w,
            out_h,
            fps,
            in_size: (0, 0),
            enumerator: None,
            processor: None,
            input_view: None,
            output_views: HashMap::new(),
        })
    }

    /// (Re)builds the video processor for a source size.
    fn configure(&mut self, in_w: u32, in_h: u32) -> Result<()> {
        if self.processor.is_some() && self.in_size == (in_w, in_h) {
            return Ok(());
        }
        self.input_view = None;
        self.output_views.clear();
        unsafe {
            let rate = DXGI_RATIONAL { Numerator: self.fps, Denominator: 1 };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: in_w,
                InputHeight: in_h,
                OutputFrameRate: rate,
                OutputWidth: self.out_w,
                OutputHeight: self.out_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = self.video_device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = self.video_device.CreateVideoProcessor(&enumerator, 0)?;
            let vc = &self.video_context;

            let source = RECT { left: 0, top: 0, right: in_w as i32, bottom: in_h as i32 };
            let dest = fit_rect(in_w, in_h, self.out_w, self.out_h);
            let target = RECT { left: 0, top: 0, right: self.out_w as i32, bottom: self.out_h as i32 };
            vc.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vc.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            vc.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dest));
            vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
            // Drivers like to "enhance" video (denoise, sharpen); that ruins text.
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            // Input: full-range RGB. Output: BT.709 limited-range YCbCr.
            // Bit layout: Usage:1, RGB_Range:1, YCbCr_Matrix:1, YCbCr_xvYCC:1, Nominal_Range:2.
            let input_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let output_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
            vc.VideoProcessorSetStreamColorSpace(&processor, 0, &input_space);
            vc.VideoProcessorSetOutputColorSpace(&processor, &output_space);
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);

            self.enumerator = Some(enumerator);
            self.processor = Some(processor);
        }
        self.in_size = (in_w, in_h);
        Ok(())
    }

    fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        in_w: u32,
        in_h: u32,
        dest: &ID3D11Texture2D,
        dest_subresource: u32,
    ) -> Result<()> {
        self.configure(in_w, in_h)?;
        let enumerator = self.enumerator.clone().unwrap();
        let processor = self.processor.clone().unwrap();
        unsafe {
            let source_key = source.as_raw() as usize;
            if self.input_view.as_ref().map(|(key, _)| *key) != Some(source_key) {
                let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                    },
                };
                let mut view = None;
                self.video_device.CreateVideoProcessorInputView(source, &enumerator, &desc, Some(&mut view))?;
                self.input_view = Some((source_key, view.context("no input view")?));
            }
            let input_view = self.input_view.as_ref().unwrap().1.clone();

            let dest_key = (dest.as_raw() as usize, dest_subresource);
            if !self.output_views.contains_key(&dest_key) {
                let desc = if dest_subresource == 0 {
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                        },
                    }
                } else {
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                            Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                                MipSlice: 0,
                                FirstArraySlice: dest_subresource,
                                ArraySize: 1,
                            },
                        },
                    }
                };
                let mut view = None;
                self.video_device.CreateVideoProcessorOutputView(dest, &enumerator, &desc, Some(&mut view))?;
                self.output_views.insert(dest_key, view.context("no output view")?);
            }
            let output_view = &self.output_views[&dest_key];

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input_view)),
                ..Default::default()
            };
            let result = self.video_context.VideoProcessorBlt(&processor, output_view, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.context("GPU frame conversion failed")?;
        }
        Ok(())
    }
}

pub struct TickerContext {
    pub shared: Arc<VideoShared>,
    pub encoder: Arc<Encoder>,
    pub clock: Arc<RecClock>,
    pub stop: Arc<AtomicBool>,
    pub errors: Arc<ErrorSlot>,
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub out_w: u32,
    pub out_h: u32,
    pub fps: u32,
}

unsafe impl Send for TickerContext {}

/// Body of the video thread: emits exactly one frame per frame interval of
/// media time, each showing the newest captured picture.
pub fn run_ticker(ctx: TickerContext) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // Keep the PC and the display awake for as long as this thread lives,
        // so a long meeting is not cut short by the sleep timer. Windows drops
        // the request automatically when the thread exits.
        SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
    }
    crate::boost_video_thread();
    let mut converter = match Converter::new(&ctx.device, &ctx.context, ctx.out_w, ctx.out_h, ctx.fps) {
        Ok(c) => c,
        Err(e) => {
            ctx.errors.set(format!("video setup failed: {e:#}"));
            return;
        }
    };

    let fps = ctx.fps as i64;
    let mut next_index: i64 = 0;
    while !ctx.stop.load(Ordering::Relaxed) {
        let source_pos = ctx.clock.frames_at(qpc_hns());
        let Some(media_pos) = ctx.clock.media_frames(source_pos) else {
            thread::sleep(Duration::from_millis(5)); // paused
            continue;
        };
        let media_hns = frames_to_hns(media_pos);
        let index = media_hns * fps / HNS_PER_SEC;
        if index < next_index {
            let due_hns = next_index * HNS_PER_SEC / fps;
            let wait = ((due_hns - media_hns) / 10).clamp(500, 20_000);
            thread::sleep(Duration::from_micros(wait as u64));
            continue;
        }
        if index > next_index {
            ctx.shared.skipped.fetch_add((index - next_index) as u64, Ordering::Relaxed);
        }
        next_index = index + 1;

        match emit_frame(&ctx, &mut converter, index * HNS_PER_SEC / fps) {
            Ok(true) => {}
            Ok(false) => {
                ctx.shared.skipped.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                ctx.errors.set(format!("video encoding failed: {e:#}"));
                return;
            }
        }
    }
}

/// Returns `Ok(false)` if the frame was skipped because the encoder is saturated.
fn emit_frame(ctx: &TickerContext, converter: &mut Converter, pts_hns: i64) -> Result<bool> {
    let Some(frame) = ctx.encoder.alloc_video_sample()? else { return Ok(false) };
    {
        // Held across the conversion so the capture thread cannot replace or
        // overwrite the texture while the GPU command is being issued.
        let slot = ctx.shared.slot.lock().unwrap();
        let Some(source) = slot.texture.as_ref() else { return Ok(false) };
        converter.convert(source, slot.width, slot.height, &frame.texture, frame.subresource)?;
    }
    ctx.encoder.write_video(frame, pts_hns)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_shape_fills_the_output() {
        let r = fit_rect(1920, 1080, 1920, 1080);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1920, 1080));
        let r = fit_rect(3840, 2160, 1920, 1080);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1920, 1080));
    }

    #[test]
    fn narrower_source_is_pillarboxed() {
        let r = fit_rect(1000, 1000, 1920, 1080);
        assert_eq!((r.top, r.bottom), (0, 1080));
        assert_eq!(r.right - r.left, 1080);
        assert_eq!(r.left, 420);
    }

    #[test]
    fn wider_source_is_letterboxed_on_even_pixels() {
        let r = fit_rect(2000, 500, 1920, 1080);
        assert_eq!((r.left, r.right), (0, 1920));
        assert_eq!(r.bottom - r.top, 480);
        assert_eq!(r.top % 2, 0);
        let r = fit_rect(1001, 333, 1280, 720);
        assert!(r.left % 2 == 0 && r.top % 2 == 0 && (r.right - r.left) % 2 == 0 && (r.bottom - r.top) % 2 == 0);
        assert!(r.right <= 1280 && r.bottom <= 720);
    }
}
