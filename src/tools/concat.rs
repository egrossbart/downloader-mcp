//! `media_concat` — join several files into one.

use anyhow::{Context as _, Result, bail};

use crate::domain::report::MediaReport;
use crate::domain::spec::{Format, Quality};
use crate::infra::paths::{job_tmp, reserve_output, resolve_dest, resolve_input};
use crate::infra::transcode;
use crate::tools::MediaContext;

pub fn concat(
    _ctx: &MediaContext,
    dest: &str,
    paths: &[String],
    format: Format,
    crossfade_ms: Option<u32>,
) -> Result<MediaReport> {
    if paths.len() < 2 {
        bail!("joining needs at least two inputs");
    }

    let mut inputs = Vec::with_capacity(paths.len());
    for path in paths {
        inputs.push(resolve_input(path)?);
    }

    let crossfade = crossfade_ms.unwrap_or(0);
    if !format.is_audio() && crossfade > 0 {
        bail!("crossfade applies to audio joins only; pass crossfade_ms=0 for video");
    }
    if crossfade > 0 {
        for path in &inputs {
            let secs = crate::infra::probe::probe_file(path)?.duration_s;
            if secs * 1000.0 <= f64::from(crossfade) {
                bail!(
                    "{} is not longer than crossfade_ms={crossfade}",
                    path.display()
                );
            }
        }
    }

    let dest = resolve_dest(std::path::Path::new(dest))?;
    let target = reserve_output(&dest, "joined", format.extension())?;
    if format.is_audio() {
        transcode::concat_audio(&inputs, &target, format, Quality::Best, crossfade)
    } else {
        let scratch = job_tmp(&dest);
        crate::infra::paths::ensure_dir(&scratch)?;
        crate::infra::video::concat_video(&inputs, &target, format, None, &scratch)
    }
    .context("join failed")
}
