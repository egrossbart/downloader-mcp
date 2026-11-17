//! MCP tool implementations.

pub mod concat;
pub mod convert;
pub mod fetch;
pub mod health;
pub mod normalize;
pub mod probe;
pub mod trim;

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::config::Config;
use crate::infra::paths::confine_input;

/// Budget for a job: the configured floor, or twice the media duration plus a minute.
pub fn scaled_timeout(config_s: u64, duration_s: f64) -> Duration {
    Duration::from_secs_f64((duration_s * 2.0 + 60.0).max(config_s as f64))
}

/// Same, from the local inputs' durations (summed; unreadable files count as zero,
/// the job itself reports the real error).
pub async fn timeout_for_paths(ctx: &MediaContext, paths: &[String]) -> Duration {
    let (root, paths) = (ctx.root().to_path_buf(), paths.to_vec());
    let total = tokio::task::spawn_blocking(move || {
        paths
            .iter()
            .filter_map(|p| confine_input(p, &root).ok())
            .filter_map(|p| crate::infra::probe::probe_file(&p).ok())
            .map(|r| r.duration_s)
            .sum::<f64>()
    })
    .await
    .unwrap_or(0.0);
    scaled_timeout(ctx.config.transcode_timeout_s, total)
}

/// Shared state for every tool: configuration and the concurrency gate.
#[derive(Clone)]
pub struct MediaContext {
    pub config: Arc<Config>,
    pub permits: Arc<Semaphore>,
}

impl MediaContext {
    pub fn new(config: Config) -> Self {
        let permits = Arc::new(Semaphore::new(config.max_concurrent));
        Self {
            config: Arc::new(config),
            permits,
        }
    }

    pub fn root(&self) -> &std::path::Path {
        &self.config.root
    }
}

#[cfg(test)]
mod tests {
    use super::scaled_timeout;

    #[test]
    fn two_hour_source_gets_at_least_four_hours() {
        assert!(scaled_timeout(3600, 7200.0).as_secs() >= 4 * 3600);
        assert_eq!(scaled_timeout(3600, 10.0).as_secs(), 3600); // floor wins
    }
}
