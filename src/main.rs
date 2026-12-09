use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use filmpack::archive::{self, MasterStatus, PackOptions, UnpackOptions, human};
use filmpack::format::{ArchiveMode, ArchiveReader};
use filmpack::media::Encoder;

#[derive(Parser)]
#[command(name = "filmpack", version, about = "Content-aware, verifiable film-set archives (.film)")]
struct Cli {
    /// Only print errors and the final summary.
    #[arg(short, long, global = true)]
    quiet: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pack a directory into a .film archive.
    Pack {
        dir: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        /// vault = bit-exact lossless; ship = HEVC proxies for video, everything else lossless.
        #[arg(long, value_enum)]
        mode: ArchiveMode,
        #[arg(long, default_value_t = 9, allow_negative_numbers = true,
              value_parser = clap::value_parser!(i32).range(-7..=22))]
        zstd_level: i32,
        /// .cube LUT burned into ship-mode proxies.
        #[arg(long)]
        lut: Option<PathBuf>,
        /// Proxy video encoder.
        #[arg(long, value_enum, default_value_t = Encoder::Cpu)]
        encoder: Encoder,
        /// Overwrite the output archive if it exists.
        #[arg(long)]
        force: bool,
    },
    /// Extract an archive, verifying every BLAKE3 hash.
    Unpack {
        archive: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        /// Only extract these archive paths (file or folder; repeatable).
        #[arg(long = "only", value_name = "PATH")]
        only: Vec<String>,
        /// Overwrite existing files.
        #[arg(long)]
        force: bool,
    },
    /// Show what an archive contains.
    Inspect {
        archive: PathBuf,
        /// Print the full manifest as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check original masters on disk against the hashes in an archive.
    VerifyMasters {
        archive: PathBuf,
        #[arg(long)]
        vault: PathBuf,
    },
}

fn run(cli: Cli) -> Result<bool> {
    match cli.cmd {
        Cmd::Pack { dir, output, mode, zstd_level, lut, encoder, force } => {
            let opts = PackOptions { mode, zstd_level, lut, encoder, force, quiet: cli.quiet };
            let r = archive::pack(&dir, &output, &opts)?;
            println!(
                "packed {} files ({} unique, {} deduplicated): {} -> {}  [{}]",
                r.files,
                r.unique_payloads,
                r.deduplicated,
                human(r.original_bytes),
                human(r.archive_bytes),
                output.display()
            );
            if !r.warnings.is_empty() {
                println!("{} warning(s):", r.warnings.len());
                for w in &r.warnings {
                    println!("  - {w}");
                }
            }
            Ok(true)
        }
        Cmd::Unpack { archive: a, output, only, force } => {
            let opts = UnpackOptions { only, force, quiet: cli.quiet };
            let r = archive::unpack(&a, &output, &opts)?;
            println!(
                "extracted {} files: {} verified bit-exact, {} proxies, {} manifest-only skipped",
                r.extracted,
                r.verified_bit_exact,
                r.proxies,
                r.skipped_manifest_only.len()
            );
            Ok(true)
        }
        Cmd::Inspect { archive: a, json } => {
            let r = ArchiveReader::open(&a)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r.manifest)?);
            } else {
                print!("{}", archive::inspect_text(&r));
            }
            Ok(true)
        }
        Cmd::VerifyMasters { archive: a, vault } => {
            let r = archive::verify_masters(&a, &vault, cli.quiet)?;
            println!(
                "verify-masters: {} ok, {} mismatched, {} missing",
                r.count(MasterStatus::Ok),
                r.count(MasterStatus::Mismatch),
                r.count(MasterStatus::Missing)
            );
            Ok(r.all_ok())
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}
