//! `MediaSpec` — what the operator ordered.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::time::TimeRange;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Audio,
    Video,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Mp3,
    Wav,
    Flac,
    M4a,
    Opus,
    Mp4,
    Mkv,
    Webm,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Mp3 => "mp3",
            Format::Wav => "wav",
            Format::Flac => "flac",
            Format::M4a => "m4a",
            Format::Opus => "opus",
            Format::Mp4 => "mp4",
            Format::Mkv => "mkv",
            Format::Webm => "webm",
        }
    }

    pub fn is_audio(self) -> bool {
        matches!(
            self,
            Format::Mp3 | Format::Wav | Format::Flac | Format::M4a | Format::Opus
        )
    }

    pub fn kind(self) -> MediaKind {
        if self.is_audio() {
            MediaKind::Audio
        } else {
            MediaKind::Video
        }
    }

    /// Encoder name as libavcodec knows it.
    pub fn audio_codec(self) -> &'static str {
        match self {
            Format::Mp3 => "libmp3lame",
            Format::Wav => "pcm_s16le",
            Format::Flac => "flac",
            Format::M4a => "aac",
            Format::Opus => "libopus",
            _ => "aac",
        }
    }

    /// Encoder name as libavcodec knows it.
    pub fn video_codec(self) -> &'static str {
        match self {
            Format::Webm => "libvpx-vp9",
            _ => "libx264",
        }
    }

    /// Container name as libavformat knows it.
    pub fn muxer(self) -> &'static str {
        match self {
            Format::Mp3 => "mp3",
            Format::Wav => "wav",
            Format::Flac => "flac",
            Format::M4a => "ipod",
            Format::Opus => "opus",
            Format::Mp4 => "mp4",
            Format::Mkv => "matroska",
            Format::Webm => "webm",
        }
    }

    /// Lossless formats keep the source bit depth and skip bitrate control.
    pub fn is_lossless(self) -> bool {
        matches!(self, Format::Wav | Format::Flac)
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "mp3" => Format::Mp3,
            "wav" | "wave" => Format::Wav,
            "flac" => Format::Flac,
            "m4a" | "aac" => Format::M4a,
            "opus" => Format::Opus,
            "mp4" => Format::Mp4,
            "mkv" => Format::Mkv,
            "webm" => Format::Webm,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    #[default]
    Best,
    Lossless,
    Bitrate(u32),
}

impl Quality {
    /// Audio bitrate in kbps for lossy targets.
    pub fn audio_kbps(self, format: Format) -> Option<u32> {
        if format.is_lossless() {
            return None;
        }
        match self {
            Quality::Bitrate(kbps) => Some(kbps),
            Quality::Lossless => Some(320),
            Quality::Best => Some(match format {
                Format::Mp3 => 320,
                Format::M4a => 256,
                Format::Opus => 160,
                _ => 192,
            }),
        }
    }

    /// Video bitrate in kbps, when the caller pinned one.
    pub fn video_kbps(self) -> Option<u32> {
        match self {
            Quality::Bitrate(kbps) => Some(kbps),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaSpec {
    pub kind: MediaKind,
    pub format: Format,
    pub quality: Quality,
    pub range: Option<TimeRange>,
    pub name: Option<String>,
}

impl MediaSpec {
    pub fn new(format: Format, quality: Quality, range: Option<TimeRange>) -> Self {
        Self {
            kind: format.kind(),
            format,
            quality,
            range,
            name: None,
        }
    }

    pub fn with_name(mut self, name: Option<String>) -> Self {
        self.name = name;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_formats_report_audio_kind() {
        for format in [
            Format::Mp3,
            Format::Wav,
            Format::Flac,
            Format::M4a,
            Format::Opus,
        ] {
            assert_eq!(format.kind(), MediaKind::Audio);
        }
        for format in [Format::Mp4, Format::Mkv, Format::Webm] {
            assert_eq!(format.kind(), MediaKind::Video);
        }
    }

    #[test]
    fn lossless_formats_skip_bitrate() {
        assert_eq!(Quality::Best.audio_kbps(Format::Wav), None);
        assert_eq!(Quality::Best.audio_kbps(Format::Flac), None);
        assert_eq!(Quality::Best.audio_kbps(Format::Mp3), Some(320));
    }

    #[test]
    fn explicit_bitrate_wins() {
        assert_eq!(Quality::Bitrate(128).audio_kbps(Format::Mp3), Some(128));
    }

    #[test]
    fn parses_aliases() {
        assert_eq!(Format::parse("wave"), Some(Format::Wav));
        assert_eq!(Format::parse("AAC"), Some(Format::M4a));
        assert_eq!(Format::parse("ogg"), None);
    }
}
