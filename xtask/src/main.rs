mod build;
mod model;
mod proc_metrics;
mod render_html;
mod render_term;
mod runner;
mod stats;
mod suites;

use anyhow::{Context, Result};
use build::BuildOptions;
use clap::{Parser, Subcommand};
use model::{
    BenchmarkReport, PinMode, REPORT_SCHEMA_VERSION, ReportPayload, SuiteName, VerificationPolicy,
};
use runner::RunContext;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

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

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self> {
        let now_ns = OffsetDateTime::now_utc().unix_timestamp_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{now_ns}", std::process::id()));
        fs::create_dir_all(&path)
            .with_context(|| format!("failed to create temporary run dir {}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn use_color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn current_command_string() -> String {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        "cargo bench-e2e".to_owned()
    } else {
        format!("cargo bench-e2e {}", args.join(" "))
    }
}

fn timestamp_utc_and_slug() -> (String, String) {
    let now = OffsetDateTime::now_utc();
    let rfc3339 = now
        .format(&Rfc3339)
        .unwrap_or_else(|_| format!("{}", now.unix_timestamp()));
    let slug = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    );
    (rfc3339, slug)
}

fn sanitize_slug(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(24)
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "target".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn resolve_summary_path(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join("summary.json")
    } else {
        path.to_path_buf()
    }
}

fn load_report(path: &Path) -> Result<BenchmarkReport> {
    let summary_path = resolve_summary_path(path);
    let raw = fs::read_to_string(&summary_path)
        .with_context(|| format!("failed to read report JSON {}", summary_path.display()))?;
    serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse report JSON {}", summary_path.display()))
}

fn write_report_artifacts(
    out_dir: &Path,
    report: &BenchmarkReport,
    markdown: &str,
    html: &str,
) -> Result<(PathBuf, PathBuf, PathBuf)> {
    fs::create_dir_all(out_dir)
        .with_context(|| format!("failed to create output dir {}", out_dir.display()))?;
    let json_path = out_dir.join("summary.json");
    let md_path = out_dir.join("summary.md");
    let html_path = out_dir.join("report.html");

    let json = serde_json::to_string_pretty(report).context("failed to serialize summary JSON")?;
    fs::write(&json_path, format!("{json}\n"))
        .with_context(|| format!("failed to write {}", json_path.display()))?;
    fs::write(&md_path, markdown)
        .with_context(|| format!("failed to write {}", md_path.display()))?;
    fs::write(&html_path, html)
        .with_context(|| format!("failed to write {}", html_path.display()))?;

    Ok((json_path, md_path, html_path))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Compare {
            base,
            cand,
            suite,
            cases,
            pairs,
            verify,
            pin,
            no_native,
            nntpbench,
            out,
        } => {
            let root = build::repo_root()?;
            let specs = suites::resolve_cases(suite, &cases, pairs, verify)?;
            let opts = BuildOptions {
                target_cpu_native: !no_native,
                ..BuildOptions::default()
            };

            eprintln!("==> resolving nntpbench...");
            let nb = build::resolve_nntpbench(&root, nntpbench.as_deref(), &opts)?;
            eprintln!("==> resolving base target '{base}'...");
            let base_bin = build::resolve_proxy_target(&root, &base, &opts)?;
            eprintln!("==> resolving candidate target '{cand}'...");
            let cand_bin = build::resolve_proxy_target(&root, &cand, &opts)?;

            let mut host = proc_metrics::collect_host_info();
            let pinning = proc_metrics::resolve_pinning(&host, pin, false)?;
            let temp_work = TempDirGuard::create("nntp-bench-run")?;
            let ctx = RunContext {
                host: &host,
                pinning: &pinning,
                nntpbench: &nb,
                work_dir: temp_work.path(),
            };

            let mut results = Vec::with_capacity(specs.len());
            for spec in &specs {
                eprintln!(
                    "==> comparing {} ({}, {} GiB, n={} pairs)...",
                    spec.name,
                    spec.transport.as_str(),
                    spec.transfer_gib,
                    spec.default_pairs
                );
                results.push(runner::run_compare_case(&ctx, spec, &base_bin, &cand_bin)?);
            }

            host.load_end = Some(proc_metrics::read_loadavg());
            let (timestamp_utc, slug) = timestamp_utc_and_slug();
            let base_slug = sanitize_slug(&base_bin.label);
            let cand_slug = sanitize_slug(&cand_bin.label);
            let out_dir = out.unwrap_or_else(|| {
                root.join("target/bench-results")
                    .join(format!("compare-{slug}-{base_slug}-vs-{cand_slug}"))
            });

            let mut report = BenchmarkReport {
                schema_version: REPORT_SCHEMA_VERSION,
                timestamp_utc,
                command: current_command_string(),
                host,
                pinning,
                nntpbench: nb,
                payload: ReportPayload::Compare {
                    base: base_bin,
                    cand: cand_bin,
                    cases: results,
                },
                warnings: Vec::new(),
            };
            report.warnings = stats::collect_report_warnings(&report);

            let markdown = render_term::render_markdown(&report);
            let html = render_html::render_html(&report, &markdown);
            let (json_path, md_path, html_path) =
                write_report_artifacts(&out_dir, &report, &markdown, &html)?;

            print!("{}", render_term::render_terminal(&report, use_color()));
            println!(
                "Artifacts:\n  HTML: {}\n  JSON: {}\n  MD:   {}",
                html_path.display(),
                json_path.display(),
                md_path.display()
            );
            Ok(())
        }
        Command::Run {
            target,
            suite,
            cases,
            pairs,
            verify,
            pin,
            direct,
            no_native,
            nntpbench,
            out,
        } => {
            let root = build::repo_root()?;
            let specs = suites::resolve_cases(suite, &cases, pairs, verify)?;
            let opts = BuildOptions {
                target_cpu_native: !no_native,
                ..BuildOptions::default()
            };

            eprintln!("==> resolving nntpbench...");
            let nb = build::resolve_nntpbench(&root, nntpbench.as_deref(), &opts)?;
            let target_bin = if direct {
                None
            } else {
                eprintln!("==> resolving target '{target}'...");
                Some(build::resolve_proxy_target(&root, &target, &opts)?)
            };

            let mut host = proc_metrics::collect_host_info();
            let pinning = proc_metrics::resolve_pinning(&host, pin, direct)?;
            let temp_work = TempDirGuard::create("nntp-bench-run")?;
            let ctx = RunContext {
                host: &host,
                pinning: &pinning,
                nntpbench: &nb,
                work_dir: temp_work.path(),
            };

            let mut results = Vec::with_capacity(specs.len());
            for spec in &specs {
                eprintln!(
                    "==> running {} ({}, {} GiB, n={})...",
                    spec.name,
                    if direct {
                        "direct"
                    } else {
                        spec.transport.as_str()
                    },
                    spec.transfer_gib,
                    spec.default_pairs
                );
                results.push(runner::run_single_case(
                    &ctx,
                    spec,
                    target_bin.as_ref(),
                    direct,
                )?);
            }

            host.load_end = Some(proc_metrics::read_loadavg());
            let (timestamp_utc, slug) = timestamp_utc_and_slug();
            let target_slug = if direct {
                "direct".to_owned()
            } else {
                target_bin
                    .as_ref()
                    .map_or_else(|| sanitize_slug(&target), |b| sanitize_slug(&b.label))
            };
            let out_dir = out.unwrap_or_else(|| {
                root.join("target/bench-results")
                    .join(format!("run-{slug}-{target_slug}"))
            });

            let mut report = BenchmarkReport {
                schema_version: REPORT_SCHEMA_VERSION,
                timestamp_utc,
                command: current_command_string(),
                host,
                pinning,
                nntpbench: nb,
                payload: ReportPayload::Single {
                    target: target_bin,
                    direct,
                    cases: results,
                },
                warnings: Vec::new(),
            };
            report.warnings = stats::collect_report_warnings(&report);

            let markdown = render_term::render_markdown(&report);
            let html = render_html::render_html(&report, &markdown);
            let (json_path, md_path, html_path) =
                write_report_artifacts(&out_dir, &report, &markdown, &html)?;

            print!("{}", render_term::render_terminal(&report, use_color()));
            println!(
                "Artifacts:\n  HTML: {}\n  JSON: {}\n  MD:   {}",
                html_path.display(),
                json_path.display(),
                md_path.display()
            );
            Ok(())
        }
        Command::Report {
            path,
            diff,
            markdown,
        } => {
            let report = if let Some(ref cand_path) = diff {
                let base_report = load_report(&path)?;
                let cand_report = load_report(cand_path)?;
                stats::diff_single_reports(&base_report, &cand_report)?
            } else {
                load_report(&path)?
            };

            let md = render_term::render_markdown(&report);
            if path.is_dir() && diff.is_none() {
                let html = render_html::render_html(&report, &md);
                let _ = write_report_artifacts(&path, &report, &md, &html)?;
            }

            if markdown {
                print!("{md}");
            } else {
                print!("{}", render_term::render_terminal(&report, use_color()));
            }
            Ok(())
        }
        Command::Clean { keep_results } => {
            let root = build::repo_root()?;
            let opts = BuildOptions::default();
            let results_dir = if keep_results {
                PathBuf::new()
            } else {
                root.join("target/bench-results")
            };
            build::clean_artifacts(&root, &opts.cache_dir, &results_dir)?;
            println!(
                "Cleaned benchmark cache ({}){}",
                opts.cache_dir.display(),
                if keep_results {
                    ""
                } else {
                    " and target/bench-results"
                }
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_slug_strips_path_and_special_chars() {
        assert_eq!(sanitize_slug("origin/main"), "origin-main");
        assert_eq!(sanitize_slug("///"), "target");
        assert_eq!(sanitize_slug("4e481198"), "4e481198");
    }

    #[test]
    fn resolve_summary_path_handles_file_and_dir() {
        let file = Path::new("/tmp/foo/summary.json");
        assert_eq!(
            resolve_summary_path(file),
            PathBuf::from("/tmp/foo/summary.json")
        );
    }

    #[test]
    fn cli_parses_compare_with_cases_and_pairs() {
        let cli = Cli::try_parse_from([
            "bench-e2e",
            "compare",
            "ec96e528",
            "HEAD",
            "--case",
            "plain-8-32-32",
            "--case",
            "tls-4-16-16",
            "--pairs",
            "5",
        ])
        .unwrap();
        match cli.command {
            Command::Compare {
                base,
                cand,
                cases,
                pairs,
                ..
            } => {
                assert_eq!(base, "ec96e528");
                assert_eq!(cand, "HEAD");
                assert_eq!(cases, vec!["plain-8-32-32", "tls-4-16-16"]);
                assert_eq!(pairs, Some(5));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
