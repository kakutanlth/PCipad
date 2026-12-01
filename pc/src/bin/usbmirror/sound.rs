//! Plays the game audio through WASAPI (Windows' audio API) in shared mode.
//!
//! The iPad's 44.1 kHz stereo is handed to Windows as-is; Windows converts
//! it to the device's rate. The buffer is kept small (~10 ms) because the
//! jitter buffer in [`usbmirror::audio::AudioBuffer`] already absorbs arrival
//! jitter. If the device disappears (DAC unplugged) it retries every second.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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

/// The default playback device, or the first whose name contains `wanted`
/// (case-insensitive).
unsafe fn find_device(wanted: Option<&str>) -> Result<(IMMDevice, String)> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    if let Some(wanted) = wanted {
        let wanted = wanted.to_lowercase();
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..devices.GetCount()? {
            let device = devices.Item(i)?;
            let name = device_name(&device);
            if name.to_lowercase().contains(&wanted) {
                return Ok((device, name));
            }
        }
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_INVALIDARG,
            format!("no playback device named like \"{wanted}\" (see --list-audio-devices)"),
        ));
    }
    let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
    let name = device_name(&device);
    Ok((device, name))
}

pub struct AudioOutput {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioOutput {
    pub fn start(buffer: Arc<AudioBuffer>, device: Option<String>) -> AudioOutput {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("usbmirror-audio".into())
                .spawn(move || run(buffer, device, stop))
                .expect("spawning audio thread")
        };
        AudioOutput {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(buffer: Arc<AudioBuffer>, device: Option<String>, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut last_error = String::new();
    while !stop.load(Ordering::Relaxed) {
        let rate = buffer.sample_rate();
        if rate == 0 {
            // No audio has arrived yet.
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        match unsafe { play(&buffer, rate, device.as_deref(), &stop) } {
            Ok(()) => last_error.clear(),
            Err(e) => {
                let message = format!("audio output: {e}");
                if message != last_error {
                    eprintln!("{message} (retrying every second)");
                    last_error = message;
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Plays until stopped, the sample rate changes, or the device fails.
unsafe fn play(
    buffer: &AudioBuffer,
    rate: u32,
    device: Option<&str>,
    stop: &AtomicBool,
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
        while !stop.load(Ordering::Relaxed) && buffer.sample_rate() == rate {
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
