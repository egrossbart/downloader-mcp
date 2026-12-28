//! `media_trim` — cut a segment from a local file.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

use crate::domain::report::{MediaReport, Mode};
use crate::domain::spec::Format;
use crate::domain::time::TimeRange;
use crate::infra::paths::{job_tmp, reserve_output, resolve_dest, resolve_input, with_suffix};
use crate::infra::probe;
use crate::infra::transcode;
use crate::tools::MediaContext;

pub fn trim(
    _ctx: &MediaContext,
    dest: &str,
    path: &str,
    start: Option<&str>,
    end: Option<&str>,
    mode: Option<&str>,
) -> Result<MediaReport> {
    let dest = resolve_dest(Path::new(dest))?;
    let source_buf = resolve_input(path)?;
    let source = source_buf.as_path();

    let range = TimeRange::parse(start, end)?;
    let source_report = probe::probe_file(source).context("cannot read the source")?;

    if let Some(range) = range {
        range
            .validate_against(Duration::from_secs_f64(source_report.duration_s))
            .map_err(|error| {
                anyhow::anyhow!("{error} (source is {:.3}s)", source_report.duration_s)
            })?;
    }

    let format = source_format(source)?;
    let has_video = source_report
        .streams
        .iter()
        .any(|stream| stream.kind == "video");

    let requested = mode.unwrap_or(if has_video { "copy" } else { "reencode" });
    let use_copy = match requested {
        "copy" => true,
        "reencode" => false,
        other => bail!("unknown mode `{other}`; use `copy` or `reencode`"),
    };

    if !use_copy && has_video && format.is_audio() {
        bail!("an audio target cannot carry the video stream; use media_extract_audio");
    }

    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "media".to_string());
    let target = reserve_output(&dest, &with_suffix(&stem, "-cut"), format.extension())?;

    let report = if use_copy {
        transcode::copy_segment(source, &target, format, range)?
    } else if has_video {
        let scratch = job_tmp(&dest);
        crate::infra::paths::ensure_dir(&scratch)?;
        crate::infra::video::reencode_av(source, &target, format, None, range, &scratch)?
    } else {
        transcode::transcode_audio(source, &target, format, Default::default(), range)?
    };

    Ok(MediaReport {
        mode_used: if use_copy { Mode::Copy } else { Mode::Reencode },
        ..report
    })
}

/// Format of a local file, from its extension.
pub fn source_format(path: &Path) -> Result<Format> {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    Format::parse(&extension).with_context(|| format!("unsupported container `.{}`", extension))
}
