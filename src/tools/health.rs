//! `media_health` — preflight, offline.

use std::path::Path;

use crate::domain::report::{Check, HealthReport};
use crate::infra::probe;
use crate::infra::ytdlp::YtDlp;
use crate::tools::MediaContext;

/// Encoders the server promises to provide.
const REQUIRED_ENCODERS: &[&str] = &[
    "libmp3lame",
    "aac",
    "flac",
    "libopus",
    "pcm_s16le",
    "libx264",
];

pub fn health(ctx: &MediaContext) -> HealthReport {
    probe::init();
    let started = std::time::Instant::now();
    let mut checks = Vec::new();

    let root = ctx.root().to_path_buf();
    let root_exists = root.is_dir();
    checks.push(Check {
        name: "media_root.exists".to_string(),
        status: if root_exists { "OK" } else { "FAIL" }.to_string(),
        detail: root.display().to_string(),
    });

    let writable = if root_exists {
        let probe_path = root.join(".write-probe");
        let ok = std::fs::write(&probe_path, b"ok").is_ok();
        let _ = std::fs::remove_file(&probe_path);
        ok
    } else {
        false
    };
    checks.push(Check {
        name: "media_root.writable".to_string(),
        status: if writable { "OK" } else { "FAIL" }.to_string(),
        detail: if writable {
            "writes succeed".to_string()
        } else {
            "cannot write under the media root".to_string()
        },
    });

    let ffmpeg_version = ffmpeg_version();
    checks.push(Check {
        name: "ffmpeg.linked".to_string(),
        status: "OK".to_string(),
        detail: ffmpeg_version.clone(),
    });

    let mut available = Vec::new();
    let mut missing = Vec::new();
    for name in REQUIRED_ENCODERS {
        match ffmpeg_next::codec::encoder::find_by_name(name) {
            Some(_) => available.push((*name).to_string()),
            None => missing.push((*name).to_string()),
        }
    }
    checks.push(Check {
        name: "ffmpeg.encoders".to_string(),
        status: if missing.is_empty() { "OK" } else { "WARN" }.to_string(),
        detail: if missing.is_empty() {
            format!("{} encoders present", available.len())
        } else {
            format!("missing: {}", missing.join(", "))
        },
    });

    let mut missing_mux = Vec::new();
    for name in [
        "mp3", "wav", "flac", "ipod", "opus", "mp4", "matroska", "webm",
    ] {
        let c = std::ffi::CString::new(name).unwrap();
        let found = unsafe {
            !ffmpeg_next::ffi::av_guess_format(c.as_ptr(), std::ptr::null(), std::ptr::null())
                .is_null()
        };
        if !found {
            missing_mux.push(name);
        }
    }
    checks.push(Check {
        name: "ffmpeg.muxers".to_string(),
        status: if missing_mux.is_empty() { "OK" } else { "WARN" }.to_string(),
        detail: if missing_mux.is_empty() {
            "all required muxers present".to_string()
        } else {
            format!("missing: {}", missing_mux.join(", "))
        },
    });

    let (ytdlp_version, ytdlp_age_days, ytdlp_status, ytdlp_detail) =
        match YtDlp::resolve(&ctx.config) {
            Ok(tool) => {
                let version = tool.version();
                let age = tool.age_days();
                let status = if tool.is_stale() { "WARN" } else { "OK" };
                let detail = match (&version, age) {
                    (Some(version), Some(age)) => {
                        if age > 90 {
                            format!("{version}, {age} days old — update it")
                        } else {
                            format!("{version}, {age} days old")
                        }
                    }
                    (Some(version), None) => version.clone(),
                    _ => "version unknown".to_string(),
                };
                (version, age, status.to_string(), detail)
            }
            Err(error) => (None, None, "FAIL".to_string(), error.to_string()),
        };
    checks.push(Check {
        name: "ytdlp.present".to_string(),
        status: ytdlp_status,
        detail: ytdlp_detail,
    });

    let cookies_ok = ctx.config.cookies_file.is_some() || ctx.config.cookies_from_browser != "none";
    checks.push(Check {
        name: "cookies.configured".to_string(),
        status: if cookies_ok { "OK" } else { "WARN" }.to_string(),
        detail: match &ctx.config.cookies_file {
            Some(path) => format!("cookies file: {}", path.display()),
            None => format!("browser: {}", ctx.config.cookies_from_browser),
        },
    });

    let ok = checks.iter().all(|check| check.status != "FAIL");

    HealthReport {
        ok,
        media_root: root.display().to_string(),
        media_root_writable: writable,
        ffmpeg_version,
        ffmpeg_codecs: available,
        ytdlp_version,
        ytdlp_age_days,
        cookies_from_browser: ctx.config.cookies_from_browser.clone(),
        checks,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

fn ffmpeg_version() -> String {
    unsafe {
        let pointer = ffmpeg_next::ffi::av_version_info();
        if pointer.is_null() {
            return "unknown".to_string();
        }
        std::ffi::CStr::from_ptr(pointer)
            .to_string_lossy()
            .to_string()
    }
}

/// True when `path` is readable as a regular file.
pub fn readable_file(path: &Path) -> bool {
    path.is_file()
}
