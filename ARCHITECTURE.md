# downloader-mcp — Architecture

> The target product. This document is the contract the code is built toward.
> Everything described here ships. Everything else waits.

---

## 1. Product

**One MCP server that turns a link and a spoken order into a finished media file.**

The agent sends a URL and a specification, and receives an absolute path to a file
in the requested container, the requested segment, the requested quality.
Downloading is the first stage of the pipeline, and the pipeline is the product.

The scenario that defines the build:

> "grab me the song from this video, minute 3 to minute 5, as wav"

→ **one call** to `media_fetch`, one file on disk, exactly 120.000 seconds.

The second scenario:

> "take these three pieces and join them into one mp4"

→ `media_concat`, one file, sample-accurate.

---

## 2. Principles

| # | Principle | Consequence |
|---|---|---|
| P1 | **Rust owns the whole pipeline** | Server, timing, pipeline, containers, trimming, joining, normalization — all Rust. One binary, one language. |
| P2 | **FFmpeg is a library** | `ffmpeg-next` links libav\* into the binary. The media engine is a function call. |
| P3 | **Python lives in exactly one place** | `yt-dlp` handles URL extraction. It sits behind the `Downloader` trait, 200 lines, swappable by one implementation. |
| P4 | **One call, one result** | A typical order resolves in a single tool call. Granular tools exist for composition. |
| P5 | **Absolute paths always** | Every response carries an absolute path. Relative paths are a bug. |
| P6 | **Errors name a checkable cause** | Every failure carries a `hint` pointing at something the operator can verify. |
| P7 | **The destination is named per call** | Every job carries `dest`; the server has no media root and no default folder. |

---

## 3. Stack

Versions are pinned and verified on the operator's machine (macOS, Apple Silicon).

| Layer | Crate | Version | Notes |
|---|---|---|---|
| MCP server | `rmcp` | 3.10 | features: `server`, `macros`, `transport-io` |
| Runtime | `tokio` | 1 | `rt-multi-thread`, `macros`, `process`, `sync`, `time`, `fs` |
| Schemas | `schemars` | 1.0 | JSON Schema generated from structs |
| Serialization | `serde` / `serde_json` | 1 | |
| Config | `figment` | 0.10 | `toml` + `env` |
| Logging | `tracing` / `tracing-subscriber` | 0.1 / 0.3 | **stderr**, stdio stays clean |
| Errors | `anyhow` / `thiserror` | 1 / 2 | |
| **Media engine** | **`ffmpeg-next`** | **9.1** | links `ffmpeg-sys-next` 9.1.1 |
| Extraction | `yt-dlp` (external) | ≥ 2026.10 | behind the `Downloader` trait |

### Verified on this machine

```
FFmpeg 9.0.1 · libavcodec 63.1.101 · libavformat 63.1.101 · libswresample 7.1.101
ffmpeg-sys-next 9.1.1 compiles against these headers
rustc 1.95.0 · cargo 1.95.0 · edition 2024
```

### Selection rationale

Each choice below wins on a concrete axis.

| Choice | Why it wins |
|---|---|
| `ffmpeg-next` | One linked library covers decode, encode, trim, join, mux and probe. Frame-accurate, maintained weekly (9.1.0 released 2026-11-11). |
| `yt-dlp` behind a trait | The living YouTube extractor, released every two weeks by a large maintainer team. Isolation keeps the swap to one file. |
| `rmcp` 3.10 | The proven pattern from `avatar-media-mcp`: `tool_router`, `tool_failure`, `not_yet`. |
| `schemars` 1.0 | Tool schemas derive from the same structs the code uses, so the contract stays single-source. |

---

## 4. Tree

```
downloader-mcp/
├── ARCHITECTURE.md          this document
├── README.md
├── LICENSE                  PolyForm Shield 1.0.0
├── Cargo.toml
├── Makefile                 fmt, lint, test, release, smoke
├── .env.example
├── src/
│   ├── main.rs              entry point: stdio, tracing, tool_router, tool schemas
│   ├── lib.rs               module surface for the integration tests
│   ├── config.rs            figment: env + toml → Config
│   ├── domain/
│   │   ├── mod.rs
│   │   ├── time.rs          TimeRange: parse, validate, half-open interval
│   │   ├── spec.rs          Format, Quality, MediaSpec
│   │   └── report.rs        MediaReport, ProbeReport, HealthReport
│   ├── infra/
│   │   ├── mod.rs
│   │   ├── paths.rs         resolve_dest, confine_output, reserve_output, job_tmp
│   │   ├── probe.rs         ffmpeg-next: metadata for a local file
│   │   ├── transcode.rs     decode → resample → encode → mux; trim; audio join
│   │   ├── video.rs         copy_segment, reencode_video, concat_video, deliver_video
│   │   └── ytdlp.rs         URL extraction, the only place Python appears
│   └── tools/
│       ├── mod.rs           MediaContext, scaled timeouts
│       ├── fetch.rs         media_fetch
│       ├── probe.rs         media_probe
│       ├── trim.rs          media_trim
│       ├── convert.rs       media_convert, media_extract_audio
│       ├── concat.rs        media_concat
│       ├── normalize.rs     media_normalize
│       └── health.rs        media_health
├── tests/
│   ├── audio_roundtrip.rs   every format, trimmed and full; join; crossfade; cancel
│   └── video_copy.rs        copy, re-encode, remux, video join, codec delivery
├── scripts/
│   └── smoke.py             end-to-end through the release binary
└── examples/
    ├── probe_check.rs
    ├── trim_check.rs
    ├── copy_check.rs
    └── frame_debug.rs
```

---

## 5. Data model

### 5.1 `TimeRange`

The one place where a silent wrong answer is possible. Pinned hard.

```rust
pub struct TimeRange { pub start: Duration, pub end: Option<Duration> }
```

| Rule | Value |
|---|---|
| Accepted formats | `SS`, `SS.mmm`, `MM:SS`, `HH:MM:SS`, `HH:MM:SS.mmm` |
| Semantics | **half-open** `[start, end)` |
| "minute 3 to minute 5" | `03:00` → `05:00`, exactly 120.000 s |
| `end` alone | starts at zero |
| `start` alone | runs to the end |
| `end <= start` | `invalid_params`, with the reason in the text |
| `start` past the duration | `invalid_params`, carrying the actual duration |

### 5.2 `MediaSpec`

```rust
pub struct MediaSpec {
    pub kind: MediaKind,        // Audio | Video
    pub format: Format,         // Mp3 | Wav | Flac | M4a | Opus | Mp4 | Mkv | Webm
    pub quality: Quality,       // Best | Bitrate(kbps) | Lossless
    pub range: Option<TimeRange>,
    pub name: Option<String>,   // without extension; sanitized
}
```

### 5.3 `MediaReport`

```rust
pub struct MediaReport {
    pub ok: bool,
    pub path: String,           // absolute, always
    pub duration_s: f64,
    pub size_bytes: u64,
    pub format: String,
    pub codec: String,
    pub bitrate: Option<String>,
    pub mode_used: Mode,        // Copy | Reencode
    pub elapsed_ms: u64,
}
```

---

## 6. Tool surface

| Tool | Purpose | Arguments | Returns |
|---|---|---|---|
| `media_fetch` | **primary.** URL → file, trimmed in one pass | `dest`, `url`, `format`, `bitrate`, `lossless`, `start`, `end`, `name` | `MediaReport` |
| `media_probe` | metadata for a URL or a file | `target` | `ProbeReport` |
| `media_trim` | cut a segment from a local file | `dest`, `path`, `start`, `end`, `mode` (`copy`\|`reencode`) | `MediaReport` |
| `media_convert` | change container, codec, bitrate, rate, channels | `dest`, `path`, `format`, `bitrate`, `samplerate`, `channels` | `MediaReport` |
| `media_extract_audio` | video → audio | `dest`, `path`, `format`, `bitrate` | `MediaReport` |
| `media_concat` | join N files, audio or video | `dest`, `paths[]`, `format`, `crossfade_ms` | `MediaReport` |
| `media_normalize` | loudness to EBU R128 | `dest`, `path`, `target_lufs`, `true_peak`, `format` | `MediaReport` |
| `media_health` | preflight, offline | — | `HealthReport` |

`dest` is a required absolute folder for every tool that writes a file. It is
created when missing, and the job's scratch workspace lives in `dest/.tmp`.

`media_convert` honours `samplerate` and `channels` on audio targets: the
resampler rebuilds the output layout, and a rate the target codec cannot carry
is refused with the supported list. On video targets both are refused — the
remux keeps the source streams.

### 6.1 `media_fetch` in detail

The download is the whole media; the segment is cut in the engine, so the
boundary is sample-accurate. `yt-dlp`'s own section extraction pads the cut to
the surrounding keyframes — a 120 s request came back as 130 s — so it is not
used.

Sequence:

1. `yt-dlp` with `--match-filter "!is_live & duration<=?MEDIA_MAX_DURATION_S"` → temp file in a per-job directory under `dest/.tmp/`. A source that is live or too long is refused before a byte of media moves.
2. `probe` the download → duration, streams.
3. Cut the segment in the engine: `transcode_audio` for audio targets, `copy_segment` for video targets.
4. `MediaReport`.

The per-job directory is removed by a `Drop` guard, including on panic and on
cancellation.

### 6.2 `media_trim` modes

| Mode | When | What it does |
|---|---|---|
| `copy` (default for video) | codec stays the same | repack without decode, milliseconds, cuts on keyframes |
| `reencode` (default for audio) | frame-accurate boundaries required | full decode → encode, slower, exact |

In `copy` mode the start moves **back** to the keyframe at or before `start`, so
the output may begin up to one GOP early, and timestamps are shifted so the
output begins at zero. `media_fetch` never takes this path when a range is set:
a requested segment is always cut frame-accurately.

---

## 7. Response contract

Success is one JSON object:

```json
{
  "ok": true,
  "path": "/Users/you/Videos/Ennio Morricone - The Thing [meU2gAU7Xss].wav",
  "duration_s": 120.0,
  "size_bytes": 21168044,
  "format": "wav",
  "codec": "pcm_s16le",
  "bitrate": "1411k",
  "mode_used": "copy",
  "elapsed_ms": 4210
}
```

Failure is the same shape, delivered inside an `isError` result so the model sees it:

```json
{
  "ok": false,
  "error": "yt-dlp exited 1: Sign in to confirm you're not a bot",
  "hint": "YouTube requires a session. Sign into youtube.com in Chrome, or set MEDIA_COOKIES_FROM_BROWSER."
}
```

`hint` names a **checkable** cause. A guess in `hint` is a bug.

---

## 8. Configuration

`.env.example`:

```dotenv
# Engines. Empty means: resolve from PATH.
MEDIA_YTDLP=

# Extraction
MEDIA_COOKIES_FROM_BROWSER=chrome   # chrome|safari|firefox|edge|brave|none
MEDIA_COOKIES_FILE=                 # Netscape cookies.txt; takes priority over the browser
MEDIA_MAX_DURATION_S=7200           # ceiling for a single file
MEDIA_MAX_CONCURRENT=2

# Timeouts
MEDIA_FETCH_TIMEOUT_S=1800
MEDIA_TRANSCODE_TIMEOUT_S=3600

# Logging
MEDIA_LOG=info
```

Source priority: env > `.env` > `config.toml` > defaults. `.env` is read from the
working directory; an MCP client that launches the binary from an unpredictable
cwd should set the variables in its own server config instead.

There is no output folder in the configuration: `dest` is passed with every job.

---

## 9. Safety and limits

| Threat | Measure |
|---|---|
| Writes outside `dest` | `resolve_dest` creates the folder; `confine_output` rejects `..` and any absolute path outside it |
| Reads of a missing or non-file target | `resolve_input`: canonicalize, require a regular file |
| Injection through a filename | sanitize to `[A-Za-z0-9 ._()[]-]`, cap at 180 bytes, cut on a UTF-8 boundary |
| Injection through a URL | `check_url`: http(s) only, no whitespace, `--` before the argument |
| Oversized sources | `--match-filter "!is_live & duration<=?MEDIA_MAX_DURATION_S"` in `yt-dlp`, before the download |
| Hung processes | `tokio::time::timeout` per stage, a cancel flag the engine polls, `kill_on_drop` on `yt-dlp` |
| Parallel overload | `Semaphore(MEDIA_MAX_CONCURRENT)` around every job, including URL probes |
| Disk litter | per-job `.tmp/` directory inside `dest`, with a `Drop` guard, swept at job start |

---

## 10. Performance targets

| Operation | Path | Target |
|---|---|---|
| Trim, same codec | stream copy | < 1 s at any length |
| Trim, frame-accurate | re-encode | ≈19× realtime (measured) |
| Trim, early exit | stops at the range end | proportional to the segment, not the file |
| Segment download | full download, cut in the engine | sample-accurate boundary |
| Join, audio | decode → resample → encode | ≈19× realtime (measured) |
| Probe | headers only | < 200 ms |

### Measured on M5 Pro (1080p H.264 source, 10 s segment, 2026-11-17)

| Path | Time | Note |
|---|---|---|
| Re-encode through the server (libx264) | 534 ms | 19× realtime |
| Re-encode through the ffmpeg CLI | 510 ms | reference |
| h264_videotoolbox | 690 ms | slower, 7× larger file; not used |

---

## 11. Roadmap

| Milestone | Content | Definition of done |
|---|---|---|
| **M0** | Skeleton: `Cargo.toml`, `main.rs`, `config.rs`, `media_health` | **Done.** The server answers over stdio; `media_health` reports encoders and muxers. |
| **M1** | `media_probe` + `media_trim` on a local file | **Done.** wav/mp3/mp4 trimming, both modes, `TimeRange` boundary tests green. |
| **M2** | `media_fetch` via `yt-dlp` | **Done.** "minute 3 to 5 as wav" in one call, 120.000 s. |
| **M3** | `media_convert`, `media_extract_audio`, `media_normalize` | **Done.** Convert, extract, and two-pass EBU R128 normalization. |
| **M4** | `media_concat`, `crossfade_ms` | **Done.** Audio joins with an optional crossfade; video joins follow the first input's frame size and rate. |
| **M5** | `rmcp` 0.3 → 3.x migration | **Done.** `rmcp` 3.10, tool surface unchanged. |

---

## 12. Product boundaries

The product is a local file transformer shipped as a single binary.

- **Scope:** one URL or one local path in, one finished file out.
- **Surface:** MCP over stdio, eight tools, JSON in and JSON out.
- **Storage:** the destination folder the caller names in `dest`.
- **Extraction:** delegated to `yt-dlp`, the living implementation, behind one trait.
- **Editing by timeline, effects and titles:** the domain of `avatar-media-mcp`.
- **Delivery:** a file on disk, ready for the agent to link.

---

## 13. Registration

`~/.config/cha0s/settings.json`:

```json
{
  "context_servers": {
    "downloader": {
      "command": "/abs/path/to/downloader-mcp/target/release/downloader-mcp",
      "args": [],
      "env": {
        "MEDIA_COOKIES_FROM_BROWSER": "chrome",
        "MEDIA_LOG": "info"
      },
      "timeout": 3600
    }
  }
}
```
