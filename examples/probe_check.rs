//! Manual probe check: `cargo run --example probe_check -- <path>`.

fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("usage: probe_check <path>");
    let report = downloader_mcp::infra::probe::probe_file(std::path::Path::new(&path))?;
    println!("{}", report.to_json());
    Ok(())
}
