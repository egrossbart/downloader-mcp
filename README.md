# downloader-mcp

**A Rust MCP server that turns a link and a spoken order into a finished media file** — download, probe, trim, convert, join, normalize. FFmpeg is linked as a library, not spawned as a process.

![Rust](https://img.shields.io/badge/rust-edition_2024-000000?logo=rust&logoColor=white)
![MCP](https://img.shields.io/badge/MCP-rmcp_3.10-6E4AFF)
![FFmpeg](https://img.shields.io/badge/FFmpeg-9.0.1_linked-007808?logo=ffmpeg&logoColor=white)
![Tools](https://img.shields.io/badge/tools-8-6E4AFF)
![Tests](https://img.shields.io/badge/tests-54_passing-2ea043)
![License](https://img.shields.io/badge/license-PolyForm_Shield_1.0.0-blue)
![Status](https://img.shields.io/badge/status-shipped-2ea043)

---

> **One call, one file.**
>
> The agent sends a URL and a specification, and receives an absolute path to a
> file in the requested container, the requested segment, the requested quality.
> Downloading is the first stage of the pipeline, and the pipeline is the product.

---

## What works today

| Piece | State |
| --- | --- |
| `media_fetch` — URL to file, trimmed in one pass | ✅ |
| `media_probe` — local file or URL metadata | ✅ |
| `media_trim` — stream copy or frame-accurate re-encode | ✅ |
| `media_convert` — container, codec, bitrate, rate, channels | ✅ |
| `media_extract_audio` — video to audio | ✅ |
| `media_concat` — audio and video joins, optional crossfade | ✅ |
| `media_normalize` — two-pass EBU R128 | ✅ |
| `media_health` — offline preflight | ✅ |

Eight tools. Every one is an explicit act: the server has no schedule, no
background worker, and never starts work on its own.

## Quick start

```bash
cargo build --release
```

FFmpeg 9 headers must be present (`brew install ffmpeg`). `yt-dlp` must be on
`PATH` for `media_fetch`; everything else runs without it.

### Wire it into CHA0S AOE

`~/.config/cha0s/settings.json`, root-level key — zero changes to the AOE itself:

```jsonc
"context_servers": {
  "downloader": {
    "enabled": true,
    "remote": false,
    "command": "/abs/path/to/downloader-mcp/target/release/downloader-mcp",
    "args": [],
    "env": {
      "MEDIA_COOKIES_FROM_BROWSER": "chrome",
      "MEDIA_LOG": "info"
    },
    "timeout": 3600
  }
}
```

Tools appear as `mcp:downloader:<tool>`. The profile needs
`enable_all_context_servers: true` (or the tool named in its preset) before it
sees them.

There is no output folder to configure: every job carries `dest`, the absolute
folder the result goes into. It is created when missing, and the scratch
workspace stays in `dest/.tmp`.

## The one call that matters

```jsonc
{"dest": "/Users/you/Videos", "url": "https://youtu.be/…", "format": "wav", "start": "03:00", "end": "05:00"}
```

→ one file, exactly 120.000 seconds, absolute path in the response.

`start` and `end` accept `SS`, `MM:SS`, `HH:MM:SS` and `HH:MM:SS.mmm`. The
interval is **half-open**: `03:00 → 05:00` is 120 seconds, not 121.

## Design in three lines

- **Rust owns the pipeline.** Server, timing, containers, trimming, joining, normalization — one binary, one language.
- **FFmpeg is a library.** `ffmpeg-next` links libav\* into the binary. The media engine is a function call, not a subprocess.
- **Python lives in exactly one place.** `yt-dlp` handles URL extraction behind one module, and is the only external process the server ever starts.

## Requirements

- Rust 1.88+ (edition 2024)
- FFmpeg 9 development headers — the server links libavcodec, libavformat, libavutil, libswresample
- `yt-dlp` on `PATH`, for `media_fetch` only. A build older than 90 days stops understanding YouTube; `media_health` reports its age

## Tests

```bash
cargo test     # 54 passing
make smoke     # end-to-end through the release binary: handshake, tools, health
```

Video tests generate their own fixtures with `ffmpeg -f lavfi` and skip
themselves when `ffmpeg` or `libx264` is unavailable.

## Performance

Measured on an M5 Pro, 1080p H.264 source, 10 s segment:

| Path | Time | Note |
| --- | --- | --- |
| Re-encode through the server (libx264) | 534 ms | 19× realtime |
| Re-encode through the ffmpeg CLI | 510 ms | reference |
| `h264_videotoolbox` | 690 ms | slower, 7× larger file; not used |

## Docs

`ARCHITECTURE.md` — the code map: data model, tool surface, response contract, safety limits, roadmap.

## License

[PolyForm Shield 1.0.0](LICENSE) — source-available. Read it, run it, modify it,
redistribute it; do not use it to ship a product that competes with this software
or with a product the licensor provides using it.

Required Notice: Copyright 2026 Eugene Grossbart (https://github.com/egrossbart)
