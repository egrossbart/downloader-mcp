//! Manual stream-copy check:
//! `cargo run --example copy_check -- <input> <output> <format> [start] [end]`

use std::path::Path;

use downloader_mcp::domain::spec::Format;
use downloader_mcp::domain::time::TimeRange;
use downloader_mcp::infra::transcode;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let input = Path::new(&args[1]);
    let output = Path::new(&args[2]);
    let format = Format::parse(&args[3]).expect("unknown format");
    let start = args.get(4).map(String::as_str);
    let end = args.get(5).map(String::as_str);

    let range = TimeRange::parse(start, end)?;
    let report = transcode::copy_segment(input, output, format, range)?;
    println!("{}", report.to_json());
    Ok(())
}
