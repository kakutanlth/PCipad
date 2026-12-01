//! usbmirror: the viewer. Shows the iPad's screen in a window, decoded on the
//! GPU, and plays the game audio, with the lowest delay we can manage.

#[cfg(windows)]
mod decoder;
#[cfg(windows)]
mod present;
#[cfg(windows)]
mod sound;
#[cfg(windows)]
mod window;

const USAGE: &str = "\
usbmirror: show your iPad's screen and play its game audio from the USB Mirror app

USAGE:
    usbmirror [OPTIONS]

OPTIONS:
    --udid <UDID>             Use this device (default: the first one connected by USB)
    --port <PORT>             Port the broadcast extension listens on (default: 7655)
    --software                Decode video on the CPU instead of the GPU
    --tearing                 Show frames immediately (up to one refresh sooner, but tear lines)
    --no-audio                Don't play the game audio
    --audio-device <NAME>     Play on the device whose name contains NAME (default: Windows default)
    --list-audio-devices      List playback devices and exit
    --audio-buffer <MS>       Audio kept in reserve against hiccups (default: 40)
    --video-delay <MS>        Delay video by MS to line it up with audio (turns off auto sync)
    --no-sync                 Don't delay video automatically to match the audio
    -h, --help                Show this help

KEYS:
    F11 / double-click   Fullscreen on/off      Esc     Leave fullscreen
    R                    Rotate 90°             C       Switch color range
    M                    Mute on/off            V       Tearing on/off
    [ ]                  Audio buffer -/+ 5 ms  , .     Video delay -/+ 5 ms
    S                    Auto sync on/off";

struct Args {
    udid: Option<String>,
    port: u16,
    software: bool,
    tearing: bool,
    audio: bool,
    audio_device: Option<String>,
    list_audio_devices: bool,
    audio_buffer_ms: f64,
    video_delay_ms: Option<f64>,
    sync: bool,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut args = Args {
        udid: None,
        port: usbmirror::proto::DEFAULT_PORT,
        software: false,
        tearing: false,
        audio: true,
        audio_device: None,
        list_audio_devices: false,
        audio_buffer_ms: 40.0,
        video_delay_ms: None,
        sync: true,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--udid" => args.udid = Some(value("--udid")?),
            "--port" => {
                args.port = value("--port")?
                    .parse()
                    .map_err(|_| "--port must be a number between 1 and 65535")?
            }
            "--software" => args.software = true,
            "--tearing" => args.tearing = true,
            "--no-audio" => args.audio = false,
            "--audio-device" => args.audio_device = Some(value("--audio-device")?),
            "--list-audio-devices" => args.list_audio_devices = true,
            "--audio-buffer" => {
                let ms: f64 = value("--audio-buffer")?
                    .parse()
                    .map_err(|_| "--audio-buffer must be a number of milliseconds")?;
                args.audio_buffer_ms = ms.clamp(10.0, 500.0);
            }
            "--video-delay" => {
                let ms: f64 = value("--video-delay")?
                    .parse()
                    .map_err(|_| "--video-delay must be a number of milliseconds")?;
                args.video_delay_ms = Some(ms.clamp(0.0, 1000.0));
                args.sync = false;
            }
            "--no-sync" => args.sync = false,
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
    use std::collections::VecDeque;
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

    use usbmirror::audio::AudioBuffer;
    use usbmirror::client::{
        now_ns, Client, ClientOptions, Connection, FrameQueue, Millis, ReceivedFrame, Report,
    };
    use usbmirror::proto::CODEC_H264_ANNEX_B;
    use usbmirror::usbmux::Mux;

    use crate::decoder::{DecodedFrame, Decoder, FrameMeta};
    use crate::present::Presenter;
    use crate::sound::{self, AudioOutput};
    use crate::window::{Window, WindowEvent, VK_DOUBLE_CLICK};
    use crate::Args;

    // Virtual-key codes for the punctuation keys (US layout positions).
    const VK_OEM_COMMA: u16 = 0xBC;
    const VK_OEM_PERIOD: u16 = 0xBE;
    const VK_OEM_4: u16 = 0xDB; // [
    const VK_OEM_6: u16 = 0xDD; // ]
    /// More delayed frames than this means something is wrong; start over.
    const MAX_DELAYED_FRAMES: usize = 120;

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

    /// How much the video is held back so it lines up with the audio.
    struct Sync {
        auto: bool,
        delay_ms: f64,
    }

    pub fn run(args: Args) -> Result<()> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        }
        if args.list_audio_devices {
            for name in sound::list_devices()? {
                println!("{name}");
            }
            return Ok(());
        }

        let mut window = Window::create("USB Mirror", 1280, 960)?;
        let (device, manager) = create_device()?;
        let (w, h) = window.client_size();
        let mut presenter = Presenter::new(&device, window.hwnd, w, h)?;
        presenter.allow_tearing = args.tearing && presenter.tearing_supported();
        println!("USB Mirror viewer. F11 = fullscreen, M = mute, S = auto sync, V = tearing. --help lists all keys.");

        let audio = args
            .audio
            .then(|| Arc::new(AudioBuffer::new(args.audio_buffer_ms)));
        let _audio_output = audio
            .as_ref()
            .map(|buffer| AudioOutput::start(Arc::clone(buffer), args.audio_device.clone()));

        let queue = Arc::new(FrameQueue::new(6));
        let client = Client::start(
            ClientOptions {
                mux: Mux::from_env(),
                udid: args.udid.clone(),
                port: args.port,
                audio: audio.clone(),
            },
            Arc::clone(&queue),
        );

        let mut decoder: Option<(Decoder, u32, u32)> = None;
        let mut shown: Option<DecodedFrame> = None;
        let mut delayed: VecDeque<ReceivedFrame> = VecDeque::new();
        let mut sync = Sync {
            auto: args.sync && audio.is_some(),
            delay_ms: args.video_delay_ms.unwrap_or(0.0),
        };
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
                    WindowEvent::Key(key) => {
                        redraw |= handle_key(
                            key,
                            &mut window,
                            &mut presenter,
                            audio.as_deref(),
                            &mut sync,
                            &mut extra_turns,
                            &mut range_flipped,
                        )
                    }
                }
            }

            // Take new frames, waking early if a delayed frame becomes due.
            let delay_ns = (sync.delay_ms * 1e6) as u64;
            let wait = match delayed.front() {
                Some(f) => {
                    let due = f.received_ns + delay_ns;
                    Duration::from_nanos(due.saturating_sub(now_ns())).min(Duration::from_millis(4))
                }
                None => Duration::from_millis(4),
            };
            delayed.extend(queue.take_all(wait));
            if delayed.len() > MAX_DELAYED_FRAMES {
                delayed.clear();
                queue.resync();
            }

            let mut new_picture = false;
            while delayed
                .front()
                .is_some_and(|f| f.received_ns + delay_ns <= now_ns())
            {
                let ReceivedFrame {
                    frame,
                    received_ns,
                    capture_to_pc_ns,
                } = delayed.pop_front().unwrap();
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
                            delayed.clear();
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
                        delayed.clear();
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
                                stats.record(&picture.meta, sync.delay_ms);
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
                    delayed.clear();
                    let _ = presenter.clear();
                }
                if connected && sync.auto {
                    auto_sync(&mut sync, &stats, audio.as_deref());
                }
                let title = match &report.connection {
                    Connection::Connected(_) => {
                        stats.title(&report, queue.dropped(), audio.as_deref(), &sync, presenter.allow_tearing)
                    }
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

    /// Returns whether the picture should be redrawn.
    fn handle_key(
        key: u16,
        window: &mut Window,
        presenter: &mut Presenter,
        audio: Option<&AudioBuffer>,
        sync: &mut Sync,
        extra_turns: &mut u32,
        range_flipped: &mut bool,
    ) -> bool {
        match key {
            k if k == VK_F11.0 || k == VK_DOUBLE_CLICK => window.toggle_fullscreen(),
            k if k == VK_ESCAPE.0 && window.is_fullscreen() => window.toggle_fullscreen(),
            k if k == u16::from(b'R') => {
                *extra_turns = (*extra_turns + 1) % 4;
                return true;
            }
            k if k == u16::from(b'C') => {
                *range_flipped = !*range_flipped;
                println!(
                    "color range switched ({})",
                    if *range_flipped { "flipped" } else { "auto" }
                );
                return true;
            }
            k if k == u16::from(b'V') => {
                if presenter.tearing_supported() {
                    presenter.allow_tearing = !presenter.allow_tearing;
                    println!(
                        "tearing {}",
                        if presenter.allow_tearing {
                            "on (lowest delay)"
                        } else {
                            "off"
                        }
                    );
                } else {
                    println!("this system doesn't support tearing presents");
                }
            }
            k if k == u16::from(b'M') => {
                if let Some(a) = audio {
                    a.set_muted(!a.muted());
                    println!("audio {}", if a.muted() { "muted" } else { "unmuted" });
                }
            }
            k if k == u16::from(b'S') => {
                if audio.is_some() {
                    sync.auto = !sync.auto;
                    println!("auto sync {}", if sync.auto { "on" } else { "off" });
                }
            }
            VK_OEM_4 | VK_OEM_6 => {
                if let Some(a) = audio {
                    let step = if key == VK_OEM_6 { 5.0 } else { -5.0 };
                    a.set_target_ms((a.target_ms() + step).clamp(10.0, 500.0));
                    println!("audio buffer {:.0} ms", a.target_ms());
                }
            }
            VK_OEM_COMMA | VK_OEM_PERIOD => {
                let step = if key == VK_OEM_PERIOD { 5.0 } else { -5.0 };
                sync.auto = false;
                sync.delay_ms = (sync.delay_ms + step).clamp(0.0, 1000.0);
                println!("video delay {:.0} ms (auto sync off)", sync.delay_ms);
            }
            _ => {}
        }
        false
    }

    /// Delays the video so it arrives on screen when its sound plays.
    fn auto_sync(sync: &mut Sync, stats: &ViewerStats, audio: Option<&AudioBuffer>) {
        let Some(audio_ms) = audio.and_then(|a| a.stats().latency_ms) else {
            return;
        };
        let Some(video_ms) = stats.undelayed.avg() else {
            return;
        };
        let target = (audio_ms - video_ms).clamp(0.0, 500.0);
        // Move gradually so the picture doesn't jump.
        sync.delay_ms += (target - sync.delay_ms) * 0.3;
        sync.delay_ms = sync.delay_ms.round();
    }

    #[derive(Default)]
    struct ViewerStats {
        shown: u64,
        /// iPad capture -> presented on the PC, including any sync delay.
        total: Millis,
        /// The same without the sync delay: what the pipeline itself costs.
        undelayed: Millis,
        decode_errors: u64,
        hardware: bool,
    }

    impl ViewerStats {
        fn record(&mut self, meta: &FrameMeta, delay_ms: f64) {
            let pc_ms = now_ns().saturating_sub(meta.received_ns) as f64 / 1e6;
            self.shown += 1;
            if let Some(ns) = meta.capture_to_pc_ns {
                let total = ns as f64 / 1e6 + pc_ms;
                self.total.add(total);
                self.undelayed.add((total - delay_ms).max(0.0));
            }
        }

        fn reset_window(&mut self) {
            self.shown = 0;
            self.total = Millis::default();
            self.undelayed = Millis::default();
        }

        fn title(
            &self,
            r: &Report,
            pc_dropped: u64,
            audio: Option<&AudioBuffer>,
            sync: &Sync,
            tearing: bool,
        ) -> String {
            let secs = r.seconds.max(1e-3);
            let ms = |m: &Millis| m.avg().map_or("--".into(), |v| format!("{v:.1}"));
            let mut t = format!(
                "USB Mirror - {:.0} fps | {:.1} Mbit/s | video {} ms (encode {}, max {:.0})",
                self.shown as f64 / secs,
                r.video_bytes as f64 * 8.0 / secs / 1e6,
                ms(&self.undelayed),
                ms(&r.encode),
                self.undelayed.max,
            );
            if let Some(a) = audio.map(|a| a.stats()) {
                match a.latency_ms {
                    Some(lat) => t += &format!(" | audio {lat:.0} ms (buffer {:.0})", a.target_ms),
                    None => t += " | audio --",
                }
                if a.underruns > 0 {
                    t += &format!(", {} dropouts", a.underruns);
                }
                if a.muted {
                    t += ", muted";
                }
                t += &format!(
                    " | video delay {:.0} ms{}",
                    sync.delay_ms,
                    if sync.auto { " (auto)" } else { "" }
                );
            }
            // Frames that took far longer than usual to arrive (a real hiccup,
            // unlike a still screen, where ReplayKit simply sends nothing).
            if r.capture_to_pc.max > 100.0 {
                t += &format!(" | late frames up to {:.0} ms", r.capture_to_pc.max);
            }
            t += &format!(" | dropped iPad {} PC {pc_dropped}", r.ipad_dropped);
            if let Some(mem) = r.ipad_memory_bytes {
                t += &format!(" | ext {:.0} MB", mem as f64 / (1024.0 * 1024.0));
            }
            if self.decode_errors > 0 {
                t += &format!(" | decode errors {}", self.decode_errors);
            }
            if tearing {
                t += " | tearing";
            }
            t += if self.hardware { " | GPU" } else { " | CPU" };
            t
        }
    }
}
