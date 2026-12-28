//! `media_convert` and `media_extract_audio`.

use std::path::Path;

use anyhow::{Context as _, Result, bail};

use crate::domain::report::MediaReport;
use crate::domain::spec::{Format, Quality};
use crate::infra::paths::{reserve_output, resolve_dest, resolve_input};
use crate::infra::probe;
use crate::infra::transcode;
use crate::tools::MediaContext;
use crate::tools::trim::source_format;

pub fn convert(
    _ctx: &MediaContext,
    dest: &str,
    path: &str,
    format: Format,
    bitrate: Option<u32>,
    samplerate: Option<u32>,
    channels: Option<u32>,
) -> Result<MediaReport> {
    let dest = resolve_dest(Path::new(dest))?;
    let source_buf = resolve_input(path)?;
    let source = source_buf.as_path();

    let quality = match bitrate {
        Some(kbps) => Quality::Bitrate(kbps),
        None => Quality::Best,
    };

    let source_report = probe::probe_file(source).context("cannot read the source")?;
    let has_video = source_report
        .streams
        .iter()
        .any(|stream| stream.kind == "video");

    let stem = stem_of(source);

    if format.is_audio() {
        let target = reserve_output(&dest, &stem, format.extension())?;
        return transcode::transcode_audio_with(
            source, &target, format, quality, None, samplerate, channels,
        );
    }
    if samplerate.is_some() || channels.is_some() {
        bail!("samplerate/channels apply to audio targets only");
    }

    if !has_video {
        bail!("the source carries no video stream; pick an audio format instead");
    }

    // Video targets are remuxed: the container changes, the codecs stay.
    let source_format = source_format(source)?;
    if source_format == format {
        bail!("source is already {format:?}; nothing to remux");
    }
    let target = reserve_output(&dest, &stem, format.extension())?;
    transcode::copy_segment(source, &target, format, None)
}

pub fn extract_audio(
    _ctx: &MediaContext,
    dest: &str,
    path: &str,
    format: Format,
    bitrate: Option<u32>,
) -> Result<MediaReport> {
    if !format.is_audio() {
        bail!(
            "`{}` is a video container; pick mp3, wav, flac, m4a or opus",
            format.extension()
        );
    }

    let dest = resolve_dest(Path::new(dest))?;
    let source_buf = resolve_input(path)?;
    let source = source_buf.as_path();

    let quality = match bitrate {
        Some(kbps) => Quality::Bitrate(kbps),
        None => Quality::Best,
    };

    let stem = stem_of(source);
    let target = reserve_output(&dest, &stem, format.extension())?;

    transcode::transcode_audio(source, &target, format, quality, None)
}

fn stem_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "media".to_string())
}
