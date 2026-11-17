//! downloader-mcp — universal media MCP server.
//!
//! Rust owns the pipeline. FFmpeg is linked as a library, not spawned as a
//! process. `yt-dlp` handles URL extraction behind the `Downloader` trait.

pub mod config;
pub mod domain;
pub mod infra;
pub mod tools;
