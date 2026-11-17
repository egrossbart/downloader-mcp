//! URL extraction. `yt-dlp` is the living implementation; it sits behind this
//! module and nowhere else.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

use crate::config::Config;
use crate::domain::spec::Format;
use crate::domain::time::TimeRange;

/// Days after which a `yt-dlp` build stops understanding YouTube.
const STALE_DAYS: i64 = 90;

/// Only plain http(s) URLs reach yt-dlp. Anything else (`--exec=...`, `file://`)
/// is refused before it can be read as an option.
fn check_url(url: &str) -> Result<()> {
    if !is_http_url(url) || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("only http(s) URLs without whitespace are accepted");
    }
    Ok(())
}

/// Prefer streams that already fit the container; fall back to anything.
fn format_selector(format: Format) -> &'static str {
    match format {
        Format::Mp4 | Format::Mkv => "bv*[vcodec^=avc1]+ba[acodec^=mp4a]/bv*+ba/b",
        Format::Webm => "bv*[vcodec^=vp9]+ba[acodec^=opus]/bv*+ba/b",
        _ => "ba/b",
    }
}

/// True for `http://` and `https://` prefixes, case-insensitive.
pub fn is_http_url(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub struct YtDlp {
    binary: PathBuf,
    cookies_from_browser: String,
    cookies_file: Option<PathBuf>,
}

impl YtDlp {
    pub fn resolve(config: &Config) -> Result<Self> {
        let binary = match &config.ytdlp {
            Some(path) => path.clone(),
            None => which("yt-dlp").context(
                "yt-dlp is not on PATH; install it or set MEDIA_YTDLP to its absolute path",
            )?,
        };
        Ok(Self {
            binary,
            cookies_from_browser: config.cookies_from_browser.clone(),
            cookies_file: config.cookies_file.clone(),
        })
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// Version string as printed by `yt-dlp --version`.
    pub fn version(&self) -> Option<String> {
        let output = std::process::Command::new(&self.binary)
            .arg("--version")
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Age of the build in days, when the version is a `YYYY.MM.DD` stamp.
    pub fn age_days(&self) -> Option<i64> {
        let version = self.version()?;
        let mut parts = version.split('.');
        let year: i32 = parts.next()?.parse().ok()?;
        let month: u32 = parts.next()?.parse().ok()?;
        let day: u32 = parts.next()?.parse().ok()?;

        let released = chrono_like_date(year, month, day)?;
        let today_seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs() as i64;
        let today_days = today_seconds / 86_400;
        Some(today_days - released)
    }

    pub fn is_stale(&self) -> bool {
        self.age_days().is_some_and(|days| days > STALE_DAYS)
    }

    /// Metadata for a URL, without downloading the media.
    pub async fn metadata(
        &self,
        url: &str,
        timeout: Duration,
    ) -> Result<crate::domain::report::ProbeReport> {
        check_url(url)?;
        let started = std::time::Instant::now();
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .kill_on_drop(true)
            .arg("--no-warnings")
            .arg("--no-playlist")
            .arg("--skip-download")
            .arg("--dump-single-json")
            .arg("--remote-components")
            .arg("ejs:github");

        if let Some(cookies) = &self.cookies_file {
            command.arg("--cookies").arg(cookies);
        } else if self.cookies_from_browser != "none" {
            command
                .arg("--cookies-from-browser")
                .arg(&self.cookies_from_browser);
        }

        command.arg("--").arg(url);

        let output = tokio::time::timeout(timeout, command.output())
            .await
            .map_err(|_| anyhow::anyhow!("yt-dlp metadata exceeded {}s", timeout.as_secs()))?
            .context("cannot run yt-dlp")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let last = stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("yt-dlp metadata failed")
                .to_string();
            return Err(anyhow::anyhow!("{}", explain(&last)));
        }

        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).context("yt-dlp returned malformed JSON")?;

        let title = value
            .get("title")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        let duration_s = value
            .get("duration")
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0);
        let format = value
            .get("ext")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown")
            .to_string();

        let mut streams = Vec::new();
        if let Some(formats) = value.get("formats").and_then(|value| value.as_array()) {
            for (index, entry) in formats.iter().enumerate() {
                let acodec = entry
                    .get("acodec")
                    .and_then(|value| value.as_str())
                    .unwrap_or("none");
                let vcodec = entry
                    .get("vcodec")
                    .and_then(|value| value.as_str())
                    .unwrap_or("none");
                let (kind, codec) = match (acodec, vcodec) {
                    ("none", "none") => continue,
                    (_, "none") => ("audio", acodec),
                    ("none", _) => ("video", vcodec),
                    _ => ("video", vcodec),
                };
                streams.push(crate::domain::report::StreamInfo {
                    index: index as u32,
                    kind: kind.to_string(),
                    codec: codec.to_string(),
                    bitrate: entry
                        .get("abr")
                        .or_else(|| entry.get("tbr"))
                        .and_then(|value| value.as_f64())
                        .map(|kbps| format!("{}k", kbps.round() as u64)),
                    sample_rate: entry
                        .get("asr")
                        .and_then(|value| value.as_u64())
                        .map(|rate| rate as u32),
                    channels: entry
                        .get("audio_channels")
                        .and_then(|value| value.as_u64())
                        .map(|channels| channels as u32),
                    width: entry
                        .get("width")
                        .and_then(|value| value.as_u64())
                        .map(|width| width as u32),
                    height: entry
                        .get("height")
                        .and_then(|value| value.as_u64())
                        .map(|height| height as u32),
                    fps: entry.get("fps").and_then(|value| value.as_f64()),
                });
            }
        }

        Ok(crate::domain::report::ProbeReport {
            ok: true,
            target: url.to_string(),
            title,
            duration_s,
            format,
            streams,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Download `url` into `dest_dir` and return the produced file.
    pub async fn fetch(
        &self,
        url: &str,
        format: Format,
        range: Option<TimeRange>,
        dest_dir: &Path,
        timeout: Duration,
        max_duration_s: u64,
    ) -> Result<(PathBuf, Option<String>)> {
        check_url(url)?;
        let template = dest_dir.join("%(id)s.%(ext)s");
        let mut command = tokio::process::Command::new(&self.binary);

        command
            .kill_on_drop(true)
            .arg("--no-warnings")
            .arg("--no-progress")
            .arg("--newline")
            .arg("--no-playlist")
            .arg("--remote-components")
            .arg("ejs:github")
            .arg("-o")
            .arg(&template)
            .arg("--print")
            .arg("after_move:filepath");
        // The ceiling guards what is written, not the source: a three-hour video
        // with a thirty-second range is a thirty-second job.
        let filter = match range {
            Some(_) => "!is_live".to_string(),
            None => format!("!is_live & duration<=?{max_duration_s}"),
        };
        command.arg("--match-filter").arg(filter);
        // The downloaded stream often carries no title tag; ask the extractor.
        command.arg("--print").arg("after_move:__TITLE__%(title)s");

        command.arg("-f").arg(format_selector(format));

        // `--download-sections` pads the cut to the surrounding keyframes
        // (a 120s request came back as 130s), so the segment is cut here, in
        // the engine, where the boundary is sample-accurate.
        let _ = range;

        if let Some(cookies) = &self.cookies_file {
            command.arg("--cookies").arg(cookies);
        } else if self.cookies_from_browser != "none" {
            command
                .arg("--cookies-from-browser")
                .arg(&self.cookies_from_browser);
        }

        command.arg("--").arg(url);

        let output = tokio::time::timeout(timeout, command.output())
            .await
            .map_err(|_| anyhow::anyhow!("yt-dlp exceeded {}s", timeout.as_secs()))?
            .context("cannot run yt-dlp")?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() {
            let last = stderr
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("yt-dlp failed without a message")
                .to_string();
            return Err(anyhow::anyhow!("{}", explain(&last)));
        }

        if stdout.contains("does not pass filter") || stderr.contains("does not pass filter") {
            bail!(
                "source skipped: live stream or longer than MEDIA_MAX_DURATION_S={max_duration_s}s"
            );
        }

        let title = stdout
            .lines()
            .map(str::trim)
            .find_map(|line| line.strip_prefix("__TITLE__"))
            .map(str::to_string)
            .filter(|title| !title.trim().is_empty());

        let produced = stdout
            .lines()
            .map(str::trim)
            .rfind(|line| line.starts_with('/') && Path::new(line).exists())
            .map(PathBuf::from);

        if let Some(path) = produced {
            return Ok((path, title));
        }

        // Fall back to the newest file in the destination directory.
        let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
        for entry in std::fs::read_dir(dest_dir).context("cannot list the temp directory")? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let modified = entry.metadata()?.modified()?;
            if newest.as_ref().is_none_or(|(best, _)| modified > *best) {
                newest = Some((modified, path));
            }
        }

        match newest {
            Some((_, path)) => Ok((path, title)),
            None => bail!(
                "yt-dlp produced no file: the source is live or longer than MEDIA_MAX_DURATION_S={max_duration_s}s, or the extractor found nothing"
            ),
        }
    }
}

/// Turn a raw `yt-dlp` failure into a checkable cause.
fn explain(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("sign in to confirm") || lower.contains("not a bot") {
        return format!(
            "{message}\nHINT: YouTube requires a session. Sign into youtube.com in the browser named by MEDIA_COOKIES_FROM_BROWSER, or set MEDIA_COOKIES_FILE."
        );
    }
    if lower.contains("requested format is not available") {
        return format!(
            "{message}\nHINT: the source offers no stream for this selector. Run media_probe on the URL to see what exists."
        );
    }
    if lower.contains("private video") || lower.contains("video unavailable") {
        return format!(
            "{message}\nHINT: the source refuses anonymous access; check the URL in a browser."
        );
    }
    message.to_string()
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Days since the Unix epoch for a calendar date, without pulling in `chrono`.
fn chrono_like_date(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from civil algorithm (Howard Hinnant).
    let y = if month <= 2 { year - 1 } else { year } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((month as i64) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + (day as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_matches_known_epochs() {
        assert_eq!(chrono_like_date(1970, 1, 1), Some(0));
        assert_eq!(chrono_like_date(2000, 1, 1), Some(10957));
        assert_eq!(chrono_like_date(2026, 11, 17), Some(20774));
    }

    #[test]
    fn civil_date_rejects_nonsense() {
        assert_eq!(chrono_like_date(2026, 13, 1), None);
        assert_eq!(chrono_like_date(2026, 1, 32), None);
    }

    #[test]
    fn explain_names_the_bot_wall() {
        let message = explain("ERROR: Sign in to confirm you're not a bot");
        assert!(message.contains("HINT:"));
        assert!(message.contains("MEDIA_COOKIES_FROM_BROWSER"));
    }

    #[test]
    fn explain_passes_other_errors_through() {
        assert_eq!(explain("ERROR: something else"), "ERROR: something else");
    }
}

#[cfg(test)]
mod url_tests {
    use super::check_url;

    #[test]
    fn rejects_option_and_file_urls() {
        for bad in [
            "--exec=id",
            "-o x",
            "file:///etc/passwd",
            "ftp://x/y",
            "https://a b",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
        assert!(check_url("https://youtu.be/abc").is_ok());
    }
}
