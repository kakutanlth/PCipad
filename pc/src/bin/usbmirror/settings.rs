//! Choices made in the viewer's right-click menu, remembered between runs in
//! `usbmirror-settings.txt` next to `usbmirror.exe`.
//!
//! The file is plain text so it can be read or deleted by hand:
//!
//! ```text
//! audio_device=Speakers (USB DAC)
//! audio_buffer_ms=25
//! volume=80
//! ```
//!
//! An empty `audio_device` means "follow the Windows default device".

use std::path::PathBuf;

pub const FILE_NAME: &str = "usbmirror-settings.txt";
pub const DEFAULT_AUDIO_BUFFER_MS: f64 = 40.0;
pub const MIN_AUDIO_BUFFER_MS: f64 = 10.0;
pub const MAX_AUDIO_BUFFER_MS: f64 = 500.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Playback device name; `None` follows the Windows default device.
    pub audio_device: Option<String>,
    pub audio_buffer_ms: f64,
    /// Percent, 0-100.
    pub volume: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            audio_device: None,
            audio_buffer_ms: DEFAULT_AUDIO_BUFFER_MS,
            volume: 100.0,
        }
    }
}

pub fn clamp_audio_buffer(ms: f64) -> f64 {
    ms.clamp(MIN_AUDIO_BUFFER_MS, MAX_AUDIO_BUFFER_MS)
}

impl Settings {
    /// Reads settings text. Unknown lines and bad values are ignored, so a
    /// damaged file falls back to the defaults instead of failing.
    pub fn parse(text: &str) -> Settings {
        let mut settings = Settings::default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "audio_device" => {
                    settings.audio_device = (!value.is_empty()).then(|| value.to_string())
                }
                "audio_buffer_ms" => {
                    if let Ok(ms) = value.parse::<f64>() {
                        if ms.is_finite() {
                            settings.audio_buffer_ms = clamp_audio_buffer(ms);
                        }
                    }
                }
                "volume" => {
                    if let Ok(v) = value.parse::<f64>() {
                        if v.is_finite() {
                            settings.volume = v.clamp(0.0, 100.0).round();
                        }
                    }
                }
                _ => {}
            }
        }
        settings
    }

    pub fn to_text(&self) -> String {
        format!(
            "# USB Mirror viewer settings, changed from the right-click menu.\n\
             # An empty audio_device follows the Windows default device.\n\
             audio_device={}\n\
             audio_buffer_ms={}\n\
             volume={}\n",
            self.audio_device.as_deref().unwrap_or(""),
            self.audio_buffer_ms,
            self.volume
        )
    }

    /// Where the settings live: next to the program.
    pub fn path() -> Option<PathBuf> {
        std::env::current_exe()
            .ok()
            .map(|exe| exe.with_file_name(FILE_NAME))
    }

    /// The saved settings, or the defaults if there are none yet.
    pub fn load() -> Settings {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|text| Settings::parse(&text))
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path =
            Self::path().ok_or_else(|| std::io::Error::other("can't find the program's folder"))?;
        std::fs::write(path, self.to_text())
    }
}

/// Which of `names` a wanted device name means: an exact (case-insensitive)
/// match if there is one, else the first name containing it. This lets
/// `--audio-device G321` work while a full name saved from the menu can't
/// pick a different device whose name merely contains it.
pub fn pick_device(names: &[String], wanted: &str) -> Option<usize> {
    let wanted = wanted.to_lowercase();
    names
        .iter()
        .position(|n| n.to_lowercase() == wanted)
        .or_else(|| {
            names
                .iter()
                .position(|n| n.to_lowercase().contains(&wanted))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let s = Settings {
            audio_device: Some("Speakers (USB DAC = 2)".into()),
            audio_buffer_ms: 25.0,
            volume: 35.0,
        };
        assert_eq!(Settings::parse(&s.to_text()), s);
        assert_eq!(
            Settings::parse(&Settings::default().to_text()),
            Settings::default()
        );
    }

    #[test]
    fn damaged_file_falls_back() {
        let s = Settings::parse("garbage\naudio_buffer_ms=lots\naudio_device=\nnope=1\n");
        assert_eq!(s, Settings::default());
        assert_eq!(
            Settings::parse("audio_buffer_ms=2").audio_buffer_ms,
            MIN_AUDIO_BUFFER_MS
        );
        assert_eq!(
            Settings::parse("audio_buffer_ms=inf").audio_buffer_ms,
            DEFAULT_AUDIO_BUFFER_MS
        );
        assert_eq!(Settings::parse("volume=250").volume, 100.0);
        assert_eq!(Settings::parse("volume=-3").volume, 0.0);
        // Files saved before the volume setting existed keep full volume.
        assert_eq!(Settings::parse("audio_buffer_ms=25\n").volume, 100.0);
    }

    #[test]
    fn exact_name_wins_over_partial() {
        let names = vec![
            "Speakers (G321 LIGHTSPEED) Extra".to_string(),
            "Speakers (G321 LIGHTSPEED)".to_string(),
            "VG27AQ5A (AMD High Definition Audio Device)".to_string(),
        ];
        assert_eq!(pick_device(&names, "speakers (g321 lightspeed)"), Some(1));
        assert_eq!(pick_device(&names, "G321"), Some(0));
        assert_eq!(pick_device(&names, "vg27"), Some(2));
        assert_eq!(pick_device(&names, "DAC"), None);
    }
}
