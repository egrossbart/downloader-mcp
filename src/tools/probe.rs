//! `media_probe` — metadata for a URL or a local file.

use std::time::Duration;

use anyhow::{Context as _, Result};

use crate::domain::report::ProbeReport;
use crate::infra::paths::confine_input;
use crate::infra::probe;
use crate::infra::ytdlp::{YtDlp, is_http_url};
use crate::tools::MediaContext;

pub async fn probe_target(ctx: &MediaContext, target: &str) -> Result<ProbeReport> {
    if is_http_url(target) {
        let _permit = ctx
            .permits
            .acquire()
            .await
            .context("server is shutting down")?;
        let tool = YtDlp::resolve(&ctx.config)?;
        let timeout = Duration::from_secs(ctx.config.fetch_timeout_s);
        return tool.metadata(target, timeout).await;
    }

    let path = confine_input(target, ctx.root())?;
    tokio::task::spawn_blocking(move || probe::probe_file(&path).context("probe failed"))
        .await
        .context("worker task")?
}
