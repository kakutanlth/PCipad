//! usbmirror: the viewer. Shows the iPad's screen in a window, decoded on the
//! GPU, and plays the game audio, with the lowest delay we can manage.

#[cfg(windows)]
mod decoder;
#[cfg(windows)]
mod present;
// Plain file handling; built everywhere so its tests run on any system.
#[cfg_attr(not(windows), allow(dead_code))]
mod settings;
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
    --audio-device <NAME>     Play on the device whose name contains NAME
    --list-audio-devices      List playback devices and exit
    --audio-buffer <MS>       Audio kept in reserve against hiccups (default: 40)
    --video-delay <MS>        Delay video by MS to line it up with audio (turns off auto sync)
    --no-sync                 Don't delay video automatically to match the audio
    -h, --help                Show this help

The audio device, buffer and volume are normally picked from the right-click
menu and remembered in usbmirror-settings.txt. --audio-device and --audio-buffer
override them each time the viewer starts.

RIGHT-CLICK the picture for the settings menu.

KEYS:
    F11 / double-click   Fullscreen on/off      Esc     Leave fullscreen
    R                    Rotate 90°             C       Switch color range
    M                    Mute on/off            V       Tearing on/off
    [ ]                  Audio buffer -/+ 5 ms  , .     Video delay -/+ 5 ms
    S                    Auto sync on/off       Up Down Volume +/- 5% (or the mouse wheel)";

struct Args {
    udid: Option<String>,
    port: u16,
    software: bool,
    tearing: bool,
    audio: bool,
    audio_device: Option<String>,
    list_audio_devices: bool,
    audio_buffer_ms: Option<f64>,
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
        audio_buffer_ms: None,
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
                args.audio_buffer_ms = Some(settings::clamp_audio_buffer(ms));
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
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_ESCAPE, VK_F11, VK_UP};

    use usbmirror::audio::AudioBuffer;
    use usbmirror::client::{
        now_ns, Client, ClientOptions, Connection, FrameQueue, Millis, ReceivedFrame, Report,
    };
    use usbmirror::proto::CODEC_H264_ANNEX_B;
    use usbmirror::usbmux::Mux;

    use crate::decoder::{DecodedFrame, Decoder, FrameMeta};
    use crate::present::Presenter;
    use crate::settings::{self, pick_device, Settings};
    use crate::sound::{self, AudioOutput};
    use crate::window::{MenuItem, Window, WindowEvent, VK_DOUBLE_CLICK};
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

    /// What the keys and the right-click menu can change.
    struct Controls {
        sync: Sync,
        extra_turns: u32,
        range_flipped: bool,
        /// Remembered between runs.
        settings: Settings,
        /// Settings changed since they were last written. Saving waits for
        /// the next once-a-second tick so dragging the volume slider doesn't
        /// rewrite the file on every pixel.
        settings_changed: bool,
    }

    impl Controls {
        fn settings_changed(&mut self) {
            self.settings_changed = true;
        }

        fn save_settings_if_changed(&mut self) {
            if !std::mem::take(&mut self.settings_changed) {
                return;
            }
            match self.settings.save() {
                Ok(()) => {}
                Err(e) => eprintln!(
                    "couldn't save {} next to usbmirror.exe ({e}); the change lasts until you close the viewer",
                    settings::FILE_NAME
                ),
            }
        }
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
        println!("USB Mirror viewer. Right-click the picture for settings. F11 = fullscreen, M = mute. --help lists all keys.");

        let mut settings = Settings::load();
        if let Some(device) = &args.audio_device {
            settings.audio_device = Some(device.clone());
        }
        if let Some(ms) = args.audio_buffer_ms {
            settings.audio_buffer_ms = ms;
        }
        let audio = args
            .audio
            .then(|| Arc::new(AudioBuffer::new(settings.audio_buffer_ms)));
        if let Some(a) = &audio {
            a.set_volume(settings.volume);
        }
        let audio_output = audio
            .as_ref()
            .map(|buffer| AudioOutput::start(Arc::clone(buffer), settings.audio_device.clone()));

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
        let mut controls = Controls {
            sync: Sync {
                auto: args.sync && audio.is_some(),
                delay_ms: args.video_delay_ms.unwrap_or(0.0),
            },
            extra_turns: 0,
            range_flipped: false,
            settings,
            settings_changed: false,
        };
        let mut stats = ViewerStats::default();
        let mut next_report = Instant::now() + Duration::from_secs(1);
        let mut title_state = String::new();
        let _ = presenter.clear();

        loop {
            let mut redraw = false;
            for event in window.pump() {
                match event {
                    WindowEvent::Close => {
                        controls.save_settings_if_changed();
                        return Ok(());
                    }
                    WindowEvent::Resized(w, h) => {
                        if let Err(e) = presenter.resize(w, h) {
                            eprintln!("resize failed: {e}");
                        }
                        redraw = true;
                    }
                    WindowEvent::Redraw => redraw = true,
                    WindowEvent::Key(key) => {
                        if let Some(action) = key_action(key, &window) {
                            redraw |= apply(
                                action,
                                &mut window,
                                &mut presenter,
                                audio.as_deref(),
                                audio_output.as_ref(),
                                &mut controls,
                            );
                        }
                    }
                    WindowEvent::Volume(percent) => {
                        apply(
                            Action::Volume(percent as f64),
                            &mut window,
                            &mut presenter,
                            audio.as_deref(),
                            audio_output.as_ref(),
                            &mut controls,
                        );
                    }
                    WindowEvent::Wheel(delta) => {
                        apply(
                            Action::VolumeStep(VOLUME_STEP * delta as f64 / 120.0),
                            &mut window,
                            &mut presenter,
                            audio.as_deref(),
                            audio_output.as_ref(),
                            &mut controls,
                        );
                    }
                    WindowEvent::Menu => {
                        if let Some(action) =
                            show_menu(&window, &presenter, audio.as_deref(), &controls)
                        {
                            redraw |= apply(
                                action,
                                &mut window,
                                &mut presenter,
                                audio.as_deref(),
                                audio_output.as_ref(),
                                &mut controls,
                            );
                        }
                    }
                }
            }

            // Take new frames, waking early if a delayed frame becomes due.
            let delay_ns = (controls.sync.delay_ms * 1e6) as u64;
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
                    let full_range = picture.full_range != controls.range_flipped;
                    match presenter.present(picture, controls.extra_turns, full_range) {
                        Ok(()) => {
                            if new_picture {
                                stats.record(&picture.meta, controls.sync.delay_ms);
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
                if connected && controls.sync.auto {
                    auto_sync(&mut controls.sync, &stats, audio.as_deref());
                }
                let title = match &report.connection {
                    Connection::Connected(_) => {
                        stats.title(&report, queue.dropped(), audio.as_deref(), &controls.sync, presenter.allow_tearing)
                    }
                    Connection::WaitingForBroadcast => {
                        "USB Mirror - iPad found. Start the broadcast: USB Mirror app > record button (right-click for settings)".into()
                    }
                    Connection::Searching(why) => format!("USB Mirror - {why} (right-click for settings)"),
                };
                if connected {
                    println!("{title}");
                }
                if title != title_state {
                    window.set_title(&title);
                    title_state = title;
                }
                stats.reset_window();
                controls.save_settings_if_changed();
            }
        }
    }

    /// Something the user asked for, from a key or the right-click menu.
    enum Action {
        Fullscreen,
        Rotate,
        ColorRange,
        Tearing,
        Mute,
        AutoSync,
        AudioBuffer(f64),
        AudioBufferStep(f64),
        VideoDelayStep(f64),
        /// `None` follows the Windows default device.
        AudioDevice(Option<String>),
        ShowVolumeSlider,
        /// Percent, from the slider.
        Volume(f64),
        /// Percent up or down, from the keys or the mouse wheel.
        VolumeStep(f64),
    }

    /// Volume change per arrow key press or wheel notch, in percent.
    const VOLUME_STEP: f64 = 5.0;

    fn key_action(key: u16, window: &Window) -> Option<Action> {
        Some(match key {
            k if k == VK_F11.0 || k == VK_DOUBLE_CLICK => Action::Fullscreen,
            k if k == VK_ESCAPE.0 && window.is_fullscreen() => Action::Fullscreen,
            k if k == u16::from(b'R') => Action::Rotate,
            k if k == u16::from(b'C') => Action::ColorRange,
            k if k == u16::from(b'V') => Action::Tearing,
            k if k == u16::from(b'M') => Action::Mute,
            k if k == u16::from(b'S') => Action::AutoSync,
            VK_OEM_4 => Action::AudioBufferStep(-5.0),
            VK_OEM_6 => Action::AudioBufferStep(5.0),
            VK_OEM_COMMA => Action::VideoDelayStep(-5.0),
            VK_OEM_PERIOD => Action::VideoDelayStep(5.0),
            k if k == VK_UP.0 => Action::VolumeStep(VOLUME_STEP),
            k if k == VK_DOWN.0 => Action::VolumeStep(-VOLUME_STEP),
            _ => return None,
        })
    }

    /// Returns whether the picture should be redrawn.
    fn apply(
        action: Action,
        window: &mut Window,
        presenter: &mut Presenter,
        audio: Option<&AudioBuffer>,
        audio_output: Option<&AudioOutput>,
        controls: &mut Controls,
    ) -> bool {
        match action {
            Action::Fullscreen => window.toggle_fullscreen(),
            Action::Rotate => {
                controls.extra_turns = (controls.extra_turns + 1) % 4;
                return true;
            }
            Action::ColorRange => {
                controls.range_flipped = !controls.range_flipped;
                println!(
                    "color range switched ({})",
                    if controls.range_flipped {
                        "flipped"
                    } else {
                        "auto"
                    }
                );
                return true;
            }
            Action::Tearing => {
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
            Action::Mute => {
                if let Some(a) = audio {
                    a.set_muted(!a.muted());
                    println!("audio {}", if a.muted() { "muted" } else { "unmuted" });
                }
            }
            Action::AutoSync => {
                if audio.is_some() {
                    controls.sync.auto = !controls.sync.auto;
                    println!(
                        "auto sync {}",
                        if controls.sync.auto { "on" } else { "off" }
                    );
                }
            }
            Action::AudioBuffer(ms) | Action::AudioBufferStep(ms) => {
                if let Some(a) = audio {
                    let ms = match action {
                        Action::AudioBufferStep(step) => a.target_ms() + step,
                        _ => ms,
                    };
                    a.set_target_ms(settings::clamp_audio_buffer(ms));
                    println!("audio buffer {:.0} ms", a.target_ms());
                    controls.settings.audio_buffer_ms = a.target_ms();
                    controls.settings_changed();
                }
            }
            Action::VideoDelayStep(step) => {
                controls.sync.auto = false;
                controls.sync.delay_ms = (controls.sync.delay_ms + step).clamp(0.0, 1000.0);
                println!(
                    "video delay {:.0} ms (auto sync off)",
                    controls.sync.delay_ms
                );
            }
            Action::ShowVolumeSlider => {
                if let Some(a) = audio {
                    window.show_volume_slider(a.volume().round() as u32);
                }
            }
            Action::Volume(percent) | Action::VolumeStep(percent) => {
                if let Some(a) = audio {
                    let from_slider = matches!(action, Action::Volume(_));
                    let percent = if from_slider {
                        percent
                    } else {
                        a.volume() + percent
                    };
                    let percent = percent.clamp(0.0, 100.0).round();
                    if percent != a.volume() {
                        a.set_volume(percent);
                        if !from_slider {
                            window.set_volume_slider(percent as u32);
                            println!("volume {percent:.0}%");
                        }
                        controls.settings.volume = percent;
                        controls.settings_changed();
                    }
                }
            }
            Action::AudioDevice(device) => {
                if let Some(output) = audio_output {
                    println!(
                        "audio output: switching to {}",
                        device.as_deref().unwrap_or("the Windows default device")
                    );
                    output.set_device(device.clone());
                    controls.settings.audio_device = device;
                    controls.settings_changed();
                }
            }
        }
        false
    }

    // Right-click menu command ids.
    const CMD_FULLSCREEN: u32 = 1;
    const CMD_ROTATE: u32 = 2;
    const CMD_COLOR_RANGE: u32 = 3;
    const CMD_TEARING: u32 = 4;
    const CMD_MUTE: u32 = 5;
    const CMD_AUTO_SYNC: u32 = 6;
    const CMD_VOLUME: u32 = 7;
    const CMD_DEFAULT_DEVICE: u32 = 100;
    /// Plus the device's index in the list (up to 99 devices).
    const CMD_DEVICE: u32 = 101;
    const MAX_DEVICES: usize = 99;
    /// Plus the index in [`BUFFER_CHOICES`].
    const CMD_BUFFER: u32 = 300;
    const BUFFER_CHOICES: [f64; 8] = [20.0, 25.0, 30.0, 40.0, 50.0, 60.0, 80.0, 120.0];

    /// Shows the right-click menu and returns what was picked.
    fn show_menu(
        window: &Window,
        presenter: &Presenter,
        audio: Option<&AudioBuffer>,
        controls: &Controls,
    ) -> Option<Action> {
        let mut items = Vec::new();
        let mut devices = Vec::new();
        if let Some(a) = audio {
            // Output device.
            let current = controls.settings.audio_device.as_deref();
            let mut outputs = vec![
                MenuItem::command(CMD_DEFAULT_DEVICE, "Windows default device")
                    .checked(current.is_none()),
                MenuItem::Separator,
            ];
            match sound::list_devices() {
                Ok(names) => {
                    let picked = current.and_then(|wanted| pick_device(&names, wanted));
                    for (i, name) in names.iter().enumerate().take(MAX_DEVICES) {
                        outputs.push(
                            MenuItem::command(CMD_DEVICE + i as u32, name.as_str())
                                .checked(picked == Some(i)),
                        );
                    }
                    if let (Some(wanted), None) = (current, picked) {
                        outputs.push(
                            MenuItem::note(format!("{wanted} (not connected)")).checked(true),
                        );
                    }
                    devices = names;
                }
                Err(e) => outputs.push(MenuItem::note(format!("Couldn't list the devices: {e}"))),
            }
            items.push(MenuItem::Submenu {
                text: format!("Audio output: {}", current.unwrap_or("Windows default")),
                items: outputs,
            });

            // Buffer size.
            let target = a.target_ms();
            let mut buffers = vec![
                MenuItem::note("Smaller = less delay, bigger = fewer dropouts"),
                MenuItem::Separator,
            ];
            let mut matched = false;
            for (i, ms) in BUFFER_CHOICES.iter().enumerate() {
                let on = (target - ms).abs() < 0.5;
                matched |= on;
                let label = if *ms == settings::DEFAULT_AUDIO_BUFFER_MS {
                    format!("{ms:.0} ms (default)")
                } else {
                    format!("{ms:.0} ms")
                };
                buffers.push(MenuItem::command(CMD_BUFFER + i as u32, label).checked(on));
            }
            if !matched {
                buffers.push(
                    MenuItem::note(format!("{target:.0} ms (set with the [ ] keys)")).checked(true),
                );
            }
            buffers.push(MenuItem::Separator);
            buffers.push(MenuItem::note(
                "Fine-tune in 5 ms steps with the [ and ] keys",
            ));
            items.push(MenuItem::Submenu {
                text: format!("Audio buffer: {target:.0} ms"),
                items: buffers,
            });

            items.push(MenuItem::command(
                CMD_VOLUME,
                format!("Volume: {:.0}%...\tUp/Down, wheel", a.volume()),
            ));
            items.push(MenuItem::command(CMD_MUTE, "Mute (the stream too)\tM").checked(a.muted()));
            items.push(
                MenuItem::command(CMD_AUTO_SYNC, "Auto sync video to audio\tS")
                    .checked(controls.sync.auto),
            );
        } else {
            items.push(MenuItem::note("Audio is off (--no-audio)"));
        }
        items.push(MenuItem::Separator);
        items.push(
            MenuItem::command(CMD_TEARING, "Tearing (lowest video delay)\tV")
                .checked(presenter.allow_tearing)
                .enabled(presenter.tearing_supported()),
        );
        items.push(MenuItem::command(CMD_ROTATE, "Rotate 90°\tR"));
        items.push(MenuItem::command(CMD_COLOR_RANGE, "Switch color range\tC"));
        items.push(
            MenuItem::command(CMD_FULLSCREEN, "Fullscreen\tF11").checked(window.is_fullscreen()),
        );

        Some(match window.popup_menu(&items)? {
            CMD_FULLSCREEN => Action::Fullscreen,
            CMD_ROTATE => Action::Rotate,
            CMD_COLOR_RANGE => Action::ColorRange,
            CMD_TEARING => Action::Tearing,
            CMD_MUTE => Action::Mute,
            CMD_AUTO_SYNC => Action::AutoSync,
            CMD_VOLUME => Action::ShowVolumeSlider,
            CMD_DEFAULT_DEVICE => Action::AudioDevice(None),
            id if (CMD_DEVICE..CMD_DEVICE + MAX_DEVICES as u32).contains(&id) => {
                Action::AudioDevice(Some(devices.get((id - CMD_DEVICE) as usize)?.clone()))
            }
            id if (CMD_BUFFER..CMD_BUFFER + BUFFER_CHOICES.len() as u32).contains(&id) => {
                Action::AudioBuffer(BUFFER_CHOICES[(id - CMD_BUFFER) as usize])
            }
            _ => return None,
        })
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
                } else if a.volume < 100.0 {
                    t += &format!(", volume {:.0}%", a.volume);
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
