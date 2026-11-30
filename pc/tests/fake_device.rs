//! End-to-end tests against a fake usbmux service + fake iPad, so the PC side
//! can be tested without a real device. The fake speaks the same usbmux and
//! USB Mirror protocols the real ones do.

use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use plist::{Dictionary, Value};
use usbmirror::proto::{self, AudioMeta, AudioSource, Message, VideoMeta};
use usbmirror::usbmux::{self, Mux};

const DEVICE_ID: u64 = 7;
const UDID: &str = "00008103-FAKE0000FAKE0000";
/// The fake iPad's clock runs 5 s ahead of ours, to exercise clock sync.
const CLOCK_OFFSET_NS: u64 = 5_000_000_000;

/// Starts a fake usbmux service. `connect_result` is what it answers to
/// `Connect` (0 = success, 3 = nothing listening on the iPad).
fn start_fake(connect_result: u64) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            thread::spawn(move || serve_usbmux(conn, connect_result));
        }
    });
    address
}

fn serve_usbmux(mut conn: TcpStream, connect_result: u64) {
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
                fake_ipad(conn);
            }
        }
        _ => {}
    }
}

/// Behaves like the broadcast extension: hello, then ~60 fps video metadata,
/// ~47/s app audio metadata, stats once a second, and answers pings and
/// throughput requests. Runs until the PC disconnects.
fn fake_ipad(conn: TcpStream) {
    let start = Instant::now();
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
    loop {
        let now_ns = device_ns();
        let alive = send(Message::VideoMeta(VideoMeta {
            pts_ns: now_ns - 3_000_000, // "captured" 3 ms ago
            sent_ns: now_ns,
            width: 2064,
            height: 2752,
            pixel_format: 0x3432_3066, // 420f
            orientation: 6,
        }));
        if !alive {
            return;
        }
        if Instant::now() >= next_audio {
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
