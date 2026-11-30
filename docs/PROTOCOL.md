# Wire protocol (v1)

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
| 0x08 | `STATS`      | `u64 extension_memory_bytes, u32 dropped_messages` (sent once per second) |

`VIDEO_META` and `AUDIO_META` are what step 1 sends instead of real media.
They let us measure frame rate, audio format and capture timing before any
encoder exists. Step 2 adds `VIDEO_FRAME` (H.264) and step 3 adds `AUDIO_PCM`.

## PC → iPad

| Type | Name            | Payload |
|------|-----------------|---------|
| 0x81 | `PING`          | `u64 nonce`. The PC uses its own clock in ns as the nonce. |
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

Media messages are droppable. If more than 2 MiB is waiting to be sent, the
extension drops new media messages instead of queueing them. Latency then
stays bounded when the PC stalls. Dropped messages are counted in `STATS`.
