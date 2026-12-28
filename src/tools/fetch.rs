//! `media_fetch` — URL to file, trimmed in one pass.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

use crate::domain::report::MediaReport;
use crate::domain::spec::{Format, Quality};
use crate::domain::time::TimeRange;
use crate::infra::paths::{ensure_dir, job_tmp, reserve_output, resolve_dest, sweep_tmp, sanitize_name, with_suffix};
use crate::infra::probe;
use crate::infra::transcode;
use crate::infra::ytdlp::YtDlp;
use crate::tools::MediaContext;

static JOB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Per-job scratch directory, removed on every exit path.
struct JobDir(PathBuf);

impl JobDir {
    fn create(tmp: &Path) -> Result<Self> {
        let id = JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = tmp.join(format!("job-{}-{id}", std::process::id()));
        ensure_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for JobDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run sync media work off the async runtime, under a deadline.
async fn blocking<T, F>(timeout: Duration, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker = flag.clone();
    let handle = tokio::task::spawn_blocking(move || transcode::with_cancel(worker, work));
    match tokio::time::timeout(timeout, handle).await {
        Err(_) => {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            bail!("operation exceeded {}s", timeout.as_secs())
        }
        Ok(Err(error)) => bail!("worker task: {error}"),
        Ok(Ok(result)) => result,
    }
}

pub async fn fetch(
    ctx: &MediaContext,
    dest: &str,
    url: &str,
    format: Format,
    quality: Quality,
    start: Option<&str>,
    end: Option<&str>,
    name: Option<&str>,
) -> Result<MediaReport> {
    let range = TimeRange::parse(start, end)?;
    let dest = resolve_dest(Path::new(dest))?;

    let tool = YtDlp::resolve(&ctx.config)?;
    let _permit = ctx
        .permits
        .acquire()
        .await
        .context("server is shutting down")?;

    let tmp = job_tmp(&dest);
    ensure_dir(&tmp)?;
    sweep_tmp(&tmp);
    let job = JobDir::create(&tmp)?;

    let fetch_timeout = Duration::from_secs(ctx.config.fetch_timeout_s);
    let work_timeout = Duration::from_secs(ctx.config.transcode_timeout_s);

    let (downloaded, title) = tool
        .fetch(
            url,
            format,
            range,
            &job.0,
            fetch_timeout,
            ctx.config.max_duration_s,
        )
        .await
        .context("download failed")?;

    let probe_path = downloaded.clone();
    let source_report = blocking(work_timeout, move || {
        probe::probe_file(&probe_path).context("cannot read the download")
    })
    .await?;

    // The ceiling applies to what is written, not to the source.
    let produced_s = match range {
        Some(range) => match range.end {
            Some(end) => (end - range.start).as_secs_f64(),
            None => (source_report.duration_s - range.start.as_secs_f64()).max(0.0),
        },
        None => source_report.duration_s,
    };
    if produced_s > ctx.config.max_duration_s as f64 {
        bail!(
            "the requested segment runs {:.0}s, above MEDIA_MAX_DURATION_S={}",
            produced_s,
            ctx.config.max_duration_s
        );
    }

    // The segment is cut in the engine, so the boundary is sample-accurate
    // rather than keyframe-aligned.
    let stem = name
        .map(str::to_string)
        .or(title)
        .or_else(|| source_report.title.clone())
        .unwrap_or_else(|| "media".to_string());
    let stem = sanitize_name(&stem);
    let stem = if range.is_some() {
        with_suffix(&stem, "-cut")
    } else {
        stem
    };

    let target = reserve_output(&dest, &stem, format.extension())?;

    let out = target.clone();
    let scratch = job.0.clone();
    let enc_timeout =
        crate::tools::scaled_timeout(ctx.config.transcode_timeout_s, source_report.duration_s);
    let report = blocking(enc_timeout, move || {
        if format.is_audio() {
            transcode::transcode_audio(&downloaded, &out, format, quality, range)
        } else {
            crate::infra::video::deliver_video(&downloaded, &out, format, range, &scratch)
        }
    })
    .await?;

    Ok(MediaReport {
        path: target.display().to_string(),
        ..report
    })
}
