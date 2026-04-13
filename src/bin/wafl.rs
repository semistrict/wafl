use std::path::PathBuf;

use clap::Parser;
use wafl::config::{BitmapMode, Features, TransformConfig};

#[derive(Parser)]
#[command(name = "wafl", about = "Instrument wasm binaries with uffd-style memory fault interception")]
struct Cli {
    /// Input wasm file.
    input: PathBuf,

    /// Output wasm file.
    #[arg(short, long)]
    output: PathBuf,

    /// Page size in bytes (power of two, >= 16).
    #[arg(long, default_value = "4096")]
    page_size: u32,

    /// Bitmap storage mode: separate, same-low, same-high.
    #[arg(long, default_value = "separate")]
    bitmap_mode: String,

    /// Enable missing-page fault interception.
    #[arg(long, default_value = "true")]
    missing: bool,

    /// Enable write-protect fault interception.
    #[arg(long)]
    write_protect: bool,

    /// Enable passive read-access tracking.
    #[arg(long)]
    track_reads: bool,

    /// Enable passive write-access tracking.
    #[arg(long)]
    track_writes: bool,

    /// Only instrument stores (skip loads entirely).
    #[arg(long)]
    stores_only: bool,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let bitmap_mode = match cli.bitmap_mode.as_str() {
        "separate" => BitmapMode::SeparateMemory,
        "same-low" => BitmapMode::SameMemoryLow,
        "same-high" => BitmapMode::SameMemoryHigh,
        other => anyhow::bail!("unknown bitmap mode: {other}"),
    };

    let config = TransformConfig {
        page_size: cli.page_size,
        bitmap_mode,
        features: Features {
            missing: cli.missing,
            write_protect: cli.write_protect,
            passive_read_tracking: cli.track_reads,
            passive_write_tracking: cli.track_writes,
        },
        stores_only: cli.stores_only,
    };

    let input = std::fs::read(&cli.input)?;
    let output = wafl::transform(&input, &config)?;
    std::fs::write(&cli.output, output)?;

    Ok(())
}
