use crate::model::{
    BenchmarkReport, BinaryProvenance, CaseCompareResult, CaseSingleResult, MetricStats, PinMode,
    ReportPayload, Verdict, WarningSeverity,
};
use crate::stats::collect_report_warnings;
use std::fmt::Write as _;

const BLOCK_EIGHTHS: [&str; 8] = ["▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];
const SPREAD_HALF_WIDTH: usize = 6;
const SHORT_REV_LEN: usize = 8;
const SHORT_SHA_LEN: usize = 12;

struct Palette {
    enabled: bool,
}

impl Palette {
    fn new(use_color: bool) -> Self {
        Self { enabled: use_color }
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    fn cyan(&self, text: &str) -> String {
        self.wrap("36", text)
    }

    fn green_bold(&self, text: &str) -> String {
        self.wrap("1;32", text)
    }

    fn red_bold(&self, text: &str) -> String {
        self.wrap("1;31", text)
    }

    fn yellow(&self, text: &str) -> String {
        self.wrap("33", text)
    }
}

pub fn render_terminal(report: &BenchmarkReport, use_color: bool) -> String {
    let pal = Palette::new(use_color);
    let mut out = String::new();

    render_header_box(&mut out, report, &pal);
    let _ = writeln!(out);

    match &report.payload {
        ReportPayload::Compare { cases, .. } => {
            render_compare_table(&mut out, cases, &pal);
        }
        ReportPayload::Single { direct, cases, .. } => {
            render_single_table(&mut out, *direct, cases, &pal);
        }
    }

    let _ = writeln!(out);
    render_warnings_terminal(&mut out, report, &pal);
    out
}

pub fn render_markdown(report: &BenchmarkReport) -> String {
    let mut out = String::new();

    match &report.payload {
        ReportPayload::Compare { base, cand, cases } => {
            let _ = writeln!(
                out,
                "### Benchmark comparison: `{}` → `{}`",
                format_provenance_short(base),
                format_provenance_short(cand)
            );
            let _ = writeln!(out);
            render_markdown_meta(&mut out, report, Some((base, cand)), None, false);
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "| Case | Base (MiB/s) | Cand (MiB/s) | Delta | Verdict | Proxy CPU (usr/sys) | Eff (MiB/cpu-s) |"
            );
            let _ = writeln!(out, "| :--- | ---: | ---: | ---: | :---: | ---: | ---: |");
            for case in cases {
                let delta = format_signed_pct(case.throughput_delta_pct);
                let cpu = format!(
                    "{:.2}/{:.2}s → {:.2}/{:.2}s ({})",
                    case.base_user_cpu.median,
                    case.base_sys_cpu.median,
                    case.cand_user_cpu.median,
                    case.cand_sys_cpu.median,
                    format_signed_pct(case.cpu_delta_pct),
                );
                let eff = format!(
                    "{} → {} ({})",
                    format_num(case.base_efficiency.median, 0),
                    format_num(case.cand_efficiency.median, 0),
                    format_signed_pct(case.efficiency_delta_pct),
                );
                let _ = writeln!(
                    out,
                    "| `{}` | {} | {} | {} | **{}** | {} | {} |",
                    case.spec.name,
                    format_num(case.base_throughput.median, 1),
                    format_num(case.cand_throughput.median, 1),
                    delta,
                    case.verdict.as_str(),
                    cpu,
                    eff,
                );
            }
            let _ = writeln!(out);
            let _ = writeln!(out, "#### Per-pair summary");
            let _ = writeln!(out);
            for case in cases {
                let _ = writeln!(
                    out,
                    "- `{}`: {} · base `{}`–`{}`, cand `{}`–`{}` MiB/s · RSS `{:.1}` → `{:.1}` MiB",
                    case.spec.name,
                    format_pair_ratios(&case.paired_ratios),
                    format_num(case.base_throughput.min, 1),
                    format_num(case.base_throughput.max, 1),
                    format_num(case.cand_throughput.min, 1),
                    format_num(case.cand_throughput.max, 1),
                    kib_to_mib(case.base_rss_kib.median),
                    kib_to_mib(case.cand_rss_kib.median),
                );
            }
        }
        ReportPayload::Single {
            target,
            direct,
            cases,
        } => {
            if *direct {
                let _ = writeln!(out, "### Direct ceiling benchmark");
            } else {
                let label = target
                    .as_ref()
                    .map_or_else(|| "unknown".to_string(), format_provenance_short);
                let _ = writeln!(out, "### Benchmark results: `{label}`");
            }
            let _ = writeln!(out);
            render_markdown_meta(&mut out, report, None, target.as_ref(), *direct);
            let _ = writeln!(out);
            let _ = writeln!(
                out,
                "| Case | Throughput (median, min–max) | Proxy CPU (usr/sys/tot) | Efficiency (MiB/cpu-s) | RSS | Bad |"
            );
            let _ = writeln!(out, "| :--- | ---: | ---: | ---: | ---: | ---: |");
            for case in cases {
                let tp = format!(
                    "{} ({}–{}) MiB/s",
                    format_num(case.throughput.median, 1),
                    format_num(case.throughput.min, 1),
                    format_num(case.throughput.max, 1),
                );
                let (cpu, eff, rss) = if *direct && case.proxy_cpu.median == 0.0 {
                    ("—".to_string(), "—".to_string(), "—".to_string())
                } else {
                    (
                        format!(
                            "{:.2}/{:.2}/{:.2}s",
                            case.proxy_user_cpu.median,
                            case.proxy_sys_cpu.median,
                            case.proxy_cpu.median
                        ),
                        format_num(case.efficiency.median, 0),
                        format!("{:.1} MiB", kib_to_mib(case.proxy_rss_kib.median)),
                    )
                };
                let _ = writeln!(
                    out,
                    "| `{}` | {} | {} | {} | {} | {} |",
                    case.spec.name, tp, cpu, eff, rss, case.bad_total,
                );
            }
        }
    }

    let warnings = collect_report_warnings(report);
    if !warnings.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "#### Warnings");
        let _ = writeln!(out);
        for warning in warnings {
            let sev = match warning.severity {
                WarningSeverity::Error => "ERROR",
                WarningSeverity::Warn => "WARN",
            };
            let _ = writeln!(out, "- **{sev}** `{}`: {}", warning.code, warning.message);
        }
    }

    out
}

fn render_markdown_meta(
    out: &mut String,
    report: &BenchmarkReport,
    compare: Option<(&BinaryProvenance, &BinaryProvenance)>,
    single_target: Option<&BinaryProvenance>,
    direct: bool,
) {
    let host = &report.host;
    let load = format_load_transition(host.load_start, host.load_end);
    let _ = writeln!(
        out,
        "- **Host:** {} ({}c/{}t, {} {})",
        host.cpu_model, host.physical_cores, host.logical_cpus, host.os, host.kernel
    );
    let _ = writeln!(
        out,
        "- **Socket buffer / load:** {} · load {}",
        format_bytes(host.socket_buffer_bytes),
        load
    );
    if let Some((base, cand)) = compare {
        let _ = writeln!(
            out,
            "- **Build:** base `{}` · cand `{}`",
            format_build_summary(base),
            format_build_summary(cand)
        );
    } else if let Some(target) = single_target {
        let _ = writeln!(out, "- **Build:** `{}`", format_build_summary(target));
    } else if direct {
        let _ = writeln!(out, "- **Mode:** direct upstream ceiling (no proxy)");
    }
    if report.pinning.mode != PinMode::None {
        let _ = writeln!(out, "- **Pinning:** {}", format_pinning(&report.pinning));
    }
    let _ = writeln!(
        out,
        "- **Generator:** nntpbench {} (`{}`)",
        report.nntpbench.source,
        short_prefix(&report.nntpbench.sha256, SHORT_SHA_LEN)
    );
}

fn render_header_box(out: &mut String, report: &BenchmarkReport, pal: &Palette) {
    let (title, mode_line, build_line) = match &report.payload {
        ReportPayload::Compare { base, cand, .. } => {
            let base_build = format_build_summary(base);
            let cand_build = format_build_summary(cand);
            let build_summary = if base_build == cand_build {
                cand_build
            } else {
                format!("{base_build} → {cand_build}")
            };
            (
                "nntp-proxy benchmark compare".to_string(),
                format!(
                    "{} {} {}",
                    pal.dim(&format_provenance_short(base)),
                    pal.dim("→"),
                    pal.bold(&format_provenance_short(cand)),
                ),
                format!(
                    "build   {build_summary}  {}  nntpbench {} ({})",
                    pal.dim("·"),
                    report.nntpbench.source,
                    short_prefix(&report.nntpbench.sha256, SHORT_SHA_LEN),
                ),
            )
        }
        ReportPayload::Single { target, direct, .. } => {
            if *direct {
                (
                    "nntp-proxy direct ceiling".to_string(),
                    pal.bold("upstream ↔ client (no proxy)"),
                    format!(
                        "build   nntpbench {} ({})",
                        report.nntpbench.source,
                        short_prefix(&report.nntpbench.sha256, SHORT_SHA_LEN),
                    ),
                )
            } else {
                let target_line = target
                    .as_ref()
                    .map_or_else(|| "unknown".to_string(), format_provenance_short);
                let build = target
                    .as_ref()
                    .map_or_else(|| "unknown".to_string(), format_build_summary);
                (
                    "nntp-proxy benchmark".to_string(),
                    pal.bold(&target_line),
                    format!(
                        "build   {}  {}  nntpbench {} ({})",
                        build,
                        pal.dim("·"),
                        report.nntpbench.source,
                        short_prefix(&report.nntpbench.sha256, SHORT_SHA_LEN),
                    ),
                )
            }
        }
    };

    let host = &report.host;
    let host_line = format!(
        "host    {} · {}c/{}t · {} {}",
        host.cpu_model, host.physical_cores, host.logical_cpus, host.os, host.kernel
    );
    let sys_line = format!(
        "system  sock {} · load {}{}",
        format_bytes(host.socket_buffer_bytes),
        format_load_transition(host.load_start, host.load_end),
        if report.pinning.mode == PinMode::None {
            String::new()
        } else {
            format!(" · pin {}", format_pinning(&report.pinning))
        }
    );

    let rows = [mode_line, host_line, sys_line, build_line];
    let title_width = visible_width(&title);
    let content_width = rows
        .iter()
        .map(|row| visible_width(row))
        .max()
        .unwrap_or(0)
        .max(title_width + 4);
    let inner_width = content_width + 2;

    let top_dashes = inner_width.saturating_sub(title_width + 3);
    let _ = writeln!(
        out,
        "{} {} {}",
        pal.cyan("╭─"),
        pal.bold(&title),
        pal.cyan(&format!("{}╮", "─".repeat(top_dashes)))
    );

    for row in &rows {
        let pad = content_width.saturating_sub(visible_width(row));
        let _ = writeln!(
            out,
            "{} {}{} {}",
            pal.cyan("│"),
            row,
            " ".repeat(pad),
            pal.cyan("│")
        );
    }

    let _ = writeln!(
        out,
        "{}",
        pal.cyan(&format!("╰{}╯", "─".repeat(inner_width)))
    );
}

fn render_compare_table(out: &mut String, cases: &[CaseCompareResult], pal: &Palette) {
    let headers = [
        "Case",
        "Base → Cand (MiB/s)",
        "Delta",
        "Verdict",
        "Proxy CPU (usr/sys)",
        "Eff (MiB/cpu-s)",
        "Spread",
    ];

    let rows: Vec<[String; 7]> = cases
        .iter()
        .map(|case| {
            let throughput = format!(
                "{} → {}",
                format_num(case.base_throughput.median, 1),
                format_num(case.cand_throughput.median, 1)
            );
            let delta = format_signed_pct(case.throughput_delta_pct);
            let verdict = case.verdict.as_str().to_string();
            let cpu = format!(
                "{:.2}/{:.2} → {:.2}/{:.2}s ({})",
                case.base_user_cpu.median,
                case.base_sys_cpu.median,
                case.cand_user_cpu.median,
                case.cand_sys_cpu.median,
                format_signed_pct(case.cpu_delta_pct),
            );
            let eff = format!(
                "{} → {} ({})",
                format_num(case.base_efficiency.median, 0),
                format_num(case.cand_efficiency.median, 0),
                format_signed_pct(case.efficiency_delta_pct),
            );
            let spread = format_spread_bar(case.base_throughput, case.cand_throughput);
            [
                case.spec.name.clone(),
                throughput,
                delta,
                verdict,
                cpu,
                eff,
                spread,
            ]
        })
        .collect();

    let mut widths = [0usize; 7];
    for i in 0..7 {
        widths[i] = visible_width(headers[i]);
    }
    for row in &rows {
        for i in 0..7 {
            widths[i] = widths[i].max(visible_width(&row[i]));
        }
    }

    let header_line = format!(
        "  {}  {}  {}  {}  {}  {}  {}",
        pad_right(headers[0], widths[0]),
        pad_left(headers[1], widths[1]),
        pad_left(headers[2], widths[2]),
        pad_left(headers[3], widths[3]),
        pad_left(headers[4], widths[4]),
        pad_left(headers[5], widths[5]),
        pad_left(headers[6], widths[6]),
    );
    let _ = writeln!(out, "{}", pal.bold(&header_line));

    let rule_len = header_line.chars().count();
    let _ = writeln!(
        out,
        "  {}",
        pal.dim(&"─".repeat(rule_len.saturating_sub(2)))
    );

    for (case, row) in cases.iter().zip(rows.iter()) {
        let styled_delta = style_verdict_value(pal, case.verdict, &pad_left(&row[2], widths[2]));
        let styled_verdict = style_verdict_value(pal, case.verdict, &pad_left(&row[3], widths[3]));
        let styled_cpu = style_cpu_cell(pal, case.cpu_delta_pct, &pad_left(&row[4], widths[4]));
        let styled_eff = style_efficiency_cell(
            pal,
            case.efficiency_delta_pct,
            &pad_left(&row[5], widths[5]),
        );
        let styled_spread = style_spread_cell(pal, case, &row[6], widths[6]);

        let _ = writeln!(
            out,
            "  {}  {}  {}  {}  {}  {}  {}",
            pal.bold(&pad_right(&row[0], widths[0])),
            pad_left(&row[1], widths[1]),
            styled_delta,
            styled_verdict,
            styled_cpu,
            styled_eff,
            styled_spread,
        );

        let detail = format!(
            "    └ {}  │  base {}–{}  cand {}–{} MiB/s  │  rss {:.1} → {:.1} MiB",
            format_pair_ratios(&case.paired_ratios),
            format_num(case.base_throughput.min, 1),
            format_num(case.base_throughput.max, 1),
            format_num(case.cand_throughput.min, 1),
            format_num(case.cand_throughput.max, 1),
            kib_to_mib(case.base_rss_kib.median),
            kib_to_mib(case.cand_rss_kib.median),
        );
        let _ = writeln!(out, "{}", pal.dim(&detail));
    }
}

fn render_single_table(out: &mut String, direct: bool, cases: &[CaseSingleResult], pal: &Palette) {
    let headers = [
        "Case",
        "Throughput (median, min–max)",
        "Proxy CPU (usr/sys/tot)",
        "Efficiency",
        "RSS",
        "Bad",
    ];

    let rows: Vec<[String; 6]> = cases
        .iter()
        .map(|case| {
            let throughput = format!(
                "{} ({}–{}) MiB/s",
                format_num(case.throughput.median, 1),
                format_num(case.throughput.min, 1),
                format_num(case.throughput.max, 1),
            );
            let (cpu, eff, rss) = if direct && case.proxy_cpu.median == 0.0 {
                ("—".to_string(), "—".to_string(), "—".to_string())
            } else {
                (
                    format!(
                        "{:.2}/{:.2}/{:.2}s",
                        case.proxy_user_cpu.median,
                        case.proxy_sys_cpu.median,
                        case.proxy_cpu.median
                    ),
                    format!("{} MiB/cpu-s", format_num(case.efficiency.median, 0)),
                    format!("{:.1} MiB", kib_to_mib(case.proxy_rss_kib.median)),
                )
            };
            let bad = case.bad_total.to_string();
            [case.spec.name.clone(), throughput, cpu, eff, rss, bad]
        })
        .collect();

    let mut widths = [0usize; 6];
    for i in 0..6 {
        widths[i] = visible_width(headers[i]);
    }
    for row in &rows {
        for i in 0..6 {
            widths[i] = widths[i].max(visible_width(&row[i]));
        }
    }

    let header_line = format!(
        "  {}  {}  {}  {}  {}  {}",
        pad_right(headers[0], widths[0]),
        pad_left(headers[1], widths[1]),
        pad_left(headers[2], widths[2]),
        pad_left(headers[3], widths[3]),
        pad_left(headers[4], widths[4]),
        pad_left(headers[5], widths[5]),
    );
    let _ = writeln!(out, "{}", pal.bold(&header_line));

    let rule_len = header_line.chars().count();
    let _ = writeln!(
        out,
        "  {}",
        pal.dim(&"─".repeat(rule_len.saturating_sub(2)))
    );

    for (case, row) in cases.iter().zip(rows.iter()) {
        let bad_cell = pad_left(&row[5], widths[5]);
        let styled_bad = if case.bad_total > 0 {
            pal.red_bold(&bad_cell)
        } else {
            pal.dim(&bad_cell)
        };
        let _ = writeln!(
            out,
            "  {}  {}  {}  {}  {}  {}",
            pal.bold(&pad_right(&row[0], widths[0])),
            pad_left(&row[1], widths[1]),
            pad_left(&row[2], widths[2]),
            pad_left(&row[3], widths[3]),
            pad_left(&row[4], widths[4]),
            styled_bad,
        );
    }
}

fn render_warnings_terminal(out: &mut String, report: &BenchmarkReport, pal: &Palette) {
    let warnings = collect_report_warnings(report);
    if warnings.is_empty() {
        let _ = writeln!(out, "  {}", pal.green_bold("✓ All validity checks passed"));
        return;
    }

    let _ = writeln!(out, "  {}", pal.bold("Warnings"));
    for warning in warnings {
        let badge = match warning.severity {
            WarningSeverity::Error => pal.red_bold("✕ ERROR"),
            WarningSeverity::Warn => pal.yellow("▲ WARN "),
        };
        let _ = writeln!(out, "    {badge} [{}] {}", warning.code, warning.message);
    }
}

fn style_verdict_value(pal: &Palette, verdict: Verdict, text: &str) -> String {
    match verdict {
        Verdict::Faster => pal.green_bold(text),
        Verdict::Slower | Verdict::Invalid => pal.red_bold(text),
        Verdict::Noise => pal.dim(text),
    }
}

fn style_cpu_cell(pal: &Palette, cpu_delta_pct: f64, text: &str) -> String {
    if cpu_delta_pct <= -2.0 {
        pal.green_bold(text)
    } else if cpu_delta_pct >= 2.0 {
        pal.red_bold(text)
    } else {
        pal.dim(text)
    }
}

fn style_efficiency_cell(pal: &Palette, eff_delta_pct: f64, text: &str) -> String {
    if eff_delta_pct >= 2.0 {
        pal.green_bold(text)
    } else if eff_delta_pct <= -2.0 {
        pal.red_bold(text)
    } else {
        pal.dim(text)
    }
}

fn style_spread_cell(pal: &Palette, case: &CaseCompareResult, raw: &str, width: usize) -> String {
    let pad = " ".repeat(width.saturating_sub(visible_width(raw)));
    if !pal.enabled {
        return format!("{pad}{raw}");
    }
    let Some((left, right)) = raw.split_once('│') else {
        return format!("{pad}{raw}");
    };
    let styled_right = style_verdict_value(pal, case.verdict, right);
    format!("{pad}{}{}{styled_right}", pal.dim(left), pal.dim("│"))
}

fn format_spread_bar(base: MetricStats, cand: MetricStats) -> String {
    let max_val = base.max.max(cand.max).max(base.median.max(cand.median));
    let left = render_bar(base.median, max_val, SPREAD_HALF_WIDTH);
    let right = render_bar(cand.median, max_val, SPREAD_HALF_WIDTH);
    format!("{left}│{right}")
}

fn render_bar(value: f64, max_val: f64, width: usize) -> String {
    if max_val <= 0.0 || value <= 0.0 {
        return " ".repeat(width);
    }
    let ratio = (value / max_val).clamp(0.0, 1.0);
    let total_eighths = (ratio * (width * 8) as f64).round() as usize;
    let full = total_eighths / 8;
    let rem = total_eighths % 8;

    let mut bar = "█".repeat(full.min(width));
    if full < width && rem > 0 {
        bar.push_str(BLOCK_EIGHTHS[rem - 1]);
    }
    let current = visible_width(&bar);
    if current < width {
        bar.push_str(&" ".repeat(width - current));
    }
    bar
}

fn format_provenance_short(prov: &BinaryProvenance) -> String {
    let rev = prov
        .git_rev
        .as_deref()
        .map(|r| short_prefix(r, SHORT_REV_LEN));
    let dirty_suffix = if prov.dirty == Some(true) {
        "-dirty"
    } else {
        ""
    };
    match rev {
        Some(r) if r != prov.label => format!("{} ({r}{dirty_suffix})", prov.label),
        Some(r) => format!("{r}{dirty_suffix}"),
        None => format!("{}{dirty_suffix}", prov.label),
    }
}

fn format_build_summary(prov: &BinaryProvenance) -> String {
    let profile = if prov.profile.is_empty() {
        "unknown"
    } else {
        prov.profile.as_str()
    };
    let cpu_flag = if prov.rustflags.contains("target-cpu=native") {
        "target-cpu=native"
    } else {
        "portable"
    };
    format!("{profile} · {cpu_flag}")
}

fn format_pinning(pinning: &crate::model::CpuPinning) -> String {
    let mut parts = vec![pinning.mode.as_str().to_string()];
    if let Some(u) = &pinning.upstream {
        parts.push(format!("up={u}"));
    }
    if let Some(m) = &pinning.measured {
        parts.push(format!("proxy={m}"));
    }
    if let Some(c) = &pinning.client {
        parts.push(format!("cli={c}"));
    }
    parts.join(" ")
}

fn format_load_transition(start: [f64; 3], end: Option<[f64; 3]>) -> String {
    match end {
        Some(e) => format!(
            "{:.2} {:.2} {:.2} → {:.2} {:.2} {:.2}",
            start[0], start[1], start[2], e[0], e[1], e[2]
        ),
        None => format!("{:.2} {:.2} {:.2}", start[0], start[1], start[2]),
    }
}

fn format_pair_ratios(ratios: &[f64]) -> String {
    if ratios.is_empty() {
        return "no pairs".to_string();
    }
    ratios
        .iter()
        .enumerate()
        .map(|(idx, r)| format!("p{} {r:.3}x", idx + 1))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn format_signed_pct(pct: f64) -> String {
    if pct >= 0.0 {
        format!("+{pct:.1}%")
    } else {
        format!("{pct:.1}%")
    }
}

fn format_num(value: f64, decimals: usize) -> String {
    let formatted = format!("{value:.decimals$}");
    let (neg, unsigned) = if let Some(rest) = formatted.strip_prefix('-') {
        (true, rest)
    } else {
        (false, formatted.as_str())
    };
    let (int_part, frac_part) = unsigned
        .split_once('.')
        .map_or((unsigned, None), |(i, f)| (i, Some(f)));

    let mut with_commas = String::with_capacity(int_part.len() + int_part.len() / 3);
    let len = int_part.len();
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            with_commas.push(',');
        }
        with_commas.push(ch);
    }

    let mut out = if neg {
        format!("-{with_commas}")
    } else {
        with_commas
    };
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(frac);
    }
    out
}

fn format_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.0} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn kib_to_mib(kib: f64) -> f64 {
    kib / 1024.0
}

fn short_prefix(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn visible_width(s: &str) -> usize {
    let mut width = 0usize;
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            for next in chars.by_ref() {
                if next == 'm' {
                    break;
                }
            }
            continue;
        }
        width += 1;
    }
    width
}

fn pad_left(text: &str, width: usize) -> String {
    let len = visible_width(text);
    if len >= width {
        text.to_string()
    } else {
        format!("{}{text}", " ".repeat(width - len))
    }
}

fn pad_right(text: &str, width: usize) -> String {
    let len = visible_width(text);
    if len >= width {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(width - len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        CaseSpec, CpuPinning, HostInfo, NntpbenchInfo, REPORT_SCHEMA_VERSION, RunSample,
        TransportMode, VerificationPolicy,
    };
    use crate::stats::{summarize_compare_case, summarize_single_case};
    use std::path::PathBuf;

    fn test_host() -> HostInfo {
        HostInfo {
            hostname: "bench01".to_string(),
            os: "linux".to_string(),
            kernel: "6.12.0".to_string(),
            arch: "x86_64".to_string(),
            cpu_model: "AMD Ryzen 9 9950X".to_string(),
            logical_cpus: 32,
            physical_cores: 16,
            socket_buffer_bytes: 262_144,
            rmem_max: Some(16_777_216),
            wmem_max: Some(16_777_216),
            l3_domains: Vec::new(),
            load_start: [0.42, 0.31, 0.25],
            load_end: Some([0.55, 0.36, 0.28]),
        }
    }

    fn test_spec(name: &str) -> CaseSpec {
        CaseSpec {
            name: name.to_string(),
            transport: TransportMode::Plain,
            proxy_threads: 8,
            backend_connections: 16,
            clients: 32,
            upstream_threads: 4,
            client_threads: 4,
            pipeline_depth: 8,
            article_bytes: 256 * 1024,
            transfer_gib: 32,
            warmup_gib: 4,
            default_pairs: 3,
            verification: VerificationPolicy::None,
            command_mix: "ARTICLE".to_string(),
        }
    }

    fn test_run(pair: usize, side: &str, tp: f64, user: f64, sys: f64) -> RunSample {
        let cpu = user + sys;
        RunSample {
            pair,
            side: side.to_string(),
            requests: 1000,
            bytes: (tp * 1024.0 * 1024.0) as u64,
            elapsed_secs: 1.0,
            mib_per_sec: tp,
            proxy_user_secs: user,
            proxy_sys_secs: sys,
            proxy_cpu_secs: cpu,
            mib_per_cpu_sec: tp / cpu,
            client_cpu_secs: 2.0,
            proxy_rss_kib: 42_000,
            incomplete_requests: 0,
            timed_out_connections: 0,
        }
    }

    fn test_compare_report() -> BenchmarkReport {
        let host = test_host();
        let spec = test_spec("plain-8t");
        let case = summarize_compare_case(
            spec,
            &host,
            [0.42, 0.31, 0.25],
            [0.55, 0.36, 0.28],
            vec![
                test_run(1, "base", 22_000.0, 1.5, 2.0),
                test_run(2, "base", 22_100.0, 1.5, 2.0),
                test_run(3, "base", 21_900.0, 1.5, 2.0),
            ],
            vec![
                test_run(1, "cand", 24_068.0, 1.3, 1.8),
                test_run(2, "cand", 24_177.0, 1.3, 1.8),
                test_run(3, "cand", 23_958.0, 1.3, 1.8),
            ],
        );

        BenchmarkReport {
            schema_version: REPORT_SCHEMA_VERSION,
            timestamp_utc: "2026-04-01T12:00:00Z".to_string(),
            command: "compare ec96e528 4e481198".to_string(),
            host,
            pinning: CpuPinning::default(),
            nntpbench: NntpbenchInfo {
                path: PathBuf::from("/usr/local/bin/nntpbench"),
                sha256: "abcdef0123456789fedcba".to_string(),
                source: "pinned".to_string(),
                git_rev: Some("deadbeef".to_string()),
                supports_tls: true,
                supports_nodelay: true,
                supports_verification_policy: true,
            },
            payload: ReportPayload::Compare {
                base: BinaryProvenance {
                    label: "ec96e528".to_string(),
                    git_rev: Some("ec96e528abcdef".to_string()),
                    dirty: Some(false),
                    path: PathBuf::from("/tmp/base"),
                    sha256: "111111".to_string(),
                    profile: "profiling".to_string(),
                    rustflags: "-C target-cpu=native".to_string(),
                    rustc_version: "rustc 1.88.0".to_string(),
                },
                cand: BinaryProvenance {
                    label: "4e481198".to_string(),
                    git_rev: Some("4e481198123456".to_string()),
                    dirty: Some(true),
                    path: PathBuf::from("/tmp/cand"),
                    sha256: "222222".to_string(),
                    profile: "profiling".to_string(),
                    rustflags: "-C target-cpu=native".to_string(),
                    rustc_version: "rustc 1.88.0".to_string(),
                },
                cases: vec![case],
            },
            warnings: Vec::new(),
        }
    }

    fn test_single_report(direct: bool) -> BenchmarkReport {
        let host = test_host();
        let spec = test_spec("plain-8t");
        let case = summarize_single_case(
            spec,
            direct,
            &host,
            [0.42, 0.31, 0.25],
            [0.55, 0.36, 0.28],
            vec![
                test_run(1, "run", 22_000.0, 1.5, 2.0),
                test_run(2, "run", 22_200.0, 1.5, 2.0),
            ],
        );

        BenchmarkReport {
            schema_version: REPORT_SCHEMA_VERSION,
            timestamp_utc: "2026-04-01T12:00:00Z".to_string(),
            command: "run HEAD".to_string(),
            host,
            pinning: CpuPinning::default(),
            nntpbench: NntpbenchInfo {
                path: PathBuf::from("/usr/local/bin/nntpbench"),
                sha256: "abcdef0123456789fedcba".to_string(),
                source: "pinned".to_string(),
                git_rev: None,
                supports_tls: true,
                supports_nodelay: true,
                supports_verification_policy: true,
            },
            payload: ReportPayload::Single {
                target: if direct {
                    None
                } else {
                    Some(BinaryProvenance {
                        label: "HEAD".to_string(),
                        git_rev: Some("4e481198123456".to_string()),
                        dirty: Some(false),
                        path: PathBuf::from("/tmp/head"),
                        sha256: "222222".to_string(),
                        profile: "profiling".to_string(),
                        rustflags: String::new(),
                        rustc_version: "rustc 1.88.0".to_string(),
                    })
                },
                direct,
                cases: vec![case],
            },
            warnings: Vec::new(),
        }
    }

    #[test]
    fn render_terminal_plain_has_no_ansi_and_color_has_ansi() {
        let report = test_compare_report();

        let plain = render_terminal(&report, false);
        assert!(!plain.contains('\x1b'));
        assert!(plain.contains("╭─"));
        assert!(plain.contains("╰"));
        assert!(plain.contains("ec96e528"));
        assert!(plain.contains("4e481198-dirty"));
        assert!(plain.contains("plain-8t"));
        assert!(plain.contains("FASTER"));
        assert!(plain.contains("p1 "));
        assert!(plain.contains("All validity checks passed"));

        let colored = render_terminal(&report, true);
        assert!(colored.contains('\x1b'));
        assert!(colored.contains("FASTER"));

        // Verify box borders have consistent visible width even with ANSI escapes.
        let box_lines: Vec<&str> = plain.lines().take_while(|l| !l.is_empty()).collect();
        let widths: Vec<usize> = box_lines.iter().map(|l| visible_width(l)).collect();
        assert!(widths.len() >= 4);
        assert!(
            widths.iter().all(|&w| w == widths[0]),
            "box widths mismatched: {widths:?}\n{plain}"
        );
    }

    #[test]
    fn render_terminal_and_markdown_include_warnings() {
        let mut report = test_compare_report();
        report.warnings.push(crate::model::Warning {
            severity: WarningSeverity::Warn,
            code: "UNMATCHED_HISTORY_DIFF".to_string(),
            message: "captured in separate sessions".to_string(),
        });

        let plain = render_terminal(&report, false);
        assert!(!plain.contains('\x1b'));
        assert!(plain.contains("Warnings"));
        assert!(plain.contains("[UNMATCHED_HISTORY_DIFF]"));
        assert!(!plain.contains("All validity checks passed"));

        let colored = render_terminal(&report, true);
        assert!(colored.contains("\x1b[33m"));

        let md = render_markdown(&report);
        assert!(md.contains("#### Warnings"));
        assert!(md.contains("- **WARN** `UNMATCHED_HISTORY_DIFF`: captured in separate sessions"));
    }

    #[test]
    fn render_terminal_single_and_markdown_outputs() {
        let single = test_single_report(false);
        let term = render_terminal(&single, false);
        assert!(!term.contains('\x1b'));
        assert!(term.contains("Throughput (median, min–max)"));
        assert!(term.contains("22,100.0"));

        let compare = test_compare_report();
        let md = render_markdown(&compare);
        assert!(md.contains("### Benchmark comparison:"));
        assert!(md.contains("| Case | Base (MiB/s) | Cand (MiB/s) | Delta | Verdict |"));
        assert!(md.contains("**FASTER**"));
        assert!(md.contains("#### Per-pair summary"));
        assert!(md.contains("p1 "));

        let md_single = render_markdown(&single);
        assert!(md_single.contains("### Benchmark results:"));
        assert!(md_single.contains("22,100.0 (22,000.0–22,200.0) MiB/s"));
    }
}
