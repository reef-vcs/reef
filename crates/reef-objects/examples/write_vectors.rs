//! Writes `tests/vectors/chunking.json` and `tests/vectors/objects.json` from the crate's
//! implementation: `cargo run -p reef-objects --example write_vectors`.

#[path = "../tests/common/mod.rs"]
mod common;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors");
    std::fs::create_dir_all(&dir)?;
    write(&dir.join("chunking.json"), &common::chunking_file())?;
    write(&dir.join("objects.json"), &common::objects_file())?;
    Ok(())
}

fn write<T: serde::Serialize>(path: &std::path::Path, value: &T) -> std::io::Result<()> {
    let mut text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    text.push('\n');
    std::fs::write(path, text)
}
