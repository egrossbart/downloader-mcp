//! Configuration: env > `config.toml` > defaults.

use std::path::PathBuf;

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};
use serde::{Deserialize, Serialize};

/// Default output root: `$HOME/Media`, or `./media` when `HOME` is unset.
pub fn default_root() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join("Media"))
        .unwrap_or_else(|| PathBuf::from("media"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Output root. Every write is confined here.
    pub root: PathBuf,
    /// Path to the `yt-dlp` binary. Empty means: resolve from PATH.
    pub ytdlp: Option<PathBuf>,
    /// Path to the `ffmpeg` binary, used for the version probe only.
    pub ffmpeg: Option<PathBuf>,
    /// Browser to lift cookies from: chrome|safari|firefox|edge|brave|none.
    pub cookies_from_browser: String,
    /// Netscape cookies.txt. Takes priority over the browser.
    pub cookies_file: Option<PathBuf>,
    /// Ceiling for a single file, in seconds.
    pub max_duration_s: u64,
    /// Parallel media jobs.
    pub max_concurrent: usize,
    /// Download timeout, in seconds.
    pub fetch_timeout_s: u64,
    /// Transcode timeout, in seconds.
    pub transcode_timeout_s: u64,
    /// Log filter.
    pub log: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root: default_root(),
            ytdlp: None,
            ffmpeg: None,
            cookies_from_browser: "chrome".to_string(),
            cookies_file: None,
            max_duration_s: 7200,
            max_concurrent: 2,
            fetch_timeout_s: 1800,
            transcode_timeout_s: 3600,
            log: "info".to_string(),
        }
    }
}

impl Config {
    /// Load from `config.toml` (when present) and the environment.
    pub fn load() -> anyhow::Result<Self> {
        let mut config: Config = Figment::from(Serialized::defaults(Config::default()))
            .merge(Toml::file("config.toml"))
            .merge(Env::prefixed("MEDIA_"))
            .extract()?;

        config.normalize();
        Ok(config)
    }

    /// Empty strings from the environment mean "unset".
    fn normalize(&mut self) {
        self.ytdlp = self.ytdlp.take().filter(|p| !p.as_os_str().is_empty());
        self.ffmpeg = self.ffmpeg.take().filter(|p| !p.as_os_str().is_empty());
        self.cookies_file = self
            .cookies_file
            .take()
            .filter(|p| !p.as_os_str().is_empty());

        if self.cookies_from_browser.trim().is_empty() {
            self.cookies_from_browser = "none".to_string();
        }
        self.cookies_from_browser = self.cookies_from_browser.trim().to_ascii_lowercase();

        if self.max_concurrent == 0 {
            self.max_concurrent = 1;
        }
        if self.max_duration_s == 0 {
            self.max_duration_s = 7200;
        }
        if self.fetch_timeout_s == 0 {
            self.fetch_timeout_s = 1800;
        }
        if self.transcode_timeout_s == 0 {
            self.transcode_timeout_s = 3600;
        }
    }

    /// Temporary workspace, swept at startup.
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join(".tmp")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let config = Config::default();
        assert_eq!(config.root, default_root());
        assert_eq!(config.cookies_from_browser, "chrome");
        assert_eq!(config.max_concurrent, 2);
        assert_eq!(config.tmp_dir(), default_root().join(".tmp"));
    }

    #[test]
    fn normalize_drops_empty_paths() {
        let mut config = Config {
            ytdlp: Some(PathBuf::from("")),
            ffmpeg: Some(PathBuf::from("")),
            cookies_file: Some(PathBuf::from("")),
            cookies_from_browser: "  ".to_string(),
            max_concurrent: 0,
            ..Config::default()
        };
        config.normalize();
        assert!(config.ytdlp.is_none());
        assert!(config.ffmpeg.is_none());
        assert!(config.cookies_file.is_none());
        assert_eq!(config.cookies_from_browser, "none");
        assert_eq!(config.max_concurrent, 1);
    }
}
