# Handoff: USB Mirror, steps 2-4 (video, audio, polish)

You are picking up a project that is partly built. Step 1 (USB link proof of
concept) is done and verified on the user's real hardware. Read this whole file,
then `docs/PROTOCOL.md` and `README.md`, then start on step 2.

## 1. Goal

Show an iPad's screen and game audio on a Windows PC over one USB cable, with
the lowest latency we can get and no capture card. The user plays a rhythm game
(Project Sekai) on the iPad and uses the PC to stream it (Discord screen share
now, OBS to Twitch later). The iPad keeps playing its own audio, and the PC must
also receive the audio so it can be streamed.

The user plays on the iPad, so what matters is a steady 60 fps, audio/video sync
and low delay, not zero delay. Discord and Twitch add far more delay than this
pipeline will.

## 2. Decisions already made (do not reopen without a reason)

- **Capture:** a ReplayKit broadcast upload extension on the iPad. Not the
  hidden QuickTime/"Valeria" USB mode (no working Windows version, needs a
  replaced USB driver).
- **Transport:** TCP on the iPad's loopback, port 7655, reached through usbmux
  (Apple Mobile Device Service on Windows). Wire format: `docs/PROTOCOL.md`.
- **iPad side:** Swift. **PC side:** Rust (the user asked for it, for light
  weight). PC output is a standalone viewer window that Discord/OBS capture
  (window capture plus application audio capture), not an OBS plugin.
- **License:** MIT. Name "USB Mirror" is a placeholder.
- **No Mac, no paid Apple account.** The iPad app is built unsigned by GitHub
  Actions on a macOS runner and sideloaded with Sideloadly/AltStore on a free
  Apple ID (7-day re-sign, about 3 app limit, extension may count as one).

## 3. Repo and tooling

- Repo: https://github.com/kakutanlth/PCipad (public), branch `main`,
  step 1 is commit `0e5690b`.
- `pc/`: Rust crate `usbmirror` (`proto.rs`, `usbmux.rs`, bin
  `usbmirror-probe`), tests in `pc/tests/fake_device.rs` (a fake usbmux service
  plus fake iPad; extend it as the protocol grows).
- `ipad/`: Swift sources, `project.yml` (XcodeGen), `Broadcast/` extension
  (`SampleHandler`, `StreamServer`, `Wire`, `Support`) and `App/`.
- CI: `.github/workflows/ipad.yml` (unsigned `.ipa`, Xcode 26.6 runner) and
  `pc.yml` (tests plus `usbmirror-probe.exe` on windows-latest). Both passed first try.
- **The cloud container cannot compile Swift** (no toolchain; the proxy blocks
  download.swift.org). The only Swift compile is the CI run, so write Swift
  carefully, push, and read the Actions result:
  `gh api repos/kakutanlth/PCipad/actions/runs`. Rust can be built and tested in
  the container; `cargo check --target x86_64-pc-windows-gnu` checks Windows code.
- GUI, Direct3D and audio-device code cannot be exercised in the container.
  Keep that code thin, put logic in testable modules, and expect the user to
  test on their Windows PC (installed at `D:\CastIpadPC`) and iPad.
- Pushing needs GitHub access attached to the session (`add_repo` with push access).
  The user must approve it.

## 4. What step 1 measured on the real hardware

Device: iPad13,10 (iPad Pro 12.9-inch, 5th gen, M1), iPadOS 26.5, USB-C.
A 325 s run, then a 10 s bulk test. The probe works through a USB hub too, as
long as the hub's cable goes to the PC and the iPad is on a data port. The hub's
PD port is power-only.

| Item | Result |
|---|---|
| Video from ReplayKit | 1920x1440 (4:3), `420f` (NV12 full range), 59.0 fps average, 0 dropped. ReplayKit downscales the 2732x2048 screen. |
| Frame rate dips | 10 of 325 s below 55 fps (lowest 11 fps). Probably static screens (ReplayKit only sends a frame when the screen changes). Not yet confirmed that none were mid-song. |
| Orientation | Every frame had orientation 3 (180 degrees). It is a per-frame attachment and will change if the iPad is flipped. The pixel buffer is not rotated. |
| App audio | `lpcm`, 44100 Hz, 2 ch, signed 16-bit **big-endian**, interleaved, 1024 frames per buffer, 43 buffers/s, continuous for 325 s. No mic (the picker's mic button is off). |
| USB link, idle | 0.5-0.7 ms from send to PC, ping about 0.8 ms. |
| USB bulk throughput | 200 MB in 5.5 s = **304 Mbit/s** (looks USB 2.0 class). |
| Link when saturated | During the bulk test, ping rose to 56-65 ms and frames arrived 30-42 ms late. Frames were not dropped, but queueing delay appeared. Keep video bitrate well below capacity. |
| Extension memory | 4.5-4.8 MB baseline, jumps to 8.6 MB a few times (about +4 MB, roughly one raw frame, 1920x1440x1.5 = 4.1 MB). **Limit is 50 MB.** |

### Measurement caveats

- **Capture-to-send delay from the probe is unreliable.** It mostly showed `--`
  because ReplayKit's frame timestamps are usually ahead of the iPad's clock at
  send time, and the probe discards those. The figures it printed (0.4-9 ms)
  come from a few frames. Do not rely on them. Measure encode time directly on
  the iPad, and measure the whole path with a camera test (see step 4).
- **An unexplained spike:** at 196 s one second showed frames up to 260 ms late
  and ping up to 136 ms, with no dropped frames and no bulk traffic. It may be a
  PC-side stall (the probe prints while holding a lock) or a USB hiccup. Log
  arrival gaps in the real viewer so this can be told apart.
- **The probe never looked at pixels or sound.** If Project Sekai blocks capture,
  frames would be black and audio silent, and the probe would look identical.
  The first real-video milestone must put the actual picture on screen. If the
  user has not yet confirmed that iPadOS Screen Recording captures the game with
  audio, ask.

## 5. Step 2: video

### iPad (Swift, in the broadcast extension)

- Hardware-encode with VideoToolbox, real-time and low-latency: no B-frames
  (frame reordering off), expected frame rate 60, real-time on, as small a
  frame-delay count as the encoder allows, and try the low-latency rate control
  encoder specification. Compare H.264 and HEVC (M1 encodes both in hardware).
  Start at H.264 High.
- Bitrate: start around 25-40 Mbit/s with a data-rate cap. The link carries
  about 300 Mbit/s, but saturation causes the delay seen above.
- Resolution: ReplayKit hands over 1920x1440. As far as I know, H.264 at
  1920x1440 and 60 fps needs level 5.1 (above 4.2). If Project Sekai is
  letterboxed (black bars on the 4:3 screen), cropping to the 16:9 game area
  gives 1920x1080 at level 4.2, which is safer for GPU decoders. Ask the user.
- Send encoder configuration (SPS/PPS, or VPS/SPS/PPS for HEVC) and a codec
  tag in a new message, and resend it with every keyframe.
- Keyframes: one at start, one every 1-2 s, and one on demand (new PC to iPad
  message, since the PC will need a fresh keyframe after any gap).
- **Memory:** the encoder has to fit in the 50 MB limit with ReplayKit's frames.
  Cap frames in flight (try 3) and report the footprint in `STATS`. Run a long
  session before declaring it safe. This is the biggest technical risk.
- **Backpressure:** the extension currently drops "droppable" messages when more
  than 2 MiB is queued. That is wrong for H.264, because dropping a P-frame
  corrupts everything until the next keyframe. When a frame is dropped, discard
  all frames until the next keyframe and force one.
- Send each frame's orientation (`VIDEO_META` already has it). ReplayKit only
  emits frames when the screen changes, so a gap is not a stall; the viewer must
  hold the last frame.
- Timestamps: use our own send-time timestamp. ReplayKit's presentation
  timestamps are mostly in the future relative to the iPad's host clock.
- Add new message types (for example `VIDEO_CONFIG`, `VIDEO_FRAME`,
  `REQUEST_KEYFRAME`). Unknown types are already ignored by both sides, so older
  peers keep working. Update `docs/PROTOCOL.md` and the Swift/Rust layout tests.

### PC (Rust)

- A viewer window: receive over usbmux, hardware-decode (Media Foundation or
  FFmpeg with D3D11VA; pick the lighter one), present with Direct3D 11/DXGI.
  Apply the per-frame orientation.
- **Latest frame wins.** No jitter buffer. If frames pile up, show the newest and
  discard the rest, then ask for a keyframe if decoding needs one.
- Keep the PC clock sync from step 1 (PING/PONG every 200 ms, lowest-RTT sample).
- The window must be capturable by Discord and OBS. Prefer a plain top-level
  window and test window capture.
- Reconnect automatically when the iPad stops and restarts the broadcast.
- Do not print to the console while holding locks in the receive path.
- Ask the user which GPU the PC has before choosing a decoder path.

### Done when

The user sees their game on the PC in real time at about 60 fps, and the iPad
extension stays well under 50 MB over a full song set.

## 6. Step 3: audio

- Send the game audio as raw PCM (about 1.4 Mbit/s). A compressed codec adds delay.
- It arrives as 16-bit big-endian stereo at 44.1 kHz in 23 ms buffers (that is a
  floor on audio latency). The PC must byte-swap, convert 44.1 kHz to the output
  device's rate, and **compensate for clock drift** between the iPad and the PC
  sound device over long sessions (adaptive resampling or a small elastic buffer).
- Play through WASAPI with a **selectable output device**. The user may route it
  to a USB DAC and IEMs, or to a device they don't listen to so Discord/OBS can
  capture it without an audible echo.
- Sync: audio and video presentation timestamps share the iPad's host clock, but
  video timestamps are unreliable (see caveats). Provide a manual audio offset
  setting and measure real A/V offset by ear or camera.
- The iPad keeps playing audio through its own speakers while broadcasting.
  Verify that on the device.
- Background: the user also asked about hearing the game on IEMs through a DAC.
  The iPad has one USB-C port, so a DAC cannot be plugged into it while the
  cable goes to the PC. Hearing the game then means playing the streamed audio on
  the PC, which adds delay; the game's own timing-offset setting may compensate if
  the delay is steady. The capture-card route avoids this and was considered as
  a fallback.

## 7. Step 4: polish

- Auto-reconnect, a statistics overlay (fps, bitrate, dropped, link delay,
  extension memory), and clean shutdown.
- A latency measurement the user can repeat: show a running millisecond timer on
  the iPad, film iPad and PC side by side with a phone in 240 fps slow motion, and
  compare. Report glass-to-glass delay.
- Update the README with the full setup and troubleshooting.

## 8. Open questions to put to the user early

1. Which GPU does the PC have (decoder choice, H.264 level)?
2. Is Project Sekai letterboxed on the iPad (black bars)?
3. Did any frame-rate dips happen during a song (not just menus and loading)?
4. Does iPadOS Screen Recording capture the game picture and audio (black frames
   or silence would end the software route)?
5. Preference between lowest delay and picture quality, and the target bitrate.

## 9. Working with this user

- They are comfortable with commands but new to this stack. Explain results in
  plain language, put commands in their own code blocks, and say clearly what is
  verified and what is only assumed.
- They test on their own Windows PC and iPad, not on a Mac. Never ask them to
  use Xcode.
- Everything runs in an ephemeral cloud container; commit and push work, since
  the container is deleted when the session ends.
