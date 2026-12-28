//! `media_normalize` — EBU R128 loudness normalization of a local file.

use anyhow::{Result, bail};

use crate::domain::spec::{Format, Quality};
use crate::infra::paths::{reserve_output, resolve_dest, resolve_input, with_suffix};
use crate::infra::transcode::{self, NormalizeResult};
use crate::tools::MediaContext;
use crate::tools::trim::source_format;

pub fn normalize(
    _ctx: &MediaContext,
    dest: &str,
    path: &str,
    target_lufs: Option<f64>,
    true_peak: Option<f64>,
    format: Option<&str>,
) -> Result<NormalizeResult> {
    let target = target_lufs.unwrap_or(-16.0);
    let ceiling = true_peak.unwrap_or(-1.0);
    if !(-70.0..=0.0).contains(&target) {
        bail!("target_lufs must be between -70 and 0");
    }
    if !(-20.0..=0.0).contains(&ceiling) {
        bail!("true_peak must be between -20 and 0 dBTP");
    }

    let dest = resolve_dest(std::path::Path::new(dest))?;
    let source = resolve_input(path)?;
    let probed = crate::infra::probe::probe_file(&source)?;
    if probed.streams.iter().any(|stream| stream.kind == "video") {
        bail!(
            "the source carries video and normalization writes audio only; run media_extract_audio first"
        );
    }
    let format = match format {
        Some(text) => {
            Format::parse(text).ok_or_else(|| anyhow::anyhow!("unknown format `{text}`"))?
        }
        None => source_format(&source)?,
    };
    if !format.is_audio() {
        bail!("normalization writes audio; pass format=mp3|wav|flac|m4a|opus");
    }

    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "media".to_string());
    let target_path = reserve_output(&dest, &with_suffix(&stem, "-norm"), format.extension())?;
    transcode::normalize_audio(
        &source,
        &target_path,
        format,
        Quality::Best,
        target,
        ceiling,
    )
}
