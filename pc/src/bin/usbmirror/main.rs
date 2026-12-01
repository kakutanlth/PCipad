//! usbmirror: the viewer. Shows the iPad's screen in a window, decoded on the
//! GPU, with the lowest delay we can manage.
//!
//! Keys: F11 or double-click = fullscreen, Esc = leave fullscreen,
//! R = rotate 90°, C = switch color range (if blacks look grey or crushed).

#[cfg(windows)]
mod decoder;
#[cfg(windows)]
mod present;
#[cfg(windows)]
mod window;

const USAGE: &str = "\
usbmirror: show your iPad's screen from the USB Mirror app

USAGE:
    usbmirror [OPTIONS]

OPTIONS:
    --udid <UDID>    Use this device (default: the first one connected by USB)
    --port <PORT>    Port the broadcast extension listens on (default: 7655)
    --software       Decode on the CPU instead of the GPU
    -h, --help       Show this help

KEYS:
    F11 / double-click   Fullscreen on/off      Esc   Leave fullscreen
    R                    Rotate 90°             C     Switch color range";

struct Args {
    udid: Option<String>,
    port: u16,
    software: bool,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut args = Args {
        udid: None,
        port: usbmirror::proto::DEFAULT_PORT,
        software: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--udid" => args.udid = Some(it.next().ok_or("--udid needs a value")?),
            "--port" => {
                args.port = it
                    .next()
                    .ok_or("--port needs a value")?
                    .parse()
                    .map_err(|_| "--port must be a number between 1 and 65535")?
            }
            "--software" => args.software = true,
            "-h" | "--help" => return Ok(None),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Some(args))
}

fn main() -> std::process::ExitCode {
    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return std::process::ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return std::process::ExitCode::from(2);
        }
    };
    #[cfg(windows)]
    {
        if let Err(e) = viewer::run(args) {
            eprintln!("error: {e}");
            return std::process::ExitCode::FAILURE;
        }
        std::process::ExitCode::SUCCESS
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        eprintln!("The viewer runs on Windows only. On other systems, use usbmirror-probe to test the link.");
        std::process::ExitCode::FAILURE
    }
}

#[cfg(windows)]
mod viewer {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use windows::core::{Interface, Result};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_F11};

    use usbmirror::client::{
        now_ns, Client, ClientOptions, Connection, FrameQueue, Millis, ReceivedFrame,
    };
    use usbmirror::proto::CODEC_H264_ANNEX_B;
    use usbmirror::usbmux::Mux;

    use crate::decoder::{DecodedFrame, Decoder, FrameMeta};
    use crate::present::Presenter;
    use crate::window::{Window, WindowEvent, VK_DOUBLE_CLICK};
    use crate::Args;

    fn create_device() -> Result<(ID3D11Device, IMFDXGIDeviceManager)> {
        unsafe {
            let mut device = None;
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let device = device.unwrap();
            // The decoder uses the device from its own threads.
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(&device, token)?;
            Ok((device, manager))
        }
    }

    pub fn run(args: Args) -> Result<()> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        }
        let mut window = Window::create("USB Mirror", 1280, 960)?;
        let (device, manager) = create_device()?;
        let (w, h) = window.client_size();
        let mut presenter = Presenter::new(&device, window.hwnd, w, h)?;
        println!(
            "USB Mirror viewer. F11 = fullscreen, R = rotate, C = color range. Tearing allowed: {}",
            presenter.tearing()
        );

        let queue = Arc::new(FrameQueue::new(6));
        let client = Client::start(
            ClientOptions {
                mux: Mux::from_env(),
                udid: args.udid.clone(),
                port: args.port,
            },
            Arc::clone(&queue),
        );

        let mut decoder: Option<(Decoder, u32, u32)> = None;
        let mut shown: Option<DecodedFrame> = None;
        let mut extra_turns = 0u32;
        let mut range_flipped = false;
        let mut stats = ViewerStats::default();
        let mut next_report = Instant::now() + Duration::from_secs(1);
        let mut title_state = String::new();
        let _ = presenter.clear();

        loop {
            let mut redraw = false;
            for event in window.pump() {
                match event {
                    WindowEvent::Close => return Ok(()),
                    WindowEvent::Resized(w, h) => {
                        if let Err(e) = presenter.resize(w, h) {
                            eprintln!("resize failed: {e}");
                        }
                        redraw = true;
                    }
                    WindowEvent::Redraw => redraw = true,
                    WindowEvent::Key(key) => match key {
                        k if k == VK_F11.0 || k == VK_DOUBLE_CLICK => window.toggle_fullscreen(),
                        k if k == VK_ESCAPE.0 && window.is_fullscreen() => {
                            window.toggle_fullscreen()
                        }
                        k if k == u16::from(b'R') => {
                            extra_turns = (extra_turns + 1) % 4;
                            redraw = true;
                        }
                        k if k == u16::from(b'C') => {
                            range_flipped = !range_flipped;
                            println!(
                                "color range switched ({})",
                                if range_flipped { "flipped" } else { "auto" }
                            );
                            redraw = true;
                        }
                        _ => {}
                    },
                }
            }

            let mut new_picture = false;
            for ReceivedFrame {
                frame,
                received_ns,
                capture_to_pc_ns,
            } in queue.take_all(Duration::from_millis(4))
            {
                if frame.codec != CODEC_H264_ANNEX_B {
                    continue;
                }
                // (Re)create the decoder when the size changes. The queue
                // only lets a stream start at a keyframe.
                if !decoder
                    .as_ref()
                    .is_some_and(|(_, dw, dh)| (*dw, *dh) == (frame.width, frame.height))
                {
                    shown = None;
                    decoder = None;
                    presenter.reset_inputs();
                    let manager = (!args.software).then_some(&manager);
                    match Decoder::new(manager, frame.width, frame.height) {
                        Ok(d) => {
                            println!(
                                "decoder: {}x{} on the {}",
                                frame.width,
                                frame.height,
                                if d.hardware { "GPU" } else { "CPU (software)" }
                            );
                            stats.hardware = d.hardware;
                            decoder = Some((d, frame.width, frame.height));
                        }
                        Err(e) => {
                            eprintln!("cannot start the H.264 decoder: {e}");
                            queue.resync();
                            break;
                        }
                    }
                }
                let meta = FrameMeta {
                    orientation: frame.orientation,
                    received_ns,
                    capture_to_pc_ns,
                };
                let (dec, _, _) = decoder.as_mut().unwrap();
                match dec.decode(&frame.data, frame.keyframe, meta) {
                    Ok(Some(picture)) => {
                        shown = Some(picture);
                        new_picture = true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("decode error ({e}); waiting for the next keyframe");
                        stats.decode_errors += 1;
                        shown = None;
                        decoder = None;
                        presenter.reset_inputs();
                        queue.resync();
                        break;
                    }
                }
            }

            if let Some(picture) = &shown {
                if new_picture || redraw {
                    let full_range = picture.full_range != range_flipped;
                    match presenter.present(picture, extra_turns, full_range) {
                        Ok(()) => {
                            if new_picture {
                                stats.record(&picture.meta);
                            }
                        }
                        Err(e) => {
                            eprintln!("present failed: {e}");
                            presenter.reset_inputs();
                        }
                    }
                }
            } else if redraw {
                let _ = presenter.clear();
            }

            if Instant::now() >= next_report {
                next_report += Duration::from_secs(1);
                let report = client.take_report();
                for line in &report.events {
                    println!("{line}");
                }
                let connected = matches!(report.connection, Connection::Connected(_));
                if !connected && shown.is_some() {
                    shown = None;
                    let _ = presenter.clear();
                }
                let title = match &report.connection {
                    Connection::Connected(_) => stats.title(&report, queue.dropped()),
                    Connection::WaitingForBroadcast => {
                        "USB Mirror - iPad found. Start the broadcast: USB Mirror app > record button".into()
                    }
                    Connection::Searching(why) => format!("USB Mirror - {why}"),
                };
                if connected {
                    println!("{title}");
                }
                if title != title_state {
                    window.set_title(&title);
                    title_state = title;
                }
                stats.reset_window();
            }
        }
    }

    #[derive(Default)]
    struct ViewerStats {
        shown: u64,
        /// Received on PC -> presented.
        pc: Millis,
        /// iPad capture -> presented on the PC.
        total: Millis,
        decode_errors: u64,
        hardware: bool,
    }

    impl ViewerStats {
        fn record(&mut self, meta: &FrameMeta) {
            let pc_ms = now_ns().saturating_sub(meta.received_ns) as f64 / 1e6;
            self.shown += 1;
            self.pc.add(pc_ms);
            if let Some(ns) = meta.capture_to_pc_ns {
                self.total.add(ns as f64 / 1e6 + pc_ms);
            }
        }

        fn reset_window(&mut self) {
            self.shown = 0;
            self.pc = Millis::default();
            self.total = Millis::default();
        }

        fn title(&self, r: &usbmirror::client::Report, pc_dropped: u64) -> String {
            let secs = r.seconds.max(1e-3);
            let ms = |m: &Millis| m.avg().map_or("--".into(), |v| format!("{v:.1}"));
            let mut t = format!(
                "USB Mirror - {:.0} fps | {:.1} Mbit/s | encode {} ms | iPad->PC {} ms | PC {} ms | total {} ms (max {:.0})",
                self.shown as f64 / secs,
                r.video_bytes as f64 * 8.0 / secs / 1e6,
                ms(&r.encode),
                ms(&r.capture_to_pc),
                ms(&self.pc),
                ms(&self.total),
                self.total.max,
            );
            if r.max_arrival_gap_ms > 100.0 {
                t += &format!(" | stall {:.0} ms", r.max_arrival_gap_ms);
            }
            let ipad_dropped = r.ipad_dropped;
            t += &format!(" | dropped iPad {ipad_dropped} PC {pc_dropped}");
            if let Some(v) = r.ipad_video {
                t += &format!(", skipped {}", v.encoder_skipped);
            }
            if let Some(mem) = r.ipad_memory_bytes {
                t += &format!(" | ext {:.0} MB", mem as f64 / (1024.0 * 1024.0));
            }
            if self.decode_errors > 0 {
                t += &format!(" | decode errors {}", self.decode_errors);
            }
            t += if self.hardware { " | GPU" } else { " | CPU" };
            t
        }
    }
}
