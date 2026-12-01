//! Connection manager for the viewer: finds the iPad, connects through
//! usbmux, reconnects when the broadcast stops and starts again, keeps the
//! two clocks in sync, and hands video frames to the decoder through a
//! [`FrameQueue`].
//!
//! Platform independent, so it is tested against the fake iPad in
//! `tests/fake_device.rs`.

use std::collections::VecDeque;
use std::io::{BufReader, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::{self, AudioBuffer};
use crate::proto::{self, AudioSource, Message, VideoFrame, VideoStats};
use crate::usbmux::{self, Device, Mux, MuxStream};

/// Nanoseconds on this PC's monotonic clock since the first call.
/// All PC-side timestamps in this crate use it.
pub fn now_ns() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// A frame as it arrived on the PC.
#[derive(Debug, Clone)]
pub struct ReceivedFrame {
    pub frame: VideoFrame,
    /// [`now_ns`] when the frame was read off the connection.
    pub received_ns: u64,
    /// Time from the iPad receiving the frame from ReplayKit to the PC
    /// receiving it (encode + USB). `None` until the clocks are synced.
    pub capture_to_pc_ns: Option<i64>,
}

#[derive(Default)]
struct QueueState {
    frames: VecDeque<ReceivedFrame>,
    waiting_for_keyframe: bool,
    dropped: u64,
}

/// Hands frames from the network thread to the decoder.
///
/// H.264 frames depend on earlier ones, so frames can only be skipped in
/// whole runs up to the next keyframe. When the decoder falls behind (the
/// queue fills up) or reports an error, everything queued is discarded, all
/// frames are dropped until the next keyframe, and a keyframe is requested
/// from the iPad. Latency stays bounded instead of growing.
pub struct FrameQueue {
    capacity: usize,
    state: Mutex<QueueState>,
    ready: Condvar,
    need_keyframe: AtomicBool,
}

impl FrameQueue {
    pub fn new(capacity: usize) -> Self {
        FrameQueue {
            capacity: capacity.max(1),
            state: Mutex::new(QueueState {
                waiting_for_keyframe: true,
                ..QueueState::default()
            }),
            ready: Condvar::new(),
            need_keyframe: AtomicBool::new(false),
        }
    }

    pub fn push(&self, frame: ReceivedFrame) {
        let mut s = self.state.lock().unwrap();
        let key = frame.frame.keyframe;
        if s.waiting_for_keyframe && !key {
            s.dropped += 1;
            return;
        }
        if key {
            // Nothing before a keyframe is needed to decode what follows;
            // skipping it keeps latency at a minimum.
            s.waiting_for_keyframe = false;
            s.dropped += s.frames.len() as u64;
            s.frames.clear();
        } else if s.frames.len() >= self.capacity {
            // The decoder is behind. Throw the backlog away and resync.
            s.dropped += s.frames.len() as u64 + 1;
            s.frames.clear();
            s.waiting_for_keyframe = true;
            self.need_keyframe.store(true, Ordering::Relaxed);
            return;
        }
        s.frames.push_back(frame);
        self.ready.notify_one();
    }

    /// Waits up to `timeout` for frames and returns everything queued, oldest
    /// first. Every frame must be decoded; only the last needs displaying.
    pub fn take_all(&self, timeout: Duration) -> Vec<ReceivedFrame> {
        let s = self.state.lock().unwrap();
        let (mut s, _) = self
            .ready
            .wait_timeout_while(s, timeout, |s| s.frames.is_empty())
            .unwrap();
        s.frames.drain(..).collect()
    }

    /// The decoder lost sync (error or stream change): drop until a keyframe.
    pub fn resync(&self) {
        let mut s = self.state.lock().unwrap();
        s.dropped += s.frames.len() as u64;
        s.frames.clear();
        s.waiting_for_keyframe = true;
        self.need_keyframe.store(true, Ordering::Relaxed);
    }

    /// A new connection: the old stream is gone. The iPad sends a keyframe
    /// first on every connection, so no request is needed.
    fn reset(&self) {
        let mut s = self.state.lock().unwrap();
        s.frames.clear();
        s.waiting_for_keyframe = true;
        self.need_keyframe.store(false, Ordering::Relaxed);
    }

    fn take_keyframe_request(&self) -> bool {
        self.need_keyframe.swap(false, Ordering::Relaxed)
    }

    /// Frames discarded so far on the PC side.
    pub fn dropped(&self) -> u64 {
        self.state.lock().unwrap().dropped
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    /// Looking for the USB service or the iPad.
    Searching(String),
    /// The iPad is there; waiting for the broadcast to start.
    WaitingForBroadcast,
    /// Streaming. Holds the iPad's hello.
    Connected(String),
}

/// Running min/avg/max in milliseconds.
#[derive(Debug, Default, Clone, Copy)]
pub struct Millis {
    pub count: u64,
    pub sum: f64,
    pub max: f64,
}

impl Millis {
    pub fn add(&mut self, ms: f64) {
        if self.count == 0 || ms > self.max {
            self.max = ms;
        }
        self.count += 1;
        self.sum += ms;
    }
    pub fn avg(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum / self.count as f64)
    }
}

/// What happened since the last [`Client::take_report`].
#[derive(Debug, Clone)]
pub struct Report {
    pub connection: Connection,
    pub seconds: f64,
    pub frames: u64,
    pub video_bytes: u64,
    pub keyframes: u64,
    /// iPad got the frame from ReplayKit -> PC received it.
    pub capture_to_pc: Millis,
    /// Time in the iPad's encoder, as reported by the iPad.
    pub encode: Millis,
    pub ping: Millis,
    /// Largest gap between two frames arriving (a long one is a stall).
    pub max_arrival_gap_ms: f64,
    pub audio_buffers: u64,
    /// Last STATS from the iPad: extension memory, messages it dropped, encoder.
    pub ipad_memory_bytes: Option<u64>,
    pub ipad_dropped: u32,
    pub ipad_video: Option<VideoStats>,
    /// Text events from the iPad and the connection, oldest first.
    pub events: Vec<String>,
}

struct Status {
    connection: Connection,
    window_start_ns: u64,
    frames: u64,
    video_bytes: u64,
    keyframes: u64,
    capture_to_pc: Millis,
    encode: Millis,
    ping: Millis,
    max_gap_ns: u64,
    last_arrival_ns: Option<u64>,
    audio_buffers: u64,
    ipad_memory_bytes: Option<u64>,
    ipad_dropped: u32,
    ipad_video: Option<VideoStats>,
    events: Vec<String>,
    /// iPad clock minus PC clock, and the RTT of the sample it came from.
    offset_ns: Option<i128>,
    offset_rtt_ns: u64,
    offset_at_ns: u64,
}

impl Status {
    fn new() -> Self {
        Status {
            connection: Connection::Searching("starting".into()),
            window_start_ns: now_ns(),
            frames: 0,
            video_bytes: 0,
            keyframes: 0,
            capture_to_pc: Millis::default(),
            encode: Millis::default(),
            ping: Millis::default(),
            max_gap_ns: 0,
            last_arrival_ns: None,
            audio_buffers: 0,
            ipad_memory_bytes: None,
            ipad_dropped: 0,
            ipad_video: None,
            events: Vec::new(),
            offset_ns: None,
            offset_rtt_ns: u64::MAX,
            offset_at_ns: 0,
        }
    }

    fn set_connection(&mut self, c: Connection) {
        if self.connection != c {
            let line = match &c {
                Connection::Searching(why) => format!("searching: {why}"),
                Connection::WaitingForBroadcast => {
                    "iPad found; start the broadcast on the iPad".to_string()
                }
                Connection::Connected(hello) => format!("connected: {hello}"),
            };
            self.events.push(line);
            self.connection = c;
        }
    }

    fn on_pong(&mut self, nonce: u64, device_ns: u64, recv_ns: u64) {
        let rtt = recv_ns.saturating_sub(nonce);
        self.ping.add(rtt as f64 / 1e6);
        // Prefer the lowest-RTT sample, but let it age out after 5 s so slow
        // clock drift is followed.
        let stale = recv_ns.saturating_sub(self.offset_at_ns) > 5_000_000_000;
        if rtt <= self.offset_rtt_ns || stale {
            self.offset_rtt_ns = rtt;
            self.offset_at_ns = recv_ns;
            self.offset_ns = Some(device_ns as i128 - (nonce + rtt / 2) as i128);
        }
    }
}

pub struct ClientOptions {
    pub mux: Mux,
    pub udid: Option<String>,
    pub port: u16,
    /// Where the game audio goes; `None` ignores it.
    pub audio: Option<Arc<AudioBuffer>>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            mux: Mux::from_env(),
            udid: None,
            port: proto::DEFAULT_PORT,
            audio: None,
        }
    }
}

/// Runs the connection in background threads until dropped.
pub struct Client {
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Client {
    pub fn start(options: ClientOptions, queue: Arc<FrameQueue>) -> Client {
        now_ns();
        let status = Arc::new(Mutex::new(Status::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (status, stop) = (Arc::clone(&status), Arc::clone(&stop));
            thread::Builder::new()
                .name("usbmirror-connection".into())
                .spawn(move || connection_loop(options, queue, status, stop))
                .expect("spawning connection thread")
        };
        Client {
            status,
            stop,
            thread: Some(thread),
        }
    }

    /// Statistics since the last call, and pending events.
    pub fn take_report(&self) -> Report {
        let mut s = self.status.lock().unwrap();
        let now = now_ns();
        let report = Report {
            connection: s.connection.clone(),
            seconds: (now.saturating_sub(s.window_start_ns)) as f64 / 1e9,
            frames: s.frames,
            video_bytes: s.video_bytes,
            keyframes: s.keyframes,
            capture_to_pc: s.capture_to_pc,
            encode: s.encode,
            ping: s.ping,
            max_arrival_gap_ms: s.max_gap_ns as f64 / 1e6,
            audio_buffers: s.audio_buffers,
            ipad_memory_bytes: s.ipad_memory_bytes,
            ipad_dropped: s.ipad_dropped,
            ipad_video: s.ipad_video,
            events: std::mem::take(&mut s.events),
        };
        s.window_start_ns = now;
        s.frames = 0;
        s.video_bytes = 0;
        s.keyframes = 0;
        s.capture_to_pc = Millis::default();
        s.encode = Millis::default();
        s.ping = Millis::default();
        s.max_gap_ns = 0;
        s.audio_buffers = 0;
        report
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn pick_device(devices: &[Device], udid: Option<&str>) -> Option<Device> {
    match udid {
        Some(u) => {
            let matching = |d: &&Device| d.serial.eq_ignore_ascii_case(u);
            devices
                .iter()
                .filter(matching)
                .find(|d| d.is_usb())
                .or_else(|| devices.iter().find(matching))
                .cloned()
        }
        None => devices.iter().find(|d| d.is_usb()).cloned(),
    }
}

/// Sleeps in short steps so a stop request is noticed quickly.
fn sleep_unless_stopped(stop: &AtomicBool, total: Duration) {
    let end = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) && Instant::now() < end {
        thread::sleep(Duration::from_millis(20));
    }
}

fn connection_loop(
    options: ClientOptions,
    queue: Arc<FrameQueue>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
) {
    let retry = Duration::from_millis(500);
    while !stop.load(Ordering::Relaxed) {
        let devices = match options.mux.list_devices() {
            Ok(d) => d,
            Err(e) => {
                let why = match e {
                    usbmux::Error::ServiceUnavailable { .. } => {
                        "Apple's USB service isn't running (install Apple Devices or iTunes)".into()
                    }
                    other => other.to_string(),
                };
                status
                    .lock()
                    .unwrap()
                    .set_connection(Connection::Searching(why));
                sleep_unless_stopped(&stop, retry);
                continue;
            }
        };
        let Some(device) = pick_device(&devices, options.udid.as_deref()) else {
            status.lock().unwrap().set_connection(Connection::Searching(
                "no iPad on USB (check the cable, unlock it, tap Trust)".into(),
            ));
            sleep_unless_stopped(&stop, retry);
            continue;
        };
        let stream = match options.mux.connect(device.id, options.port) {
            Ok(s) => s,
            Err(e) if e.is_connection_refused() => {
                status
                    .lock()
                    .unwrap()
                    .set_connection(Connection::WaitingForBroadcast);
                sleep_unless_stopped(&stop, retry);
                continue;
            }
            Err(e) => {
                status
                    .lock()
                    .unwrap()
                    .set_connection(Connection::Searching(e.to_string()));
                sleep_unless_stopped(&stop, retry);
                continue;
            }
        };
        let reason = run_session(stream, &queue, options.audio.as_ref(), &status, &stop);
        let mut s = status.lock().unwrap();
        s.events.push(format!("disconnected: {reason}"));
        s.set_connection(Connection::Searching("reconnecting".into()));
        s.last_arrival_ns = None;
        drop(s);
        sleep_unless_stopped(&stop, Duration::from_millis(200));
    }
}

/// One connection, until it ends. Returns why it ended.
fn run_session(
    stream: MuxStream,
    queue: &Arc<FrameQueue>,
    audio: Option<&Arc<AudioBuffer>>,
    status: &Arc<Mutex<Status>>,
    stop: &Arc<AtomicBool>,
) -> String {
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(e) => return e.to_string(),
    };
    queue.reset();
    if let Some(a) = audio {
        a.clear();
    }
    {
        let mut s = status.lock().unwrap();
        s.offset_ns = None;
        s.offset_rtt_ns = u64::MAX;
    }
    let ended: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let reader = {
        let (queue, status, ended) = (Arc::clone(queue), Arc::clone(status), Arc::clone(&ended));
        let audio = audio.cloned();
        thread::Builder::new()
            .name("usbmirror-reader".into())
            .spawn(move || {
                let reason = read_loop(stream, &queue, audio.as_deref(), &status);
                *ended.lock().unwrap() = Some(reason);
            })
            .expect("spawning reader thread")
    };

    let mut next_ping = Instant::now();
    let mut last_keyframe_request: Option<Instant> = None;
    let reason = loop {
        if let Some(reason) = ended.lock().unwrap().take() {
            break reason;
        }
        if stop.load(Ordering::Relaxed) {
            break "viewer closed".to_string();
        }
        let now = Instant::now();
        let mut out = Vec::new();
        if now >= next_ping {
            out.extend(Message::Ping { nonce: now_ns() }.encode());
            next_ping = now + Duration::from_millis(200);
        }
        // Rate-limited: one request covers a burst of decoder trouble.
        let can_request = last_keyframe_request
            .is_none_or(|t| now.duration_since(t) > Duration::from_millis(300));
        if can_request && queue.take_keyframe_request() {
            out.extend(Message::RequestKeyframe.encode());
            last_keyframe_request = Some(now);
        }
        if !out.is_empty() {
            if let Err(e) = writer.write_all(&out) {
                break format!("send failed: {e}");
            }
        }
        thread::sleep(Duration::from_millis(5));
    };
    let _ = writer.shutdown();
    let _ = reader.join();
    reason
}

fn read_loop(
    stream: MuxStream,
    queue: &FrameQueue,
    audio: Option<&AudioBuffer>,
    status: &Mutex<Status>,
) -> String {
    let mut audio_error_reported = false;
    let mut reader = proto::Reader::new(BufReader::with_capacity(1 << 20, stream));
    loop {
        let msg = match reader.read_message() {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return "the iPad closed the connection (broadcast stopped?)".into()
            }
            Err(e) => return format!("connection error: {e}"),
        };
        let recv_ns = now_ns();
        match msg {
            Message::VideoFrame(frame) => {
                let mut s = status.lock().unwrap();
                let capture_to_pc_ns = s
                    .offset_ns
                    .map(|off| (recv_ns as i128 - (frame.capture_ns as i128 - off)) as i64);
                s.frames += 1;
                s.video_bytes += frame.data.len() as u64;
                s.keyframes += frame.keyframe as u64;
                s.encode.add(frame.encode_us as f64 / 1e3);
                if let Some(ns) = capture_to_pc_ns {
                    s.capture_to_pc.add(ns as f64 / 1e6);
                }
                if let Some(last) = s.last_arrival_ns {
                    s.max_gap_ns = s.max_gap_ns.max(recv_ns.saturating_sub(last));
                }
                s.last_arrival_ns = Some(recv_ns);
                drop(s);
                queue.push(ReceivedFrame {
                    frame,
                    received_ns: recv_ns,
                    capture_to_pc_ns,
                });
            }
            Message::Hello(json) => status
                .lock()
                .unwrap()
                .set_connection(Connection::Connected(json)),
            Message::Pong { nonce, device_ns } => {
                status.lock().unwrap().on_pong(nonce, device_ns, recv_ns)
            }
            Message::Stats {
                memory_bytes,
                dropped,
                video,
            } => {
                let mut s = status.lock().unwrap();
                s.ipad_memory_bytes = Some(memory_bytes);
                s.ipad_dropped = dropped;
                s.ipad_video = video;
            }
            Message::Event(text) => status.lock().unwrap().events.push(format!("iPad: {text}")),
            Message::AudioMeta(_) => status.lock().unwrap().audio_buffers += 1,
            Message::AudioPcm(pcm) => {
                let capture_to_pc_ms = {
                    let mut s = status.lock().unwrap();
                    s.audio_buffers += 1;
                    s.offset_ns
                        .map(|off| (recv_ns as i128 - (pcm.capture_ns as i128 - off)) as f64 / 1e6)
                };
                let Some(sink) = audio else { continue };
                if pcm.source != AudioSource::App {
                    continue;
                }
                match audio::to_stereo_f32(&pcm) {
                    Ok(stereo) => sink.push(pcm.sample_rate, &stereo, capture_to_pc_ms),
                    Err(e) if !audio_error_reported => {
                        audio_error_reported = true;
                        status.lock().unwrap().events.push(format!("audio: {e}"));
                    }
                    Err(_) => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(key: bool, n: u8) -> ReceivedFrame {
        ReceivedFrame {
            frame: VideoFrame {
                capture_ns: 0,
                sent_ns: 0,
                width: 4,
                height: 4,
                orientation: 1,
                encode_us: 0,
                codec: proto::CODEC_H264_ANNEX_B,
                keyframe: key,
                data: vec![n],
            },
            received_ns: 0,
            capture_to_pc_ns: None,
        }
    }

    fn ids(v: &[ReceivedFrame]) -> Vec<u8> {
        v.iter().map(|f| f.frame.data[0]).collect()
    }

    #[test]
    fn waits_for_first_keyframe() {
        let q = FrameQueue::new(4);
        q.push(frame(false, 1));
        q.push(frame(true, 2));
        q.push(frame(false, 3));
        assert_eq!(ids(&q.take_all(Duration::ZERO)), vec![2, 3]);
        assert_eq!(q.dropped(), 1);
    }

    #[test]
    fn overflow_drops_backlog_and_requests_keyframe() {
        let q = FrameQueue::new(2);
        q.push(frame(true, 1));
        q.push(frame(false, 2));
        q.push(frame(false, 3)); // queue full: everything goes
        assert!(q.take_all(Duration::ZERO).is_empty());
        assert!(q.take_keyframe_request());
        assert!(!q.take_keyframe_request(), "request is consumed");
        q.push(frame(false, 4)); // still waiting for a keyframe
        q.push(frame(true, 5));
        assert_eq!(ids(&q.take_all(Duration::ZERO)), vec![5]);
        assert_eq!(q.dropped(), 4);
    }

    #[test]
    fn keyframe_skips_older_frames() {
        let q = FrameQueue::new(8);
        q.push(frame(true, 1));
        q.push(frame(false, 2));
        q.push(frame(true, 3));
        assert_eq!(ids(&q.take_all(Duration::ZERO)), vec![3]);
    }

    #[test]
    fn resync_after_decoder_error() {
        let q = FrameQueue::new(8);
        q.push(frame(true, 1));
        q.resync();
        assert!(q.take_keyframe_request());
        q.push(frame(false, 2));
        assert!(q.take_all(Duration::ZERO).is_empty());
    }

    #[test]
    fn take_all_times_out_empty() {
        let q = FrameQueue::new(2);
        let t = Instant::now();
        assert!(q.take_all(Duration::from_millis(30)).is_empty());
        assert!(t.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn clock_offset_uses_lowest_rtt() {
        let mut s = Status::new();
        // nonce = PC send time; the iPad clock is 1 s ahead.
        s.on_pong(1_000_000, 1_000_000_000 + 1_500_000, 2_000_000); // rtt 1 ms
        assert_eq!(s.offset_ns, Some(1_000_000_000));
        s.on_pong(10_000_000, 1_000_000_000 + 20_000_000, 30_000_000); // rtt 20 ms, worse
        assert_eq!(s.offset_ns, Some(1_000_000_000));
    }
}
