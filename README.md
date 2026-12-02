# USB Mirror

Stream an iPad's screen and game audio to a Windows PC over a USB cable,
with no capture card, so you can play on the iPad and stream from the PC
(Discord, OBS, Twitch).

```
iPad: game -> ReplayKit broadcast extension (Swift) -> TCP on the iPad's loopback
        |
        +-- USB cable -- Apple Mobile Device Service (usbmux) on the PC
                                   |
PC:   usbmirror (Rust) <-----------+   -> window + audio -> Discord / OBS
```

- **iPad side** (`ipad/`): a small app with a ReplayKit *broadcast upload
  extension*. iPadOS hands the extension every screen frame and the game's
  audio, and keeps playing the audio on the iPad as normal.
- **PC side** (`pc/`): Rust. It reaches the extension through Apple's USB
  service, which tunnels TCP over the cable.
- **Protocol**: [`docs/PROTOCOL.md`](docs/PROTOCOL.md).

## Status

**Step 3 of 4: game audio.** The iPad sends the game's audio uncompressed
alongside the H.264 video (about 30 Mbit/s, 60 fps). The Windows viewer
`usbmirror.exe` decodes the video on the GPU, plays the audio, and by default
delays the video slightly so picture and sound line up for your stream.

- Step 1 (done): USB link measured on an M1 iPad Pro: 60 fps at 1920x1440,
  ~0.6 ms over the cable, 304 Mbit/s throughput.
- Step 2 (done): video. Measured: 60 fps, ~12.8 ms from the iPad getting a
  frame to the PC showing it (10 ms of that is the iPad's encoder).
- Next: 4) polish (latency test, setup guide).

`usbmirror-probe.exe` is still there for diagnosing the link.

## Setup (Windows, no Mac needed)

### 1. Get the builds

Both are built by GitHub Actions on every push. Open the repository's
**Actions** tab, pick the latest run, and download from **Artifacts**:

- **iPad app** workflow -> `USBMirror-ipa` (contains `USBMirror.ipa`)
- **PC app** workflow -> `usbmirror-windows` (contains `usbmirror.exe`, the
  viewer, and `usbmirror-probe.exe`, the link tester)

Or build the PC tool yourself with [Rust](https://rustup.rs):
`cd pc` then `cargo build --release`.

### 2. Install Apple's USB service on the PC

Install **iTunes** from apple.com, or the **Apple Devices** app from the
Microsoft Store. Either one provides *Apple Mobile Device Service*, which both
the sideloading tool and the PC programs need. Sideloadly may require
the apple.com (non-Microsoft Store) versions of iTunes and iCloud; follow its
own requirements.

Plug the iPad in, unlock it, and tap **Trust**.

### 3. Install the app on the iPad (free Apple ID)

Use [Sideloadly](https://sideloadly.io) (or AltStore):

1. Drag `USBMirror.ipa` into Sideloadly, enter your Apple ID, click Start.
   A secondary Apple ID works fine if you'd rather not use your main one.
2. On the iPad, turn on **Settings > Privacy & Security > Developer Mode**
   (the option appears after the first sideload) and restart.
3. **Settings > General > VPN & Device Management** -> tap your Apple ID ->
   **Trust**.

Limits of a free Apple ID: the app stops opening after **7 days** and must be
re-signed (repeat step 1; AltStore can do this automatically). Only 3
sideloaded apps can be active at once, and the broadcast extension may count
as one of them.

### 4. Watch the iPad on the PC

1. Open **USB Mirror** on the iPad, tap the round button, choose
   **Start Broadcast**. A red indicator appears in the status bar.
   (Or: Control Center > long-press Screen Recording > USB Mirror.)
2. On the PC, run `usbmirror.exe`. The window shows the iPad's screen. The
   order doesn't matter: the viewer waits for the broadcast, and reconnects
   when you stop and restart it.
3. Switch to the game on the iPad.

**Right-click the picture** for the settings menu: audio output device, audio
buffer, volume, mute, sync, tearing, rotation, color range and fullscreen. The
audio device, buffer and volume are remembered in `usbmirror-settings.txt` next to
`usbmirror.exe`. The menu doesn't appear in a Discord or OBS window capture,
but the picture pauses while it's open.

| Key | Action |
|---|---|
| F11 or double-click | Fullscreen on/off (Esc leaves) |
| Right-click | Settings menu |
| Up / Down or mouse wheel | Volume +/- 5% (right-click > Volume opens a slider) |
| M | Mute the PC's copy of the audio on/off (the stream gets silence too) |
| S | Automatic audio/video sync on/off (on by default) |
| `,` and `.` | Video delay -/+ 5 ms (turns automatic sync off) |
| `[` and `]` | Audio buffer -/+ 5 ms (smaller = less delay, more risk of dropouts) |
| V | Tearing on/off (frames shown up to one refresh sooner, but with tear lines) |
| R | Rotate 90° (if the picture is sideways or upside down) |
| C | Switch color range (if blacks look grey or washed out, or dark areas are crushed) |

The title bar shows live numbers once a second (the console window shows the
same line, so you can copy it):

Example (the video numbers are from a real session; the audio numbers are
illustrative until measured):

```
USB Mirror - 60 fps | 29.4 Mbit/s | video 12.8 ms (encode 10.1, max 15) | audio 75 ms (buffer 40) | video delay 62 ms (auto) | dropped iPad 0 PC 0 | ext 6 MB | GPU
```

| Field | Meaning |
|---|---|
| video | From the iPad receiving a frame to the PC showing it, not counting the sync delay. Not counted: ReplayKit's own delay before that, and the monitor |
| encode | Time in the iPad's hardware encoder (part of "video") |
| audio | Estimated delay from the iPad producing a sound to it leaving the PC's sound card (includes the buffer) |
| video delay | How long the video is held back to match the audio. With auto sync it follows "audio" minus "video" |
| dropouts | Times the audio ran dry (raise the buffer with `]` if this keeps growing) |
| late frames | Frames that arrived far later than usual (a hiccup on the iPad or USB side) |
| dropped | Frames thrown away to keep the delay low (should be 0 or close) |
| ext | Memory of the iPad's broadcast extension (iPadOS kills it above 50 MB) |
| GPU / CPU | Where the video is decoded (`--software` forces CPU) |

### Audio

The iPad keeps playing the game sound itself. The viewer also plays a copy on
the PC, by default on Windows' default playback device.

- Pick the device in the right-click menu > **Audio output**. It switches
  straight away and is remembered. If that device is unplugged, the viewer
  waits for it to come back (pick another, or "Windows default", meanwhile).
- **Volume:** right-click > Volume opens a slider (Esc or × closes it), or
  use Up/Down or the mouse wheel over the picture. It changes the viewer's
  own sound, so a Discord or OBS capture of the viewer gets the same level.
- `usbmirror.exe --list-audio-devices` lists playback devices.
  `--audio-device "Name"` (part of the name is enough) and `--audio-buffer MS`
  override the saved choice every time the viewer starts, so leave them out
  of shortcuts if you use the menu.
- **For streaming without hearing an echo:** send the viewer's audio to a
  device you don't listen to (for example a virtual cable, or a monitor's
  HDMI output with nothing connected). Discord's "share window with sound" and
  OBS's Application Audio Capture take the audio from the viewer itself,
  whichever device it plays on.
- **Listening on the PC (DAC + IEMs):** possible, but this copy is about
  60-80 ms behind the iPad's own sound, which matters for a rhythm game. If
  you try it, lower the buffer (right-click > Audio buffer) and set the
  game's audio timing offset to compensate.
- `--no-audio` turns the PC's copy off completely.

**Streaming:** in Discord, share the "USB Mirror" window with sound. In OBS,
add a Window Capture of it and an Application Audio Capture of `usbmirror.exe`.
Picture and sound are already lined up by the viewer (auto sync), so no extra
offset is needed in OBS.

### Testing the link

`usbmirror-probe.exe` prints the link numbers once a second (fps, delay,
bitrate, encoder, extension memory) without showing video, and
`usbmirror-probe.exe --bench 200 --seconds 10` measures USB throughput.
Close the viewer first: only one program can be connected at a time.

### Troubleshooting

| Message | Fix |
|---|---|
| Title says the USB service isn't running | Install iTunes or Apple Devices (step 2). |
| Title says "Start the broadcast" | The iPad is found but not broadcasting. Start it (step 4.1). |
| Picture sideways or upside down | Press R. |
| Colors look washed out or too dark | Press C. |
| Tear lines in the picture | Tearing is off by default; if you see them, check the title bar doesn't say "tearing" (V toggles it). |
| No sound on the PC | Check the console for `audio:` lines; pick another device with right-click > Audio output. |
| Crackling or gaps in the sound | Raise the audio buffer (right-click > Audio buffer, the title shows dropouts). |
| Menu choices are forgotten | The shortcut still has `--audio-device` / `--audio-buffer`, which win at every start. Remove them. |
| `cannot reach the usbmux service` | Install iTunes or Apple Devices (step 2). |
| `no iPad connected by USB` | Check the cable, unlock the iPad, tap Trust. `usbmirror-probe --list` shows what the PC sees. |
| `connection refused` (probe) | The broadcast isn't running. Start it (step 4.1). |
| App won't open after a week | Re-sign it with Sideloadly. |
| Sideloadly complains about the bundle ID | Enable its option to change the bundle ID; the app finds its extension either way. |

## Development

- PC: `cd pc && cargo test`. The tests include a fake usbmux service and fake
  iPad (`pc/tests/fake_device.rs`), so the connection, reconnect and
  frame-dropping logic runs without a device. The viewer's Windows-only parts
  (`pc/src/bin/usbmirror/`: window, Media Foundation decoder, D3D11 presenter)
  can be type-checked elsewhere with `cargo check --target x86_64-pc-windows-gnu`.
- iPad: the Xcode project is generated from `ipad/project.yml` by
  [XcodeGen](https://github.com/yonaskolb/XcodeGen) on CI. See
  `.github/workflows/ipad.yml` for the exact build commands.

## License

MIT, see [LICENSE](LICENSE).
