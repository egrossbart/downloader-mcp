//! downloader-mcp — MCP stdio server.
//!
//! Rust owns the pipeline. FFmpeg is linked as a library; `yt-dlp` handles URL
//! extraction behind one trait.

use std::sync::Arc;
use std::time::Duration;

use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    model::{CallToolResult, ContentBlock, Implementation, InitializeResult, ServerCapabilities},
    tool, tool_handler, tool_router,
};

use downloader_mcp::config::Config;
use downloader_mcp::domain::report::Failure;
use downloader_mcp::domain::spec::{Format, Quality};
use downloader_mcp::tools::MediaContext;
use downloader_mcp::tools::{concat, convert, fetch, health, normalize, probe, trim};

#[derive(schemars::JsonSchema, serde::Deserialize)]
struct FetchArgs {
    /// Absolute folder the finished file goes into. Created when missing.
    dest: String,
    /// Source URL.
    url: String,
    /// Target container: mp3, wav, flac, m4a, opus, mp4, mkv, webm.
    format: String,
    /// Audio or video bitrate in kbps. Omit for the format default.
    #[serde(default)]
    bitrate: Option<u32>,
    /// Keep the source bit depth (wav, flac).
    #[serde(default)]
    lossless: Option<bool>,
    /// Segment start: SS, MM:SS, HH:MM:SS or HH:MM:SS.mmm.
    #[serde(default)]
    start: Option<String>,
    /// Segment end, half-open: the file stops exactly here.
    #[serde(default)]
    end: Option<String>,
    /// Output file name without extension.
    #[serde(default)]
    name: Option<String>,
}

#[derive(schemars::JsonSchema, serde::Deserialize)]
struct ProbeArgs {
    /// A local path or an http(s) URL.
    target: String,
}

#[derive(schemars::JsonSchema, serde::Deserialize)]
struct TrimArgs {
    /// Absolute folder the cut file goes into. Created when missing.
    dest: String,
    /// Local file to cut.
    path: String,
    /// Segment start: SS, MM:SS, HH:MM:SS or HH:MM:SS.mmm.
    #[serde(default)]
    start: Option<String>,
    /// Segment end, half-open.
    #[serde(default)]
    end: Option<String>,
    /// `copy` repacks without decoding; `reencode` is frame-accurate.
    #[serde(default)]
    mode: Option<String>,
}

#[derive(schemars::JsonSchema, serde::Deserialize)]
struct ConvertArgs {
    /// Absolute folder the converted file goes into. Created when missing.
    dest: String,
    /// Local file to convert.
    path: String,
    /// Target container: mp3, wav, flac, m4a, opus, mp4, mkv, webm.
    format: String,
    /// Audio or video bitrate in kbps.
    #[serde(default)]
    bitrate: Option<u32>,
    /// Target sample rate in Hz.
    #[serde(default)]
    samplerate: Option<u32>,
    /// Target channel count.
    #[serde(default)]
    channels: Option<u32>,
}

#[derive(schemars::JsonSchema, serde::Deserialize)]
struct ExtractAudioArgs {
    /// Absolute folder the audio file goes into. Created when missing.
    dest: String,
    /// Local video file.
    path: String,
    /// Target audio container: mp3, wav, flac, m4a, opus.
    format: String,
    /// Audio bitrate in kbps.
    #[serde(default)]
    bitrate: Option<u32>,
}

#[derive(schemars::JsonSchema, serde::Deserialize)]
struct ConcatArgs {
    /// Absolute folder the joined file goes into. Created when missing.
    dest: String,
    /// Files to join, in order.
    paths: Vec<String>,
    /// Target audio container: mp3, wav, flac, m4a, opus.
    format: String,
    /// Crossfade length in milliseconds. Zero means a hard cut.
    #[serde(default)]
    crossfade_ms: Option<u32>,
}

#[derive(schemars::JsonSchema, serde::Deserialize)]
struct NormalizeArgs {
    /// Absolute folder the normalized file goes into. Created when missing.
    dest: String,
    /// Local file to normalize.
    path: String,
    /// Target loudness in LUFS.
    #[serde(default)]
    target_lufs: Option<f64>,
    /// True-peak ceiling in dBTP.
    #[serde(default)]
    true_peak: Option<f64>,
    /// Output format (default: the source's own, if audio).
    #[serde(default)]
    format: Option<String>,
}

#[derive(Clone)]
struct MediaServer {
    ctx: MediaContext,
}

/// A tool that ran and failed. MCP wants execution failures inside the tool
/// result (`isError`), where the model sees the text.
fn tool_failure(error: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        Failure::new(error.to_string()).to_json(),
    )])
}

fn parse_format(text: &str) -> Result<Format, McpError> {
    Format::parse(text).ok_or_else(|| {
        McpError::invalid_params(
            format!("unknown format `{text}`; use mp3, wav, flac, m4a, opus, mp4, mkv or webm"),
            None,
        )
    })
}

fn quality_of(bitrate: Option<u32>, lossless: Option<bool>) -> Quality {
    match (bitrate, lossless) {
        (Some(kbps), _) => Quality::Bitrate(kbps),
        (None, Some(true)) => Quality::Lossless,
        _ => Quality::Best,
    }
}

fn json<T: serde::Serialize>(value: &T) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[tool_router]
impl MediaServer {
    fn new(ctx: MediaContext) -> Self {
        Self { ctx }
    }

    /// Run blocking media work off the async runtime, under a deadline.
    async fn blocking<T, F>(&self, timeout: Duration, work: F) -> Result<T, CallToolResult>
    where
        T: Send + 'static,
        F: FnOnce() -> anyhow::Result<T> + Send + 'static,
    {
        let _permit = self.ctx.permits.acquire().await.map_err(tool_failure)?;
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = flag.clone();
        let handle = tokio::task::spawn_blocking(move || {
            downloader_mcp::infra::transcode::with_cancel(worker, work)
        });
        let joined = tokio::time::timeout(timeout, handle).await;
        if joined.is_err() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        match joined {
            Err(_) => Err(tool_failure(format!(
                "operation exceeded {}s",
                timeout.as_secs()
            ))),
            Ok(Err(join_error)) => Err(tool_failure(format!("worker task: {join_error}"))),
            Ok(Ok(Err(error))) => Err(tool_failure(format!("{error:#}"))),
            Ok(Ok(Ok(value))) => Ok(value),
        }
    }

    #[tool(
        description = "Download a URL and deliver it in the requested container, trimmed in one pass. `start`/`end` are half-open (minute 3 to minute 5 = 03:00 to 05:00, exactly 120s). Audio targets: mp3, wav, flac, m4a, opus. Video targets: mp4, mkv, webm. Returns JSON with an absolute path."
    )]
    async fn media_fetch(
        &self,
        rmcp::handler::server::wrapper::Parameters(args): rmcp::handler::server::wrapper::Parameters<
            FetchArgs,
        >,
    ) -> Result<CallToolResult, McpError> {
        let format = parse_format(&args.format)?;
        let quality = quality_of(args.bitrate, args.lossless);
        let ctx = self.ctx.clone();
        let started = std::time::Instant::now();

        let result = fetch::fetch(
            &ctx,
            &args.dest,
            &args.url,
            format,
            quality,
            args.start.as_deref(),
            args.end.as_deref(),
            args.name.as_deref(),
        )
        .await;

        match result {
            Ok(report) => {
                tracing::info!(
                    path = %report.path,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "media_fetch done"
                );
                json(&report)
            }
            Err(error) => Ok(tool_failure(format!("{error:#}"))),
        }
    }

    #[tool(
        description = "Metadata for a local file or an http(s) URL: duration, container, streams, codecs, bitrates. For a URL this reads the page metadata and downloads nothing."
    )]
    async fn media_probe(
        &self,
        rmcp::handler::server::wrapper::Parameters(args): rmcp::handler::server::wrapper::Parameters<
            ProbeArgs,
        >,
    ) -> Result<CallToolResult, McpError> {
        match probe::probe_target(&self.ctx, &args.target).await {
            Ok(report) => json(&report),
            Err(error) => Ok(tool_failure(format!("{error:#}"))),
        }
    }

    #[tool(
        description = "Cut a segment from a local file. `mode=copy` repacks without decoding (milliseconds) and starts at the keyframe at or before `start`, so it may begin up to one GOP early; `mode=reencode` is frame-accurate. The interval is half-open. Returns JSON with an absolute path."
    )]
    async fn media_trim(
        &self,
        rmcp::handler::server::wrapper::Parameters(args): rmcp::handler::server::wrapper::Parameters<
            TrimArgs,
        >,
    ) -> Result<CallToolResult, McpError> {
        let ctx = self.ctx.clone();
        let timeout =
            downloader_mcp::tools::timeout_for_paths(&ctx, std::slice::from_ref(&args.path)).await;
        let work = move || {
            trim::trim(
                &ctx,
                &args.dest,
                &args.path,
                args.start.as_deref(),
                args.end.as_deref(),
                args.mode.as_deref(),
            )
        };
        match self.blocking(timeout, work).await {
            Ok(report) => json(&report),
            Err(failure) => Ok(failure),
        }
    }

    #[tool(
        description = "Change container, codec, bitrate, sample rate or channel count. Audio targets re-encode; video targets remux into the new container."
    )]
    async fn media_convert(
        &self,
        rmcp::handler::server::wrapper::Parameters(args): rmcp::handler::server::wrapper::Parameters<
            ConvertArgs,
        >,
    ) -> Result<CallToolResult, McpError> {
        let format = parse_format(&args.format)?;
        let ctx = self.ctx.clone();
        let timeout =
            downloader_mcp::tools::timeout_for_paths(&ctx, std::slice::from_ref(&args.path)).await;
        let work = move || {
            convert::convert(
                &ctx,
                &args.dest,
                &args.path,
                format,
                args.bitrate,
                args.samplerate,
                args.channels,
            )
        };
        match self.blocking(timeout, work).await {
            Ok(report) => json(&report),
            Err(failure) => Ok(failure),
        }
    }

    #[tool(
        description = "Extract the soundtrack of a video into an audio container: mp3, wav, flac, m4a or opus."
    )]
    async fn media_extract_audio(
        &self,
        rmcp::handler::server::wrapper::Parameters(args): rmcp::handler::server::wrapper::Parameters<
            ExtractAudioArgs,
        >,
    ) -> Result<CallToolResult, McpError> {
        let format = parse_format(&args.format)?;
        let ctx = self.ctx.clone();
        let timeout =
            downloader_mcp::tools::timeout_for_paths(&ctx, std::slice::from_ref(&args.path)).await;
        let work = move || convert::extract_audio(&ctx, &args.dest, &args.path, format, args.bitrate);
        match self.blocking(timeout, work).await {
            Ok(report) => json(&report),
            Err(failure) => Ok(failure),
        }
    }

    #[tool(
        description = "Join several files into one. Audio inputs are decoded, resampled to a common rate and layout, and re-encoded, so the seams are sample-accurate; `crossfade_ms` overlaps the tail of one input with the head of the next. Video inputs follow the first file's frame size and rate."
    )]
    async fn media_concat(
        &self,
        rmcp::handler::server::wrapper::Parameters(args): rmcp::handler::server::wrapper::Parameters<
            ConcatArgs,
        >,
    ) -> Result<CallToolResult, McpError> {
        let format = parse_format(&args.format)?;
        let ctx = self.ctx.clone();
        let timeout = downloader_mcp::tools::timeout_for_paths(&ctx, &args.paths).await;
        let work = move || concat::concat(&ctx, &args.dest, &args.paths, format, args.crossfade_ms);
        match self.blocking(timeout, work).await {
            Ok(report) => json(&report),
            Err(failure) => Ok(failure),
        }
    }

    #[tool(
        description = "Normalize loudness (EBU R128, two-pass). Defaults: -16 LUFS, -1 dBTP ceiling. Gain is reduced if it would push the true peak over the ceiling (limited_by_peak). Writes a new file; the source is untouched."
    )]
    async fn media_normalize(
        &self,
        rmcp::handler::server::wrapper::Parameters(args): rmcp::handler::server::wrapper::Parameters<
            NormalizeArgs,
        >,
    ) -> Result<CallToolResult, McpError> {
        let ctx = self.ctx.clone();
        let timeout =
            downloader_mcp::tools::timeout_for_paths(&ctx, std::slice::from_ref(&args.path)).await;
        let work = move || {
            normalize::normalize(
                &ctx,
                &args.dest,
                &args.path,
                args.target_lufs,
                args.true_peak,
                args.format.as_deref(),
            )
        };
        match self.blocking(timeout, work).await {
            Ok(report) => json(&report),
            Err(failure) => Ok(failure),
        }
    }

    #[tool(
        description = "Preflight, offline: the linked FFmpeg version, the encoders this build provides, the yt-dlp version and its age, and the cookie source. No network calls."
    )]
    async fn media_health(&self) -> Result<CallToolResult, McpError> {
        let report = health::health(&self.ctx);
        json(&report)
    }
}

#[tool_handler]
impl ServerHandler for MediaServer {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let config = Config::load()?;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(config.log.clone())),
        )
        .with_writer(std::io::stderr)
        .init();

    tracing::info!(
        concurrency = config.max_concurrent,
        "downloader-mcp starting"
    );

    let server = MediaServer::new(MediaContext::new(config));
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
