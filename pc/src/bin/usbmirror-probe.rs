//! usbmirror-probe: the step-1 test tool.
//!
//! Connects to the USB Mirror broadcast extension on the iPad over the USB
//! cable and reports, once per second:
//! - how many frames ReplayKit delivers (fps) and at what resolution,
//! - how long the iPad takes from capture to send, and the link from send to PC,
//! - the round-trip time over USB,
//! - the audio format ReplayKit hands over (app audio and mic),
//! - the extension's memory use (it is killed above 50 MB).
//!
//! `--bench <MB>` also measures raw USB throughput.

use std::io::{BufReader, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use usbmirror::proto::{self, AudioMeta, AudioSource, Message, VideoMeta};
use usbmirror::usbmux::{self, Device, Mux};

const USAGE: &str = "\
usbmirror-probe: test the USB link to the USB Mirror app on your iPad

USAGE:
    usbmirror-probe [OPTIONS]

OPTIONS:
    --list           List the iOS/iPadOS devices Apple's USB service sees, then exit
    --udid <UDID>    Use this device (default: the first one connected by USB)
    --port <PORT>    Port the broadcast extension listens on (default: 7655)
    --bench <MB>     Also measure USB throughput by having the iPad send <MB> megabytes
    --seconds <N>    Stop after N seconds and print a summary (default: run until Ctrl+C)
    -h, --help       Show this help

Start the broadcast on the iPad first (USB Mirror app > record button > Start Broadcast).";

struct Args {
    list: bool,
    udid: Option<String>,
    port: u16,
    bench_mb: Option<u32>,
    seconds: Option<u64>,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut args = Args {
        list: false,
        udid: None,
        port: proto::DEFAULT_PORT,
        bench_mb: None,
        seconds: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--list" => args.list = true,
            "--udid" => args.udid = Some(value("--udid")?),
            "--port" => {
                args.port = value("--port")?
                    .parse()
                    .map_err(|_| "--port must be a number between 1 and 65535")?
            }
            "--bench" => {
                let mb: u32 = value("--bench")?
                    .parse()
                    .map_err(|_| "--bench must be a whole number of megabytes")?;
                args.bench_mb = Some(mb.clamp(1, 1024));
            }
            "--seconds" => {
                args.seconds = Some(
                    value("--seconds")?
                        .parse()
                        .map_err(|_| "--seconds must be a whole number")?,
                )
            }
            "-h" | "--help" => return Ok(None),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Some(args))
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Nanoseconds on this PC's monotonic clock since the program started.
fn pc_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn explain(e: usbmux::Error) -> String {
    match &e {
        usbmux::Error::ServiceUnavailable { .. } => format!(
            "{e}\n\nApple's USB service isn't running.\n  \
             Windows: install \"Apple Devices\" from the Microsoft Store (or iTunes), \
             then plug the iPad in once and tap Trust on it.\n  \
             Linux: install and start usbmuxd."
        ),
        usbmux::Error::ConnectFailed(3) => format!(
            "{e}\n\nThe iPad is connected, but the broadcast isn't running.\n  \
             Open the USB Mirror app on the iPad, tap the record button and choose Start Broadcast\n  \
             (or Control Center > long-press Screen Recording > USB Mirror > Start Broadcast)."
        ),
        _ => e.to_string(),
    }
}

fn pick_device<'a>(devices: &'a [Device], udid: Option<&str>) -> Result<&'a Device, String> {
    if let Some(udid) = udid {
        let matching = |d: &&Device| d.serial.eq_ignore_ascii_case(udid);
        return devices
            .iter()
            .filter(matching)
            .find(|d| d.is_usb())
            .or_else(|| devices.iter().find(matching))
            .ok_or_else(|| format!("no device with UDID {udid} (try --list)"));
    }
    devices.iter().find(|d| d.is_usb()).ok_or_else(|| {
        "no iPad connected by USB.\n  \
         Check the cable, unlock the iPad, and tap Trust if it asks.\n  \
         `usbmirror-probe --list` shows what Apple's USB service sees."
            .to_string()
    })
}

fn run(args: Args) -> Result<(), String> {
    pc_ns(); // start the clock
    let mux = Mux::from_env();
    let devices = mux.list_devices().map_err(explain)?;

    if args.list {
        if devices.is_empty() {
            println!("No devices. Check the cable, unlock the iPad and tap Trust.");
        }
        for d in &devices {
            println!(
                "{:<8} {}  (usbmux id {}, product id {})",
                d.connection_type,
                d.serial,
                d.id,
                d.product_id.map_or("?".into(), |p| format!("0x{p:04x}"))
            );
        }
        return Ok(());
    }

    let device = pick_device(&devices, args.udid.as_deref())?;
    println!(
        "Device {} ({}), connecting to port {}...",
        device.serial, device.connection_type, args.port
    );
    let stream = mux.connect(device.id, args.port).map_err(explain)?;
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;

    let state = Arc::new(Mutex::new(State {
        window_started_ns: pc_ns(),
        ..State::default()
    }));
    {
        let state = Arc::clone(&state);
        thread::spawn(move || {
            let mut reader = proto::Reader::new(BufReader::with_capacity(256 * 1024, stream));
            loop {
                match reader.read_message() {
                    Ok(msg) => state.lock().unwrap().handle(msg, pc_ns()),
                    Err(e) => {
                        let reason = if e.kind() == std::io::ErrorKind::UnexpectedEof {
                            "the iPad closed the connection (broadcast stopped?)".to_string()
                        } else {
                            format!("connection error: {e}")
                        };
                        state.lock().unwrap().closed = Some(reason);
                        return;
                    }
                }
            }
        });
    }

    if let Some(mb) = args.bench_mb {
        send(&mut writer, Message::BenchRequest { megabytes: mb })?;
        println!("Asked the iPad to send {mb} MB for the throughput test...");
    }

    let start = Instant::now();
    let mut next_ping = start;
    let mut next_report = start + Duration::from_secs(1);
    let mut warned_no_hello = false;
    loop {
        thread::sleep(Duration::from_millis(10));
        let now = Instant::now();
        if now >= next_ping {
            if let Err(e) = send(&mut writer, Message::Ping { nonce: pc_ns() }) {
                state.lock().unwrap().closed.get_or_insert(e);
            }
            next_ping += Duration::from_millis(200);
        }

        let mut s = state.lock().unwrap();
        for line in s.log.drain(..) {
            println!("{line}");
        }
        if now >= next_report {
            let elapsed = now.duration_since(start).as_secs();
            println!("{}", s.report(elapsed));
            next_report += Duration::from_secs(1);
            if !warned_no_hello && elapsed >= 3 && s.hello.is_none() {
                println!("warning: connected, but the iPad hasn't said hello. Is the USB Mirror broadcast running?");
                warned_no_hello = true;
            }
        }
        if let Some(reason) = s.closed.take() {
            println!("{}", s.summary(start.elapsed()));
            return Err(reason);
        }
        if args
            .seconds
            .is_some_and(|limit| start.elapsed() >= Duration::from_secs(limit))
        {
            println!("{}", s.summary(start.elapsed()));
            let _ = writer.shutdown();
            return Ok(());
        }
    }
}

fn send(writer: &mut usbmux::MuxStream, msg: Message) -> Result<(), String> {
    writer
        .write_all(&msg.encode())
        .map_err(|e| format!("sending to the iPad failed: {e}"))
}

/// Running average and maximum, in milliseconds.
#[derive(Default, Clone, Copy)]
struct Summary {
    count: u64,
    sum: f64,
    max: f64,
}

impl Summary {
    fn add(&mut self, ms: f64) {
        if self.count == 0 || ms > self.max {
            self.max = ms;
        }
        self.count += 1;
        self.sum += ms;
    }
    fn avg(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum / self.count as f64)
    }
    fn show(&self) -> String {
        match self.avg() {
            Some(avg) => format!("{avg:.1} ms (max {:.1})", self.max),
            None => "--".into(),
        }
    }
}

/// Counters for the current one-second window.
#[derive(Default)]
struct Window {
    video_frames: u32,
    app_audio: u32,
    mic_audio: u32,
    capture_to_send: Summary,
    send_to_pc: Summary,
    rtt: Summary,
    best_rtt_ns: Option<u64>,
    video_bytes: u64,
    keyframes: u32,
}

#[derive(Default)]
struct State {
    window: Window,
    window_started_ns: u64,
    totals: Window,
    /// iPad clock minus PC clock, from the lowest-RTT ping of the latest window.
    offset_ns: Option<i128>,
    hello: Option<String>,
    last_video: Option<VideoMeta>,
    last_app_audio: Option<AudioMeta>,
    last_mic_audio: Option<AudioMeta>,
    extension_stats: Option<(u64, u32)>,
    encoder_stats: Option<proto::VideoStats>,
    bench_first_ns: Option<u64>,
    bench_last_ns: u64,
    bench_bytes: u64,
    log: Vec<String>,
    closed: Option<String>,
}

fn ms(ns: i128) -> f64 {
    ns as f64 / 1e6
}

impl State {
    fn handle(&mut self, msg: Message, recv_ns: u64) {
        match msg {
            Message::Hello(json) => {
                self.log.push(format!("Connected. iPad says: {json}"));
                self.hello = Some(json);
            }
            Message::VideoFrame(f) => {
                for w in [&mut self.window, &mut self.totals] {
                    w.video_bytes += f.data.len() as u64;
                    w.keyframes += f.keyframe as u32;
                }
                // Encoded frames carry the extension's own capture time, so
                // capture->send is reliable here (it includes encoding).
                self.handle(
                    Message::VideoMeta(VideoMeta {
                        pts_ns: f.capture_ns,
                        sent_ns: f.sent_ns,
                        width: f.width,
                        height: f.height,
                        pixel_format: u32::from_be_bytes(*b"h264"),
                        orientation: f.orientation,
                    }),
                    recv_ns,
                );
            }
            Message::AudioPcm(a) => self.handle(
                Message::AudioMeta(AudioMeta {
                    pts_ns: a.pts_ns,
                    sent_ns: a.capture_ns,
                    source: a.source,
                    sample_rate: a.sample_rate as f64,
                    format_id: u32::from_be_bytes(*b"lpcm"),
                    format_flags: a.format_flags,
                    channels: a.channels as u32,
                    bits_per_channel: a.bits_per_channel as u32,
                    frames: a.frames,
                }),
                recv_ns,
            ),
            Message::VideoMeta(v) => {
                for w in [&mut self.window, &mut self.totals] {
                    w.video_frames += 1;
                    if v.pts_ns > 0 && v.sent_ns >= v.pts_ns {
                        w.capture_to_send.add(ms((v.sent_ns - v.pts_ns) as i128));
                    }
                    if let Some(offset) = self.offset_ns {
                        let sent_on_pc = v.sent_ns as i128 - offset;
                        w.send_to_pc.add(ms(recv_ns as i128 - sent_on_pc));
                    }
                }
                self.last_video = Some(v);
            }
            Message::AudioMeta(a) => {
                for w in [&mut self.window, &mut self.totals] {
                    match a.source {
                        AudioSource::App => w.app_audio += 1,
                        AudioSource::Mic => w.mic_audio += 1,
                        AudioSource::Other(_) => {}
                    }
                }
                match a.source {
                    AudioSource::App => self.last_app_audio = Some(a),
                    AudioSource::Mic => self.last_mic_audio = Some(a),
                    AudioSource::Other(_) => {}
                }
            }
            Message::Pong { nonce, device_ns } => {
                let rtt = recv_ns.saturating_sub(nonce);
                for w in [&mut self.window, &mut self.totals] {
                    w.rtt.add(ms(rtt as i128));
                }
                if self.window.best_rtt_ns.is_none_or(|best| rtt <= best) {
                    self.window.best_rtt_ns = Some(rtt);
                    self.offset_ns = Some(device_ns as i128 - (nonce + rtt / 2) as i128);
                }
            }
            Message::BenchData(n) => {
                self.bench_first_ns.get_or_insert(recv_ns);
                self.bench_last_ns = recv_ns;
                self.bench_bytes += n as u64;
            }
            Message::BenchDone { total_bytes } => {
                let secs = self
                    .bench_first_ns
                    .map_or(0.0, |first| (self.bench_last_ns - first) as f64 / 1e9);
                let mb = self.bench_bytes as f64 / (1024.0 * 1024.0);
                let line = if secs > 0.0 {
                    format!(
                        "USB throughput: {mb:.1} MB in {:.0} ms = {:.0} Mbit/s",
                        secs * 1e3,
                        self.bench_bytes as f64 * 8.0 / secs / 1e6
                    )
                } else {
                    format!(
                        "USB throughput: {mb:.1} MB arrived too fast to time; try a bigger --bench"
                    )
                };
                self.log.push(line);
                if total_bytes != self.bench_bytes {
                    self.log.push(format!(
                        "warning: iPad sent {total_bytes} bench bytes but {} arrived",
                        self.bench_bytes
                    ));
                }
                self.bench_first_ns = None;
                self.bench_bytes = 0;
            }
            Message::Event(text) => self.log.push(format!("iPad event: {text}")),
            Message::Stats {
                memory_bytes,
                dropped,
                video,
            } => {
                self.extension_stats = Some((memory_bytes, dropped));
                self.encoder_stats = video;
            }
            Message::Ping { .. }
            | Message::BenchRequest { .. }
            | Message::RequestKeyframe
            | Message::Unknown(_) => {}
        }
    }

    /// Two-line report for the last second; resets the window.
    fn report(&mut self, elapsed_s: u64) -> String {
        let now = pc_ns();
        let secs = ((now - self.window_started_ns) as f64 / 1e9).max(1e-3);
        self.window_started_ns = now;
        let w = std::mem::take(&mut self.window);

        let video = match (&self.last_video, w.video_frames) {
            (_, 0) => {
                "video  0 fps (no new frames: ReplayKit only sends when the screen changes)".into()
            }
            (Some(v), n) => format!(
                "video {:5.1} fps {}x{} {} orient {} | capture->send {} | send->PC {}",
                n as f64 / secs,
                v.width,
                v.height,
                proto::fourcc(v.pixel_format),
                v.orientation,
                w.capture_to_send.show(),
                w.send_to_pc.show()
            ),
            (None, _) => unreachable!(),
        };
        let audio = |count: u32, last: &Option<AudioMeta>| match (count, last) {
            (0, _) => "none".to_string(),
            (n, Some(a)) => format!(
                "{:.0}/s {} Hz {}ch {} ({} frames)",
                n as f64 / secs,
                a.sample_rate,
                a.channels,
                a.describe_format(),
                a.frames
            ),
            (_, None) => unreachable!(),
        };
        let ext = match self.extension_stats {
            Some((mem, dropped)) => {
                format!(
                    "extension {:.1} MB, {dropped} dropped",
                    mem as f64 / (1024.0 * 1024.0)
                )
            }
            None => "extension --".into(),
        };
        let encoder = match (w.video_bytes, self.encoder_stats) {
            (0, _) => String::new(),
            (bytes, enc) => {
                let mut line = format!(
                    " | {:.1} Mbit/s, {} keyframes",
                    bytes as f64 * 8.0 / secs / 1e6,
                    w.keyframes
                );
                if let Some(e) = enc {
                    line += &format!(
                        ", encode {:.1} ms, {} skipped, low-latency {}",
                        e.encode_avg_us as f64 / 1e3,
                        e.encoder_skipped,
                        if e.low_latency { "on" } else { "off" }
                    );
                }
                line
            }
        };
        let ext = ext + &encoder;
        format!(
            "[{elapsed_s:4}s] {video} | ping {}\n        app audio {} | mic {} | {ext}",
            w.rtt.avg().map_or("--".into(), |r| format!("{r:.2} ms")),
            audio(w.app_audio, &self.last_app_audio),
            audio(w.mic_audio, &self.last_mic_audio),
        )
    }

    fn summary(&self, elapsed: Duration) -> String {
        let t = &self.totals;
        let secs = elapsed.as_secs_f64().max(1e-3);
        format!(
            "--- summary over {secs:.0} s ---\n\
             video frames: {} ({:.1} fps average)\n\
             capture->send: {}\n\
             send->PC:      {}\n\
             USB ping:      {}\n\
             app audio buffers: {}, mic audio buffers: {}",
            t.video_frames,
            t.video_frames as f64 / secs,
            t.capture_to_send.show(),
            t.send_to_pc.show(),
            t.rtt.show(),
            t.app_audio,
            t.mic_audio
        )
    }
}
