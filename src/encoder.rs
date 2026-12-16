//! H.264 + AAC in MP4 through a Media Foundation sink writer.
//!
//! Video frames reach the encoder as NV12 textures that never leave the GPU: the
//! sink writer shares our D3D11 device, so a hardware encoder (AMD, Intel, NVIDIA)
//! reads them directly. If the machine has no hardware encoder, Media Foundation
//! falls back to its software H.264 encoder without any change here.
//!
//! Every sample carries an explicit timestamp, so the container is correct even
//! when a frame is skipped or the recording is paused.

use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{GUID, HSTRING, Interface};

use crate::clock::{HNS_PER_SEC, SAMPLE_RATE, frames_to_hns};

/// NV12 textures the encoder may hold at once. When all are in flight the
/// encoder is falling behind and the next frame is skipped instead of queued,
/// which bounds memory and latency.
const VIDEO_POOL_SIZE: u32 = 12;

#[derive(Clone, Copy, Debug)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

pub struct EncoderConfig<'a> {
    pub path: &'a Path,
    /// `None` records sound only.
    pub video: Option<VideoConfig>,
    /// `None` records video only.
    pub audio_bitrate: Option<u32>,
    /// Write fragmented MP4, which stays playable if the recorder is killed.
    pub fragmented: bool,
}

pub struct Encoder {
    writer: IMFSinkWriter,
    /// Present only when recording video.
    video: Option<VideoStream>,
    audio_stream: Option<u32>,
    frame_duration: i64,
    audio_frames: AtomicI64,
    video_frames: AtomicU64,
}

// Media Foundation's sink writer, sample allocator and DXGI device manager are
// free-threaded objects, documented as safe to call from any thread.
unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

struct VideoStream {
    index: u32,
    allocator: IMFVideoSampleAllocatorEx,
    _manager: IMFDXGIDeviceManager,
}

/// One NV12 texture from the encoder's pool, wrapped in the sample that will
/// carry it. Dropping it returns the texture to the pool.
pub struct VideoSample {
    pub sample: IMFSample,
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
    buffer: IMFMediaBuffer,
}

pub fn startup() -> Result<()> {
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("Media Foundation is not available")
}

pub fn shutdown() {
    unsafe {
        let _ = MFShutdown();
    }
}

fn pack(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

fn attributes(capacity: u32) -> Result<IMFAttributes> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, capacity)? };
    attrs.context("MFCreateAttributes returned nothing")
}

/// Fields shared by the compressed and uncompressed video types.
fn video_type(subtype: &GUID, cfg: &VideoConfig) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(cfg.width, cfg.height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(cfg.fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        // The video processor produces BT.709 limited range; say so, or players
        // guess and screen recordings come out washed out or crushed.
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}

impl Encoder {
    /// `device` is the GPU device video frames live on; it is required exactly
    /// when `cfg.video` is set.
    pub fn new(cfg: &EncoderConfig, device: Option<&ID3D11Device>) -> Result<Self> {
        anyhow::ensure!(cfg.video.is_some() || cfg.audio_bitrate.is_some(), "nothing to record");
        unsafe {
            let attrs = attributes(8)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;

            let manager = match cfg.video {
                None => None,
                Some(_) => {
                    let device = device.context("recording video needs a GPU device")?;
                    let mut token = 0u32;
                    let mut manager: Option<IMFDXGIDeviceManager> = None;
                    MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                    let manager = manager.context("MFCreateDXGIDeviceManager returned nothing")?;
                    manager.ResetDevice(device, token).context("the GPU device was rejected by Media Foundation")?;
                    attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)?;
                    Some(manager)
                }
            };
            let container =
                if cfg.fragmented { MFTranscodeContainerType_FMPEG4 } else { MFTranscodeContainerType_MPEG4 };
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &container)?;

            let url = HSTRING::from(cfg.path.as_os_str());
            let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(&url, None, &attrs)
                .with_context(|| format!("cannot create output file {}", cfg.path.display()))?;

            // --- video -------------------------------------------------------
            // (stream index, uncompressed input type)
            let video_stream = match &cfg.video {
                None => None,
                Some(video) => {
                    let h264 = video_type(&MFVideoFormat_H264, video)?;
                    h264.SetUINT32(&MF_MT_AVG_BITRATE, video.bitrate)?;
                    h264.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
                    let index = writer.AddStream(&h264).context("no H.264 encoder accepted the video format")?;

                    let nv12 = video_type(&MFVideoFormat_NV12, video)?;
                    let tuning = attributes(6)?;
                    tuning.SetUINT32(
                        &CODECAPI_AVEncCommonRateControlMode,
                        eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32,
                    )?;
                    tuning.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, video.bitrate)?;
                    // A keyframe every 4 s: cheap for mostly-static screens, still seekable.
                    tuning.SetUINT32(&CODECAPI_AVEncMPVGOPSize, video.fps * 4)?;
                    tuning.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0)?;
                    if writer.SetInputMediaType(index, &nv12, &tuning).is_err() {
                        // Some encoder drivers refuse tuning hints; they are optional.
                        writer.SetInputMediaType(index, &nv12, None).context("the H.264 encoder rejected NV12 input")?;
                    }
                    Some((index, nv12))
                }
            };

            // --- audio -------------------------------------------------------
            let audio_stream = match cfg.audio_bitrate {
                None => None,
                Some(bitrate) => {
                    let aac = MFCreateMediaType()?;
                    aac.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    aac.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                    aac.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                    aac.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE as u32)?;
                    aac.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                    aac.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, aac_bytes_per_second(bitrate))?;
                    aac.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                    aac.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
                    let stream = writer.AddStream(&aac).context("no AAC encoder available")?;

                    let pcm = MFCreateMediaType()?;
                    pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                    pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                    pcm.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE as u32)?;
                    pcm.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                    pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
                    pcm.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, SAMPLE_RATE as u32 * 4)?;
                    pcm.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
                    writer.SetInputMediaType(stream, &pcm, None).context("the AAC encoder rejected PCM input")?;
                    Some(stream)
                }
            };

            // --- pool of GPU textures for video frames ------------------------
            let video = match (video_stream, manager) {
                (Some((index, nv12)), Some(manager)) => {
                    let mut allocator: Option<IMFVideoSampleAllocatorEx> = None;
                    MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut allocator as *mut _ as *mut _)?;
                    let allocator = allocator.context("MFCreateVideoSampleAllocatorEx returned nothing")?;
                    allocator.SetDirectXManager(&manager)?;
                    let pool = attributes(2)?;
                    pool.SetUINT32(
                        &MF_SA_D3D11_BINDFLAGS,
                        (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    )?;
                    pool.SetUINT32(&MF_SA_D3D11_USAGE, D3D11_USAGE_DEFAULT.0 as u32)?;
                    allocator
                        .InitializeSampleAllocatorEx(2, VIDEO_POOL_SIZE, &pool, &nv12)
                        .context("could not allocate GPU textures for encoding")?;
                    Some(VideoStream { index, allocator, _manager: manager })
                }
                _ => None,
            };

            writer.BeginWriting().context("the encoder failed to start")?;

            Ok(Self {
                writer,
                video,
                audio_stream,
                frame_duration: cfg.video.map(|v| HNS_PER_SEC / v.fps as i64).unwrap_or(0),
                audio_frames: AtomicI64::new(0),
                video_frames: AtomicU64::new(0),
            })
        }
    }

    pub fn has_audio(&self) -> bool {
        self.audio_stream.is_some()
    }

    pub fn video_frames(&self) -> u64 {
        self.video_frames.load(Ordering::Relaxed)
    }

    /// Takes a texture from the pool, or `None` if the encoder is saturated.
    pub fn alloc_video_sample(&self) -> Result<Option<VideoSample>> {
        let video = self.video.as_ref().context("this recording has no video")?;
        unsafe {
            let sample = match video.allocator.AllocateSample() {
                Ok(sample) => sample,
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(None),
                Err(e) => return Err(e).context("video sample allocation failed"),
            };
            let buffer = sample.GetBufferByIndex(0)?;
            let dxgi: IMFDXGIBuffer = buffer.cast()?;
            let mut texture: Option<ID3D11Texture2D> = None;
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut texture as *mut _ as *mut _)?;
            let texture = texture.context("pooled sample has no texture")?;
            let subresource = dxgi.GetSubresourceIndex()?;
            Ok(Some(VideoSample { sample, texture, subresource, buffer }))
        }
    }

    /// Queues a filled texture for encoding at `pts_hns` (media time).
    pub fn write_video(&self, frame: VideoSample, pts_hns: i64) -> Result<()> {
        let video = self.video.as_ref().context("this recording has no video")?;
        unsafe {
            // A texture-backed buffer reports length 0 until told otherwise, and
            // the encoder would treat the frame as empty.
            let buffer2d: IMF2DBuffer = frame.buffer.cast()?;
            frame.buffer.SetCurrentLength(buffer2d.GetContiguousLength()?)?;
            frame.sample.SetSampleTime(pts_hns)?;
            frame.sample.SetSampleDuration(self.frame_duration)?;
            self.writer.WriteSample(video.index, &frame.sample)?;
        }
        self.video_frames.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Queues interleaved 16-bit stereo PCM. Audio is timestamped by sample
    /// count, so it is gapless by construction.
    pub fn write_audio(&self, pcm: &[i16]) -> Result<()> {
        let Some(stream) = self.audio_stream else { return Ok(()) };
        let frames = (pcm.len() / 2) as i64;
        let bytes = pcm.len() * 2;
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, data, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;

            let position = self.audio_frames.fetch_add(frames, Ordering::Relaxed);
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(frames_to_hns(position))?;
            sample.SetSampleDuration(frames_to_hns(position + frames) - frames_to_hns(position))?;
            self.writer.WriteSample(stream, &sample)?;
        }
        Ok(())
    }

    /// Flushes the encoders and writes the file index. Blocks until done.
    pub fn finalize(&self) -> Result<()> {
        unsafe { self.writer.Finalize() }.context("failed to finalize the recording")
    }
}

/// The Microsoft AAC encoder accepts exactly four bitrates.
fn aac_bytes_per_second(bitrate: u32) -> u32 {
    match bitrate {
        0..=104_000 => 12_000,
        104_001..=144_000 => 16_000,
        144_001..=176_000 => 20_000,
        _ => 24_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_bitrate_snaps_to_a_supported_value() {
        assert_eq!(aac_bytes_per_second(96_000), 12_000);
        assert_eq!(aac_bytes_per_second(128_000), 16_000);
        assert_eq!(aac_bytes_per_second(160_000), 20_000);
        assert_eq!(aac_bytes_per_second(192_000), 24_000);
        assert_eq!(aac_bytes_per_second(320_000), 24_000);
    }
}
