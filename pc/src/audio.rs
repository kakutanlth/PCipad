//! Platform-independent audio handling for the viewer.
//!
//! - [`to_stereo_f32`] turns ReplayKit's buffers (16-bit big-endian stereo
//!   on the iPads measured so far, but any linear PCM layout is handled)
//!   into interleaved stereo `f32`.
//! - [`AudioBuffer`] sits between the network and the sound card. It holds a
//!   small, adjustable amount of audio to absorb arrival jitter (ReplayKit
//!   delivers ~23 ms chunks), and it plays very slightly faster or slower
//!   (at most ±0.5%) to follow the difference between the iPad's and the
//!   PC's audio clocks, so long sessions neither run dry nor build up delay.
//!   The in-between samples come from a 48-tap windowed-sinc interpolator,
//!   which keeps the treble intact (linear interpolation would dull it).

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use crate::proto::AudioPcm;

/// Core Audio `kAudioFormatFlagIsFloat`.
pub const FLAG_FLOAT: u32 = 1;
/// Core Audio `kAudioFormatFlagIsBigEndian`.
pub const FLAG_BIG_ENDIAN: u32 = 2;
/// Core Audio `kAudioFormatFlagIsNonInterleaved`.
pub const FLAG_NON_INTERLEAVED: u32 = 32;

/// Converts one buffer to interleaved stereo `f32` in -1..1. Mono is copied
/// to both sides; extra channels are ignored.
pub fn to_stereo_f32(pcm: &AudioPcm) -> Result<Vec<f32>, String> {
    let channels = pcm.channels as usize;
    let frames = pcm.frames as usize;
    let float = pcm.format_flags & FLAG_FLOAT != 0;
    let big = pcm.format_flags & FLAG_BIG_ENDIAN != 0;
    let planar = pcm.format_flags & FLAG_NON_INTERLEAVED != 0;
    let bytes = match (pcm.bits_per_channel, float) {
        (16, false) => 2,
        (32, _) => 4,
        (bits, f) => {
            return Err(format!(
                "unsupported audio format: {bits}-bit {}",
                if f { "float" } else { "integer" }
            ))
        }
    };
    if channels == 0 {
        return Err("audio buffer with 0 channels".into());
    }
    if pcm.data.len() < frames * channels * bytes {
        return Err(format!(
            "audio buffer too short: {} bytes for {frames} frames",
            pcm.data.len()
        ));
    }
    let sample = |frame: usize, ch: usize| -> f32 {
        let index = if planar {
            ch * frames + frame
        } else {
            frame * channels + ch
        };
        let at = &pcm.data[index * bytes..index * bytes + bytes];
        match (bytes, float) {
            (2, _) => {
                let raw = [at[0], at[1]];
                let v = if big {
                    i16::from_be_bytes(raw)
                } else {
                    i16::from_le_bytes(raw)
                };
                v as f32 / 32768.0
            }
            (_, true) => {
                let raw = [at[0], at[1], at[2], at[3]];
                if big {
                    f32::from_be_bytes(raw)
                } else {
                    f32::from_le_bytes(raw)
                }
            }
            (_, false) => {
                let raw = [at[0], at[1], at[2], at[3]];
                let v = if big {
                    i32::from_be_bytes(raw)
                } else {
                    i32::from_le_bytes(raw)
                };
                v as f32 / 2_147_483_648.0
            }
        }
    };
    let right = if channels >= 2 { 1 } else { 0 };
    let mut out = Vec::with_capacity(frames * 2);
    for frame in 0..frames {
        out.push(sample(frame, 0));
        out.push(sample(frame, right));
    }
    Ok(out)
}

/// Snapshot for the title bar.
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioStats {
    pub sample_rate: u32,
    /// Smoothed amount of audio waiting to be played.
    pub buffered_ms: f64,
    pub target_ms: f64,
    /// Current playback speed (1.0 = nominal).
    pub speed: f64,
    pub underruns: u64,
    /// Times a backlog was cut back to the target (after a stall).
    pub trimmed: u64,
    pub packets: u64,
    /// Estimated delay from the iPad producing a sound to it leaving the
    /// PC's sound card. `None` until audio has played.
    pub latency_ms: Option<f64>,
    pub muted: bool,
    /// Volume in percent (0-100).
    pub volume: f64,
}

/// Loudness feels roughly logarithmic, so the volume percentage is mapped
/// to a gain by a cubic curve (50% = -18 dB), like many audio mixers.
pub fn volume_gain(percent: f64) -> f32 {
    let v = (percent / 100.0).clamp(0.0, 1.0);
    (v * v * v) as f32
}

struct State {
    /// Interleaved stereo.
    samples: VecDeque<f32>,
    rate: u32,
    target_ms: f64,
    primed: bool,
    /// Fractional read position (frames) into `samples`.
    pos: f64,
    level_avg: f64,
    speed: f64,
    underruns: u64,
    trimmed: u64,
    packets: u64,
    capture_to_pc_ms: Option<f64>,
    packet_ms: f64,
    device_latency_ms: f64,
    muted: bool,
    volume: f64,
    /// Gain applied at the end of the last pull; ramps toward the volume's
    /// gain over one pull so moving the slider doesn't click.
    gain: f32,
}

pub struct AudioBuffer {
    state: Mutex<State>,
}

/// Backlog beyond the target that triggers an immediate cut (after a stall
/// the iPad's queued audio arrives in a burst).
const TRIM_EXCESS_MS: f64 = 150.0;
/// Speed correction per second of buffer error, and its limit.
const GAIN: f64 = 0.2;
const MAX_SPEED_CHANGE: f64 = 0.005;

/// Interpolation kernel: frames used on each side of the read position.
const HALF_TAPS: usize = 24;
const TAPS: usize = HALF_TAPS * 2;
/// Fractional positions the kernel is precomputed for.
const PHASES: usize = 512;
/// Cutoff as a fraction of Nyquist (19.8 kHz at 44.1 kHz).
const CUTOFF: f64 = 0.9;
const KAISER_BETA: f64 = 8.0;

/// Zeroth-order modified Bessel function, for the Kaiser window.
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x / 2.0;
    for k in 1..50 {
        term *= (half / k as f64) * (half / k as f64);
        sum += term;
        if term < 1e-12 * sum {
            break;
        }
    }
    sum
}

/// `PHASES + 1` rows of `TAPS` coefficients. Row `p` interpolates at
/// fraction `p / PHASES` past frame `idx`, using frames
/// `idx - (HALF_TAPS - 1) ..= idx + HALF_TAPS`. Each row sums to 1.
fn kernel() -> &'static [f32] {
    static KERNEL: OnceLock<Vec<f32>> = OnceLock::new();
    KERNEL.get_or_init(|| {
        let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
        let i0_beta = bessel_i0(KAISER_BETA);
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row: Vec<f64> = (0..TAPS)
                .map(|k| {
                    let x = k as f64 - (HALF_TAPS - 1) as f64 - frac;
                    let sinc = if x == 0.0 {
                        1.0
                    } else {
                        let a = std::f64::consts::PI * CUTOFF * x;
                        a.sin() / a
                    };
                    let t = x / HALF_TAPS as f64;
                    let window = if t.abs() >= 1.0 {
                        0.0
                    } else {
                        bessel_i0(KAISER_BETA * (1.0 - t * t).sqrt()) / i0_beta
                    };
                    sinc * window
                })
                .collect();
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|v| (v / sum) as f32));
        }
        table
    })
}

/// Interpolates channel `ch` of interleaved stereo at `idx + frac`.
/// Needs `idx >= HALF_TAPS - 1` and `idx + HALF_TAPS` frames available.
fn interpolate(samples: &VecDeque<f32>, idx: usize, frac: f64, ch: usize) -> f32 {
    let phase = (frac * PHASES as f64).round() as usize;
    let coeffs = &kernel()[phase * TAPS..(phase + 1) * TAPS];
    let first = idx + 1 - HALF_TAPS;
    coeffs
        .iter()
        .enumerate()
        .map(|(k, c)| c * samples[(first + k) * 2 + ch])
        .sum()
}

impl AudioBuffer {
    pub fn new(target_ms: f64) -> Self {
        AudioBuffer {
            state: Mutex::new(State {
                samples: VecDeque::new(),
                rate: 0,
                target_ms: target_ms.clamp(5.0, 1000.0),
                primed: false,
                pos: 0.0,
                level_avg: 0.0,
                speed: 1.0,
                underruns: 0,
                trimmed: 0,
                packets: 0,
                capture_to_pc_ms: None,
                packet_ms: 0.0,
                device_latency_ms: 0.0,
                muted: false,
                volume: 100.0,
                gain: 1.0,
            }),
        }
    }

    /// Adds audio at `rate` Hz (interleaved stereo). `capture_to_pc_ms` is how
    /// long the buffer took from the iPad's capture to the PC.
    pub fn push(&self, rate: u32, stereo: &[f32], capture_to_pc_ms: Option<f64>) {
        if rate == 0 {
            return;
        }
        let mut s = self.state.lock().unwrap();
        if s.rate != rate {
            s.samples.clear();
            s.rate = rate;
            s.primed = false;
            s.pos = 0.0;
        }
        s.samples.extend(stereo);
        s.packets += 1;
        s.packet_ms = stereo.len() as f64 / 2.0 / rate as f64 * 1e3;
        if let Some(ms) = capture_to_pc_ms {
            s.capture_to_pc_ms = Some(match s.capture_to_pc_ms {
                Some(avg) => avg + (ms - avg) * 0.05,
                None => ms,
            });
        }
        let frames = s.samples.len() / 2;
        let target = s.target_frames();
        let limit = target + (TRIM_EXCESS_MS * rate as f64 / 1e3) as usize;
        if frames > limit {
            let drop = (frames - target) * 2;
            s.samples.drain(..drop);
            s.pos = (HALF_TAPS - 1) as f64;
            s.level_avg = target as f64;
            s.trimmed += 1;
        }
    }

    /// Fills `out` (interleaved stereo at [`Self::sample_rate`]) with the next
    /// audio, or silence while (re)filling to the target.
    pub fn pull(&self, out: &mut [f32]) {
        let mut s = self.state.lock().unwrap();
        out.fill(0.0);
        let n = out.len() / 2;
        if s.rate == 0 || n == 0 {
            return;
        }
        let rate = s.rate as f64;
        let available = s.samples.len() / 2;
        let target = s.target_frames() as f64;
        if !s.primed {
            if (available as f64) < target {
                return;
            }
            s.primed = true;
            s.level_avg = available as f64;
            // The first frames serve as the interpolator's history.
            s.pos = (HALF_TAPS - 1) as f64;
        }

        // Follow the buffer level with a ~1 s average, then nudge the speed.
        let alpha = (n as f64 / rate).min(1.0);
        s.level_avg += (available as f64 - s.level_avg) * alpha;
        let error_s = (s.level_avg - target) / rate;
        s.speed = 1.0 + (error_s * GAIN).clamp(-MAX_SPEED_CHANGE, MAX_SPEED_CHANGE);

        let mut pos = s.pos;
        let speed = s.speed;
        let muted = s.muted;
        let mut written = 0;
        for i in 0..n {
            let idx = pos as usize;
            if idx + HALF_TAPS >= available {
                break;
            }
            if !muted {
                let frac = pos - idx as f64;
                for ch in 0..2 {
                    out[i * 2 + ch] = interpolate(&s.samples, idx, frac, ch);
                }
            }
            pos += speed;
            written += 1;
        }
        // Keep HALF_TAPS - 1 frames of history behind the read position.
        // Volume, ramped across this pull from the previous gain.
        let (from, to) = (s.gain, volume_gain(s.volume));
        if from != 1.0 || to != 1.0 {
            let step = (to - from) / n as f32;
            for (i, frame) in out.chunks_exact_mut(2).enumerate() {
                let g = from + step * (i + 1) as f32;
                frame[0] *= g;
                frame[1] *= g;
            }
        }
        s.gain = to;
        let consumed = (pos as usize).saturating_sub(HALF_TAPS - 1).min(available);
        s.samples.drain(..consumed * 2);
        s.pos = pos - consumed as f64;
        if written < n {
            // Ran dry: stay silent until the buffer is back at the target.
            s.underruns += 1;
            s.primed = false;
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.state.lock().unwrap().rate
    }

    pub fn target_ms(&self) -> f64 {
        self.state.lock().unwrap().target_ms
    }

    pub fn set_target_ms(&self, ms: f64) {
        self.state.lock().unwrap().target_ms = ms.clamp(5.0, 1000.0);
    }

    /// The sound card's own delay (its buffer plus stream latency).
    pub fn set_device_latency_ms(&self, ms: f64) {
        self.state.lock().unwrap().device_latency_ms = ms;
    }

    pub fn set_muted(&self, muted: bool) {
        self.state.lock().unwrap().muted = muted;
    }

    pub fn muted(&self) -> bool {
        self.state.lock().unwrap().muted
    }

    /// Sets the volume in percent (0-100).
    pub fn set_volume(&self, percent: f64) {
        self.state.lock().unwrap().volume = percent.clamp(0.0, 100.0);
    }

    pub fn volume(&self) -> f64 {
        self.state.lock().unwrap().volume
    }

    /// The sound card (re)started, e.g. after switching device: audio that
    /// piled up meanwhile would only add delay, so cut back to the target.
    pub fn output_restarted(&self) {
        let mut s = self.state.lock().unwrap();
        let target = s.target_frames() + HALF_TAPS;
        let frames = s.samples.len() / 2;
        if frames > target {
            s.samples.drain(..(frames - target) * 2);
            s.pos = (HALF_TAPS - 1) as f64;
            s.level_avg = target as f64;
            s.trimmed += 1;
        }
    }

    /// Drops everything buffered (new connection).
    pub fn clear(&self) {
        let mut s = self.state.lock().unwrap();
        s.samples.clear();
        s.primed = false;
        s.pos = 0.0;
        s.capture_to_pc_ms = None;
    }

    pub fn stats(&self) -> AudioStats {
        let s = self.state.lock().unwrap();
        let rate = s.rate.max(1) as f64;
        let buffered_ms = s.level_avg / rate * 1e3;
        let latency_ms = match (s.primed, s.capture_to_pc_ms) {
            // A buffer's first sample is one packet older than its arrival.
            (true, Some(c2p)) => Some(c2p + s.packet_ms + buffered_ms + s.device_latency_ms),
            _ => None,
        };
        AudioStats {
            sample_rate: s.rate,
            buffered_ms,
            target_ms: s.target_ms,
            speed: s.speed,
            underruns: s.underruns,
            trimmed: s.trimmed,
            packets: s.packets,
            latency_ms,
            muted: s.muted,
            volume: s.volume,
        }
    }
}

impl State {
    fn target_frames(&self) -> usize {
        (self.target_ms * self.rate as f64 / 1e3) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::AudioSource;

    fn pcm(flags: u32, bits: u8, channels: u8, frames: u32, data: Vec<u8>) -> AudioPcm {
        AudioPcm {
            pts_ns: 0,
            capture_ns: 0,
            source: AudioSource::App,
            channels,
            bits_per_channel: bits,
            sample_rate: 44_100,
            format_flags: flags,
            frames,
            data,
        }
    }

    #[test]
    fn converts_replaykit_s16_big_endian() {
        // The format measured on the user's iPad: flags 0xe = signed, BE, packed.
        let data = [0x40, 0x00, 0xC0, 0x00, 0x7F, 0xFF, 0x80, 0x00];
        let out = to_stereo_f32(&pcm(0xe, 16, 2, 2, data.to_vec())).unwrap();
        assert_eq!(out, vec![0.5, -0.5, 32767.0 / 32768.0, -1.0]);
    }

    #[test]
    fn converts_float_planar_and_mono() {
        let mut data = Vec::new();
        for v in [0.1f32, 0.2, -0.1, -0.2] {
            data.extend_from_slice(&v.to_le_bytes());
        }
        // Planar stereo: L L then R R.
        let out = to_stereo_f32(&pcm(FLAG_FLOAT | FLAG_NON_INTERLEAVED, 32, 2, 2, data)).unwrap();
        assert_eq!(out, vec![0.1, -0.1, 0.2, -0.2]);
        let mono = to_stereo_f32(&pcm(0, 16, 1, 1, vec![0x00, 0x40])).unwrap();
        assert_eq!(mono, vec![0.5, 0.5]);
    }

    #[test]
    fn rejects_bad_buffers() {
        assert!(to_stereo_f32(&pcm(0, 16, 2, 4, vec![0; 8])).is_err());
        assert!(to_stereo_f32(&pcm(0, 24, 2, 1, vec![0; 6])).is_err());
    }

    /// Simulates `minutes` of playback: the iPad delivers 1024-frame packets
    /// with its clock off by `drift` (e.g. 0.0003 = 300 ppm fast), with some
    /// arrival jitter; the PC pulls 10 ms periods at the nominal rate.
    fn simulate(drift: f64, minutes: f64, target_ms: f64) -> (AudioBuffer, f64) {
        let rate = 44_100u32;
        let buf = AudioBuffer::new(target_ms);
        // Only the buffer level matters here; muting skips the (slow in
        // debug builds) interpolation but consumes exactly the same.
        buf.set_muted(true);
        let packet = vec![0.25f32; 1024 * 2];
        let packet_period = 1024.0 / (rate as f64 * (1.0 + drift));
        let pull_period = 0.010;
        let mut out = vec![0f32; 441 * 2];
        let (mut t_push, mut t_pull, mut n) = (0.0f64, 0.0f64, 0u64);
        let end = minutes * 60.0;
        let mut worst_after_start: f64 = 0.0;
        while t_pull < end {
            // Deterministic jitter: every 7th packet is 8 ms late.
            let jitter = if n % 7 == 0 { 0.008 } else { 0.0 };
            if t_push + jitter <= t_pull {
                buf.push(rate, &packet, Some(2.0));
                t_push += packet_period;
                n += 1;
            } else {
                buf.pull(&mut out);
                t_pull += pull_period;
                if t_pull > 30.0 {
                    let err = (buf.stats().buffered_ms - target_ms).abs();
                    worst_after_start = worst_after_start.max(err);
                }
            }
        }
        (buf, worst_after_start)
    }

    #[test]
    fn follows_clock_drift_without_running_dry() {
        for drift in [-0.0005, 0.0, 0.0005] {
            let (buf, worst) = simulate(drift, 8.0, 40.0);
            let st = buf.stats();
            // Only the very first fill counts as a dry run.
            assert!(
                st.underruns <= 1,
                "drift {drift}: {} underruns",
                st.underruns
            );
            assert_eq!(st.trimmed, 0, "drift {drift}: backlog cut");
            assert!(
                worst < 25.0,
                "drift {drift}: level off target by {worst:.1} ms"
            );
            assert!(
                (st.speed - 1.0).abs() < 0.002,
                "drift {drift}: speed {}",
                st.speed
            );
        }
    }

    #[test]
    fn trims_a_burst_after_a_stall() {
        let buf = AudioBuffer::new(40.0);
        let mut out = vec![0f32; 441 * 2];
        let packet = vec![0.1f32; 1024 * 2];
        for _ in 0..3 {
            buf.push(44_100, &packet, None);
        }
        buf.pull(&mut out);
        // ~140 ms arrives at once after a stall, taking the backlog past
        // target + 150 ms (~59 + 139 = 198 ms): cut back to the target.
        for _ in 0..6 {
            buf.push(44_100, &packet, None);
        }
        let st = buf.stats();
        assert_eq!(st.trimmed, 1);
        assert!((st.buffered_ms - 40.0).abs() < 1.0, "{}", st.buffered_ms);
    }

    #[test]
    fn silent_until_primed_and_after_running_dry() {
        let buf = AudioBuffer::new(40.0);
        let mut out = vec![1f32; 441 * 2];
        buf.push(44_100, &vec![0.5f32; 1024 * 2], None); // 23 ms < 40 ms target
        buf.pull(&mut out);
        assert!(out.iter().all(|&v| v == 0.0));
        buf.push(44_100, &vec![0.5f32; 1024 * 2], None); // now 46 ms
        buf.pull(&mut out);
        assert!(out.iter().all(|&v| (v - 0.5).abs() < 1e-4));
        for _ in 0..10 {
            buf.pull(&mut out);
        }
        assert_eq!(buf.stats().underruns, 1);
        assert!(out.iter().all(|&v| v == 0.0));
    }

    /// Gain of the interpolator for a sine of `freq` Hz, sampled at
    /// half-sample offsets (the worst case for treble loss).
    fn gain_at(freq: f64) -> f64 {
        let rate = 44_100.0;
        let frames = 4096;
        let mut samples = VecDeque::new();
        for i in 0..frames {
            let v = (i as f64 / rate * freq * std::f64::consts::TAU).sin() as f32;
            samples.push_back(v);
            samples.push_back(v);
        }
        let mut peak = 0f64;
        for idx in 1000..3000 {
            peak = peak.max(interpolate(&samples, idx, 0.5, 0).abs() as f64);
        }
        peak
    }

    #[test]
    fn interpolation_keeps_treble() {
        // Linear interpolation would give cos(pi * f / fs): 0.48 at 15 kHz.
        for (freq, min) in [
            (1_000.0, 0.999),
            (10_000.0, 0.99),
            (15_000.0, 0.97),
            (17_000.0, 0.93),
        ] {
            let g = gain_at(freq);
            assert!(g > min && g < 1.01, "{freq} Hz: gain {g:.3}");
        }
        // Content near Nyquist is filtered out rather than aliased.
        assert!(gain_at(21_500.0) < 0.1);
    }

    #[test]
    fn restart_cuts_backlog() {
        let buf = AudioBuffer::new(40.0);
        let mut out = vec![0f32; 441 * 2];
        for _ in 0..3 {
            buf.push(44_100, &vec![0.1f32; 1024 * 2], None);
        }
        buf.pull(&mut out);
        for _ in 0..4 {
            buf.push(44_100, &vec![0.1f32; 1024 * 2], None); // +93 ms, under the trim limit
        }
        buf.output_restarted();
        let frames = buf.state.lock().unwrap().samples.len() / 2;
        assert!(frames <= 1764 + HALF_TAPS, "{frames} frames left");
    }

    #[test]
    fn mute_keeps_consuming() {
        let buf = AudioBuffer::new(20.0);
        buf.set_muted(true);
        buf.push(44_100, &vec![0.5f32; 2048 * 2], None);
        let mut out = vec![1f32; 441 * 2];
        buf.pull(&mut out);
        assert!(out.iter().all(|&v| v == 0.0));
        assert!(buf.stats().buffered_ms < 47.0);
    }

    #[test]
    fn volume_ramps_without_jumps() {
        let buf = AudioBuffer::new(20.0);
        buf.push(44_100, &vec![0.5f32; 4096 * 2], None);
        let mut out = vec![0f32; 441 * 2];
        buf.pull(&mut out);
        assert!(out.iter().all(|&v| (v - 0.5).abs() < 1e-4));

        buf.set_volume(50.0);
        buf.pull(&mut out);
        // The first pull after a change fades from full to the new level...
        let target = 0.5 * volume_gain(50.0);
        assert!((out[0] - 0.5).abs() < 0.01, "{}", out[0]);
        assert!((out[out.len() - 1] - target).abs() < 1e-4);
        for pair in out.windows(4) {
            assert!((pair[0] - pair[2]).abs() < 0.01, "step too big");
        }
        // ...and then stays there.
        buf.pull(&mut out);
        assert!(out.iter().all(|&v| (v - target).abs() < 1e-4));

        buf.set_volume(0.0);
        buf.pull(&mut out);
        buf.pull(&mut out);
        assert!(out.iter().all(|&v| v == 0.0));
        assert_eq!(buf.stats().volume, 0.0);
    }

    #[test]
    fn volume_curve() {
        assert_eq!(volume_gain(100.0), 1.0);
        assert_eq!(volume_gain(0.0), 0.0);
        assert_eq!(volume_gain(150.0), 1.0);
        let db = 20.0 * (volume_gain(50.0) as f64).log10();
        assert!((db + 18.06).abs() < 0.1, "{db}");
    }
}
