//! End-to-end tests against a fake usbmux service + fake iPad, so the PC side
//! can be tested without a real device. The fake speaks the same usbmux and
//! USB Mirror protocols the real ones do.

use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use plist::{Dictionary, Value};
use usbmirror::audio::AudioBuffer;
use usbmirror::client::{Client, ClientOptions, Connection, FrameQueue};
use usbmirror::proto::{
    self, AudioMeta, AudioPcm, AudioSource, Message, VideoFrame, VideoMeta, VideoStats,
};
use usbmirror::usbmux::{self, Mux};

const DEVICE_ID: u64 = 7;
const UDID: &str = "00008103-FAKE0000FAKE0000";
/// The fake iPad's clock runs 5 s ahead of ours, to exercise clock sync.
const CLOCK_OFFSET_NS: u64 = 5_000_000_000;

/// How the fake behaves.
#[derive(Clone, Default)]
struct Fake {
    /// Answer to `Connect`: 0 = success, 3 = nothing listening on the iPad.
    connect_result: u64,
    /// Send encoded VIDEO_FRAMEs (protocol v2) instead of VIDEO_META (v1).
    encoded_video: bool,
    /// Close each connection after this long, like stopping the broadcast.
    close_after: Option<Duration>,
    /// Counters the tests read.
    connects: Arc<AtomicUsize>,
    keyframe_requests: Arc<AtomicUsize>,
}

/// Starts a fake usbmux service (protocol v1 iPad) and returns its address.
fn start_fake(connect_result: u64) -> String {
    start(Fake {
        connect_result,
        ..Fake::default()
    })
}

fn start(fake: Fake) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            let fake = fake.clone();
            thread::spawn(move || serve_usbmux(conn, fake));
        }
    });
    address
}

fn serve_usbmux(mut conn: TcpStream, fake: Fake) {
    let connect_result = fake.connect_result;
    // Like the real extension (and usbmux), don't batch small writes.
    conn.set_nodelay(true).unwrap();
    let Ok((tag, req)) = usbmux::read_message(&mut conn) else {
        return;
    };
    let kind = req
        .get("MessageType")
        .and_then(Value::as_string)
        .unwrap_or("");
    match kind {
        "ListDevices" => {
            let mut props = Dictionary::new();
            props.insert("ConnectionType".into(), "USB".into());
            props.insert("DeviceID".into(), DEVICE_ID.into());
            props.insert("ProductID".into(), 0x12abu64.into());
            props.insert("SerialNumber".into(), UDID.into());
            let mut dev = Dictionary::new();
            dev.insert("DeviceID".into(), DEVICE_ID.into());
            dev.insert("MessageType".into(), "Attached".into());
            dev.insert("Properties".into(), Value::Dictionary(props));
            let mut resp = Dictionary::new();
            resp.insert(
                "DeviceList".into(),
                Value::Array(vec![Value::Dictionary(dev)]),
            );
            usbmux::write_message(&mut conn, tag, &resp).unwrap();
        }
        "Connect" => {
            let port = req.get("PortNumber").and_then(Value::as_unsigned_integer);
            let device = req.get("DeviceID").and_then(Value::as_unsigned_integer);
            // The port must arrive in network byte order, like htons().
            let ok =
                port == Some(u64::from(proto::DEFAULT_PORT.to_be())) && device == Some(DEVICE_ID);
            let mut resp = Dictionary::new();
            resp.insert("MessageType".into(), "Result".into());
            let code = if ok { connect_result } else { 2 };
            resp.insert("Number".into(), code.into());
            usbmux::write_message(&mut conn, tag, &resp).unwrap();
            if code == 0 {
                fake.connects.fetch_add(1, Ordering::SeqCst);
                fake_ipad(conn, &fake);
            }
        }
        _ => {}
    }
}

/// Behaves like the broadcast extension: hello, then ~60 fps video metadata,
/// ~47/s app audio metadata, stats once a second, and answers pings and
/// throughput requests. Runs until the PC disconnects.
fn fake_ipad(conn: TcpStream, fake: &Fake) {
    let start = Instant::now();
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let device_ns = move || start.elapsed().as_nanos() as u64 + CLOCK_OFFSET_NS;
    let writer = Arc::new(Mutex::new(conn.try_clone().unwrap()));
    let send = {
        let writer = Arc::clone(&writer);
        move |m: Message| writer.lock().unwrap().write_all(&m.encode()).is_ok()
    };

    send(Message::Hello(
        r#"{"proto":1,"model":"FakePad1,1","os":"Version 26.1","app":"test"}"#.into(),
    ));

    {
        let send = send.clone();
        let force_keyframe = Arc::clone(&force_keyframe);
        let keyframe_requests = Arc::clone(&fake.keyframe_requests);
        thread::spawn(move || {
            let mut reader = proto::Reader::new(BufReader::new(conn));
            while let Ok(msg) = reader.read_message() {
                match msg {
                    Message::Ping { nonce } => {
                        send(Message::Pong {
                            nonce,
                            device_ns: device_ns(),
                        });
                    }
                    Message::RequestKeyframe => {
                        keyframe_requests.fetch_add(1, Ordering::SeqCst);
                        force_keyframe.store(true, Ordering::SeqCst);
                    }
                    Message::BenchRequest { megabytes } => {
                        for _ in 0..megabytes * 16 {
                            send(Message::BenchData(65536));
                        }
                        send(Message::BenchDone {
                            total_bytes: u64::from(megabytes) << 20,
                        });
                    }
                    _ => {}
                }
            }
        });
    }

    let mut next_audio = Instant::now();
    let mut next_stats = Instant::now();
    let mut frame_number = 0u32;
    let mut audio_frame = 0u64;
    loop {
        if fake.close_after.is_some_and(|d| start.elapsed() >= d) {
            let _ = writer.lock().unwrap().shutdown(std::net::Shutdown::Both);
            return;
        }
        let now_ns = device_ns();
        let alive = if fake.encoded_video {
            let keyframe =
                force_keyframe.swap(false, Ordering::SeqCst) || frame_number.is_multiple_of(120);
            let mut data = vec![0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }];
            data.resize(if keyframe { 40_000 } else { 4_000 }, 0xAB);
            send(Message::VideoFrame(VideoFrame {
                capture_ns: now_ns - 4_000_000, // "captured" 4 ms ago
                sent_ns: now_ns,
                width: 1920,
                height: 1440,
                orientation: 3,
                encode_us: 3_000,
                codec: proto::CODEC_H264_ANNEX_B,
                keyframe,
                data,
            }))
        } else {
            send(Message::VideoMeta(VideoMeta {
                pts_ns: now_ns - 3_000_000, // "captured" 3 ms ago
                sent_ns: now_ns,
                width: 2064,
                height: 2752,
                pixel_format: 0x3432_3066, // 420f
                orientation: 6,
            }))
        };
        frame_number += 1;
        if !alive {
            return;
        }
        if fake.encoded_video && Instant::now() >= next_audio {
            // Like ReplayKit on the user's iPad: 1024 frames of 44.1 kHz
            // 16-bit big-endian stereo. A 440 Hz tone, continuous across buffers.
            let mut data = Vec::with_capacity(1024 * 4);
            for i in 0..1024u64 {
                let t = (audio_frame + i) as f64 / 44_100.0;
                let v = ((t * 440.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16;
                data.extend_from_slice(&v.to_be_bytes());
                data.extend_from_slice(&v.to_be_bytes());
            }
            audio_frame += 1024;
            send(Message::AudioPcm(AudioPcm {
                pts_ns: now_ns - 23_000_000,
                capture_ns: now_ns - 1_000_000,
                source: AudioSource::App,
                channels: 2,
                bits_per_channel: 16,
                sample_rate: 44_100,
                format_flags: 0xe,
                frames: 1024,
                data,
            }));
            next_audio += Duration::from_micros(23_220);
        } else if !fake.encoded_video && Instant::now() >= next_audio {
            send(Message::AudioMeta(AudioMeta {
                pts_ns: now_ns - 1_000_000,
                sent_ns: now_ns,
                source: AudioSource::App,
                sample_rate: 48_000.0,
                format_id: 0x6c70_636d, // lpcm
                format_flags: 0xe,      // signed int, big-endian, packed
                channels: 2,
                bits_per_channel: 16,
                frames: 1024,
            }));
            next_audio += Duration::from_micros(21_333);
        }
        if Instant::now() >= next_stats {
            send(Message::Stats {
                memory_bytes: 9 << 20,
                dropped: 0,
                video: fake.encoded_video.then_some(VideoStats {
                    frames_sent: 60,
                    bytes_sent: 3_750_000,
                    encoder_skipped: 0,
                    encode_avg_us: 3_000,
                    low_latency: true,
                }),
            });
            next_stats += Duration::from_secs(1);
        }
        thread::sleep(Duration::from_millis(16));
    }
}

#[test]
fn library_lists_connects_and_pings() {
    let mux = Mux::with_address(start_fake(0));
    let devices = mux.list_devices().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].serial, UDID);
    assert!(devices[0].is_usb());

    let stream = mux.connect(devices[0].id, proto::DEFAULT_PORT).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = proto::Reader::new(BufReader::new(stream));
    assert!(matches!(reader.read_message().unwrap(), Message::Hello(_)));

    writer
        .write_all(&Message::Ping { nonce: 1234 }.encode())
        .unwrap();
    let pong = (0..500)
        .map(|_| reader.read_message().unwrap())
        .find_map(|m| match m {
            Message::Pong { nonce, device_ns } => Some((nonce, device_ns)),
            _ => None,
        })
        .expect("no pong");
    assert_eq!(pong.0, 1234);
    assert!(pong.1 >= CLOCK_OFFSET_NS);
}

#[test]
fn connect_refused_is_reported() {
    let mux = Mux::with_address(start_fake(3));
    let err = mux.connect(DEVICE_ID, proto::DEFAULT_PORT).unwrap_err();
    assert!(err.is_connection_refused(), "{err}");
}

#[test]
fn missing_service_is_reported() {
    // Grab a free port, then close it so nothing listens there.
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let err = Mux::with_address(address).list_devices().unwrap_err();
    assert!(
        matches!(err, usbmux::Error::ServiceUnavailable { .. }),
        "{err}"
    );
}

fn run_probe(address: &str, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_usbmirror-probe"))
        .args(args)
        .env("USBMUXD_SOCKET_ADDRESS", address)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn probe_reports_video_audio_latency_and_throughput() {
    let address = start_fake(0);
    let (ok, out, err) = run_probe(&address, &["--seconds", "3", "--bench", "4"]);
    println!("{out}\n{err}");
    assert!(ok, "probe failed: {err}");
    assert!(out.contains("FakePad1,1"), "no hello in output");
    assert!(out.contains("2064x2752 420f"), "no video line");
    assert!(
        out.contains("48000 Hz 2ch lpcm s16 BE interleaved"),
        "no audio line"
    );
    assert!(out.contains("extension 9.0 MB, 0 dropped"), "no stats");
    assert!(
        out.contains("USB throughput: 4.0 MB"),
        "no throughput result"
    );

    // The fake stamps frames 3 ms after capture...
    let capture = summary_ms(&out, "capture->send:");
    assert!((2.5..3.5).contains(&capture), "capture->send {capture}");
    // ...and its clock is 5 s off; clock sync must cancel that out.
    let link = summary_ms(&out, "send->PC:");
    assert!(
        link.abs() < 50.0,
        "send->PC {link} ms: clock sync is broken"
    );
}

#[test]
fn probe_explains_when_broadcast_is_not_running() {
    let address = start_fake(3);
    let (ok, _, err) = run_probe(&address, &["--seconds", "1"]);
    assert!(!ok);
    assert!(err.contains("Start Broadcast"), "{err}");
}

#[test]
fn probe_lists_devices() {
    let address = start_fake(0);
    let (ok, out, _) = run_probe(&address, &["--list"]);
    assert!(ok);
    assert!(out.contains(UDID) && out.contains("USB"), "{out}");
}

/// Pulls the average out of a summary line like `capture->send: 3.0 ms (max 3.1)`.
fn summary_ms(out: &str, label: &str) -> f64 {
    let line = out
        .lines()
        .find(|l| l.starts_with(label))
        .unwrap_or_else(|| panic!("no '{label}' line in:\n{out}"));
    line[label.len()..]
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap_or_else(|_| panic!("can't parse '{line}'"))
}

fn v2_fake(close_after: Option<Duration>) -> (Fake, String) {
    let fake = Fake {
        encoded_video: true,
        close_after,
        ..Fake::default()
    };
    let address = start(fake.clone());
    (fake, address)
}

fn start_client(address: &str, queue: &Arc<FrameQueue>) -> Client {
    start_client_with_audio(address, queue, None)
}

fn start_client_with_audio(
    address: &str,
    queue: &Arc<FrameQueue>,
    audio: Option<Arc<AudioBuffer>>,
) -> Client {
    Client::start(
        ClientOptions {
            mux: Mux::with_address(address),
            udid: None,
            port: proto::DEFAULT_PORT,
            audio,
        },
        Arc::clone(queue),
    )
}

/// Collects frames from the queue for `duration`.
fn collect(queue: &FrameQueue, duration: Duration) -> Vec<usbmirror::client::ReceivedFrame> {
    let end = Instant::now() + duration;
    let mut frames = Vec::new();
    while Instant::now() < end {
        frames.extend(queue.take_all(Duration::from_millis(20)));
    }
    frames
}

#[test]
fn client_streams_frames_and_reconnects() {
    // Each "broadcast" lasts 0.8 s, then the iPad side closes.
    let (fake, address) = v2_fake(Some(Duration::from_millis(800)));
    let queue = Arc::new(FrameQueue::new(8));
    let client = start_client(&address, &queue);

    let frames = collect(&queue, Duration::from_millis(2500));
    let report = client.take_report();
    assert!(
        fake.connects.load(Ordering::SeqCst) >= 2,
        "did not reconnect"
    );
    assert!(frames.len() > 60, "only {} frames", frames.len());
    assert!(frames[0].frame.keyframe, "stream must start at a keyframe");
    assert_eq!(frames[0].frame.width, 1920);
    // The fake's clock is 5 s off; capture->PC should still be about 4 ms.
    let latencies: Vec<i64> = frames.iter().filter_map(|f| f.capture_to_pc_ns).collect();
    assert!(!latencies.is_empty(), "clock never synced");
    let worst_ms = *latencies.iter().max().unwrap() as f64 / 1e6;
    assert!(
        worst_ms < 60.0,
        "capture->PC {worst_ms} ms: clock sync is broken"
    );
    assert!(
        report.events.iter().any(|e| e.starts_with("disconnected")),
        "{:?}",
        report.events
    );
    assert!(report.ipad_video.is_some_and(|v| v.low_latency));
}

#[test]
fn client_asks_for_keyframe_after_decoder_trouble() {
    let (fake, address) = v2_fake(None);
    let queue = Arc::new(FrameQueue::new(8));
    let _client = start_client(&address, &queue);
    collect(&queue, Duration::from_millis(500));
    assert_eq!(fake.keyframe_requests.load(Ordering::SeqCst), 0);

    queue.resync(); // what the decoder does on an error
    let frames = collect(&queue, Duration::from_millis(500));
    assert_eq!(fake.keyframe_requests.load(Ordering::SeqCst), 1);
    assert!(
        frames.first().is_some_and(|f| f.frame.keyframe),
        "resumed without a keyframe"
    );
}

#[test]
fn client_reports_waiting_for_broadcast() {
    let address = start_fake(3);
    let queue = Arc::new(FrameQueue::new(8));
    let client = start_client(&address, &queue);
    thread::sleep(Duration::from_millis(400));
    assert_eq!(
        client.take_report().connection,
        Connection::WaitingForBroadcast
    );
}

#[test]
fn probe_understands_encoded_video() {
    let (_fake, address) = v2_fake(None);
    let (ok, out, err) = run_probe(&address, &["--seconds", "2"]);
    println!("{out}\n{err}");
    assert!(ok, "probe failed: {err}");
    assert!(out.contains("1920x1440 h264 orient 3"), "no video line");
    assert!(out.contains("Mbit/s"), "no bitrate");
    assert!(out.contains("low-latency on"), "no encoder stats");
    let capture = summary_ms(&out, "capture->send:");
    assert!((3.5..4.5).contains(&capture), "capture->send {capture}");
}

#[test]
fn client_delivers_game_audio() {
    let (_fake, address) = v2_fake(None);
    let queue = Arc::new(FrameQueue::new(8));
    let audio = Arc::new(AudioBuffer::new(40.0));
    let _client = start_client_with_audio(&address, &queue, Some(Arc::clone(&audio)));

    // Play it like the sound card would: 10 ms at a time, for a second.
    let mut out = vec![0f32; 441 * 2];
    let mut heard = Vec::new();
    let start = Instant::now();
    let mut pulls = 0u32;
    while start.elapsed() < Duration::from_millis(1200) {
        queue.take_all(Duration::ZERO);
        if start.elapsed() >= Duration::from_millis(10 * pulls as u64) {
            audio.pull(&mut out);
            heard.extend_from_slice(&out);
            pulls += 1;
        }
        thread::sleep(Duration::from_millis(1));
    }
    let st = audio.stats();
    assert_eq!(st.sample_rate, 44_100);
    assert!(st.packets > 30, "only {} audio packets", st.packets);
    // The tone came through: about 16000/32768 = 0.49 peak, both channels equal.
    let peak = heard.iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!((0.45..0.52).contains(&peak), "peak {peak}");
    assert!(heard.chunks(2).all(|lr| lr[0] == lr[1]));
    // Delay estimate: ~1 ms to the PC + 23 ms packet + ~40 ms buffer.
    let latency = st.latency_ms.expect("no latency estimate");
    assert!((40.0..120.0).contains(&latency), "latency {latency}");
}
