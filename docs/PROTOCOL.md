# Wire protocol (v3)

The iPad's broadcast extension listens on TCP port **7655**, bound to the
iPad's loopback interface. The PC reaches it through the USB cable using
usbmux (Apple Mobile Device Service on Windows, `usbmuxd` on Linux/macOS).
Binding to loopback keeps the stream off Wi-Fi.

## Framing

Every message, in both directions:

| Field   | Type      | Notes                                         |
|---------|-----------|-----------------------------------------------|
| length  | `u32` LE  | Number of bytes that follow (type + payload). |
| type    | `u8`      | Message type, see below.                      |
| payload | bytes     | `length - 1` bytes.                           |

- All integers are little-endian. `f64` is IEEE-754, little-endian.
- `length` is between 1 and 16 MiB.
- Receivers ignore message types they don't know, so new types can be added
  without breaking older peers.
- Timestamps (`*_ns`) are nanoseconds on the iPad's host clock
  (`CMClockGetHostTimeClock`, the same clock ReplayKit stamps frames with).

## iPad → PC

| Type | Name         | Payload |
|------|--------------|---------|
| 0x01 | `HELLO`      | UTF-8 JSON: `{"proto":1,"model":"iPad…","os":"…","app":"0.1.0"}` |
| 0x02 | `VIDEO_META` | `u64 pts_ns, u64 sent_ns, u32 width, u32 height, u32 pixel_format (FourCC), u32 orientation (CGImagePropertyOrientation)` |
| 0x03 | `AUDIO_META` | `u64 pts_ns, u64 sent_ns, u8 source (0 = app, 1 = mic), f64 sample_rate, u32 format_id (FourCC), u32 format_flags, u32 channels, u32 bits_per_channel, u32 frames` |
| 0x04 | `PONG`       | `u64 nonce (echoed from PING), u64 device_now_ns` |
| 0x05 | `BENCH_DATA` | Filler bytes for the throughput test. |
| 0x06 | `BENCH_DONE` | `u64 total_payload_bytes` |
| 0x07 | `EVENT`      | UTF-8 text, e.g. `paused`, `resumed`, `finished`. |
| 0x08 | `STATS`      | `u64 extension_memory_bytes, u32 dropped_messages`, then (v2) `u32 video_frames_sent, u32 video_bytes_sent` (last second), `u32 encoder_skipped, u32 encode_avg_us, u8 low_latency`. Sent once per second. Readers must accept the short v1 form. |
| 0x09 | `VIDEO_FRAME` | `u64 capture_ns, u64 sent_ns, u32 width, u32 height, u32 orientation, u32 encode_us, u8 codec, u8 flags`, then the encoded data. `codec` 1 = H.264 Annex B (start codes) with SPS/PPS in front of every keyframe. `flags` bit 0 = keyframe. |
| 0x0A | `AUDIO_PCM`  | `u64 pts_ns, u64 capture_ns, u8 source (0 = app), u8 channels, u8 bits_per_channel, u8 reserved, u32 sample_rate, u32 format_flags (Core Audio), u32 frames`, then the samples exactly as ReplayKit delivered them. On the iPads measured so far: 44100 Hz, 2 channels, 16-bit signed big-endian interleaved, 1024 frames (~1.4 Mbit/s). Only sent while a PC is connected. (v3) |

`VIDEO_META` (v1) described frames before there was an encoder; v2 sends
`VIDEO_FRAME` instead. `capture_ns` is when the extension received the frame
from ReplayKit, on its own clock. ReplayKit's presentation timestamps are not
used: they are mostly ahead of the host clock. Since v3 the
extension sends `AUDIO_PCM` instead of `AUDIO_META`. The PC converts the
samples, keeps a small jitter buffer (default 40 ms) and adjusts playback
speed by up to ±0.5% to follow clock drift between the two devices.

The iPad only encodes while a PC is connected, and every connection starts
with a keyframe.

## PC → iPad

| Type | Name            | Payload |
|------|-----------------|---------|
| 0x81 | `PING`          | `u64 nonce`. The PC uses its own clock in ns as the nonce. |
| 0x83 | `REQUEST_KEYFRAME` | Empty. The PC's decoder lost sync; the iPad drops video until it sends a fresh keyframe. |
| 0x82 | `BENCH_REQUEST` | `u32 megabytes` (capped at 1024). The iPad answers with that many MiB of `BENCH_DATA` in 64 KiB messages, then `BENCH_DONE`. |

## Clock sync

The PC sends a `PING` every 200 ms. For each `PONG`:

```
rtt    = pc_receive_ns - nonce
offset = device_now_ns - (nonce + rtt / 2)     // device clock minus PC clock
```

The sample with the smallest RTT in each second is used. Over USB the RTT is
well under a millisecond, so the offset is accurate to a fraction of a
millisecond. With it the PC can turn any iPad timestamp into PC time, and
measure how long a frame took to reach it.

## Backpressure

H.264 frames depend on earlier ones, so video is only ever dropped in whole
runs up to the next keyframe:

- **iPad:** at most 3 frames inside the encoder (extra frames are skipped
  before encoding, which is harmless). If more than 1 MiB of video is waiting
  to be sent, the frame is dropped, everything after it is dropped until the
  next keyframe, and a keyframe is forced. Audio metadata is dropped beyond
  2 MiB queued.
- **PC:** frames wait in a short queue for the decoder. If it fills (the
  decoder fell behind) or the decoder reports an error, the queue is
  discarded, frames are skipped until a keyframe, and `REQUEST_KEYFRAME` is sent.

Skips are counted in `STATS` (iPad) and in the viewer's title bar (PC).
