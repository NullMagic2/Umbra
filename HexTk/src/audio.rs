//! Module: hex_toolkit::audio
//! Purpose: Lightweight PCM and tone playback API backed by system audio tools.
//! Architecture: Safe, bounded sound playback without in-process ALSA ioctls,
//! PulseAudio wire protocols, or audio daemons.

use std::fmt;
use std::io::Write;
use std::process::{Command, Stdio};

/// Maximum PCM buffer size accepted by a single playback call (32 MiB).
pub const MAX_AUDIO_BYTES: usize = 32 * 1024 * 1024;
/// Minimum supported sample rate in Hz.
pub const MIN_SAMPLE_RATE: u32 = 8_000;
/// Maximum supported sample rate in Hz.
pub const MAX_SAMPLE_RATE: u32 = 192_000;
/// Maximum supported channel count.
pub const MAX_CHANNELS: u8 = 8;

/// Interleaved signed 16-bit little-endian PCM format descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u8,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self {
            sample_rate: 44_100,
            channels: 2,
        }
    }
}

impl AudioFormat {
    pub fn new(sample_rate: u32, channels: u8) -> Result<Self, AudioError> {
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(AudioError::InvalidFormat("sample rate out of range"));
        }
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(AudioError::InvalidFormat("channel count out of range"));
        }
        Ok(Self {
            sample_rate,
            channels,
        })
    }

    /// Bytes per single multi-channel frame (16-bit signed LE per channel).
    pub const fn frame_bytes(self) -> usize {
        self.channels as usize * 2
    }
}

/// Errors returned by the sound playback API.
#[derive(Debug)]
pub enum AudioError {
    InvalidFormat(&'static str),
    BufferTooLarge(usize),
    UnalignedBuffer,
    NoBackendAvailable,
    Io(std::io::Error),
    PlaybackFailed(i32),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat(msg) => write!(f, "invalid audio format: {msg}"),
            Self::BufferTooLarge(len) => write!(f, "audio buffer too large: {len} bytes"),
            Self::UnalignedBuffer => write!(f, "PCM buffer length is not a multiple of frame size"),
            Self::NoBackendAvailable => {
                write!(f, "no system audio playback backend (paplay/aplay) found")
            }
            Self::Io(err) => write!(f, "audio I/O error: {err}"),
            Self::PlaybackFailed(code) => write!(f, "audio playback exited with status {code}"),
        }
    }
}

impl std::error::Error for AudioError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for AudioError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Simple system audio output with volume scaling and mute support.
#[derive(Clone, Debug)]
pub struct AudioOutput {
    format: AudioFormat,
    gain: f32,
    muted: bool,
}

impl Default for AudioOutput {
    fn default() -> Self {
        Self::new(AudioFormat::default())
    }
}

impl AudioOutput {
    pub fn new(format: AudioFormat) -> Self {
        Self {
            format,
            gain: 1.0,
            muted: false,
        }
    }

    pub const fn format(&self) -> AudioFormat {
        self.format
    }

    pub const fn gain(&self) -> f32 {
        self.gain
    }

    pub fn set_gain(&mut self, gain: f32) {
        self.gain = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            1.0
        };
    }

    pub const fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Play interleaved 16-bit signed little-endian PCM samples.
    pub fn play_pcm_i16(&self, samples: &[i16]) -> Result<(), AudioError> {
        let byte_len = samples.len().saturating_mul(2);
        if byte_len > MAX_AUDIO_BYTES {
            return Err(AudioError::BufferTooLarge(byte_len));
        }
        if !samples.len().is_multiple_of(self.format.channels as usize) {
            return Err(AudioError::UnalignedBuffer);
        }
        if self.muted || samples.is_empty() || self.gain == 0.0 {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(byte_len);
        for &sample in samples {
            let scaled = if (self.gain - 1.0).abs() <= f32::EPSILON {
                sample
            } else {
                (f32::from(sample) * self.gain).round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
            };
            bytes.extend_from_slice(&scaled.to_le_bytes());
        }
        play_raw_pcm(self.format, &bytes)
    }

    /// Synthesize and play a simple sine-wave notification tone.
    pub fn play_tone(&self, frequency_hz: f32, duration_ms: u32) -> Result<(), AudioError> {
        if !frequency_hz.is_finite() || frequency_hz <= 0.0 {
            return Err(AudioError::InvalidFormat("frequency must be positive"));
        }
        let frames = ((u64::from(self.format.sample_rate) * u64::from(duration_ms)) / 1_000) as usize;
        let channels = self.format.channels as usize;
        let sample_count = frames.saturating_mul(channels);
        if sample_count.saturating_mul(2) > MAX_AUDIO_BYTES {
            return Err(AudioError::BufferTooLarge(sample_count.saturating_mul(2)));
        }
        let mut samples = Vec::with_capacity(sample_count);
        let rate = self.format.sample_rate as f32;
        let fade = (frames / 20).clamp(1, 256);
        for frame in 0..frames {
            let env = if frame < fade {
                frame as f32 / fade as f32
            } else if frame + fade > frames {
                (frames - frame) as f32 / fade as f32
            } else {
                1.0
            };
            let phase = 2.0 * std::f32::consts::PI * frequency_hz * (frame as f32 / rate);
            let value = (phase.sin() * env * 12_000.0).round() as i16;
            for _ in 0..channels {
                samples.push(value);
            }
        }
        self.play_pcm_i16(&samples)
    }
}

/// Play raw 16-bit signed LE PCM bytes via `paplay` (PulseAudio/PipeWire) or `aplay` (ALSA).
pub fn play_raw_pcm(format: AudioFormat, bytes: &[u8]) -> Result<(), AudioError> {
    if bytes.len() > MAX_AUDIO_BYTES {
        return Err(AudioError::BufferTooLarge(bytes.len()));
    }
    if !bytes.len().is_multiple_of(format.frame_bytes()) {
        return Err(AudioError::UnalignedBuffer);
    }
    if bytes.is_empty() {
        return Ok(());
    }
    let rate = format.sample_rate.to_string();
    let channels = format.channels.to_string();
    let backends: [(&str, Vec<&str>); 2] = [
        (
            "paplay",
            vec![
                "--raw",
                "--format=s16le",
                "--rate",
                &rate,
                "--channels",
                &channels,
            ],
        ),
        (
            "aplay",
            vec!["-q", "-t", "raw", "-f", "S16_LE", "-r", &rate, "-c", &channels],
        ),
    ];
    for (program, args) in backends {
        match Command::new(program)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(bytes)?;
                }
                let status = child.wait()?;
                return if status.success() {
                    Ok(())
                } else {
                    Err(AudioError::PlaybackFailed(status.code().unwrap_or(-1)))
                };
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(AudioError::Io(err)),
        }
    }
    Err(AudioError::NoBackendAvailable)
}
