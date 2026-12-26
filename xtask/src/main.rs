#![allow(dead_code)]

mod build;
mod model;
mod proc_metrics;
mod render_html;
mod render_term;
mod runner;
mod stats;
mod suites;

use anyhow::Result;
use clap::{Parser, Subcommand};
use model::{PinMode, SuiteName, VerificationPolicy};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "bench-e2e",
    about = "End-to-end benchmark harness for nntp-proxy"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run an interleaved A/B benchmark between two git refs or binary paths.
    Compare {
        base: String,
        cand: String,
        #[arg(long, value_enum, default_value_t = SuiteName::Standard)]
        suite: SuiteName,
        #[arg(long = "case")]
        cases: Vec<String>,
        #[arg(long)]
        pairs: Option<usize>,
        #[arg(long, value_enum)]
        verify: Option<VerificationPolicy>,
        #[arg(long, value_enum, default_value_t = PinMode::None)]
        pin: PinMode,
        #[arg(long)]
        no_native: bool,
        #[arg(long)]
        nntpbench: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Run a single-target benchmark or raw generator ceiling (--direct).
    Run {
        #[arg(default_value = "HEAD")]
        target: String,
        #[arg(long, value_enum, default_value_t = SuiteName::Standard)]
        suite: SuiteName,
        #[arg(long = "case")]
        cases: Vec<String>,
        #[arg(long)]
        pairs: Option<usize>,
        #[arg(long, value_enum)]
        verify: Option<VerificationPolicy>,
        #[arg(long, value_enum, default_value_t = PinMode::None)]
        pin: PinMode,
        #[arg(long)]
        direct: bool,
        #[arg(long)]
        no_native: bool,
        #[arg(long)]
        nntpbench: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Re-render terminal, Markdown, and HTML reports from saved summary.json files.
    Report {
        path: PathBuf,
        #[arg(long)]
        diff: Option<PathBuf>,
        #[arg(long)]
        markdown: bool,
    },
    /// Remove cached binaries, stale worktrees, and benchmark result artifacts.
    Clean {
        #[arg(long)]
        keep_results: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let _ = cli.command;
    anyhow::bail!("xtask CLI not wired yet")
}
