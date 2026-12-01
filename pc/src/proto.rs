//! Messages exchanged with the iPad's broadcast extension.
//! The format is specified in `docs/PROTOCOL.md`.

use std::io::{self, Read};

/// TCP port the broadcast extension listens on (on the iPad's loopback).
pub const DEFAULT_PORT: u16 = 7655;
pub const PROTOCOL_VERSION: u32 = 2;
/// `VideoFrame::codec`: H.264 Annex B byte stream, SPS/PPS before each keyframe.
pub const CODEC_H264_ANNEX_B: u8 = 1;
pub const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;

/// Message type bytes.
pub mod kind {
    // iPad -> PC
    pub const HELLO: u8 = 0x01;
    pub const VIDEO_META: u8 = 0x02;
    pub const AUDIO_META: u8 = 0x03;
    pub const PONG: u8 = 0x04;
    pub const BENCH_DATA: u8 = 0x05;
    pub const BENCH_DONE: u8 = 0x06;
    pub const EVENT: u8 = 0x07;
    pub const STATS: u8 = 0x08;
    pub const VIDEO_FRAME: u8 = 0x09;
    pub const AUDIO_PCM: u8 = 0x0A;
    // PC -> iPad
    pub const PING: u8 = 0x81;
    pub const BENCH_REQUEST: u8 = 0x82;
    pub const REQUEST_KEYFRAME: u8 = 0x83;
}

/// One encoded video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// When the extension received the frame from ReplayKit (iPad clock).
    pub capture_ns: u64,
    /// When the extension sent it (iPad clock).
    pub sent_ns: u64,
    pub width: u32,
    pub height: u32,
    /// CGImagePropertyOrientation (1 = up, 3 = 180°, 6 = 90° CW, 8 = 90° CCW).
    pub orientation: u32,
    /// Time spent in the iPad's hardware encoder.
    pub encode_us: u32,
    pub codec: u8,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// One buffer of uncompressed audio, as ReplayKit delivered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPcm {
    /// ReplayKit's presentation timestamp (iPad clock).
    pub pts_ns: u64,
    /// When the extension received the buffer (iPad clock).
    pub capture_ns: u64,
    pub source: AudioSource,
    pub channels: u8,
    pub bits_per_channel: u8,
    pub sample_rate: u32,
    /// Core Audio format flags (float, big-endian, non-interleaved...).
    pub format_flags: u32,
    pub frames: u32,
    pub data: Vec<u8>,
}

/// Encoder fields appended to STATS by protocol v2 extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoStats {
    /// Video frames and bytes sent during the last second.
    pub frames_sent: u32,
    pub bytes_sent: u32,
    /// Frames skipped because the encoder already held its maximum.
    pub encoder_skipped: u32,
    pub encode_avg_us: u32,
    /// Apple's low-latency rate control is active.
    pub low_latency: bool,
}

/// Metadata for one captured video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoMeta {
    pub pts_ns: u64,
    pub sent_ns: u64,
    pub width: u32,
    pub height: u32,
    /// CoreVideo pixel format FourCC, e.g. `420f`.
    pub pixel_format: u32,
    /// CGImagePropertyOrientation (1 = up, 6/8 = rotated 90°).
    pub orientation: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSource {
    App,
    Mic,
    Other(u8),
}

/// Metadata for one captured audio buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioMeta {
    pub pts_ns: u64,
    pub sent_ns: u64,
    pub source: AudioSource,
    pub sample_rate: f64,
    /// Core Audio format FourCC, `lpcm` for raw PCM.
    pub format_id: u32,
    pub format_flags: u32,
    pub channels: u32,
    pub bits_per_channel: u32,
    pub frames: u32,
}

impl AudioMeta {
    /// Human-readable sample format, e.g. `s16 LE interleaved`.
    pub fn describe_format(&self) -> String {
        const FLOAT: u32 = 1;
        const BIG_ENDIAN: u32 = 2;
        const NON_INTERLEAVED: u32 = 32;
        let f = self.format_flags;
        let sample = if f & FLOAT != 0 { "f" } else { "s" };
        let endian = if f & BIG_ENDIAN != 0 { "BE" } else { "LE" };
        let layout = if f & NON_INTERLEAVED != 0 {
            "planar"
        } else {
            "interleaved"
        };
        format!(
            "{} {}{} {} {}",
            fourcc(self.format_id),
            sample,
            self.bits_per_channel,
            endian,
            layout
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Hello(String),
    VideoMeta(VideoMeta),
    AudioMeta(AudioMeta),
    Pong {
        nonce: u64,
        device_ns: u64,
    },
    /// Throughput-test filler; only the payload length is kept.
    BenchData(usize),
    BenchDone {
        total_bytes: u64,
    },
    Event(String),
    Stats {
        memory_bytes: u64,
        dropped: u32,
        /// Absent when the iPad app predates video (protocol v1).
        video: Option<VideoStats>,
    },
    VideoFrame(VideoFrame),
    AudioPcm(AudioPcm),
    RequestKeyframe,
    Ping {
        nonce: u64,
    },
    BenchRequest {
        megabytes: u32,
    },
    /// A type this build doesn't know; ignored for forward compatibility.
    Unknown(u8),
}

impl Message {
    pub fn kind(&self) -> u8 {
        match self {
            Message::Hello(_) => kind::HELLO,
            Message::VideoMeta(_) => kind::VIDEO_META,
            Message::AudioMeta(_) => kind::AUDIO_META,
            Message::Pong { .. } => kind::PONG,
            Message::BenchData(_) => kind::BENCH_DATA,
            Message::BenchDone { .. } => kind::BENCH_DONE,
            Message::Event(_) => kind::EVENT,
            Message::Stats { .. } => kind::STATS,
            Message::VideoFrame(_) => kind::VIDEO_FRAME,
            Message::AudioPcm(_) => kind::AUDIO_PCM,
            Message::RequestKeyframe => kind::REQUEST_KEYFRAME,
            Message::Ping { .. } => kind::PING,
            Message::BenchRequest { .. } => kind::BENCH_REQUEST,
            Message::Unknown(k) => *k,
        }
    }

    /// Encodes the message with its length prefix, ready to write.
    pub fn encode(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(64);
        match self {
            Message::Hello(s) | Message::Event(s) => p.extend_from_slice(s.as_bytes()),
            Message::VideoMeta(v) => {
                put_u64(&mut p, v.pts_ns);
                put_u64(&mut p, v.sent_ns);
                put_u32(&mut p, v.width);
                put_u32(&mut p, v.height);
                put_u32(&mut p, v.pixel_format);
                put_u32(&mut p, v.orientation);
            }
            Message::AudioMeta(a) => {
                put_u64(&mut p, a.pts_ns);
                put_u64(&mut p, a.sent_ns);
                p.push(match a.source {
                    AudioSource::App => 0,
                    AudioSource::Mic => 1,
                    AudioSource::Other(x) => x,
                });
                put_u64(&mut p, a.sample_rate.to_bits());
                put_u32(&mut p, a.format_id);
                put_u32(&mut p, a.format_flags);
                put_u32(&mut p, a.channels);
                put_u32(&mut p, a.bits_per_channel);
                put_u32(&mut p, a.frames);
            }
            Message::Pong { nonce, device_ns } => {
                put_u64(&mut p, *nonce);
                put_u64(&mut p, *device_ns);
            }
            Message::BenchData(n) => p.resize(*n, 0),
            Message::BenchDone { total_bytes } => put_u64(&mut p, *total_bytes),
            Message::Stats {
                memory_bytes,
                dropped,
                video,
            } => {
                put_u64(&mut p, *memory_bytes);
                put_u32(&mut p, *dropped);
                if let Some(v) = video {
                    put_u32(&mut p, v.frames_sent);
                    put_u32(&mut p, v.bytes_sent);
                    put_u32(&mut p, v.encoder_skipped);
                    put_u32(&mut p, v.encode_avg_us);
                    p.push(v.low_latency as u8);
                }
            }
            Message::VideoFrame(v) => {
                p.reserve(VIDEO_FRAME_HEADER + v.data.len());
                put_u64(&mut p, v.capture_ns);
                put_u64(&mut p, v.sent_ns);
                put_u32(&mut p, v.width);
                put_u32(&mut p, v.height);
                put_u32(&mut p, v.orientation);
                put_u32(&mut p, v.encode_us);
                p.push(v.codec);
                p.push(v.keyframe as u8);
                p.extend_from_slice(&v.data);
            }
            Message::AudioPcm(a) => {
                p.reserve(AUDIO_PCM_HEADER + a.data.len());
                put_u64(&mut p, a.pts_ns);
                put_u64(&mut p, a.capture_ns);
                p.push(source_byte(a.source));
                p.push(a.channels);
                p.push(a.bits_per_channel);
                p.push(0);
                put_u32(&mut p, a.sample_rate);
                put_u32(&mut p, a.format_flags);
                put_u32(&mut p, a.frames);
                p.extend_from_slice(&a.data);
            }
            Message::RequestKeyframe => {}
            Message::Ping { nonce } => put_u64(&mut p, *nonce),
            Message::BenchRequest { megabytes } => put_u32(&mut p, *megabytes),
            Message::Unknown(_) => {}
        }
        frame(self.kind(), &p)
    }

    /// Decodes a message body (type byte already split off).
    pub fn decode(kind: u8, payload: &[u8]) -> io::Result<Message> {
        let mut f = Fields { p: payload, off: 0 };
        Ok(match kind {
            kind::HELLO => Message::Hello(String::from_utf8_lossy(payload).into_owned()),
            kind::EVENT => Message::Event(String::from_utf8_lossy(payload).into_owned()),
            kind::VIDEO_META => Message::VideoMeta(VideoMeta {
                pts_ns: f.u64()?,
                sent_ns: f.u64()?,
                width: f.u32()?,
                height: f.u32()?,
                pixel_format: f.u32()?,
                orientation: f.u32()?,
            }),
            kind::AUDIO_META => Message::AudioMeta(AudioMeta {
                pts_ns: f.u64()?,
                sent_ns: f.u64()?,
                source: match f.u8()? {
                    0 => AudioSource::App,
                    1 => AudioSource::Mic,
                    x => AudioSource::Other(x),
                },
                sample_rate: f64::from_bits(f.u64()?),
                format_id: f.u32()?,
                format_flags: f.u32()?,
                channels: f.u32()?,
                bits_per_channel: f.u32()?,
                frames: f.u32()?,
            }),
            kind::PONG => Message::Pong {
                nonce: f.u64()?,
                device_ns: f.u64()?,
            },
            kind::BENCH_DATA => Message::BenchData(payload.len()),
            kind::BENCH_DONE => Message::BenchDone {
                total_bytes: f.u64()?,
            },
            kind::STATS => Message::Stats {
                memory_bytes: f.u64()?,
                dropped: f.u32()?,
                video: if f.remaining() >= 17 {
                    Some(VideoStats {
                        frames_sent: f.u32()?,
                        bytes_sent: f.u32()?,
                        encoder_skipped: f.u32()?,
                        encode_avg_us: f.u32()?,
                        low_latency: f.u8()? != 0,
                    })
                } else {
                    None
                },
            },
            kind::VIDEO_FRAME => Message::VideoFrame(VideoFrame {
                capture_ns: f.u64()?,
                sent_ns: f.u64()?,
                width: f.u32()?,
                height: f.u32()?,
                orientation: f.u32()?,
                encode_us: f.u32()?,
                codec: f.u8()?,
                keyframe: f.u8()? & 1 != 0,
                data: payload[VIDEO_FRAME_HEADER..].to_vec(),
            }),
            kind::AUDIO_PCM => Message::AudioPcm(AudioPcm {
                pts_ns: f.u64()?,
                capture_ns: f.u64()?,
                source: source_from(f.u8()?),
                channels: f.u8()?,
                bits_per_channel: f.u8()?,
                sample_rate: {
                    f.u8()?; // reserved
                    f.u32()?
                },
                format_flags: f.u32()?,
                frames: f.u32()?,
                data: payload[AUDIO_PCM_HEADER..].to_vec(),
            }),
            kind::REQUEST_KEYFRAME => Message::RequestKeyframe,
            kind::PING => Message::Ping { nonce: f.u64()? },
            kind::BENCH_REQUEST => Message::BenchRequest {
                megabytes: f.u32()?,
            },
            other => Message::Unknown(other),
        })
    }
}

/// Size of the VIDEO_FRAME fields before the encoded data.
const VIDEO_FRAME_HEADER: usize = 34;
/// Size of the AUDIO_PCM fields before the samples.
const AUDIO_PCM_HEADER: usize = 32;

fn source_byte(s: AudioSource) -> u8 {
    match s {
        AudioSource::App => 0,
        AudioSource::Mic => 1,
        AudioSource::Other(x) => x,
    }
}

fn source_from(b: u8) -> AudioSource {
    match b {
        0 => AudioSource::App,
        1 => AudioSource::Mic,
        x => AudioSource::Other(x),
    }
}

/// Builds a length-prefixed frame.
pub fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.extend_from_slice(&((payload.len() + 1) as u32).to_le_bytes());
    out.push(kind);
    out.extend_from_slice(payload);
    out
}

/// Reads messages from a stream. Wrap the stream in a `BufReader`.
pub struct Reader<R> {
    inner: R,
    buf: Vec<u8>,
}

impl<R: Read> Reader<R> {
    pub fn new(inner: R) -> Self {
        Reader {
            inner,
            buf: Vec::new(),
        }
    }

    /// Blocks until a full message arrives. Returns `UnexpectedEof` when the
    /// iPad closes the connection.
    pub fn read_message(&mut self) -> io::Result<Message> {
        let mut header = [0u8; 5];
        self.inner.read_exact(&mut header)?;
        let len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        if len == 0 || len > MAX_MESSAGE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad message length {len}"),
            ));
        }
        self.buf.resize(len - 1, 0);
        self.inner.read_exact(&mut self.buf)?;
        Message::decode(header[4], &self.buf)
    }
}

/// Formats a FourCC code such as `0x34323066` as `420f`.
pub fn fourcc(code: u32) -> String {
    let bytes = code.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{code:08x}")
    }
}

fn put_u32(p: &mut Vec<u8>, v: u32) {
    p.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(p: &mut Vec<u8>, v: u64) {
    p.extend_from_slice(&v.to_le_bytes());
}

struct Fields<'a> {
    p: &'a [u8],
    off: usize,
}

impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let bytes = self
            .p
            .get(self.off..self.off + N)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "message too short"))?;
        self.off += N;
        Ok(bytes.try_into().unwrap())
    }
    fn remaining(&self) -> usize {
        self.p.len().saturating_sub(self.off)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take::<1>()?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn round_trip(m: Message) {
        let bytes = m.encode();
        let mut r = Reader::new(Cursor::new(bytes));
        assert_eq!(r.read_message().unwrap(), m);
    }

    #[test]
    fn all_messages_round_trip() {
        round_trip(Message::Hello(r#"{"proto":1}"#.into()));
        round_trip(Message::VideoMeta(VideoMeta {
            pts_ns: 1,
            sent_ns: 2,
            width: 2064,
            height: 2752,
            pixel_format: 0x3432_3066,
            orientation: 6,
        }));
        round_trip(Message::AudioMeta(AudioMeta {
            pts_ns: 10,
            sent_ns: 11,
            source: AudioSource::App,
            sample_rate: 48_000.0,
            format_id: 0x6c70_636d,
            format_flags: 0xe,
            channels: 2,
            bits_per_channel: 16,
            frames: 1024,
        }));
        round_trip(Message::Pong {
            nonce: 7,
            device_ns: 9,
        });
        round_trip(Message::BenchData(65536));
        round_trip(Message::BenchDone {
            total_bytes: 1 << 20,
        });
        round_trip(Message::Event("paused".into()));
        round_trip(Message::Stats {
            memory_bytes: 12 << 20,
            dropped: 3,
            video: None,
        });
        round_trip(Message::Stats {
            memory_bytes: 12 << 20,
            dropped: 3,
            video: Some(VideoStats {
                frames_sent: 60,
                bytes_sent: 3_750_000,
                encoder_skipped: 1,
                encode_avg_us: 4200,
                low_latency: true,
            }),
        });
        round_trip(Message::VideoFrame(VideoFrame {
            capture_ns: 1,
            sent_ns: 2,
            width: 1920,
            height: 1440,
            orientation: 3,
            encode_us: 4000,
            codec: CODEC_H264_ANNEX_B,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x67, 0x64],
        }));
        round_trip(Message::RequestKeyframe);
        round_trip(Message::AudioPcm(AudioPcm {
            pts_ns: 5,
            capture_ns: 6,
            source: AudioSource::App,
            channels: 2,
            bits_per_channel: 16,
            sample_rate: 44_100,
            format_flags: 0xe,
            frames: 2,
            data: vec![0, 1, 0, 2, 0, 3, 0, 4],
        }));
        // AUDIO_PCM header is 32 bytes, as in the Swift writer.
        let a = Message::AudioPcm(AudioPcm {
            pts_ns: 0,
            capture_ns: 0,
            source: AudioSource::App,
            channels: 2,
            bits_per_channel: 16,
            sample_rate: 44_100,
            format_flags: 0,
            frames: 0,
            data: vec![],
        });
        assert_eq!(a.encode().len(), 5 + 32);
        round_trip(Message::Ping { nonce: 5 });
        round_trip(Message::BenchRequest { megabytes: 100 });
    }

    #[test]
    fn matches_the_swift_layout() {
        // VIDEO_META: 4-byte length + type + 32-byte payload.
        let v = Message::VideoMeta(VideoMeta {
            pts_ns: 0,
            sent_ns: 0,
            width: 1,
            height: 2,
            pixel_format: 3,
            orientation: 4,
        });
        let b = v.encode();
        assert_eq!(b.len(), 5 + 32);
        assert_eq!(&b[0..5], &[33, 0, 0, 0, kind::VIDEO_META]);
        // AUDIO_META payload is 45 bytes.
        let a = Message::AudioMeta(AudioMeta {
            pts_ns: 0,
            sent_ns: 0,
            source: AudioSource::Mic,
            sample_rate: 44_100.0,
            format_id: 0,
            format_flags: 0,
            channels: 1,
            bits_per_channel: 16,
            frames: 0,
        });
        assert_eq!(a.encode().len(), 5 + 45);
    }

    #[test]
    fn video_frame_matches_the_swift_layout() {
        let v = Message::VideoFrame(VideoFrame {
            capture_ns: 0,
            sent_ns: 0,
            width: 0,
            height: 0,
            orientation: 0,
            encode_us: 0,
            codec: 1,
            keyframe: true,
            data: vec![9; 10],
        });
        let b = v.encode();
        assert_eq!(b.len(), 5 + 34 + 10);
        assert_eq!(b[4], kind::VIDEO_FRAME);
        assert_eq!(&b[5 + 32..5 + 34], &[1, 1]); // codec, flags
                                                 // STATS from the v2 extension: 8 + 4 + 4*4 + 1 bytes.
        let st = Message::Stats {
            memory_bytes: 0,
            dropped: 0,
            video: Some(VideoStats::default()),
        };
        assert_eq!(st.encode().len(), 5 + 29);
    }

    #[test]
    fn unknown_types_are_skipped_not_fatal() {
        let mut bytes = frame(0x55, b"future stuff");
        bytes.extend(Message::Ping { nonce: 1 }.encode());
        let mut r = Reader::new(Cursor::new(bytes));
        assert_eq!(r.read_message().unwrap(), Message::Unknown(0x55));
        assert_eq!(r.read_message().unwrap(), Message::Ping { nonce: 1 });
    }

    #[test]
    fn rejects_bad_lengths_and_short_payloads() {
        let mut r = Reader::new(Cursor::new(vec![0, 0, 0, 0, 1]));
        assert_eq!(
            r.read_message().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let short = frame(kind::PONG, &[1, 2, 3]);
        let mut r = Reader::new(Cursor::new(short));
        assert_eq!(
            r.read_message().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn formats() {
        assert_eq!(fourcc(0x3432_3066), "420f");
        assert_eq!(fourcc(0x6c70_636d), "lpcm");
        let a = AudioMeta {
            pts_ns: 0,
            sent_ns: 0,
            source: AudioSource::App,
            sample_rate: 44_100.0,
            format_id: 0x6c70_636d,
            format_flags: 0xe,
            channels: 2,
            bits_per_channel: 16,
            frames: 1024,
        };
        assert_eq!(a.describe_format(), "lpcm s16 BE interleaved");
    }
}
