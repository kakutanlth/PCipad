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

**Step 1 of 4: proof of concept.** The iPad sends only *metadata* for each
frame and audio buffer (size, format, timestamps). The PC tool,
`usbmirror-probe`, measures what the real pipeline will get:

| What                 | Why it matters                                        |
|----------------------|-------------------------------------------------------|
| Video fps            | Does ReplayKit deliver 60 fps during a song?          |
| Resolution / format  | What the encoder will be fed in step 2                |
| capture -> send      | Delay inside the iPad before a frame can leave        |
| send -> PC, ping     | Delay added by the USB link                           |
| App audio format     | Is game audio captured, and in what format?           |
| Extension memory     | iPadOS kills the extension above 50 MB                |
| `--bench` throughput | How much bitrate the cable can carry                  |

Next: 2) H.264 video + Rust viewer window, 3) synced audio, 4) polish
(reconnect, stats overlay, latency measurement).

## Setup (Windows, no Mac needed)

### 1. Get the builds

Both are built by GitHub Actions on every push. Open the repository's
**Actions** tab, pick the latest run, and download from **Artifacts**:

- **iPad app** workflow -> `USBMirror-ipa` (contains `USBMirror.ipa`)
- **PC app** workflow -> `usbmirror-windows` (contains `usbmirror-probe.exe`)

Or build the PC tool yourself with [Rust](https://rustup.rs):
`cd pc` then `cargo build --release`.

### 2. Install Apple's USB service on the PC

Install **iTunes** from apple.com, or the **Apple Devices** app from the
Microsoft Store. Either one provides *Apple Mobile Device Service*, which both
the sideloading tool and `usbmirror-probe` need. Sideloadly may require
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

### 4. Run the test

1. Open **USB Mirror** on the iPad, tap the round button, choose
   **Start Broadcast**. A red indicator appears in the status bar.
   (Or: Control Center > long-press Screen Recording > USB Mirror.)
2. On the PC, in a terminal:
   ```
   usbmirror-probe.exe
   ```
   It prints a report every second. Leave it running.
3. Switch to the game on the iPad and play a song for about a minute.
4. Stop the probe with Ctrl+C, then measure throughput:
   ```
   usbmirror-probe.exe --bench 200 --seconds 10
   ```

ReplayKit only delivers frames when the screen changes, so a still screen
shows low fps. That's expected.

Example report line:

```
[  12s] video  60.0 fps 2064x2752 420f orient 6 | capture->send 2.1 ms (max 4.0) | send->PC 0.4 ms (max 0.9) | ping 0.62 ms
        app audio 47/s 48000 Hz 2ch lpcm s16 BE interleaved (1024 frames) | mic none | extension 11.2 MB, 0 dropped
```

### Troubleshooting

| Message | Fix |
|---|---|
| `cannot reach the usbmux service` | Install iTunes or Apple Devices (step 2). |
| `no iPad connected by USB` | Check the cable, unlock the iPad, tap Trust. `usbmirror-probe --list` shows what the PC sees. |
| `connection refused` | The broadcast isn't running. Start it (step 4.1). |
| App won't open after a week | Re-sign it with Sideloadly. |
| Sideloadly complains about the bundle ID | Enable its option to change the bundle ID; the app finds its extension either way. |

## Development

- PC: `cd pc && cargo test`. The tests include a fake usbmux service and fake
  iPad (`pc/tests/fake_device.rs`), so the whole PC side runs without a device.
- iPad: the Xcode project is generated from `ipad/project.yml` by
  [XcodeGen](https://github.com/yonaskolb/XcodeGen) on CI. See
  `.github/workflows/ipad.yml` for the exact build commands.

## License

MIT, see [LICENSE](LICENSE).
