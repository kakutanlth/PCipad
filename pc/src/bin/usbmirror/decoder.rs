//! H.264 decoding with Microsoft's built-in decoder (a Media Foundation
//! transform). When given the D3D11 device it decodes on the GPU (DXVA) and
//! hands back GPU textures; otherwise it falls back to software decoding into
//! system memory.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;

use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

/// Per-frame information carried from input to output.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameMeta {
    pub orientation: u32,
    pub received_ns: u64,
    pub capture_to_pc_ns: Option<i64>,
}

/// Where a decoded picture lives.
pub enum Picture {
    /// GPU decode: a slice of the decoder's texture array.
    Gpu {
        texture: ID3D11Texture2D,
        slice: u32,
    },
    /// Software decode: NV12 in system memory (Y plane, then UV plane).
    Cpu,
}

pub struct DecodedFrame {
    /// Keeps the decoder's buffer alive while the frame is shown.
    pub sample: IMFSample,
    pub picture: Picture,
    /// Coded size of the decoded surface.
    pub coded_width: u32,
    pub coded_height: u32,
    /// Visible area (coded size minus padding, e.g. 1088 -> 1080).
    pub width: u32,
    pub height: u32,
    /// Full range (0-255) as opposed to video range (16-235).
    pub full_range: bool,
    pub meta: FrameMeta,
}

pub struct Decoder {
    mft: IMFTransform,
    pub hardware: bool,
    provides_samples: bool,
    output_buffer_size: u32,
    coded_width: u32,
    coded_height: u32,
    width: u32,
    height: u32,
    full_range: bool,
    pending: VecDeque<(i64, FrameMeta)>,
    last_meta: FrameMeta,
}

impl Decoder {
    /// `manager` enables GPU decoding.
    pub fn new(manager: Option<&IMFDXGIDeviceManager>, width: u32, height: u32) -> Result<Decoder> {
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let attributes = mft.GetAttributes()?;
            // Without this the decoder holds several frames back.
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);

            let mut hardware = false;
            if let Some(manager) = manager {
                let aware = attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
                if aware
                    && mft
                        .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                        .is_ok()
                {
                    hardware = true;
                }
            }

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(0, &input, 0)?;

            let mut decoder = Decoder {
                mft,
                hardware,
                provides_samples: false,
                output_buffer_size: 0,
                coded_width: width,
                coded_height: height,
                width,
                height,
                full_range: true,
                pending: VecDeque::new(),
                last_meta: FrameMeta::default(),
            };
            decoder.configure_output()?;
            decoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    /// Picks NV12 output and reads the picture size and range.
    fn configure_output(&mut self) -> Result<()> {
        unsafe {
            let mut index = 0;
            let chosen = loop {
                // Errors with MF_E_NO_MORE_TYPES when NV12 isn't offered.
                let t = self.mft.GetOutputAvailableType(0, index)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    break t;
                }
                index += 1;
            };
            self.mft.SetOutputType(0, &chosen, 0)?;

            if let Ok(size) = chosen.GetUINT64(&MF_MT_FRAME_SIZE) {
                self.coded_width = (size >> 32) as u32;
                self.coded_height = size as u32;
            }
            self.width = self.coded_width;
            self.height = self.coded_height;
            let mut area = MFVideoArea::default();
            let mut area_size = 0u32;
            let area_bytes = std::slice::from_raw_parts_mut(
                &mut area as *mut MFVideoArea as *mut u8,
                std::mem::size_of::<MFVideoArea>(),
            );
            if chosen
                .GetBlob(
                    &MF_MT_MINIMUM_DISPLAY_APERTURE,
                    area_bytes,
                    Some(&mut area_size),
                )
                .is_ok()
                && area.Area.cx > 0
                && area.Area.cy > 0
            {
                self.width = area.Area.cx as u32;
                self.height = area.Area.cy as u32;
            }
            // The source is 420f (full range); trust the decoder if it says otherwise.
            self.full_range = match chosen.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) {
                Ok(r) => r as i32 != MFNominalRange_16_235.0,
                Err(_) => true,
            };

            let info = self.mft.GetOutputStreamInfo(0)?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.provides_samples = info.dwFlags & provides != 0;
            self.output_buffer_size = info.cbSize;
            Ok(())
        }
    }

    /// Decodes one access unit. Returns the newest picture that came out, if any.
    pub fn decode(
        &mut self,
        data: &[u8],
        keyframe: bool,
        meta: FrameMeta,
    ) -> Result<Option<DecodedFrame>> {
        // Sample times only need to be unique and increasing.
        let time = (meta.received_ns / 100) as i64;
        let sample = unsafe { input_sample(data, time, keyframe)? };
        self.pending.push_back((time, meta));
        while self.pending.len() > 32 {
            self.pending.pop_front();
        }

        let mut newest = None;
        loop {
            match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(e) if e.code() == MF_E_NOTACCEPTING => match self.next_output()? {
                    Some(frame) => newest = Some(frame),
                    None => return Err(e),
                },
                Err(e) => return Err(e),
            }
        }
        while let Some(frame) = self.next_output()? {
            newest = Some(frame);
        }
        Ok(newest)
    }

    fn next_output(&mut self) -> Result<Option<DecodedFrame>> {
        loop {
            let provided = if self.provides_samples {
                None
            } else {
                Some(unsafe { output_sample(self.output_buffer_size.max(1))? })
            };
            let mut buffer = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let result = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status)
            };
            let sample = unsafe { ManuallyDrop::take(&mut buffer.pSample) };
            drop(unsafe { ManuallyDrop::take(&mut buffer.pEvents) });
            match result {
                Ok(()) => match sample {
                    Some(sample) => return self.wrap(sample).map(Some),
                    None => return Ok(None),
                },
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.configure_output()?;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn wrap(&mut self, sample: IMFSample) -> Result<DecodedFrame> {
        unsafe {
            let time = sample.GetSampleTime().unwrap_or(0);
            while self.pending.front().is_some_and(|(t, _)| *t < time) {
                self.pending.pop_front();
            }
            let meta = match self.pending.front() {
                Some((t, m)) if *t == time => {
                    let m = *m;
                    self.pending.pop_front();
                    m
                }
                _ => self.last_meta,
            };
            self.last_meta = meta;

            let buffer = sample.GetBufferByIndex(0)?;
            let picture = match buffer.cast::<IMFDXGIBuffer>() {
                Ok(dxgi) => {
                    let mut raw = std::ptr::null_mut();
                    dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                    Picture::Gpu {
                        texture: ID3D11Texture2D::from_raw(raw),
                        slice: dxgi.GetSubresourceIndex()?,
                    }
                }
                Err(_) => Picture::Cpu,
            };
            Ok(DecodedFrame {
                sample,
                picture,
                coded_width: self.coded_width,
                coded_height: self.coded_height,
                width: self.width,
                height: self.height,
                full_range: self.full_range,
                meta,
            })
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

unsafe fn input_sample(data: &[u8], time: i64, keyframe: bool) -> Result<IMFSample> {
    let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
    let mut ptr = std::ptr::null_mut();
    buffer.Lock(&mut ptr, None, None)?;
    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
    buffer.Unlock()?;
    buffer.SetCurrentLength(data.len() as u32)?;
    let sample = MFCreateSample()?;
    sample.AddBuffer(&buffer)?;
    sample.SetSampleTime(time)?;
    sample.SetSampleDuration(166_667)?; // 1/60 s in 100 ns units
    if keyframe {
        sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
    }
    Ok(sample)
}

unsafe fn output_sample(size: u32) -> Result<IMFSample> {
    let buffer = MFCreateMemoryBuffer(size)?;
    let sample = MFCreateSample()?;
    sample.AddBuffer(&buffer)?;
    Ok(sample)
}
