//! Metadata for a file. FFmpeg is linked, so this is a function call.

use std::path::Path;
use std::sync::Once;

use anyhow::{Context as _, Result};

use crate::domain::report::{ProbeReport, StreamInfo};

static INIT: Once = Once::new();

/// Register FFmpeg's log callbacks exactly once per process.
pub fn init() {
    INIT.call_once(|| {
        let _ = ffmpeg_next::init();
        // Keep FFmpeg's chatter out of the MCP stdio channel and out of the
        // operator's terminal. Real failures still surface as Rust errors.
        ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);
    });
}

/// Probe a local file.
pub fn probe_file(path: &Path) -> Result<ProbeReport> {
    init();
    let started = std::time::Instant::now();

    let input = ffmpeg_next::format::input(path)
        .with_context(|| format!("cannot open {}", path.display()))?;

    let duration_s = duration_seconds(&input);
    let format_name = input.format().name().to_string();
    let title = input
        .metadata()
        .get("title")
        .map(|value| value.to_string())
        .filter(|value| !value.trim().is_empty());

    let mut streams = Vec::new();
    for stream in input.streams() {
        let parameters = stream.parameters();
        let medium = parameters.medium();
        let kind = match medium {
            ffmpeg_next::media::Type::Audio => "audio",
            ffmpeg_next::media::Type::Video => "video",
            ffmpeg_next::media::Type::Subtitle => "subtitle",
            _ => "data",
        };

        let codec_context =
            ffmpeg_next::codec::context::Context::from_parameters(parameters.clone())
                .with_context(|| format!("stream {}: bad parameters", stream.index()))?;

        let codec = codec_context
            .codec()
            .map(|codec| codec.name().to_string())
            .unwrap_or_else(|| format!("{:?}", parameters.id()))
            .to_ascii_lowercase();

        let mut info = StreamInfo {
            index: stream.index() as u32,
            kind: kind.to_string(),
            codec,
            bitrate: bitrate_text(parameters.bit_rate()),
            sample_rate: None,
            channels: None,
            width: None,
            height: None,
            fps: None,
        };

        match medium {
            ffmpeg_next::media::Type::Audio => {
                if let Ok(decoder) = codec_context.decoder().audio() {
                    info.sample_rate = Some(decoder.rate());
                    info.channels = Some(u32::from(decoder.channels()));
                }
            }
            ffmpeg_next::media::Type::Video => {
                if let Ok(decoder) = codec_context.decoder().video() {
                    info.width = Some(decoder.width());
                    info.height = Some(decoder.height());
                }
                let rate = stream.avg_frame_rate();
                if rate.numerator() > 0 && rate.denominator() > 0 {
                    info.fps = Some(f64::from(rate.numerator()) / f64::from(rate.denominator()));
                }
            }
            _ => {}
        }

        streams.push(info);
    }

    Ok(ProbeReport {
        ok: true,
        target: path.display().to_string(),
        title,
        duration_s,
        format: format_name,
        streams,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Container duration in seconds, falling back to the longest stream.
fn duration_seconds(input: &ffmpeg_next::format::context::Input) -> f64 {
    let container = input.duration();
    if container > 0 {
        return container as f64 / f64::from(ffmpeg_next::ffi::AV_TIME_BASE);
    }

    let mut longest = 0f64;
    for stream in input.streams() {
        let time_base = stream.time_base();
        let duration = stream.duration();
        if duration > 0 && time_base.numerator() > 0 && time_base.denominator() > 0 {
            let seconds = duration as f64 * f64::from(time_base.numerator())
                / f64::from(time_base.denominator());
            longest = longest.max(seconds);
        }
    }
    longest
}

fn bitrate_text(bits_per_second: i64) -> Option<String> {
    if bits_per_second <= 0 {
        return None;
    }
    Some(format!("{}k", bits_per_second / 1000))
}

/// Human-readable summary of the streams, for logs.
pub fn stream_summary(report: &ProbeReport) -> String {
    report
        .streams
        .iter()
        .map(|stream| format!("{}:{}", stream.kind, stream.codec))
        .collect::<Vec<_>>()
        .join(", ")
}
