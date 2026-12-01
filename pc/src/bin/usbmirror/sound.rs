//! Plays the game audio through WASAPI (Windows' audio API) in shared mode.
//!
//! The iPad's 44.1 kHz stereo is handed to Windows as-is; Windows converts
//! it to the device's rate. The buffer is kept small (~10 ms) because the
//! jitter buffer in [`usbmirror::audio::AudioBuffer`] already absorbs arrival
//! jitter. If the device disappears (DAC unplugged) it retries every second.
//! The device can be changed while playing (right-click menu).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::Result;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use usbmirror::audio::AudioBuffer;

use crate::settings::pick_device;

/// IEEE float samples (WAVE_FORMAT_IEEE_FLOAT).
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// Requested WASAPI buffer, in 100 ns units (10 ms).
const BUFFER_HNS: i64 = 100_000;

/// Friendly names of the active playback devices.
pub fn list_devices() -> Result<Vec<String>> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut names = Vec::new();
        for i in 0..devices.GetCount()? {
            names.push(device_name(&devices.Item(i)?));
        }
        Ok(names)
    }
}

unsafe fn device_name(device: &IMMDevice) -> String {
    device
        .OpenPropertyStore(STGM_READ)
        .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
        .map(|value| value.to_string())
        .unwrap_or_else(|_| "(unknown device)".into())
}

/// The default playback device, or the one `wanted` names (see
/// [`pick_device`]).
unsafe fn find_device(wanted: Option<&str>) -> Result<(IMMDevice, String)> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    if let Some(wanted) = wanted {
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut found = Vec::new();
        for i in 0..devices.GetCount()? {
            let device = devices.Item(i)?;
            found.push((device_name(&device), device));
        }
        let names: Vec<String> = found.iter().map(|(name, _)| name.clone()).collect();
        if let Some(i) = pick_device(&names, wanted) {
            let (name, device) = found.swap_remove(i);
            return Ok((device, name));
        }
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_INVALIDARG,
            format!("playback device \"{wanted}\" not found (unplugged?). Right-click the picture to pick another"),
        ));
    }
    let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
    let name = device_name(&device);
    Ok((device, name))
}

pub struct AudioOutput {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

struct Shared {
    stop: AtomicBool,
    /// The chosen device; `None` follows the Windows default.
    device: Mutex<Option<String>>,
    /// Bumped on every device change so the playing stream lets go.
    generation: AtomicU64,
}

impl Shared {
    fn changed_since(&self, generation: u64) -> bool {
        self.stop.load(Ordering::Relaxed) || self.generation.load(Ordering::Relaxed) != generation
    }
}

impl AudioOutput {
    pub fn start(buffer: Arc<AudioBuffer>, device: Option<String>) -> AudioOutput {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            device: Mutex::new(device),
            generation: AtomicU64::new(0),
        });
        let thread = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("usbmirror-audio".into())
                .spawn(move || run(buffer, shared))
                .expect("spawning audio thread")
        };
        AudioOutput {
            shared,
            thread: Some(thread),
        }
    }

    /// Moves playback to another device (`None` = the Windows default).
    /// Returns at once; the audio thread switches within ~200 ms.
    pub fn set_device(&self, device: Option<String>) {
        *self.shared.device.lock().unwrap() = device;
        self.shared.generation.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(buffer: Arc<AudioBuffer>, shared: Arc<Shared>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut last_error = String::new();
    while !shared.stop.load(Ordering::Relaxed) {
        let rate = buffer.sample_rate();
        if rate == 0 {
            // No audio has arrived yet.
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        let generation = shared.generation.load(Ordering::Relaxed);
        let device = shared.device.lock().unwrap().clone();
        match unsafe { play(&buffer, rate, device.as_deref(), &shared, generation) } {
            Ok(()) => last_error.clear(),
            Err(e) => {
                let message = format!("audio output: {e}");
                if message != last_error {
                    eprintln!("{message} (retrying every second)");
                    last_error = message;
                }
                // Wait a second, but react at once to a new device choice.
                for _ in 0..20 {
                    if shared.changed_since(generation) {
                        last_error.clear();
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
}

/// Plays until stopped, the sample rate changes, or the device fails.
unsafe fn play(
    buffer: &AudioBuffer,
    rate: u32,
    device: Option<&str>,
    shared: &Shared,
    generation: u64,
) -> Result<()> {
    let (device, name) = find_device(device)?;
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: 2,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        BUFFER_HNS,
        0,
        &format,
        None,
    )?;
    let event = CreateEventW(None, false, false, None)?;
    let result = (|| -> Result<()> {
        client.SetEventHandle(event)?;
        let size = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;
        let stream_latency_ms = client.GetStreamLatency().unwrap_or(0) as f64 / 1e4;
        let mut scratch = vec![0f32; size as usize * 2];
        println!(
            "audio: playing on \"{name}\" ({rate} Hz, {:.0} ms device buffer)",
            size as f64 / rate as f64 * 1e3
        );
        // Audio that piled up while there was no output would only add delay.
        buffer.output_restarted();
        client.Start()?;
        while !shared.changed_since(generation) && buffer.sample_rate() == rate {
            WaitForSingleObject(event, 200);
            let padding = client.GetCurrentPadding()?;
            let free = size.saturating_sub(padding);
            if free == 0 {
                continue;
            }
            let samples = &mut scratch[..free as usize * 2];
            buffer.pull(samples);
            let dest = render.GetBuffer(free)? as *mut f32;
            std::ptr::copy_nonoverlapping(samples.as_ptr(), dest, samples.len());
            render.ReleaseBuffer(free, 0)?;
            // Everything now queued in the device, plus its own latency.
            buffer.set_device_latency_ms(size as f64 / rate as f64 * 1e3 + stream_latency_ms);
        }
        let _ = client.Stop();
        Ok(())
    })();
    let _ = CloseHandle(event);
    result
}
