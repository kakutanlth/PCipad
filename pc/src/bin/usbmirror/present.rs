//! Shows decoded frames in the window.
//!
//! Uses the Direct3D 11 video processor, which converts NV12 to RGB, rotates
//! by quarter turns and scales in one GPU pass, straight into a flip-model
//! swap chain. Presents without blocking on vsync. By default the desktop
//! compositor shows each frame at the next refresh (no tearing); optionally
//! frames can be shown immediately, which saves up to one refresh at the
//! cost of visible tearing lines (`--tearing` or the V key).

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use windows::core::{Interface, Result};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::IMF2DBuffer;

use crate::decoder::{DecodedFrame, Picture};

struct Processor {
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    width: u32,
    height: u32,
}

pub struct Presenter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    video_context1: Option<ID3D11VideoContext1>,
    swap_chain: IDXGISwapChain1,
    /// The system supports presenting with tearing.
    tearing_supported: bool,
    /// Present immediately, tearing allowed (lower delay, visible tear lines).
    pub allow_tearing: bool,
    width: u32,
    height: u32,
    processor: Option<Processor>,
    output_view: Option<ID3D11VideoProcessorOutputView>,
    /// Input views for the decoder's texture-array slices, created once each.
    input_views: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
    /// For software decoding: frames are uploaded here first.
    upload: Option<(ID3D11Texture2D, u32, u32)>,
}

impl Presenter {
    pub fn new(device: &ID3D11Device, hwnd: HWND, width: u32, height: u32) -> Result<Presenter> {
        unsafe {
            let context = device.GetImmediateContext()?;
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            let video_context1 = video_context.cast::<ID3D11VideoContext1>().ok();

            let dxgi_device: IDXGIDevice1 = device.cast()?;
            // At most one frame queued for display.
            let _ = dxgi_device.SetMaximumFrameLatency(1);
            let factory: IDXGIFactory2 = dxgi_device.GetAdapter()?.GetParent()?;
            let tearing = factory
                .cast::<IDXGIFactory5>()
                .map(|f5| {
                    let mut allow = windows::core::BOOL(0);
                    f5.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        &mut allow as *mut _ as *mut _,
                        std::mem::size_of_val(&allow) as u32,
                    )
                    .is_ok()
                        && allow.as_bool()
                })
                .unwrap_or(false);

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width.max(1),
                Height: height.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: swap_chain_flags(tearing).0 as u32,
                ..Default::default()
            };
            let swap_chain = factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None)?;
            // We handle fullscreen ourselves (borderless window).
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);

            Ok(Presenter {
                device: device.clone(),
                context,
                video_device,
                video_context,
                video_context1,
                swap_chain,
                tearing_supported: tearing,
                allow_tearing: false,
                width: width.max(1),
                height: height.max(1),
                processor: None,
                output_view: None,
                input_views: HashMap::new(),
                upload: None,
            })
        }
    }

    pub fn tearing_supported(&self) -> bool {
        self.tearing_supported
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.width, self.height) {
            return Ok(());
        }
        self.output_view = None;
        unsafe {
            self.swap_chain.ResizeBuffers(
                0,
                width,
                height,
                DXGI_FORMAT_UNKNOWN,
                swap_chain_flags(self.tearing_supported),
            )?;
        }
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Forget cached views (after the decoder was recreated).
    pub fn reset_inputs(&mut self) {
        self.input_views.clear();
    }

    /// Draws `frame`, rotated by its orientation plus `extra_quarter_turns`
    /// clockwise, scaled to fit the window, and presents it.
    pub fn present(
        &mut self,
        frame: &DecodedFrame,
        extra_quarter_turns: u32,
        full_range: bool,
    ) -> Result<()> {
        unsafe {
            self.ensure_processor(frame.coded_width, frame.coded_height)?;
            let input = self.input_view(frame)?;
            let output = self.output_view()?;
            let processor = &self.processor.as_ref().unwrap().processor;
            let vc = &self.video_context;

            let turns =
                (orientation_quarter_turns(frame.meta.orientation) + extra_quarter_turns) % 4;
            let rotation = match turns {
                1 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
                2 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
                3 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
                _ => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
            };
            let (shown_w, shown_h) = if turns % 2 == 1 {
                (frame.height, frame.width)
            } else {
                (frame.width, frame.height)
            };
            let dest = fit(shown_w, shown_h, self.width, self.height);
            let source = RECT {
                left: 0,
                top: 0,
                right: frame.width as i32,
                bottom: frame.height as i32,
            };
            let target = RECT {
                left: 0,
                top: 0,
                right: self.width as i32,
                bottom: self.height as i32,
            };

            vc.VideoProcessorSetStreamFrameFormat(
                processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            vc.VideoProcessorSetStreamAutoProcessingMode(processor, 0, false);
            vc.VideoProcessorSetStreamRotation(processor, 0, true, rotation);
            vc.VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&source));
            vc.VideoProcessorSetStreamDestRect(processor, 0, true, Some(&dest));
            vc.VideoProcessorSetOutputTargetRect(processor, true, Some(&target));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            vc.VideoProcessorSetOutputBackgroundColor(processor, false, &black);
            if let Some(vc1) = &self.video_context1 {
                let input_space = if full_range {
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                } else {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                };
                vc1.VideoProcessorSetStreamColorSpace1(processor, 0, input_space);
                vc1.VideoProcessorSetOutputColorSpace1(
                    processor,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            }

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input)),
                ..Default::default()
            };
            let blt = vc.VideoProcessorBlt(processor, &output, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            blt?;

            let flags = if self.tearing_supported && self.allow_tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            self.swap_chain.Present(0, flags).ok()
        }
    }

    /// Clears the window to black (no stream).
    pub fn clear(&mut self) -> Result<()> {
        unsafe {
            let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let mut rtv = None;
            self.device
                .CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            if let Some(rtv) = rtv {
                self.context
                    .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            self.swap_chain.Present(0, DXGI_PRESENT(0)).ok()
        }
    }

    unsafe fn ensure_processor(&mut self, width: u32, height: u32) -> Result<()> {
        if self
            .processor
            .as_ref()
            .is_some_and(|p| p.width == width && p.height == height)
        {
            return Ok(());
        }
        self.processor = None;
        self.output_view = None;
        self.input_views.clear();
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = self.video_device.CreateVideoProcessorEnumerator(&desc)?;
        let processor = self.video_device.CreateVideoProcessor(&enumerator, 0)?;
        self.processor = Some(Processor {
            enumerator,
            processor,
            width,
            height,
        });
        Ok(())
    }

    unsafe fn output_view(&mut self) -> Result<ID3D11VideoProcessorOutputView> {
        if let Some(v) = &self.output_view {
            return Ok(v.clone());
        }
        // With a flip-model swap chain, buffer 0 is always the current back buffer.
        let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view = None;
        self.video_device.CreateVideoProcessorOutputView(
            &back,
            &self.processor.as_ref().unwrap().enumerator,
            &desc,
            Some(&mut view),
        )?;
        let view = view.unwrap();
        self.output_view = Some(view.clone());
        Ok(view)
    }

    unsafe fn input_view(&mut self, frame: &DecodedFrame) -> Result<ID3D11VideoProcessorInputView> {
        let (texture, slice) = match &frame.picture {
            Picture::Gpu { texture, slice } => (texture.clone(), *slice),
            Picture::Cpu => (self.upload_cpu_frame(frame)?, 0),
        };
        let key = (texture.as_raw() as usize, slice);
        if let Some(v) = self.input_views.get(&key) {
            return Ok(v.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        let mut view = None;
        self.video_device.CreateVideoProcessorInputView(
            &texture,
            &self.processor.as_ref().unwrap().enumerator,
            &desc,
            Some(&mut view),
        )?;
        let view = view.unwrap();
        // The decoder recycles a small pool of textures, so this stays small.
        if self.input_views.len() > 64 {
            self.input_views.clear();
        }
        self.input_views.insert(key, view.clone());
        Ok(view)
    }

    /// Software decode path: copy the NV12 picture into a GPU texture.
    unsafe fn upload_cpu_frame(&mut self, frame: &DecodedFrame) -> Result<ID3D11Texture2D> {
        let (w, h) = (frame.coded_width, frame.coded_height);
        if !self
            .upload
            .as_ref()
            .is_some_and(|(_, uw, uh)| (*uw, *uh) == (w, h))
        {
            self.input_views.clear();
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_DECODER.0 as u32,
                ..Default::default()
            };
            let mut texture = None;
            if self
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .is_err()
            {
                desc.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut texture))?;
            }
            self.upload = Some((texture.unwrap(), w, h));
        }
        let texture = self.upload.as_ref().unwrap().0.clone();
        let buffer = frame.sample.GetBufferByIndex(0)?;
        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scanline = std::ptr::null_mut();
            let mut pitch = 0i32;
            buffer2d.Lock2D(&mut scanline, &mut pitch)?;
            self.context.UpdateSubresource(
                &texture,
                0,
                None,
                scanline as *const _,
                pitch as u32,
                0,
            );
            buffer2d.Unlock2D()?;
        } else {
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            self.context
                .UpdateSubresource(&texture, 0, None, ptr as *const _, w, 0);
            buffer.Unlock()?;
        }
        Ok(texture)
    }
}

fn swap_chain_flags(tearing: bool) -> DXGI_SWAP_CHAIN_FLAG {
    if tearing {
        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
    } else {
        DXGI_SWAP_CHAIN_FLAG(0)
    }
}

/// CGImagePropertyOrientation -> clockwise quarter turns needed to show it upright.
pub fn orientation_quarter_turns(orientation: u32) -> u32 {
    match orientation {
        3 | 4 => 2,
        6 | 7 => 1,
        5 | 8 => 3,
        _ => 0,
    }
}

/// The largest rectangle with aspect `w:h` centered in `bw x bh`.
fn fit(w: u32, h: u32, bw: u32, bh: u32) -> RECT {
    let (w, h, bw, bh) = (w.max(1) as u64, h.max(1) as u64, bw as u64, bh as u64);
    let (dw, dh) = if bw * h > bh * w {
        (bh * w / h, bh)
    } else {
        (bw, bw * h / w)
    };
    let left = ((bw - dw) / 2) as i32;
    let top = ((bh - dh) / 2) as i32;
    RECT {
        left,
        top,
        right: left + dw as i32,
        bottom: top + dh as i32,
    }
}
