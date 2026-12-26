use crate::model::{
    BenchmarkReport, BinaryProvenance, CaseCompareResult, CaseSingleResult, MetricStats,
    ReportPayload, RunSample, TransportMode, Verdict, Warning, WarningSeverity,
};
use std::fmt::Write as _;

const SVG_WIDTH: f64 = 1040.0;
const SVG_SMALL_WIDTH: f64 = 640.0;
const SPARK_WIDTH: f64 = 300.0;
const SPARK_HEIGHT: f64 = 96.0;

#[derive(Debug, Clone, Copy)]
enum Tone {
    Good,
    Bad,
    Warn,
    Neutral,
}

impl Tone {
    fn class(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Bad => "bad",
            Self::Warn => "warn",
            Self::Neutral => "neutral",
        }
    }
}

struct KpiCard {
    label: &'static str,
    value: String,
    unit: &'static str,
    sub: String,
    badge: Option<(String, Tone)>,
    tone: Tone,
}

struct WarningEntry<'a> {
    scope: &'a str,
    warning: &'a Warning,
}

struct MetricBarRow<'a> {
    name: &'a str,
    subtitle: String,
    base: MetricStats,
    cand: Option<MetricStats>,
    base_samples: Vec<(usize, f64)>,
    cand_samples: Vec<(usize, f64)>,
    delta_label: Option<(String, Tone)>,
    verdict: Option<Verdict>,
    readout_top: String,
    readout_bottom: Option<String>,
}

struct CpuRow<'a> {
    name: &'a str,
    base_user: f64,
    base_sys: f64,
    cand_user: Option<f64>,
    cand_sys: Option<f64>,
    delta_label: Option<(String, Tone)>,
}

struct SparkRow<'a> {
    name: &'a str,
    transport: TransportMode,
    base_points: Vec<(usize, f64)>,
    cand_points: Vec<(usize, f64)>,
    single_mode: bool,
    direct: bool,
}

struct PairTableRow<'a> {
    case_name: &'a str,
    sample: &'a RunSample,
}

struct BarDrawSpec<'a> {
    y: f64,
    bar_h: f64,
    stats: MetricStats,
    samples: &'a [(usize, f64)],
    bar_class: &'a str,
    dot_class: &'a str,
    case_name: &'a str,
    side_label: &'a str,
    unit: &'a str,
}

struct CpuBarDrawSpec<'a> {
    y: f64,
    h: f64,
    user: f64,
    sys: f64,
    usr_class: &'a str,
    sys_fill: &'a str,
    case_name: &'a str,
    side: &'a str,
}

struct SparkSeriesSpec<'a> {
    points: &'a [(usize, f64)],
    baseline: f64,
    line_class: &'a str,
    area_class: &'a str,
    dot_class: &'a str,
    case_name: &'a str,
    side: &'a str,
}

struct AxisConfig {
    left: f64,
    width: f64,
    max_val: f64,
    ticks: usize,
}

pub fn render_html(report: &BenchmarkReport, markdown: &str) -> String {
    let mut out = String::with_capacity(32_768);
    let mode_label = mode_label(&report.payload);
    let title = format!("nntp-proxy Benchmark — {mode_label}");

    let _ = writeln!(out, "<!DOCTYPE html>");
    let _ = writeln!(out, "<html lang=\"en\">");
    let _ = writeln!(out, "<head>");
    let _ = writeln!(out, "<meta charset=\"utf-8\">");
    let _ = writeln!(
        out,
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">"
    );
    let _ = writeln!(out, "<title>{}</title>", escape_html(&title));
    let _ = writeln!(out, "<style>{CSS}</style>");
    let _ = writeln!(out, "</head>");
    let _ = writeln!(out, "<body>");
    let _ = writeln!(out, "<div class=\"shell\">");

    render_header(&mut out, report, mode_label);

    let warnings = collect_warnings(report);
    render_kpis(&mut out, report, &warnings);

    if !warnings.is_empty() {
        render_warnings_banner(&mut out, &warnings);
    }

    render_charts(&mut out, report);
    render_raw_data_section(&mut out, report);
    render_provenance_section(&mut out, report);
    render_markdown_section(&mut out, markdown);

    let _ = writeln!(out, "</div>");
    let _ = writeln!(out, "<script>{JS}</script>");
    let _ = writeln!(out, "</body>");
    let _ = writeln!(out, "</html>");
    out
}

fn mode_label(payload: &ReportPayload) -> &'static str {
    match payload {
        ReportPayload::Compare { .. } => "A/B Comparison",
        ReportPayload::Single { direct: true, .. } => "Direct Ceiling",
        ReportPayload::Single { direct: false, .. } => "Single Run",
    }
}

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn finite(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

fn non_neg(value: f64) -> f64 {
    let value = finite(value);
    if value < 0.0 { 0.0 } else { value }
}

fn short_prefix(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn fmt_fixed(value: f64, decimals: usize) -> String {
    let value = finite(value);
    let formatted = format!("{value:.decimals$}");
    let (neg, unsigned) = if let Some(rest) = formatted.strip_prefix('-') {
        (true, rest)
    } else {
        (false, formatted.as_str())
    };
    let (int_part, frac_part) = unsigned
        .split_once('.')
        .map_or((unsigned, None), |(i, f)| (i, Some(f)));
    let mut out = String::with_capacity(formatted.len() + int_part.len() / 3);
    if neg {
        out.push('-');
    }
    let len = int_part.len();
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(frac);
    }
    out
}

fn fmt_delta_pct(pct: f64) -> String {
    let pct = finite(pct);
    if pct >= 0.0 {
        format!("+{pct:.1}%")
    } else {
        format!("{pct:.1}%")
    }
}

fn fmt_load(load: [f64; 3]) -> String {
    format!(
        "{:.2}, {:.2}, {:.2}",
        non_neg(load[0]),
        non_neg(load[1]),
        non_neg(load[2])
    )
}

fn fmt_bytes_iec(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn pct_change(base: f64, cand: f64) -> Option<f64> {
    let base = non_neg(base);
    let cand = non_neg(cand);
    if base <= f64::EPSILON {
        None
    } else {
        Some(((cand - base) / base) * 100.0)
    }
}

fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    for v in values.iter_mut() {
        *v = finite(*v);
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        Some(f64::midpoint(values[mid - 1], values[mid]))
    } else {
        Some(values[mid])
    }
}

fn verdict_tone(verdict: Verdict) -> Tone {
    match verdict {
        Verdict::Faster => Tone::Good,
        Verdict::Slower | Verdict::Invalid => Tone::Bad,
        Verdict::Noise => Tone::Neutral,
    }
}

fn throughput_delta_tone(delta_pct: f64) -> Tone {
    let d = finite(delta_pct);
    if d >= 2.0 {
        Tone::Good
    } else if d <= -2.0 {
        Tone::Bad
    } else {
        Tone::Neutral
    }
}

fn cpu_delta_tone(delta_pct: f64) -> Tone {
    let d = finite(delta_pct);
    if d <= -2.0 {
        Tone::Good
    } else if d >= 2.0 {
        Tone::Bad
    } else {
        Tone::Neutral
    }
}

fn nice_scale_max(raw_max: f64) -> f64 {
    let raw_max = non_neg(raw_max);
    if raw_max <= f64::EPSILON {
        return 1.0;
    }
    let exp = raw_max.log10().floor();
    let mag = 10.0_f64.powf(exp);
    let norm = raw_max / mag;
    let nice = if norm <= 1.0 {
        1.0
    } else if norm <= 1.5 {
        1.5
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 2.5 {
        2.5
    } else if norm <= 3.0 {
        3.0
    } else if norm <= 4.0 {
        4.0
    } else if norm <= 5.0 {
        5.0
    } else if norm <= 6.0 {
        6.0
    } else if norm <= 8.0 {
        8.0
    } else {
        10.0
    };
    let result = nice * mag;
    if result.is_finite() && result > 0.0 {
        result
    } else {
        raw_max
    }
}

fn render_header(out: &mut String, report: &BenchmarkReport, mode_label: &str) {
    let mode_class = match &report.payload {
        ReportPayload::Compare { .. } => "mode-compare",
        ReportPayload::Single { direct: true, .. } => "mode-direct",
        ReportPayload::Single { direct: false, .. } => "mode-single",
    };

    let _ = writeln!(out, "<header class=\"hero\">");
    let _ = writeln!(out, "<div class=\"hero-top\">");
    let _ = writeln!(out, "<div class=\"hero-title-group\">");
    let _ = writeln!(out, "<div class=\"eyebrow-row\">");
    let _ = writeln!(
        out,
        "<span class=\"pill mode-pill {mode_class}\">{}</span>",
        escape_html(mode_label)
    );
    let _ = writeln!(
        out,
        "<span class=\"pill schema-pill\">schema v{}</span>",
        report.schema_version
    );
    let _ = writeln!(
        out,
        "<span class=\"timestamp mono\">{}</span>",
        escape_html(&report.timestamp_utc)
    );
    let _ = writeln!(out, "</div>");
    let _ = writeln!(
        out,
        "<h1>nntp-proxy <span class=\"muted-heading\">End-to-End Telemetry</span></h1>"
    );

    let _ = writeln!(out, "<div class=\"rev-row\">");
    match &report.payload {
        ReportPayload::Compare { base, cand, .. } => {
            render_rev_chip(out, "base", "series-base", base);
            let _ = writeln!(
                out,
                "<span class=\"rev-arrow\" aria-hidden=\"true\">&#8594;</span>"
            );
            render_rev_chip(out, "cand", "series-cand", cand);
        }
        ReportPayload::Single {
            target: Some(target),
            direct,
            ..
        } => {
            let role = if *direct { "target (direct)" } else { "target" };
            render_rev_chip(out, role, "series-base", target);
        }
        ReportPayload::Single {
            target: None,
            direct,
            ..
        } => {
            let label = if *direct {
                "Direct generator ceiling (no proxy binary)"
            } else {
                "Unspecified target"
            };
            let _ = writeln!(
                out,
                "<span class=\"rev-chip\"><span class=\"dot series-base\"></span>{}</span>",
                escape_html(label)
            );
        }
    }
    let _ = writeln!(out, "</div>");
    let _ = writeln!(out, "</div>");

    let _ = writeln!(out, "<div class=\"hero-actions\">");
    let _ = writeln!(
        out,
        "<button type=\"button\" class=\"btn-copy\" id=\"copy-md-btn\" aria-label=\"Copy Markdown report\">"
    );
    let _ = writeln!(
        out,
        "<span class=\"copy-icon\" aria-hidden=\"true\">&#9112;</span>"
    );
    let _ = writeln!(out, "<span id=\"copy-md-label\">Copy Markdown</span>");
    let _ = writeln!(out, "</button>");
    let _ = writeln!(out, "</div>");
    let _ = writeln!(out, "</div>");

    // Host telemetry chip strip
    let host = &report.host;
    let load_text = match host.load_end {
        Some(end) => format!("{} &#8594; {}", fmt_load(host.load_start), fmt_load(end)),
        None => fmt_load(host.load_start),
    };
    let nntp_sha = short_prefix(&report.nntpbench.sha256, 8);
    let nntp_rev = report
        .nntpbench
        .git_rev
        .as_deref()
        .map(|r| short_prefix(r, 8));

    let _ = writeln!(out, "<div class=\"chip-strip\">");
    render_host_chip(out, "CPU", &escape_html(&host.cpu_model));
    render_host_chip(
        out,
        "Cores",
        &format!("{}C / {}T", host.physical_cores, host.logical_cpus),
    );
    render_host_chip(
        out,
        "Kernel",
        &escape_html(&format!("{} ({})", host.kernel, host.arch)),
    );
    render_host_chip(out, "Load", &load_text);
    let bench_val = if let Some(rev) = nntp_rev {
        format!(
            "{} @ {}",
            escape_html(&report.nntpbench.source),
            escape_html(&rev)
        )
    } else {
        format!(
            "{} ({})",
            escape_html(&report.nntpbench.source),
            escape_html(&nntp_sha)
        )
    };
    render_host_chip(out, "nntpbench", &bench_val);
    render_host_chip(out, "Pin", &escape_html(report.pinning.mode.as_str()));
    let _ = writeln!(out, "</div>");

    let _ = writeln!(out, "</header>");
}

fn render_rev_chip(out: &mut String, role: &str, dot_class: &str, prov: &BinaryProvenance) {
    let _ = write!(out, "<span class=\"rev-chip\">");
    let _ = write!(out, "<span class=\"dot {dot_class}\"></span>");
    let _ = write!(out, "<span class=\"rev-role\">{}</span>", escape_html(role));
    let _ = write!(
        out,
        "<strong class=\"mono\">{}</strong>",
        escape_html(&prov.label)
    );
    if let Some(rev) = prov.git_rev.as_deref() {
        let _ = write!(
            out,
            "<span class=\"rev-sha mono\">{}</span>",
            escape_html(&short_prefix(rev, 8))
        );
    }
    if prov.dirty == Some(true) {
        let _ = write!(out, "<span class=\"dirty-badge\">dirty</span>");
    }
    let _ = writeln!(out, "</span>");
}

fn render_host_chip(out: &mut String, label: &str, html_value: &str) {
    let _ = writeln!(
        out,
        "<div class=\"host-chip\"><span class=\"chip-k\">{}</span><span class=\"chip-v mono\">{html_value}</span></div>",
        escape_html(label)
    );
}

fn collect_warnings(report: &BenchmarkReport) -> Vec<WarningEntry<'_>> {
    let mut entries = Vec::new();
    let mut case_entries = Vec::new();
    match &report.payload {
        ReportPayload::Compare { cases, .. } => {
            for case in cases {
                for warning in &case.warnings {
                    case_entries.push(WarningEntry {
                        scope: &case.spec.name,
                        warning,
                    });
                }
            }
        }
        ReportPayload::Single { cases, .. } => {
            for case in cases {
                for warning in &case.warnings {
                    case_entries.push(WarningEntry {
                        scope: &case.spec.name,
                        warning,
                    });
                }
            }
        }
    }
    for warning in &report.warnings {
        let already_covered = case_entries.iter().any(|ce| {
            ce.warning.code == warning.code
                && (ce.warning.message == warning.message
                    || warning.message == format!("{}: {}", ce.scope, ce.warning.message))
        });
        if !already_covered {
            entries.push(WarningEntry {
                scope: "report",
                warning,
            });
        }
    }
    entries.extend(case_entries);
    entries
}

fn render_kpis(out: &mut String, report: &BenchmarkReport, warnings: &[WarningEntry<'_>]) {
    let plain_kpi = build_peak_kpi(report, TransportMode::Plain, "Peak Plain Throughput");
    let tls_kpi = build_peak_kpi(report, TransportMode::Tls, "Peak TLS Throughput");
    let eff_kpi = build_efficiency_kpi(report);
    let validity_kpi = build_validity_kpi(report, warnings);

    let _ = writeln!(
        out,
        "<section class=\"kpi-grid\" aria-label=\"Summary metrics\">"
    );
    for card in [plain_kpi, tls_kpi, eff_kpi, validity_kpi] {
        let _ = writeln!(
            out,
            "<article class=\"kpi-card tone-{}\">",
            card.tone.class()
        );
        let _ = writeln!(out, "<div class=\"kpi-head\">");
        let _ = writeln!(
            out,
            "<span class=\"kpi-label\">{}</span>",
            escape_html(card.label)
        );
        if let Some((badge_text, badge_tone)) = &card.badge {
            let _ = writeln!(
                out,
                "<span class=\"badge badge-{}\">{}</span>",
                badge_tone.class(),
                escape_html(badge_text)
            );
        }
        let _ = writeln!(out, "</div>");
        let _ = writeln!(out, "<div class=\"kpi-value mono\">");
        let _ = write!(out, "{}", escape_html(&card.value));
        if !card.unit.is_empty() {
            let _ = write!(
                out,
                " <span class=\"kpi-unit\">{}</span>",
                escape_html(card.unit)
            );
        }
        let _ = writeln!(out, "</div>");
        let _ = writeln!(
            out,
            "<div class=\"kpi-sub\">{}</div>",
            escape_html(&card.sub)
        );
        let _ = writeln!(out, "</article>");
    }
    let _ = writeln!(out, "</section>");
}

fn build_peak_kpi(
    report: &BenchmarkReport,
    transport: TransportMode,
    label: &'static str,
) -> KpiCard {
    match &report.payload {
        ReportPayload::Compare { cases, .. } => {
            let best = cases
                .iter()
                .filter(|c| c.spec.transport == transport)
                .max_by(|a, b| {
                    non_neg(a.cand_throughput.median).total_cmp(&non_neg(b.cand_throughput.median))
                });
            let Some(case) = best else {
                return KpiCard {
                    label,
                    value: "—".to_owned(),
                    unit: "",
                    sub: format!("No {} cases in run", transport.as_str()),
                    badge: None,
                    tone: Tone::Neutral,
                };
            };
            let base_v = non_neg(case.base_throughput.median);
            let cand_v = non_neg(case.cand_throughput.median);
            let delta = fmt_delta_pct(case.throughput_delta_pct);
            let tone = verdict_tone(case.verdict);
            KpiCard {
                label,
                value: fmt_fixed(cand_v, 1),
                unit: "MiB/s",
                sub: format!(
                    "{} · {} → {} MiB/s ({delta})",
                    case.spec.name,
                    fmt_fixed(base_v, 1),
                    fmt_fixed(cand_v, 1)
                ),
                badge: Some((case.verdict.as_str().to_owned(), tone)),
                tone,
            }
        }
        ReportPayload::Single { cases, direct, .. } => {
            let best = cases
                .iter()
                .filter(|c| c.spec.transport == transport)
                .max_by(|a, b| {
                    non_neg(a.throughput.median).total_cmp(&non_neg(b.throughput.median))
                });
            let Some(case) = best else {
                return KpiCard {
                    label,
                    value: "—".to_owned(),
                    unit: "",
                    sub: format!("No {} cases in run", transport.as_str()),
                    badge: None,
                    tone: Tone::Neutral,
                };
            };
            let val = non_neg(case.throughput.median);
            let range = format!(
                "{} · range {}–{} MiB/s",
                case.spec.name,
                fmt_fixed(non_neg(case.throughput.min), 1),
                fmt_fixed(non_neg(case.throughput.max), 1)
            );
            let badge = if *direct {
                Some(("CEILING".to_owned(), Tone::Neutral))
            } else {
                None
            };
            KpiCard {
                label,
                value: fmt_fixed(val, 1),
                unit: "MiB/s",
                sub: range,
                badge,
                tone: Tone::Neutral,
            }
        }
    }
}

fn build_efficiency_kpi(report: &BenchmarkReport) -> KpiCard {
    let label = "Median CPU Efficiency";
    match &report.payload {
        ReportPayload::Compare { cases, .. } => {
            let mut base_vals: Vec<f64> = cases
                .iter()
                .map(|c| non_neg(c.base_efficiency.median))
                .filter(|v| *v > f64::EPSILON)
                .collect();
            let mut cand_vals: Vec<f64> = cases
                .iter()
                .map(|c| non_neg(c.cand_efficiency.median))
                .filter(|v| *v > f64::EPSILON)
                .collect();
            let Some(cand_med) = median_f64(&mut cand_vals) else {
                return KpiCard {
                    label,
                    value: "—".to_owned(),
                    unit: "",
                    sub: "No proxy CPU efficiency samples".to_owned(),
                    badge: None,
                    tone: Tone::Neutral,
                };
            };
            let base_med = median_f64(&mut base_vals).unwrap_or(0.0);
            let delta = pct_change(base_med, cand_med);
            let (badge, tone, sub) = if let Some(pct) = delta {
                let t = throughput_delta_tone(pct);
                let d_str = fmt_delta_pct(pct);
                (
                    Some((d_str, t)),
                    t,
                    format!(
                        "{} → {} MiB/cpu-s across {} case(s)",
                        fmt_fixed(base_med, 1),
                        fmt_fixed(cand_med, 1),
                        cases.len()
                    ),
                )
            } else {
                (
                    None,
                    Tone::Neutral,
                    format!("Across {} case(s)", cases.len()),
                )
            };
            KpiCard {
                label,
                value: fmt_fixed(cand_med, 1),
                unit: "MiB/cpu-s",
                sub,
                badge,
                tone,
            }
        }
        ReportPayload::Single { cases, direct, .. } => {
            let mut vals: Vec<f64> = cases
                .iter()
                .map(|c| non_neg(c.efficiency.median))
                .filter(|v| *v > f64::EPSILON)
                .collect();
            let Some(med) = median_f64(&mut vals) else {
                let sub = if *direct {
                    "Not applicable in direct ceiling mode".to_owned()
                } else {
                    "No proxy CPU efficiency samples".to_owned()
                };
                return KpiCard {
                    label,
                    value: "—".to_owned(),
                    unit: "",
                    sub,
                    badge: None,
                    tone: Tone::Neutral,
                };
            };
            KpiCard {
                label,
                value: fmt_fixed(med, 1),
                unit: "MiB/cpu-s",
                sub: format!("Median across {} case(s)", cases.len()),
                badge: None,
                tone: Tone::Neutral,
            }
        }
    }
}

fn build_validity_kpi(report: &BenchmarkReport, warnings: &[WarningEntry<'_>]) -> KpiCard {
    let error_count = warnings
        .iter()
        .filter(|entry| entry.warning.severity == WarningSeverity::Error)
        .count();
    let warn_count = warnings.len().saturating_sub(error_count);

    let (invalid_cases, bad_total): (usize, u64) = match &report.payload {
        ReportPayload::Compare { cases, .. } => {
            let inv = cases
                .iter()
                .filter(|c| c.verdict == Verdict::Invalid)
                .count();
            let bad = cases
                .iter()
                .map(|c| c.base_bad_total.saturating_add(c.cand_bad_total))
                .fold(0u64, u64::saturating_add);
            (inv, bad)
        }
        ReportPayload::Single { cases, .. } => {
            let bad = cases
                .iter()
                .map(|c| c.bad_total)
                .fold(0u64, u64::saturating_add);
            (0, bad)
        }
    };

    let (status, tone) = if error_count > 0 || invalid_cases > 0 || bad_total > 0 {
        ("INVALID", Tone::Bad)
    } else if warn_count > 0 {
        ("WARNINGS", Tone::Warn)
    } else {
        ("PASS", Tone::Good)
    };

    let sub = format!("{error_count} error(s) · {warn_count} warning(s) · {bad_total} bad req(s)");
    KpiCard {
        label: "Validity Status",
        value: status.to_owned(),
        unit: "",
        sub,
        badge: if warnings.is_empty() && bad_total == 0 {
            Some(("CLEAN".to_owned(), Tone::Good))
        } else {
            Some((format!("{} notice(s)", warnings.len()), tone))
        },
        tone,
    }
}

fn render_warnings_banner(out: &mut String, warnings: &[WarningEntry<'_>]) {
    let has_error = warnings
        .iter()
        .any(|entry| entry.warning.severity == WarningSeverity::Error);
    let banner_class = if has_error {
        "callout callout-error"
    } else {
        "callout callout-warn"
    };
    let title = if has_error {
        "Validation errors & warnings detected"
    } else {
        "Benchmark advisories & warnings"
    };

    let _ = writeln!(out, "<section class=\"{banner_class}\" role=\"alert\">");
    let _ = writeln!(
        out,
        "<div class=\"callout-title\">{title} ({})</div>",
        warnings.len()
    );
    let _ = writeln!(out, "<ul class=\"warning-list\">");
    for entry in warnings {
        let sev_class = match entry.warning.severity {
            WarningSeverity::Error => "sev-error",
            WarningSeverity::Warn => "sev-warn",
        };
        let sev_label = match entry.warning.severity {
            WarningSeverity::Error => "ERR",
            WarningSeverity::Warn => "WARN",
        };
        let _ = writeln!(
            out,
            "<li><span class=\"sev-pill {sev_class}\">{sev_label}</span><span class=\"warn-scope mono\">{}</span><code class=\"warn-code\">{}</code><span class=\"warn-msg\">{}</span></li>",
            escape_html(entry.scope),
            escape_html(&entry.warning.code),
            escape_html(&entry.warning.message)
        );
    }
    let _ = writeln!(out, "</ul>");
    let _ = writeln!(out, "</section>");
}

fn render_charts(out: &mut String, report: &BenchmarkReport) {
    let is_compare = matches!(report.payload, ReportPayload::Compare { .. });
    let is_direct = matches!(report.payload, ReportPayload::Single { direct: true, .. });
    let has_cases = match &report.payload {
        ReportPayload::Compare { cases, .. } => !cases.is_empty(),
        ReportPayload::Single { cases, .. } => !cases.is_empty(),
    };

    if !has_cases {
        let _ = writeln!(out, "<section class=\"panel empty-panel\">");
        let _ = writeln!(out, "<h2>No benchmark cases</h2>");
        let _ = writeln!(
            out,
            "<p class=\"panel-sub\">This report contains zero benchmark cases. Run a suite with <code>cargo bench-e2e</code> to populate telemetry charts.</p>"
        );
        let _ = writeln!(out, "</section>");
        return;
    }

    // Chart 1: Throughput Comparison
    let throughput_rows = build_throughput_rows(report);
    let _ = writeln!(out, "<section class=\"panel\">");
    let _ = writeln!(out, "<div class=\"panel-head\">");
    let _ = writeln!(out, "<div>");
    let _ = writeln!(out, "<h2>Throughput Comparison</h2>");
    let _ = writeln!(
        out,
        "<p class=\"panel-sub\">Median MiB/s with min&#8211;max whiskers and per-pair scatter dots</p>"
    );
    let _ = writeln!(out, "</div>");
    render_series_legend(out, is_compare, is_direct, true);
    let _ = writeln!(out, "</div>");
    let _ = writeln!(
        out,
        "<div class=\"svg-wrap\">{}</div>",
        render_metric_bar_svg(
            "Throughput comparison chart",
            "MiB/s",
            &throughput_rows,
            is_compare
        )
    );
    let _ = writeln!(out, "</section>");

    // Charts 2 & 3: CPU Breakdown + Efficiency side-by-side
    let _ = writeln!(out, "<div class=\"charts-two-col\">");

    let cpu_rows = build_cpu_rows(report);
    let _ = writeln!(out, "<section class=\"panel\">");
    let _ = writeln!(out, "<div class=\"panel-head\">");
    let _ = writeln!(out, "<div>");
    let _ = writeln!(out, "<h2>Proxy CPU Breakdown</h2>");
    let _ = writeln!(
        out,
        "<p class=\"panel-sub\">Median user-space vs kernel/syscall CPU seconds</p>"
    );
    let _ = writeln!(out, "</div>");
    render_cpu_legend(out, is_compare);
    let _ = writeln!(out, "</div>");
    if is_direct
        && cpu_rows
            .iter()
            .all(|r| r.base_user + r.base_sys <= f64::EPSILON)
    {
        let _ = writeln!(
            out,
            "<div class=\"muted-empty\">Direct ceiling mode bypasses nntp-proxy; no proxy CPU time was collected.</div>"
        );
    } else {
        let _ = writeln!(
            out,
            "<div class=\"svg-wrap\">{}</div>",
            render_cpu_breakdown_svg(&cpu_rows, is_compare)
        );
    }
    let _ = writeln!(out, "</section>");

    let eff_rows = build_efficiency_rows(report);
    let _ = writeln!(out, "<section class=\"panel\">");
    let _ = writeln!(out, "<div class=\"panel-head\">");
    let _ = writeln!(out, "<div>");
    let _ = writeln!(out, "<h2>CPU Efficiency</h2>");
    let _ = writeln!(
        out,
        "<p class=\"panel-sub\">Median MiB transferred per proxy CPU-second</p>"
    );
    let _ = writeln!(out, "</div>");
    render_series_legend(out, is_compare, is_direct, false);
    let _ = writeln!(out, "</div>");
    if is_direct
        && eff_rows
            .iter()
            .all(|r| non_neg(r.base.median) <= f64::EPSILON)
    {
        let _ = writeln!(
            out,
            "<div class=\"muted-empty\">Direct ceiling mode bypasses nntp-proxy; efficiency is not applicable.</div>"
        );
    } else {
        let _ = writeln!(
            out,
            "<div class=\"svg-wrap\">{}</div>",
            render_compact_eff_svg(&eff_rows, is_compare)
        );
    }
    let _ = writeln!(out, "</section>");

    let _ = writeln!(out, "</div>");

    // Chart 4: Per-Pair Drift Sparklines
    let spark_rows = build_spark_rows(report);
    let _ = writeln!(out, "<section class=\"panel\">");
    let _ = writeln!(out, "<div class=\"panel-head\">");
    let _ = writeln!(out, "<div>");
    let _ = writeln!(out, "<h2>Per-Pair Drift Sparklines</h2>");
    let _ = writeln!(
        out,
        "<p class=\"panel-sub\">Throughput trajectory across pairs (p1 &#8594; pN) to spot thermal throttling or host spikes</p>"
    );
    let _ = writeln!(out, "</div>");
    render_series_legend(out, is_compare, is_direct, false);
    let _ = writeln!(out, "</div>");
    let _ = writeln!(out, "<div class=\"spark-grid\">");
    for spark in &spark_rows {
        render_spark_card(out, spark);
    }
    let _ = writeln!(out, "</div>");
    let _ = writeln!(out, "</section>");
}

fn render_series_legend(out: &mut String, is_compare: bool, is_direct: bool, include_marks: bool) {
    let _ = writeln!(out, "<div class=\"legend\">");
    if is_compare {
        let _ = writeln!(
            out,
            "<span class=\"legend-item\"><span class=\"swatch swatch-base\"></span>Base</span>"
        );
        let _ = writeln!(
            out,
            "<span class=\"legend-item\"><span class=\"swatch swatch-cand\"></span>Cand</span>"
        );
    } else {
        let name = if is_direct { "Direct" } else { "Target" };
        let _ = writeln!(
            out,
            "<span class=\"legend-item\"><span class=\"swatch swatch-base\"></span>{name}</span>"
        );
    }
    if include_marks {
        let _ = writeln!(
            out,
            "<span class=\"legend-item\"><span class=\"swatch-whisker\"></span>min&#8211;max</span>"
        );
        let _ = writeln!(
            out,
            "<span class=\"legend-item\"><span class=\"swatch-dot\"></span>pair run</span>"
        );
    }
    let _ = writeln!(out, "</div>");
}

fn render_cpu_legend(out: &mut String, is_compare: bool) {
    let _ = writeln!(out, "<div class=\"legend\">");
    let _ = writeln!(
        out,
        "<span class=\"legend-item\"><span class=\"swatch swatch-base\"></span>Base usr</span>"
    );
    let _ = writeln!(
        out,
        "<span class=\"legend-item\"><span class=\"swatch swatch-base-sys\"></span>Base sys</span>"
    );
    if is_compare {
        let _ = writeln!(
            out,
            "<span class=\"legend-item\"><span class=\"swatch swatch-cand\"></span>Cand usr</span>"
        );
        let _ = writeln!(
            out,
            "<span class=\"legend-item\"><span class=\"swatch swatch-cand-sys\"></span>Cand sys</span>"
        );
    }
    let _ = writeln!(out, "</div>");
}

fn case_subtitle(case: &crate::model::CaseSpec) -> String {
    format!(
        "{} · {}t · {}c · d{} · {}G",
        case.transport.as_str(),
        case.proxy_threads,
        case.clients,
        case.pipeline_depth,
        case.transfer_gib
    )
}

fn build_throughput_rows(report: &BenchmarkReport) -> Vec<MetricBarRow<'_>> {
    match &report.payload {
        ReportPayload::Compare { cases, .. } => cases
            .iter()
            .map(|c: &CaseCompareResult| MetricBarRow {
                name: &c.spec.name,
                subtitle: case_subtitle(&c.spec),
                base: c.base_throughput,
                cand: Some(c.cand_throughput),
                base_samples: c
                    .base_runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_sec)))
                    .collect(),
                cand_samples: c
                    .cand_runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_sec)))
                    .collect(),
                delta_label: Some((
                    fmt_delta_pct(c.throughput_delta_pct),
                    throughput_delta_tone(c.throughput_delta_pct),
                )),
                verdict: Some(c.verdict),
                readout_top: format!("{} MiB/s", fmt_fixed(non_neg(c.base_throughput.median), 1)),
                readout_bottom: Some(format!(
                    "{} MiB/s",
                    fmt_fixed(non_neg(c.cand_throughput.median), 1)
                )),
            })
            .collect(),
        ReportPayload::Single { cases, .. } => cases
            .iter()
            .map(|c: &CaseSingleResult| MetricBarRow {
                name: &c.spec.name,
                subtitle: case_subtitle(&c.spec),
                base: c.throughput,
                cand: None,
                base_samples: c
                    .runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_sec)))
                    .collect(),
                cand_samples: Vec::new(),
                delta_label: None,
                verdict: None,
                readout_top: format!("{} MiB/s", fmt_fixed(non_neg(c.throughput.median), 1)),
                readout_bottom: Some(format!(
                    "{}–{}",
                    fmt_fixed(non_neg(c.throughput.min), 1),
                    fmt_fixed(non_neg(c.throughput.max), 1)
                )),
            })
            .collect(),
    }
}

fn build_efficiency_rows(report: &BenchmarkReport) -> Vec<MetricBarRow<'_>> {
    match &report.payload {
        ReportPayload::Compare { cases, .. } => cases
            .iter()
            .map(|c| MetricBarRow {
                name: &c.spec.name,
                subtitle: case_subtitle(&c.spec),
                base: c.base_efficiency,
                cand: Some(c.cand_efficiency),
                base_samples: c
                    .base_runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_cpu_sec)))
                    .collect(),
                cand_samples: c
                    .cand_runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_cpu_sec)))
                    .collect(),
                delta_label: Some((
                    fmt_delta_pct(c.efficiency_delta_pct),
                    throughput_delta_tone(c.efficiency_delta_pct),
                )),
                verdict: None,
                readout_top: fmt_fixed(non_neg(c.base_efficiency.median), 1),
                readout_bottom: Some(fmt_fixed(non_neg(c.cand_efficiency.median), 1)),
            })
            .collect(),
        ReportPayload::Single { cases, .. } => cases
            .iter()
            .map(|c| MetricBarRow {
                name: &c.spec.name,
                subtitle: case_subtitle(&c.spec),
                base: c.efficiency,
                cand: None,
                base_samples: c
                    .runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_cpu_sec)))
                    .collect(),
                cand_samples: Vec::new(),
                delta_label: None,
                verdict: None,
                readout_top: fmt_fixed(non_neg(c.efficiency.median), 1),
                readout_bottom: None,
            })
            .collect(),
    }
}

fn build_cpu_rows(report: &BenchmarkReport) -> Vec<CpuRow<'_>> {
    match &report.payload {
        ReportPayload::Compare { cases, .. } => cases
            .iter()
            .map(|c| CpuRow {
                name: &c.spec.name,
                base_user: non_neg(c.base_user_cpu.median),
                base_sys: non_neg(c.base_sys_cpu.median),
                cand_user: Some(non_neg(c.cand_user_cpu.median)),
                cand_sys: Some(non_neg(c.cand_sys_cpu.median)),
                delta_label: Some((
                    fmt_delta_pct(c.cpu_delta_pct),
                    cpu_delta_tone(c.cpu_delta_pct),
                )),
            })
            .collect(),
        ReportPayload::Single { cases, .. } => cases
            .iter()
            .map(|c| CpuRow {
                name: &c.spec.name,
                base_user: non_neg(c.proxy_user_cpu.median),
                base_sys: non_neg(c.proxy_sys_cpu.median),
                cand_user: None,
                cand_sys: None,
                delta_label: None,
            })
            .collect(),
    }
}

fn build_spark_rows(report: &BenchmarkReport) -> Vec<SparkRow<'_>> {
    match &report.payload {
        ReportPayload::Compare { cases, .. } => cases
            .iter()
            .map(|c| {
                let mut base_points: Vec<(usize, f64)> = c
                    .base_runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_sec)))
                    .collect();
                base_points.sort_by_key(|(pair, _)| *pair);
                let mut cand_points: Vec<(usize, f64)> = c
                    .cand_runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_sec)))
                    .collect();
                cand_points.sort_by_key(|(pair, _)| *pair);
                SparkRow {
                    name: &c.spec.name,
                    transport: c.spec.transport,
                    base_points,
                    cand_points,
                    single_mode: false,
                    direct: false,
                }
            })
            .collect(),
        ReportPayload::Single { cases, direct, .. } => cases
            .iter()
            .map(|c| {
                let mut base_points: Vec<(usize, f64)> = c
                    .runs
                    .iter()
                    .map(|r| (r.pair, non_neg(r.mib_per_sec)))
                    .collect();
                base_points.sort_by_key(|(pair, _)| *pair);
                SparkRow {
                    name: &c.spec.name,
                    transport: c.spec.transport,
                    base_points,
                    cand_points: Vec::new(),
                    single_mode: true,
                    direct: *direct,
                }
            })
            .collect(),
    }
}

fn rows_max_value(rows: &[MetricBarRow<'_>]) -> f64 {
    let mut max_val = 0.0_f64;
    for row in rows {
        max_val = max_val
            .max(non_neg(row.base.median))
            .max(non_neg(row.base.max));
        for &(_, v) in &row.base_samples {
            max_val = max_val.max(non_neg(v));
        }
        if let Some(cand) = row.cand {
            max_val = max_val.max(non_neg(cand.median)).max(non_neg(cand.max));
        }
        for &(_, v) in &row.cand_samples {
            max_val = max_val.max(non_neg(v));
        }
    }
    nice_scale_max(max_val)
}

fn render_axis_grid(out: &mut String, axis: &AxisConfig, top: f64, bottom: f64, unit_suffix: &str) {
    for i in 0..=axis.ticks {
        let ratio = i as f64 / axis.ticks as f64;
        let x = axis.left + ratio * axis.width;
        let val = ratio * axis.max_val;
        let stroke_class = if i == 0 { "grid-axis" } else { "grid-line" };
        let _ = writeln!(
            out,
            "<line x1=\"{x:.1}\" y1=\"{top:.1}\" x2=\"{x:.1}\" y2=\"{bottom:.1}\" class=\"{stroke_class}\"/>"
        );
        let decimals = usize::from(axis.max_val < 10.0);
        let label = if i == axis.ticks && !unit_suffix.is_empty() {
            format!("{} {unit_suffix}", fmt_fixed(val, decimals))
        } else {
            fmt_fixed(val, decimals)
        };
        let _ = writeln!(
            out,
            "<text x=\"{x:.1}\" y=\"{:.1}\" class=\"tick-label\" text-anchor=\"middle\">{}</text>",
            top - 8.0,
            escape_html(&label)
        );
    }
}

fn render_metric_bar_svg(
    title: &str,
    unit: &str,
    rows: &[MetricBarRow<'_>],
    is_compare: bool,
) -> String {
    let left = 192.0_f64;
    let right_margin = if is_compare { 222.0_f64 } else { 142.0_f64 };
    let plot_w = SVG_WIDTH - left - right_margin;
    let top_pad = 34.0_f64;
    let row_h = if is_compare { 58.0_f64 } else { 44.0_f64 };
    let height = top_pad + rows.len() as f64 * row_h + 16.0;
    let axis = AxisConfig {
        left,
        width: plot_w,
        max_val: rows_max_value(rows),
        ticks: 5,
    };

    let mut svg = String::with_capacity(4096);
    let _ = writeln!(
        svg,
        "<svg viewBox=\"0 0 {SVG_WIDTH:.0} {height:.0}\" width=\"100%\" role=\"img\" aria-label=\"{}\">",
        escape_html(title)
    );
    let _ = writeln!(svg, "<title>{}</title>", escape_html(title));
    render_axis_grid(&mut svg, &axis, top_pad, height - 12.0, unit);

    for (idx, row) in rows.iter().enumerate() {
        let y0 = top_pad + idx as f64 * row_h;
        if idx > 0 {
            let _ = writeln!(
                svg,
                "<line x1=\"8\" y1=\"{y0:.1}\" x2=\"{:.1}\" y2=\"{y0:.1}\" class=\"row-sep\"/>",
                SVG_WIDTH - 8.0
            );
        }

        let label_y = y0 + if is_compare { 23.0 } else { 20.0 };
        let _ = writeln!(
            svg,
            "<text x=\"8\" y=\"{label_y:.1}\" class=\"case-label\">{}</text>",
            escape_html(row.name)
        );
        let _ = writeln!(
            svg,
            "<text x=\"8\" y=\"{:.1}\" class=\"case-sub\">{}</text>",
            label_y + 15.0,
            escape_html(&row.subtitle)
        );

        let bar_h = 15.0_f64;
        if let Some(cand) = row.cand {
            draw_bar_whisker_dots(
                &mut svg,
                &axis,
                &BarDrawSpec {
                    y: y0 + 11.0,
                    bar_h,
                    stats: row.base,
                    samples: &row.base_samples,
                    bar_class: "bar-base",
                    dot_class: "dot-base",
                    case_name: row.name,
                    side_label: "base",
                    unit,
                },
            );
            draw_bar_whisker_dots(
                &mut svg,
                &axis,
                &BarDrawSpec {
                    y: y0 + 31.0,
                    bar_h,
                    stats: cand,
                    samples: &row.cand_samples,
                    bar_class: "bar-cand",
                    dot_class: "dot-cand",
                    case_name: row.name,
                    side_label: "cand",
                    unit,
                },
            );
        } else {
            draw_bar_whisker_dots(
                &mut svg,
                &axis,
                &BarDrawSpec {
                    y: y0 + 14.0,
                    bar_h: 16.0,
                    stats: row.base,
                    samples: &row.base_samples,
                    bar_class: "bar-base",
                    dot_class: "dot-base",
                    case_name: row.name,
                    side_label: "target",
                    unit,
                },
            );
        }

        // Dedicated right readout column prevents overlap at any bar length
        let readout_x = left + plot_w + 18.0;
        let _ = writeln!(
            svg,
            "<text x=\"{readout_x:.1}\" y=\"{:.1}\" class=\"readout-base\">{}</text>",
            y0 + if is_compare { 23.0 } else { 20.0 },
            escape_html(&row.readout_top)
        );
        if let Some(bottom_txt) = &row.readout_bottom {
            let cls = if is_compare {
                "readout-cand"
            } else {
                "readout-range"
            };
            let _ = writeln!(
                svg,
                "<text x=\"{readout_x:.1}\" y=\"{:.1}\" class=\"{cls}\">{}</text>",
                y0 + if is_compare { 43.0 } else { 34.0 },
                escape_html(bottom_txt)
            );
        }

        if is_compare {
            let badge_x = SVG_WIDTH - 102.0;
            if let Some((delta_txt, delta_tone)) = &row.delta_label {
                let _ = writeln!(
                    svg,
                    "<text x=\"{:.1}\" y=\"{:.1}\" class=\"delta-svg fill-{}\" text-anchor=\"end\">{}</text>",
                    SVG_WIDTH - 12.0,
                    y0 + 23.0,
                    delta_tone.class(),
                    escape_html(delta_txt)
                );
            }
            if let Some(verdict) = row.verdict {
                let tone = verdict_tone(verdict);
                let _ = writeln!(
                    svg,
                    "<rect x=\"{badge_x:.1}\" y=\"{:.1}\" width=\"90\" height=\"20\" rx=\"5\" class=\"vpill vpill-{}\"/>",
                    y0 + 28.0,
                    tone.class()
                );
                let _ = writeln!(
                    svg,
                    "<text x=\"{:.1}\" y=\"{:.1}\" class=\"vpill-text fill-{}\" text-anchor=\"middle\">{}</text>",
                    badge_x + 45.0,
                    y0 + 42.0,
                    tone.class(),
                    verdict.as_str()
                );
            }
        }
    }

    let _ = writeln!(svg, "</svg>");
    svg
}

fn draw_bar_whisker_dots(svg: &mut String, axis: &AxisConfig, spec: &BarDrawSpec<'_>) {
    let scale = |val: f64| -> f64 {
        let clamped = non_neg(val).min(axis.max_val * 1.02);
        axis.left + (clamped / axis.max_val) * axis.width
    };
    let med = non_neg(spec.stats.median);
    let min_v = non_neg(spec.stats.min);
    let max_v = non_neg(spec.stats.max);
    let w = (scale(med) - axis.left).max(0.0);
    let cy = spec.y + spec.bar_h * 0.5;
    let escaped_case = escape_html(spec.case_name);

    let _ = writeln!(
        svg,
        "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{w:.1}\" height=\"{:.1}\" rx=\"3\" class=\"{}\"><title>{escaped_case} · {} median: {} {} (min {}, max {})</title></rect>",
        axis.left,
        spec.y,
        spec.bar_h,
        spec.bar_class,
        spec.side_label,
        fmt_fixed(med, 1),
        spec.unit,
        fmt_fixed(min_v, 1),
        fmt_fixed(max_v, 1)
    );

    // Min-max whisker line + end caps
    if max_v > min_v + f64::EPSILON {
        let x_min = scale(min_v);
        let x_max = scale(max_v);
        let _ = writeln!(
            svg,
            "<line x1=\"{x_min:.1}\" y1=\"{cy:.1}\" x2=\"{x_max:.1}\" y2=\"{cy:.1}\" class=\"whisker\"/>"
        );
        let _ = writeln!(
            svg,
            "<line x1=\"{x_min:.1}\" y1=\"{:.1}\" x2=\"{x_min:.1}\" y2=\"{:.1}\" class=\"whisker\"/>",
            cy - 4.0,
            cy + 4.0
        );
        let _ = writeln!(
            svg,
            "<line x1=\"{x_max:.1}\" y1=\"{:.1}\" x2=\"{x_max:.1}\" y2=\"{:.1}\" class=\"whisker\"/>",
            cy - 4.0,
            cy + 4.0
        );
    }

    // Individual pair run dots with subtle deterministic vertical jitter so ties remain visible
    for (idx, &(pair, val)) in spec.samples.iter().enumerate() {
        let cx = scale(val);
        let jitter = match idx % 3 {
            0 => -2.2,
            1 => 2.2,
            _ => 0.0,
        };
        let _ = writeln!(
            svg,
            "<circle cx=\"{cx:.1}\" cy=\"{:.1}\" r=\"3.1\" class=\"sample-dot {}\"><title>{escaped_case} · {} p{pair}: {} {}</title></circle>",
            cy + jitter,
            spec.dot_class,
            spec.side_label,
            fmt_fixed(non_neg(val), 1),
            spec.unit
        );
    }
}

fn render_cpu_breakdown_svg(rows: &[CpuRow<'_>], is_compare: bool) -> String {
    let left = 136.0_f64;
    let right_margin = 108.0_f64;
    let plot_w = SVG_SMALL_WIDTH - left - right_margin;
    let top_pad = 32.0_f64;
    let row_h = if is_compare { 52.0_f64 } else { 38.0_f64 };
    let height = top_pad + rows.len() as f64 * row_h + 14.0;

    let mut max_total = 0.0_f64;
    for row in rows {
        max_total = max_total.max(row.base_user + row.base_sys);
        if let (Some(cu), Some(cs)) = (row.cand_user, row.cand_sys) {
            max_total = max_total.max(cu + cs);
        }
    }
    let axis = AxisConfig {
        left,
        width: plot_w,
        max_val: nice_scale_max(max_total),
        ticks: 4,
    };

    let mut svg = String::with_capacity(3072);
    let _ = writeln!(
        svg,
        "<svg viewBox=\"0 0 {SVG_SMALL_WIDTH:.0} {height:.0}\" width=\"100%\" role=\"img\" aria-label=\"Proxy CPU breakdown chart\">"
    );
    let _ = writeln!(
        svg,
        "<title>Proxy CPU breakdown: user vs system seconds</title>"
    );
    let _ = writeln!(svg, "<defs>");
    let _ = writeln!(
        svg,
        "<pattern id=\"hatch-base-sys\" width=\"6\" height=\"6\" patternUnits=\"userSpaceOnUse\" patternTransform=\"rotate(45)\"><rect width=\"6\" height=\"6\" fill=\"#0284c7\"/><line x1=\"0\" y1=\"0\" x2=\"0\" y2=\"6\" stroke=\"#0b0f17\" stroke-width=\"2\" stroke-opacity=\"0.42\"/></pattern>"
    );
    let _ = writeln!(
        svg,
        "<pattern id=\"hatch-cand-sys\" width=\"6\" height=\"6\" patternUnits=\"userSpaceOnUse\" patternTransform=\"rotate(45)\"><rect width=\"6\" height=\"6\" fill=\"#c4b5fd\"/><line x1=\"0\" y1=\"0\" x2=\"0\" y2=\"6\" stroke=\"#0b0f17\" stroke-width=\"2\" stroke-opacity=\"0.38\"/></pattern>"
    );
    let _ = writeln!(svg, "</defs>");

    render_axis_grid(&mut svg, &axis, top_pad, height - 10.0, "s");

    for (idx, row) in rows.iter().enumerate() {
        let y0 = top_pad + idx as f64 * row_h;
        if idx > 0 {
            let _ = writeln!(
                svg,
                "<line x1=\"6\" y1=\"{y0:.1}\" x2=\"{:.1}\" y2=\"{y0:.1}\" class=\"row-sep\"/>",
                SVG_SMALL_WIDTH - 6.0
            );
        }
        let label_y = y0 + if is_compare { 30.0 } else { 23.0 };
        let _ = writeln!(
            svg,
            "<text x=\"6\" y=\"{label_y:.1}\" class=\"case-label-sm\">{}</text>",
            escape_html(row.name)
        );

        let rx = left + plot_w + 10.0;
        let base_tot = row.base_user + row.base_sys;
        if let (Some(cu), Some(cs)) = (row.cand_user, row.cand_sys) {
            draw_stacked_cpu_bar(
                &mut svg,
                &axis,
                &CpuBarDrawSpec {
                    y: y0 + 10.0,
                    h: 13.0,
                    user: row.base_user,
                    sys: row.base_sys,
                    usr_class: "bar-base",
                    sys_fill: "url(#hatch-base-sys)",
                    case_name: row.name,
                    side: "base",
                },
            );
            draw_stacked_cpu_bar(
                &mut svg,
                &axis,
                &CpuBarDrawSpec {
                    y: y0 + 27.0,
                    h: 13.0,
                    user: cu,
                    sys: cs,
                    usr_class: "bar-cand",
                    sys_fill: "url(#hatch-cand-sys)",
                    case_name: row.name,
                    side: "cand",
                },
            );
            let cand_tot = cu + cs;
            let _ = writeln!(
                svg,
                "<text x=\"{rx:.1}\" y=\"{:.1}\" class=\"readout-base-sm\">{}s</text>",
                y0 + 21.0,
                fmt_fixed(base_tot, 1)
            );
            let _ = writeln!(
                svg,
                "<text x=\"{rx:.1}\" y=\"{:.1}\" class=\"readout-cand-sm\">{}s</text>",
                y0 + 38.0,
                fmt_fixed(cand_tot, 1)
            );
            if let Some((delta_txt, delta_tone)) = &row.delta_label {
                let _ = writeln!(
                    svg,
                    "<text x=\"{:.1}\" y=\"{:.1}\" class=\"delta-svg-sm fill-{}\" text-anchor=\"end\">{}</text>",
                    SVG_SMALL_WIDTH - 8.0,
                    y0 + 30.0,
                    delta_tone.class(),
                    escape_html(delta_txt)
                );
            }
        } else {
            draw_stacked_cpu_bar(
                &mut svg,
                &axis,
                &CpuBarDrawSpec {
                    y: y0 + 11.0,
                    h: 15.0,
                    user: row.base_user,
                    sys: row.base_sys,
                    usr_class: "bar-base",
                    sys_fill: "url(#hatch-base-sys)",
                    case_name: row.name,
                    side: "target",
                },
            );
            let _ = writeln!(
                svg,
                "<text x=\"{rx:.1}\" y=\"{:.1}\" class=\"readout-base-sm\">{}s</text>",
                y0 + 23.0,
                fmt_fixed(base_tot, 1)
            );
        }
    }

    let _ = writeln!(svg, "</svg>");
    svg
}

fn draw_stacked_cpu_bar(svg: &mut String, axis: &AxisConfig, spec: &CpuBarDrawSpec<'_>) {
    let total = spec.user + spec.sys;
    let w_usr = (non_neg(spec.user) / axis.max_val) * axis.width;
    let w_sys = (non_neg(spec.sys) / axis.max_val) * axis.width;
    let tip = format!(
        "{} · {}: usr {}s + sys {}s = {}s",
        escape_html(spec.case_name),
        spec.side,
        fmt_fixed(spec.user, 2),
        fmt_fixed(spec.sys, 2),
        fmt_fixed(total, 2)
    );
    if w_usr > 0.0 {
        let _ = writeln!(
            svg,
            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{w_usr:.1}\" height=\"{:.1}\" rx=\"2\" class=\"{}\"><title>{tip}</title></rect>",
            axis.left, spec.y, spec.h, spec.usr_class
        );
    }
    if w_sys > 0.0 {
        let _ = writeln!(
            svg,
            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{w_sys:.1}\" height=\"{:.1}\" rx=\"2\" fill=\"{}\"><title>{tip}</title></rect>",
            axis.left + w_usr,
            spec.y,
            spec.h,
            spec.sys_fill
        );
    }
}

fn render_compact_eff_svg(rows: &[MetricBarRow<'_>], is_compare: bool) -> String {
    let left = 136.0_f64;
    let right_margin = 108.0_f64;
    let plot_w = SVG_SMALL_WIDTH - left - right_margin;
    let top_pad = 32.0_f64;
    let row_h = if is_compare { 52.0_f64 } else { 38.0_f64 };
    let height = top_pad + rows.len() as f64 * row_h + 14.0;
    let axis = AxisConfig {
        left,
        width: plot_w,
        max_val: rows_max_value(rows),
        ticks: 4,
    };

    let mut svg = String::with_capacity(3072);
    let _ = writeln!(
        svg,
        "<svg viewBox=\"0 0 {SVG_SMALL_WIDTH:.0} {height:.0}\" width=\"100%\" role=\"img\" aria-label=\"CPU efficiency comparison chart\">"
    );
    let _ = writeln!(
        svg,
        "<title>CPU efficiency: MiB per proxy CPU-second</title>"
    );
    render_axis_grid(&mut svg, &axis, top_pad, height - 10.0, "");

    for (idx, row) in rows.iter().enumerate() {
        let y0 = top_pad + idx as f64 * row_h;
        if idx > 0 {
            let _ = writeln!(
                svg,
                "<line x1=\"6\" y1=\"{y0:.1}\" x2=\"{:.1}\" y2=\"{y0:.1}\" class=\"row-sep\"/>",
                SVG_SMALL_WIDTH - 6.0
            );
        }
        let label_y = y0 + if is_compare { 30.0 } else { 23.0 };
        let _ = writeln!(
            svg,
            "<text x=\"6\" y=\"{label_y:.1}\" class=\"case-label-sm\">{}</text>",
            escape_html(row.name)
        );
        let rx = left + plot_w + 10.0;
        if let Some(cand) = row.cand {
            draw_bar_whisker_dots(
                &mut svg,
                &axis,
                &BarDrawSpec {
                    y: y0 + 10.0,
                    bar_h: 13.0,
                    stats: row.base,
                    samples: &row.base_samples,
                    bar_class: "bar-base",
                    dot_class: "dot-base",
                    case_name: row.name,
                    side_label: "base",
                    unit: "MiB/cpu-s",
                },
            );
            draw_bar_whisker_dots(
                &mut svg,
                &axis,
                &BarDrawSpec {
                    y: y0 + 27.0,
                    bar_h: 13.0,
                    stats: cand,
                    samples: &row.cand_samples,
                    bar_class: "bar-cand",
                    dot_class: "dot-cand",
                    case_name: row.name,
                    side_label: "cand",
                    unit: "MiB/cpu-s",
                },
            );
            let _ = writeln!(
                svg,
                "<text x=\"{rx:.1}\" y=\"{:.1}\" class=\"readout-base-sm\">{}</text>",
                y0 + 21.0,
                escape_html(&row.readout_top)
            );
            if let Some(bottom_txt) = &row.readout_bottom {
                let _ = writeln!(
                    svg,
                    "<text x=\"{rx:.1}\" y=\"{:.1}\" class=\"readout-cand-sm\">{}</text>",
                    y0 + 38.0,
                    escape_html(bottom_txt)
                );
            }
            if let Some((delta_txt, delta_tone)) = &row.delta_label {
                let _ = writeln!(
                    svg,
                    "<text x=\"{:.1}\" y=\"{:.1}\" class=\"delta-svg-sm fill-{}\" text-anchor=\"end\">{}</text>",
                    SVG_SMALL_WIDTH - 8.0,
                    y0 + 30.0,
                    delta_tone.class(),
                    escape_html(delta_txt)
                );
            }
        } else {
            draw_bar_whisker_dots(
                &mut svg,
                &axis,
                &BarDrawSpec {
                    y: y0 + 11.0,
                    bar_h: 15.0,
                    stats: row.base,
                    samples: &row.base_samples,
                    bar_class: "bar-base",
                    dot_class: "dot-base",
                    case_name: row.name,
                    side_label: "target",
                    unit: "MiB/cpu-s",
                },
            );
            let _ = writeln!(
                svg,
                "<text x=\"{rx:.1}\" y=\"{:.1}\" class=\"readout-base-sm\">{}</text>",
                y0 + 23.0,
                escape_html(&row.readout_top)
            );
        }
    }

    let _ = writeln!(svg, "</svg>");
    svg
}

fn render_spark_card(out: &mut String, spark: &SparkRow<'_>) {
    let mut all_vals = Vec::with_capacity(spark.base_points.len() + spark.cand_points.len());
    let mut all_pairs = Vec::with_capacity(spark.base_points.len() + spark.cand_points.len());
    for &(pair, val) in &spark.base_points {
        all_pairs.push(pair);
        all_vals.push(non_neg(val));
    }
    for &(pair, val) in &spark.cand_points {
        all_pairs.push(pair);
        all_vals.push(non_neg(val));
    }

    let min_pair = all_pairs.iter().copied().min().unwrap_or(1);
    let max_pair = all_pairs.iter().copied().max().unwrap_or(min_pair);
    let pair_label = if all_pairs.is_empty() {
        "no runs".to_owned()
    } else if min_pair == max_pair {
        format!("p{min_pair}")
    } else {
        format!("p{min_pair}&#8594;p{max_pair}")
    };

    let (y_min_raw, y_max_raw) = all_vals
        .iter()
        .copied()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    let (y_lo, y_hi, has_vals) = if all_vals.is_empty() {
        (0.0, 1.0, false)
    } else if (y_max_raw - y_min_raw).abs() <= f64::EPSILON {
        let pad = (y_max_raw * 0.1).max(1.0);
        ((y_min_raw - pad).max(0.0), y_max_raw + pad, true)
    } else {
        let span = y_max_raw - y_min_raw;
        (
            (y_min_raw - span * 0.14).max(0.0),
            y_max_raw + span * 0.14,
            true,
        )
    };
    let y_span = (y_hi - y_lo).max(f64::EPSILON);

    let pad_l = 10.0_f64;
    let pad_r = 10.0_f64;
    let pad_t = 12.0_f64;
    let pad_b = 18.0_f64;
    let plot_w = SPARK_WIDTH - pad_l - pad_r;
    let plot_h = SPARK_HEIGHT - pad_t - pad_b;
    let baseline = pad_t + plot_h;

    let x_for = |pair: usize| -> f64 {
        if max_pair == min_pair {
            pad_l + plot_w * 0.5
        } else {
            pad_l + ((pair - min_pair) as f64 / (max_pair - min_pair) as f64) * plot_w
        }
    };
    let y_for = |val: f64| -> f64 {
        let ratio = ((non_neg(val) - y_lo) / y_span).clamp(0.0, 1.0);
        pad_t + (1.0 - ratio) * plot_h
    };

    let _ = writeln!(out, "<article class=\"spark-card\">");
    let _ = writeln!(out, "<div class=\"spark-head\">");
    let _ = writeln!(
        out,
        "<span class=\"spark-name mono\">{}</span>",
        escape_html(spark.name)
    );
    let _ = writeln!(
        out,
        "<span class=\"spark-meta mono\">{} · {pair_label}</span>",
        escape_html(spark.transport.as_str())
    );
    let _ = writeln!(out, "</div>");

    let _ = writeln!(
        out,
        "<svg viewBox=\"0 0 {SPARK_WIDTH:.0} {SPARK_HEIGHT:.0}\" width=\"100%\" role=\"img\" aria-label=\"Drift sparkline for {}\">",
        escape_html(spark.name)
    );
    let _ = writeln!(
        out,
        "<title>Per-pair throughput drift for {}</title>",
        escape_html(spark.name)
    );
    // Horizontal reference guides
    for frac in [0.0, 0.5, 1.0] {
        let gy = pad_t + frac * plot_h;
        let _ = writeln!(
            out,
            "<line x1=\"{pad_l:.1}\" y1=\"{gy:.1}\" x2=\"{:.1}\" y2=\"{gy:.1}\" class=\"spark-grid\"/>",
            SPARK_WIDTH - pad_r
        );
    }

    if has_vals {
        let base_label = if spark.single_mode {
            if spark.direct { "direct" } else { "target" }
        } else {
            "base"
        };
        draw_spark_series(
            out,
            &SparkSeriesSpec {
                points: &spark.base_points,
                baseline,
                line_class: "spark-line-base",
                area_class: "spark-area-base",
                dot_class: "dot-base",
                case_name: spark.name,
                side: base_label,
            },
            x_for,
            y_for,
        );
        if !spark.cand_points.is_empty() {
            draw_spark_series(
                out,
                &SparkSeriesSpec {
                    points: &spark.cand_points,
                    baseline,
                    line_class: "spark-line-cand",
                    area_class: "spark-area-cand",
                    dot_class: "dot-cand",
                    case_name: spark.name,
                    side: "cand",
                },
                x_for,
                y_for,
            );
        }
        // X-axis endpoints
        let _ = writeln!(
            out,
            "<text x=\"{pad_l:.1}\" y=\"{:.1}\" class=\"spark-tick\">p{min_pair}</text>",
            SPARK_HEIGHT - 4.0
        );
        if max_pair != min_pair {
            let _ = writeln!(
                out,
                "<text x=\"{:.1}\" y=\"{:.1}\" class=\"spark-tick\" text-anchor=\"end\">p{max_pair}</text>",
                SPARK_WIDTH - pad_r,
                SPARK_HEIGHT - 4.0
            );
        }
    } else {
        let _ = writeln!(
            out,
            "<text x=\"{:.1}\" y=\"{:.1}\" class=\"spark-tick\" text-anchor=\"middle\">no samples</text>",
            SPARK_WIDTH * 0.5,
            SPARK_HEIGHT * 0.5
        );
    }

    let _ = writeln!(out, "</svg>");

    let _ = writeln!(out, "<div class=\"spark-foot mono\">");
    if has_vals {
        let series_spread = |pts: &[(usize, f64)]| -> f64 {
            if pts.len() < 2 {
                return 0.0;
            }
            let (lo, hi) = pts
                .iter()
                .map(|&(_, v)| non_neg(v))
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| {
                    (a.min(v), b.max(v))
                });
            if lo > f64::EPSILON {
                ((hi - lo) / lo) * 100.0
            } else {
                0.0
            }
        };
        let spread_pct = series_spread(&spark.base_points).max(series_spread(&spark.cand_points));
        let _ = writeln!(
            out,
            "<span>{} &#8211; {} MiB/s</span>",
            fmt_fixed(y_min_raw, 1),
            fmt_fixed(y_max_raw, 1)
        );
        let spread_class = if spread_pct >= 12.0 {
            "warn"
        } else {
            "neutral"
        };
        let _ = writeln!(
            out,
            "<span class=\"spread-{spread_class}\">drift {:.1}%</span>",
            finite(spread_pct)
        );
    } else {
        let _ = writeln!(out, "<span>—</span>");
    }
    let _ = writeln!(out, "</div>");
    let _ = writeln!(out, "</article>");
}

fn draw_spark_series<FX, FY>(out: &mut String, spec: &SparkSeriesSpec<'_>, x_for: FX, y_for: FY)
where
    FX: Fn(usize) -> f64,
    FY: Fn(f64) -> f64,
{
    if spec.points.is_empty() {
        return;
    }
    if spec.points.len() >= 2 {
        let mut poly = String::with_capacity(spec.points.len() * 14);
        let mut area = String::with_capacity(spec.points.len() * 16 + 32);
        let first_x = x_for(spec.points[0].0);
        let last_x = x_for(spec.points[spec.points.len() - 1].0);
        let _ = write!(area, "M {first_x:.1} {:.1}", spec.baseline);
        for (idx, &(pair, val)) in spec.points.iter().enumerate() {
            let x = x_for(pair);
            let y = y_for(val);
            if idx > 0 {
                poly.push(' ');
            }
            let _ = write!(poly, "{x:.1},{y:.1}");
            let _ = write!(area, " L {x:.1} {y:.1}");
        }
        let _ = write!(area, " L {last_x:.1} {:.1} Z", spec.baseline);
        let _ = writeln!(out, "<path d=\"{area}\" class=\"{}\"/>", spec.area_class);
        let _ = writeln!(
            out,
            "<polyline points=\"{poly}\" class=\"{}\"/>",
            spec.line_class
        );
    }
    let escaped_case = escape_html(spec.case_name);
    for &(pair, val) in spec.points {
        let x = x_for(pair);
        let y = y_for(val);
        let _ = writeln!(
            out,
            "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"3\" class=\"sample-dot {}\"><title>{escaped_case} · {} p{pair}: {} MiB/s</title></circle>",
            spec.dot_class,
            spec.side,
            fmt_fixed(val, 1)
        );
    }
}

fn render_raw_data_section(out: &mut String, report: &BenchmarkReport) {
    let mut rows = Vec::new();
    match &report.payload {
        ReportPayload::Compare { cases, .. } => {
            for case in cases {
                for r in &case.base_runs {
                    rows.push(PairTableRow {
                        case_name: &case.spec.name,
                        sample: r,
                    });
                }
                for r in &case.cand_runs {
                    rows.push(PairTableRow {
                        case_name: &case.spec.name,
                        sample: r,
                    });
                }
            }
        }
        ReportPayload::Single { cases, .. } => {
            for case in cases {
                for r in &case.runs {
                    rows.push(PairTableRow {
                        case_name: &case.spec.name,
                        sample: r,
                    });
                }
            }
        }
    }

    let _ = writeln!(out, "<details class=\"drawer\">");
    let _ = writeln!(
        out,
        "<summary>Raw Per-Pair Data <span class=\"summary-meta mono\">{} sample(s)</span></summary>",
        rows.len()
    );
    let _ = writeln!(out, "<div class=\"drawer-body\">");
    if rows.is_empty() {
        let _ = writeln!(out, "<p class=\"panel-sub\">No run samples recorded.</p>");
    } else {
        let _ = writeln!(out, "<div class=\"table-scroll\">");
        let _ = writeln!(out, "<table class=\"data-table\">");
        let _ = writeln!(
            out,
            "<thead><tr><th>Case</th><th class=\"num\">Pair</th><th>Side</th><th class=\"num\">MiB/s</th><th class=\"num\">Usr (s)</th><th class=\"num\">Sys (s)</th><th class=\"num\">Total CPU (s)</th><th class=\"num\">Eff (MiB/cpu-s)</th><th class=\"num\">RSS (MiB)</th><th class=\"num\">Bad</th></tr></thead>"
        );
        let _ = writeln!(out, "<tbody>");
        for row in rows {
            let s = row.sample;
            let bad = s
                .incomplete_requests
                .saturating_add(s.timed_out_connections);
            let bad_class = if bad > 0 {
                " class=\"num bad-cell\""
            } else {
                " class=\"num\""
            };
            let side_class = if s.side == "cand" {
                "side-pill side-cand"
            } else {
                "side-pill side-base"
            };
            let rss_mib = s.proxy_rss_kib as f64 / 1024.0;
            let _ = writeln!(
                out,
                "<tr><td class=\"mono\">{}</td><td class=\"num mono\">p{}</td><td><span class=\"{side_class}\">{}</span></td><td class=\"num mono\">{}</td><td class=\"num mono\">{}</td><td class=\"num mono\">{}</td><td class=\"num mono\">{}</td><td class=\"num mono\">{}</td><td class=\"num mono\">{}</td><td{bad_class}>{}</td></tr>",
                escape_html(row.case_name),
                s.pair,
                escape_html(&s.side),
                fmt_fixed(non_neg(s.mib_per_sec), 1),
                fmt_fixed(non_neg(s.proxy_user_secs), 2),
                fmt_fixed(non_neg(s.proxy_sys_secs), 2),
                fmt_fixed(non_neg(s.proxy_cpu_secs), 2),
                fmt_fixed(non_neg(s.mib_per_cpu_sec), 1),
                fmt_fixed(rss_mib, 1),
                bad
            );
        }
        let _ = writeln!(out, "</tbody></table></div>");
    }
    let _ = writeln!(out, "</div></details>");
}

fn render_provenance_section(out: &mut String, report: &BenchmarkReport) {
    let _ = writeln!(out, "<details class=\"drawer\">");
    let _ = writeln!(
        out,
        "<summary>Provenance, Pinning &amp; Environment <span class=\"summary-meta mono\">{}</span></summary>",
        escape_html(&report.host.hostname)
    );
    let _ = writeln!(out, "<div class=\"drawer-body prov-stack\">");

    // Repro command
    let _ = writeln!(out, "<div class=\"prov-block\">");
    let _ = writeln!(out, "<h3>Repro Command</h3>");
    let _ = writeln!(
        out,
        "<pre class=\"code-block\"><code>{}</code></pre>",
        escape_html(&report.command)
    );
    let _ = writeln!(out, "</div>");

    // Binary provenance cards
    let _ = writeln!(out, "<div class=\"prov-grid\">");
    match &report.payload {
        ReportPayload::Compare { base, cand, .. } => {
            render_binary_card(out, "Base Binary", "series-base", base);
            render_binary_card(out, "Candidate Binary", "series-cand", cand);
        }
        ReportPayload::Single {
            target: Some(target),
            direct,
            ..
        } => {
            let heading = if *direct {
                "Target Binary (Direct Mode)"
            } else {
                "Target Binary"
            };
            render_binary_card(out, heading, "series-base", target);
        }
        ReportPayload::Single { target: None, .. } => {
            let _ = writeln!(out, "<div class=\"sub-card\">");
            let _ = writeln!(out, "<h4>Target Binary</h4>");
            let _ = writeln!(
                out,
                "<p class=\"panel-sub\">None (direct generator ceiling run)</p>"
            );
            let _ = writeln!(out, "</div>");
        }
    }

    // nntpbench card
    let nb = &report.nntpbench;
    let _ = writeln!(out, "<div class=\"sub-card\">");
    let _ = writeln!(out, "<h4>nntpbench Generator</h4>");
    let _ = writeln!(out, "<dl class=\"kv-list\">");
    render_kv(out, "Source", &escape_html(&nb.source));
    if let Some(rev) = &nb.git_rev {
        render_kv(out, "Git rev", &escape_html(rev));
    }
    render_kv(out, "Path", &escape_html(&nb.path.display().to_string()));
    render_kv(out, "SHA-256", &escape_html(&nb.sha256));
    let caps = format!(
        "TLS: {} · NODELAY: {} · Verify: {}",
        yes_no(nb.supports_tls),
        yes_no(nb.supports_nodelay),
        yes_no(nb.supports_verification_policy)
    );
    render_kv(out, "Capabilities", &escape_html(&caps));
    let _ = writeln!(out, "</dl></div>");

    // Host & pinning card
    let h = &report.host;
    let p = &report.pinning;
    let _ = writeln!(out, "<div class=\"sub-card\">");
    let _ = writeln!(out, "<h4>Host &amp; Pinning</h4>");
    let _ = writeln!(out, "<dl class=\"kv-list\">");
    render_kv(out, "Hostname", &escape_html(&h.hostname));
    render_kv(
        out,
        "OS / Kernel",
        &escape_html(&format!("{} · {} · {}", h.os, h.kernel, h.arch)),
    );
    render_kv(out, "CPU", &escape_html(&h.cpu_model));
    render_kv(
        out,
        "Topology",
        &escape_html(&format!(
            "{} physical / {} logical",
            h.physical_cores, h.logical_cpus
        )),
    );
    render_kv(
        out,
        "Socket buf",
        &escape_html(&fmt_bytes_iec(h.socket_buffer_bytes as u64)),
    );
    let sysctl = format!(
        "rmem_max: {} · wmem_max: {}",
        h.rmem_max.map_or_else(|| "n/a".to_owned(), fmt_bytes_iec),
        h.wmem_max.map_or_else(|| "n/a".to_owned(), fmt_bytes_iec)
    );
    render_kv(out, "Sysctl", &escape_html(&sysctl));
    render_kv(out, "Pin mode", &escape_html(p.mode.as_str()));
    if let Some(u) = &p.upstream {
        render_kv(out, "Pin upstream", &escape_html(u));
    }
    if let Some(m) = &p.measured {
        render_kv(out, "Pin measured", &escape_html(m));
    }
    if let Some(c) = &p.client {
        render_kv(out, "Pin client", &escape_html(c));
    }
    let _ = writeln!(out, "</dl></div>");
    let _ = writeln!(out, "</div>");

    // L3 domains
    if !h.l3_domains.is_empty() {
        let _ = writeln!(out, "<div class=\"prov-block\">");
        let _ = writeln!(out, "<h3>L3 Cache Domains</h3>");
        let _ = writeln!(out, "<div class=\"table-scroll\">");
        let _ = writeln!(
            out,
            "<table class=\"data-table\"><thead><tr><th>Domain</th><th>Physical Cores</th><th>Logical CPUs</th></tr></thead><tbody>"
        );
        for d in &h.l3_domains {
            let phys = join_usize(&d.physical_cores);
            let logic = join_usize(&d.logical_cpus);
            let _ = writeln!(
                out,
                "<tr><td class=\"mono\">{}</td><td class=\"mono\">{}</td><td class=\"mono\">{}</td></tr>",
                escape_html(&d.id),
                escape_html(&phys),
                escape_html(&logic)
            );
        }
        let _ = writeln!(out, "</tbody></table></div></div>");
    }

    let _ = writeln!(out, "</div></details>");
}

fn render_binary_card(out: &mut String, heading: &str, dot_class: &str, prov: &BinaryProvenance) {
    let _ = writeln!(out, "<div class=\"sub-card\">");
    let _ = writeln!(
        out,
        "<h4><span class=\"dot {dot_class}\"></span>{}</h4>",
        escape_html(heading)
    );
    let _ = writeln!(out, "<dl class=\"kv-list\">");
    render_kv(out, "Label", &escape_html(&prov.label));
    if let Some(rev) = &prov.git_rev {
        let dirty = match prov.dirty {
            Some(true) => " (dirty)",
            Some(false) => " (clean)",
            None => "",
        };
        render_kv(out, "Git rev", &escape_html(&format!("{rev}{dirty}")));
    }
    render_kv(out, "Profile", &escape_html(&prov.profile));
    render_kv(out, "rustc", &escape_html(&prov.rustc_version));
    let rf = if prov.rustflags.is_empty() {
        "(none)"
    } else {
        prov.rustflags.as_str()
    };
    render_kv(out, "RUSTFLAGS", &escape_html(rf));
    render_kv(out, "Path", &escape_html(&prov.path.display().to_string()));
    render_kv(out, "SHA-256", &escape_html(&prov.sha256));
    let _ = writeln!(out, "</dl></div>");
}

fn render_kv(out: &mut String, key: &str, escaped_val: &str) {
    let _ = writeln!(
        out,
        "<dt>{}</dt><dd class=\"mono\">{escaped_val}</dd>",
        escape_html(key)
    );
}

fn yes_no(flag: bool) -> &'static str {
    if flag { "yes" } else { "no" }
}

fn join_usize(values: &[usize]) -> String {
    values
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_markdown_section(out: &mut String, markdown: &str) {
    let _ = writeln!(out, "<details class=\"drawer\">");
    let _ = writeln!(
        out,
        "<summary>Markdown Report Preview <span class=\"summary-meta mono\">{} bytes</span></summary>",
        markdown.len()
    );
    let _ = writeln!(out, "<div class=\"drawer-body\">");
    let _ = writeln!(
        out,
        "<pre class=\"code-block\" id=\"markdown-source\">{}</pre>",
        escape_html(markdown)
    );
    let _ = writeln!(out, "</div></details>");
}

const CSS: &str = r#"
:root {
  --bg: #0b0f17;
  --surface: #131a26;
  --surface-2: #182132;
  --border: #1f2a3c;
  --border-strong: #2b3a52;
  --text: #e6edf7;
  --muted: #8fa0b8;
  --dim: #64748b;
  --base: #38bdf8;
  --base-soft: rgba(56, 189, 248, 0.14);
  --cand: #a78bfa;
  --cand-soft: rgba(167, 139, 250, 0.14);
  --good: #34d399;
  --good-soft: rgba(52, 211, 153, 0.14);
  --bad: #fb7185;
  --bad-soft: rgba(251, 113, 133, 0.14);
  --warn: #fbbf24;
  --warn-soft: rgba(251, 191, 36, 0.14);
  --font-sans: ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif;
  --font-mono: ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, "Liberation Mono", monospace;
}

*, *::before, *::after { box-sizing: border-box; }

html, body {
  margin: 0;
  padding: 0;
  background: radial-gradient(ellipse 80% 420px at 50% -120px, rgba(56, 189, 248, 0.08), transparent), var(--bg);
  color: var(--text);
  font-family: var(--font-sans);
  line-height: 1.45;
  -webkit-font-smoothing: antialiased;
}

.shell {
  max-width: 1420px;
  margin: 0 auto;
  padding: 24px 20px 56px;
  display: flex;
  flex-direction: column;
  gap: 18px;
}

.mono {
  font-family: var(--font-mono);
  font-variant-numeric: tabular-nums;
}

code {
  font-family: var(--font-mono);
  font-size: 0.9em;
  background: var(--surface-2);
  border: 1px solid var(--border);
  border-radius: 4px;
  padding: 1px 5px;
}

.hero {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 14px;
  padding: 20px 22px 16px;
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.hero-top {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 16px;
  flex-wrap: wrap;
}

.hero-title-group {
  display: flex;
  flex-direction: column;
  gap: 10px;
  min-width: 0;
}

.eyebrow-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.pill {
  display: inline-flex;
  align-items: center;
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.04em;
  text-transform: uppercase;
  padding: 3px 9px;
  border-radius: 999px;
  border: 1px solid var(--border-strong);
  background: var(--surface-2);
  color: var(--muted);
}

.mode-compare {
  color: var(--cand);
  border-color: rgba(167, 139, 250, 0.4);
  background: var(--cand-soft);
}

.mode-single {
  color: var(--base);
  border-color: rgba(56, 189, 248, 0.4);
  background: var(--base-soft);
}

.mode-direct {
  color: var(--warn);
  border-color: rgba(251, 191, 36, 0.4);
  background: var(--warn-soft);
}

.timestamp {
  font-size: 12px;
  color: var(--muted);
}

h1 {
  margin: 0;
  font-size: clamp(20px, 2.4vw, 27px);
  font-weight: 700;
  letter-spacing: -0.02em;
}

.muted-heading {
  font-weight: 400;
  color: var(--muted);
}

h2 {
  margin: 0;
  font-size: 15px;
  font-weight: 650;
  letter-spacing: -0.01em;
}

h3 {
  margin: 0 0 8px;
  font-size: 12px;
  text-transform: uppercase;
  letter-spacing: 0.05em;
  color: var(--muted);
}

h4 {
  margin: 0 0 10px;
  font-size: 13px;
  font-weight: 600;
  display: flex;
  align-items: center;
  gap: 8px;
}

.rev-row {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}

.rev-chip {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  background: var(--surface-2);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 5px 10px;
  font-size: 12.5px;
}

.rev-role {
  color: var(--muted);
  font-size: 11px;
  text-transform: uppercase;
  letter-spacing: 0.04em;
}

.rev-sha {
  color: var(--dim);
  font-size: 11.5px;
}

.rev-arrow {
  color: var(--dim);
  font-size: 15px;
}

.dirty-badge {
  font-size: 10px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  color: var(--warn);
  background: var(--warn-soft);
  border: 1px solid rgba(251, 191, 36, 0.35);
  border-radius: 4px;
  padding: 1px 5px;
}

.dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  flex-shrink: 0;
}

.series-base { background: var(--base); }
.series-cand { background: var(--cand); }

.btn-copy {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  cursor: pointer;
  border: 1px solid var(--border-strong);
  background: var(--surface-2);
  color: var(--text);
  font-family: var(--font-sans);
  font-size: 12.5px;
  font-weight: 600;
  padding: 8px 14px;
  border-radius: 8px;
  transition: border-color 0.15s ease, background 0.15s ease, color 0.15s ease;
}

.btn-copy:hover {
  border-color: var(--base);
  background: rgba(56, 189, 248, 0.1);
}

.btn-copy.copied {
  border-color: var(--good);
  background: var(--good-soft);
  color: var(--good);
}

.chip-strip {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  padding-top: 12px;
  border-top: 1px solid var(--border);
}

.host-chip {
  display: inline-flex;
  align-items: baseline;
  gap: 6px;
  background: rgba(11, 15, 23, 0.55);
  border: 1px solid var(--border);
  border-radius: 7px;
  padding: 4px 9px;
  font-size: 11.5px;
  max-width: 100%;
}

.chip-k {
  color: var(--dim);
  text-transform: uppercase;
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0.04em;
  flex-shrink: 0;
}

.chip-v {
  color: var(--text);
  overflow-wrap: anywhere;
}

.kpi-grid {
  display: grid;
  grid-template-columns: repeat(4, minmax(0, 1fr));
  gap: 14px;
}

.kpi-card {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 15px 16px;
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
}

.kpi-card.tone-good { border-top: 2px solid var(--good); }
.kpi-card.tone-bad { border-top: 2px solid var(--bad); }
.kpi-card.tone-warn { border-top: 2px solid var(--warn); }
.kpi-card.tone-neutral { border-top: 2px solid var(--border-strong); }

.kpi-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}

.kpi-label {
  font-size: 11.5px;
  font-weight: 600;
  color: var(--muted);
  text-transform: uppercase;
  letter-spacing: 0.04em;
}

.kpi-value {
  font-size: clamp(22px, 2.2vw, 28px);
  font-weight: 700;
  letter-spacing: -0.02em;
  line-height: 1.15;
}

.kpi-unit {
  font-size: 12px;
  font-weight: 500;
  color: var(--muted);
}

.kpi-sub {
  font-size: 11.5px;
  color: var(--muted);
  overflow-wrap: anywhere;
}

.badge {
  font-family: var(--font-mono);
  font-size: 10.5px;
  font-weight: 700;
  padding: 2px 7px;
  border-radius: 5px;
  letter-spacing: 0.03em;
  white-space: nowrap;
}

.badge-good { color: var(--good); background: var(--good-soft); border: 1px solid rgba(52, 211, 153, 0.35); }
.badge-bad { color: var(--bad); background: var(--bad-soft); border: 1px solid rgba(251, 113, 133, 0.35); }
.badge-warn { color: var(--warn); background: var(--warn-soft); border: 1px solid rgba(251, 191, 36, 0.35); }
.badge-neutral { color: var(--muted); background: var(--surface-2); border: 1px solid var(--border-strong); }

.callout {
  border-radius: 12px;
  padding: 13px 16px;
  border: 1px solid transparent;
}

.callout-warn {
  background: rgba(251, 191, 36, 0.08);
  border-color: rgba(251, 191, 36, 0.35);
}

.callout-error {
  background: rgba(251, 113, 133, 0.09);
  border-color: rgba(251, 113, 133, 0.4);
}

.callout-title {
  font-size: 12.5px;
  font-weight: 700;
  margin-bottom: 8px;
  letter-spacing: 0.01em;
}

.callout-warn .callout-title { color: var(--warn); }
.callout-error .callout-title { color: var(--bad); }

.warning-list {
  margin: 0;
  padding: 0;
  list-style: none;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.warning-list li {
  display: flex;
  align-items: baseline;
  flex-wrap: wrap;
  gap: 8px;
  font-size: 12.5px;
}

.sev-pill {
  font-family: var(--font-mono);
  font-size: 10px;
  font-weight: 700;
  padding: 1px 6px;
  border-radius: 4px;
}

.sev-warn { color: var(--warn); background: var(--warn-soft); }
.sev-error { color: var(--bad); background: var(--bad-soft); }

.warn-scope {
  font-size: 11.5px;
  color: var(--muted);
}

.warn-code {
  font-size: 11px;
  color: var(--text);
}

.warn-msg {
  color: var(--text);
}

.panel {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 14px;
  padding: 16px 18px;
  min-width: 0;
}

.empty-panel {
  text-align: center;
  padding: 36px 20px;
}

.panel-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
  margin-bottom: 12px;
}

.panel-sub {
  margin: 3px 0 0;
  font-size: 12px;
  color: var(--muted);
}

.muted-empty {
  padding: 28px 12px;
  text-align: center;
  font-size: 12.5px;
  color: var(--muted);
  background: rgba(11, 15, 23, 0.4);
  border: 1px dashed var(--border-strong);
  border-radius: 10px;
}

.legend {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 12px;
  font-size: 11.5px;
  color: var(--muted);
}

.legend-item {
  display: inline-flex;
  align-items: center;
  gap: 5px;
}

.swatch {
  width: 11px;
  height: 11px;
  border-radius: 3px;
  display: inline-block;
}

.swatch-base { background: var(--base); }
.swatch-cand { background: var(--cand); }
.swatch-base-sys {
  background: repeating-linear-gradient(45deg, #0284c7, #0284c7 2px, #0b0f17 2px, #0b0f17 4px);
  border: 1px solid rgba(56, 189, 248, 0.35);
}
.swatch-cand-sys {
  background: repeating-linear-gradient(45deg, #c4b5fd, #c4b5fd 2px, #0b0f17 2px, #0b0f17 4px);
  border: 1px solid rgba(196, 181, 253, 0.35);
}
.swatch-whisker {
  width: 14px;
  height: 2px;
  background: #e2e8f0;
  display: inline-block;
  border-left: 2px solid #e2e8f0;
  border-right: 2px solid #e2e8f0;
}
.swatch-dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: rgba(255, 255, 255, 0.72);
  border: 1px solid #0b0f17;
  display: inline-block;
}

.charts-two-col {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 14px;
}

.svg-wrap {
  width: 100%;
  overflow-x: auto;
}

.svg-wrap svg {
  display: block;
  min-width: 520px;
}

/* SVG theme styles */
.grid-line { stroke: #1d283a; stroke-width: 1; stroke-dasharray: 3 3; }
.grid-axis { stroke: #2b3a52; stroke-width: 1; }
.row-sep { stroke: #1b2434; stroke-width: 1; }
.tick-label { fill: #6f829c; font-family: var(--font-mono); font-size: 10.5px; }
.case-label { fill: #e6edf7; font-family: var(--font-mono); font-size: 12.5px; font-weight: 600; }
.case-label-sm { fill: #e6edf7; font-family: var(--font-mono); font-size: 11px; font-weight: 600; }
.case-sub { fill: #7c8fa8; font-family: var(--font-mono); font-size: 10px; }
.bar-base { fill: var(--base); fill-opacity: 0.88; }
.bar-cand { fill: var(--cand); fill-opacity: 0.9; }
.whisker { stroke: #e6edf7; stroke-width: 1.4; stroke-opacity: 0.82; }
.sample-dot { stroke: #0b0f17; stroke-width: 1; fill-opacity: 0.82; }
.dot-base { fill: #bae6fd; }
.dot-cand { fill: #ddd6fe; }
.readout-base { fill: #bae6fd; font-family: var(--font-mono); font-size: 11.5px; font-weight: 600; }
.readout-cand { fill: #ddd6fe; font-family: var(--font-mono); font-size: 11.5px; font-weight: 600; }
.readout-range { fill: #8fa0b8; font-family: var(--font-mono); font-size: 10.5px; }
.readout-base-sm { fill: #bae6fd; font-family: var(--font-mono); font-size: 10.5px; font-weight: 600; }
.readout-cand-sm { fill: #ddd6fe; font-family: var(--font-mono); font-size: 10.5px; font-weight: 600; }
.delta-svg { font-family: var(--font-mono); font-size: 12px; font-weight: 700; }
.delta-svg-sm { font-family: var(--font-mono); font-size: 10.5px; font-weight: 700; }
.fill-good { fill: var(--good); }
.fill-bad { fill: var(--bad); }
.fill-warn { fill: var(--warn); }
.fill-neutral { fill: var(--muted); }
.vpill { stroke-width: 1; }
.vpill-good { fill: rgba(52, 211, 153, 0.14); stroke: rgba(52, 211, 153, 0.42); }
.vpill-bad { fill: rgba(251, 113, 133, 0.14); stroke: rgba(251, 113, 133, 0.42); }
.vpill-warn { fill: rgba(251, 191, 36, 0.14); stroke: rgba(251, 191, 36, 0.42); }
.vpill-neutral { fill: rgba(143, 160, 184, 0.1); stroke: rgba(143, 160, 184, 0.3); }
.vpill-text { font-family: var(--font-mono); font-size: 10px; font-weight: 700; letter-spacing: 0.04em; }

/* Sparklines */
.spark-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
  gap: 12px;
}

.spark-card {
  background: rgba(11, 15, 23, 0.55);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 10px 12px 9px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.spark-head {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
}

.spark-name {
  font-size: 12px;
  font-weight: 600;
  color: var(--text);
}

.spark-meta {
  font-size: 10.5px;
  color: var(--dim);
}

.spark-grid { stroke: #1a2435; stroke-width: 1; }
svg .spark-grid { fill: none; }
.spark-line-base { fill: none; stroke: var(--base); stroke-width: 2; stroke-linejoin: round; stroke-linecap: round; }
.spark-line-cand { fill: none; stroke: var(--cand); stroke-width: 2; stroke-linejoin: round; stroke-linecap: round; }
.spark-area-base { fill: var(--base); fill-opacity: 0.09; stroke: none; }
.spark-area-cand { fill: var(--cand); fill-opacity: 0.09; stroke: none; }
.spark-tick { fill: #64748b; font-family: var(--font-mono); font-size: 9.5px; }

.spark-foot {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 10.5px;
  color: var(--muted);
}

.spread-warn { color: var(--warn); font-weight: 600; }
.spread-neutral { color: var(--dim); }

/* Drawers / details */
.drawer {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  overflow: hidden;
}

.drawer > summary {
  cursor: pointer;
  list-style: none;
  padding: 13px 18px;
  font-size: 13.5px;
  font-weight: 600;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  user-select: none;
}

.drawer > summary::-webkit-details-marker { display: none; }
.drawer > summary::before {
  content: "\25B8";
  color: var(--dim);
  margin-right: 8px;
  transition: transform 0.15s ease;
}
.drawer[open] > summary::before { transform: rotate(90deg); }
.drawer[open] > summary { border-bottom: 1px solid var(--border); }

.summary-meta {
  margin-left: auto;
  font-size: 11.5px;
  font-weight: 500;
  color: var(--muted);
}

.drawer-body {
  padding: 16px 18px;
}

.table-scroll {
  overflow-x: auto;
}

.data-table {
  width: 100%;
  border-collapse: collapse;
  font-size: 12px;
}

.data-table th, .data-table td {
  padding: 7px 10px;
  border-bottom: 1px solid var(--border);
  text-align: left;
  white-space: nowrap;
}

.data-table th {
  font-size: 10.5px;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  color: var(--muted);
  background: var(--surface-2);
}

.data-table tbody tr:hover {
  background: rgba(255, 255, 255, 0.025);
}

.data-table .num { text-align: right; }
.bad-cell { color: var(--bad); font-weight: 700; }

.side-pill {
  font-family: var(--font-mono);
  font-size: 10.5px;
  font-weight: 600;
  padding: 1px 6px;
  border-radius: 4px;
}

.side-base { color: var(--base); background: var(--base-soft); }
.side-cand { color: var(--cand); background: var(--cand-soft); }

.prov-stack {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.prov-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(290px, 1fr));
  gap: 12px;
}

.sub-card {
  background: rgba(11, 15, 23, 0.55);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 13px 14px;
  min-width: 0;
}

.kv-list {
  margin: 0;
  display: grid;
  grid-template-columns: max-content minmax(0, 1fr);
  gap: 5px 12px;
  font-size: 11.5px;
}

.kv-list dt {
  color: var(--dim);
  font-weight: 600;
}

.kv-list dd {
  margin: 0;
  color: var(--text);
  overflow-wrap: anywhere;
}

.code-block {
  margin: 0;
  padding: 12px 14px;
  background: #080c13;
  border: 1px solid var(--border);
  border-radius: 8px;
  font-family: var(--font-mono);
  font-size: 11.5px;
  line-height: 1.5;
  overflow-x: auto;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  color: #cbd5e1;
}

@media (max-width: 1040px) {
  .charts-two-col {
    grid-template-columns: 1fr;
  }
}

@media (max-width: 960px) {
  .kpi-grid {
    grid-template-columns: repeat(2, minmax(0, 1fr));
  }
}

@media (max-width: 560px) {
  .shell {
    padding: 14px 12px 36px;
  }
  .kpi-grid {
    grid-template-columns: 1fr;
  }
}
"#;

const JS: &str = r"
(function () {
  var btn = document.getElementById('copy-md-btn');
  var label = document.getElementById('copy-md-label');
  var src = document.getElementById('markdown-source');
  if (!btn || !label || !src) return;

  function fallbackCopy(text) {
    var ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand('copy');
    } finally {
      document.body.removeChild(ta);
    }
  }

  btn.addEventListener('click', function () {
    var text = src.textContent || '';
    var done = function () {
      btn.classList.add('copied');
      label.textContent = 'Copied!';
      window.setTimeout(function () {
        btn.classList.remove('copied');
        label.textContent = 'Copy Markdown';
      }, 1800);
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(done, function () {
        fallbackCopy(text);
        done();
      });
    } else {
      fallbackCopy(text);
      done();
    }
  });
})();
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        CaseSpec, CpuPinning, HostInfo, L3Domain, NntpbenchInfo, PinMode, REPORT_SCHEMA_VERSION,
        VerificationPolicy,
    };
    use std::path::PathBuf;

    fn sample_host() -> HostInfo {
        HostInfo {
            hostname: "bench-box-01".to_owned(),
            os: "Linux".to_owned(),
            kernel: "6.12.5".to_owned(),
            arch: "x86_64".to_owned(),
            cpu_model: "AMD Ryzen 9 9950X".to_owned(),
            logical_cpus: 32,
            physical_cores: 16,
            socket_buffer_bytes: 16_777_216,
            rmem_max: Some(67_108_864),
            wmem_max: Some(67_108_864),
            l3_domains: vec![L3Domain {
                id: "L3-0".to_owned(),
                physical_cores: vec![0, 1, 2, 3, 4, 5, 6, 7],
                logical_cpus: vec![0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23],
            }],
            load_start: [0.22, 0.19, 0.14],
            load_end: Some([0.38, 0.29, 0.19]),
        }
    }

    fn sample_nntpbench() -> NntpbenchInfo {
        NntpbenchInfo {
            path: PathBuf::from("/usr/local/bin/nntpbench"),
            sha256: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789".to_owned(),
            source: "local-build".to_owned(),
            git_rev: Some("1122334455667788".to_owned()),
            supports_tls: true,
            supports_nodelay: true,
            supports_verification_policy: true,
        }
    }

    fn sample_prov(label: &str, rev: &str, dirty: bool) -> BinaryProvenance {
        BinaryProvenance {
            label: label.to_owned(),
            git_rev: Some(rev.to_owned()),
            dirty: Some(dirty),
            path: PathBuf::from(format!("/tmp/bin/{label}")),
            sha256: format!("deadbeef{rev}deadbeef{rev}"),
            profile: "release".to_owned(),
            rustflags: "-C target-cpu=native".to_owned(),
            rustc_version: "rustc 1.95.0".to_owned(),
        }
    }

    fn sample_spec(name: &str, transport: TransportMode, threads: usize) -> CaseSpec {
        CaseSpec {
            name: name.to_owned(),
            transport,
            proxy_threads: threads,
            backend_connections: threads * 4,
            clients: threads * 4,
            upstream_threads: 8,
            client_threads: threads.clamp(1, 8),
            pipeline_depth: 32,
            article_bytes: 786_432,
            transfer_gib: 20,
            warmup_gib: 2,
            default_pairs: 3,
            verification: VerificationPolicy::None,
            command_mix: "article".to_owned(),
        }
    }

    fn sample_run(pair: usize, side: &str, mib_s: f64, usr: f64, sys: f64) -> RunSample {
        let cpu = usr + sys;
        RunSample {
            pair,
            side: side.to_owned(),
            requests: 25_000,
            bytes: 21_474_836_480,
            elapsed_secs: 20_480.0 / mib_s.max(1.0),
            mib_per_sec: mib_s,
            proxy_user_secs: usr,
            proxy_sys_secs: sys,
            proxy_cpu_secs: cpu,
            mib_per_cpu_sec: if cpu > 0.0 { mib_s / cpu } else { 0.0 },
            client_cpu_secs: 1.5,
            proxy_rss_kib: 48_128,
            incomplete_requests: 0,
            timed_out_connections: 0,
        }
    }

    fn assert_no_bad_svg_floats(html: &str) {
        let mut cursor = html;
        while let Some(start) = cursor.find("<svg") {
            let rest = &cursor[start..];
            let end = rest.find("</svg>").expect("closing </svg> tag");
            let svg = &rest[..end];
            assert!(!svg.contains("NaN"), "found NaN in SVG: {svg}");
            assert!(!svg.contains("=\"inf"), "found inf attr in SVG: {svg}");
            assert!(!svg.contains("=\"-inf"), "found -inf attr in SVG: {svg}");
            assert!(!svg.contains("Infinity"), "found Infinity in SVG: {svg}");
            cursor = &rest[end + 6..];
        }
    }

    #[test]
    fn renders_compare_report_with_charts_warnings_and_markdown() {
        let report = BenchmarkReport {
            schema_version: REPORT_SCHEMA_VERSION,
            timestamp_utc: "2026-12-26T16:00:00Z".to_owned(),
            command: "cargo bench-e2e compare main HEAD --suite standard".to_owned(),
            host: sample_host(),
            pinning: CpuPinning {
                mode: PinMode::SameCcd,
                upstream: Some("0-3".to_owned()),
                measured: Some("4-7".to_owned()),
                client: Some("8-11".to_owned()),
            },
            nntpbench: sample_nntpbench(),
            warnings: vec![Warning {
                severity: WarningSeverity::Warn,
                code: "load_drift".to_owned(),
                message: "Host load increased slightly during the run".to_owned(),
            }],
            payload: ReportPayload::Compare {
                base: sample_prov("main", "aaaa111122223333", false),
                cand: sample_prov("HEAD", "bbbb444455556666", true),
                cases: vec![
                    CaseCompareResult {
                        spec: sample_spec("plain-8-32-32", TransportMode::Plain, 8),
                        load_before: [0.2, 0.2, 0.1],
                        load_after: [0.3, 0.25, 0.15],
                        base_runs: vec![
                            sample_run(1, "base", 3800.0, 2.2, 4.1),
                            sample_run(2, "base", 3850.0, 2.1, 4.2),
                            sample_run(3, "base", 3780.0, 2.3, 4.0),
                        ],
                        cand_runs: vec![
                            sample_run(1, "cand", 4210.0, 1.9, 3.5),
                            sample_run(2, "cand", 4290.0, 1.8, 3.4),
                            sample_run(3, "cand", 4240.0, 1.9, 3.6),
                        ],
                        base_throughput: MetricStats {
                            median: 3800.0,
                            min: 3780.0,
                            max: 3850.0,
                        },
                        cand_throughput: MetricStats {
                            median: 4240.0,
                            min: 4210.0,
                            max: 4290.0,
                        },
                        throughput_delta_pct: 11.6,
                        paired_ratios: vec![1.108, 1.114, 1.122],
                        paired_ratio_median: 1.114,
                        base_cpu: MetricStats {
                            median: 6.3,
                            min: 6.3,
                            max: 6.3,
                        },
                        cand_cpu: MetricStats {
                            median: 5.4,
                            min: 5.2,
                            max: 5.5,
                        },
                        base_user_cpu: MetricStats {
                            median: 2.2,
                            min: 2.1,
                            max: 2.3,
                        },
                        cand_user_cpu: MetricStats {
                            median: 1.9,
                            min: 1.8,
                            max: 1.9,
                        },
                        base_sys_cpu: MetricStats {
                            median: 4.1,
                            min: 4.0,
                            max: 4.2,
                        },
                        cand_sys_cpu: MetricStats {
                            median: 3.5,
                            min: 3.4,
                            max: 3.6,
                        },
                        cpu_delta_pct: -14.3,
                        base_efficiency: MetricStats {
                            median: 603.2,
                            min: 600.0,
                            max: 611.1,
                        },
                        cand_efficiency: MetricStats {
                            median: 785.2,
                            min: 770.9,
                            max: 825.0,
                        },
                        efficiency_delta_pct: 30.2,
                        base_rss_kib: MetricStats {
                            median: 48_128.0,
                            min: 47_000.0,
                            max: 49_000.0,
                        },
                        cand_rss_kib: MetricStats {
                            median: 46_080.0,
                            min: 45_500.0,
                            max: 46_500.0,
                        },
                        base_bad_total: 0,
                        cand_bad_total: 0,
                        verdict: Verdict::Faster,
                        warnings: Vec::new(),
                    },
                    CaseCompareResult {
                        spec: sample_spec("tls-4-16-16", TransportMode::Tls, 4),
                        load_before: [0.3, 0.25, 0.15],
                        load_after: [0.38, 0.29, 0.19],
                        base_runs: vec![
                            sample_run(1, "base", 1900.0, 5.1, 2.2),
                            sample_run(2, "base", 1920.0, 5.0, 2.2),
                        ],
                        cand_runs: vec![
                            sample_run(1, "cand", 1810.0, 5.4, 2.4),
                            sample_run(2, "cand", 1830.0, 5.3, 2.4),
                        ],
                        base_throughput: MetricStats {
                            median: 1910.0,
                            min: 1900.0,
                            max: 1920.0,
                        },
                        cand_throughput: MetricStats {
                            median: 1820.0,
                            min: 1810.0,
                            max: 1830.0,
                        },
                        throughput_delta_pct: -4.7,
                        paired_ratios: vec![0.953, 0.953],
                        paired_ratio_median: 0.953,
                        base_cpu: MetricStats {
                            median: 7.25,
                            min: 7.2,
                            max: 7.3,
                        },
                        cand_cpu: MetricStats {
                            median: 7.75,
                            min: 7.7,
                            max: 7.8,
                        },
                        base_user_cpu: MetricStats {
                            median: 5.05,
                            min: 5.0,
                            max: 5.1,
                        },
                        cand_user_cpu: MetricStats {
                            median: 5.35,
                            min: 5.3,
                            max: 5.4,
                        },
                        base_sys_cpu: MetricStats {
                            median: 2.2,
                            min: 2.2,
                            max: 2.2,
                        },
                        cand_sys_cpu: MetricStats {
                            median: 2.4,
                            min: 2.4,
                            max: 2.4,
                        },
                        cpu_delta_pct: 6.9,
                        base_efficiency: MetricStats {
                            median: 263.4,
                            min: 260.3,
                            max: 266.7,
                        },
                        cand_efficiency: MetricStats {
                            median: 234.8,
                            min: 232.1,
                            max: 237.7,
                        },
                        efficiency_delta_pct: -10.9,
                        base_rss_kib: MetricStats {
                            median: 52_000.0,
                            min: 51_000.0,
                            max: 53_000.0,
                        },
                        cand_rss_kib: MetricStats {
                            median: 54_000.0,
                            min: 53_500.0,
                            max: 54_500.0,
                        },
                        base_bad_total: 0,
                        cand_bad_total: 0,
                        verdict: Verdict::Slower,
                        warnings: vec![Warning {
                            severity: WarningSeverity::Warn,
                            code: "tls_regression".to_owned(),
                            message: "TLS throughput dropped beyond noise threshold".to_owned(),
                        }],
                    },
                ],
            },
        };

        let md = "# Benchmark\n\n| case | delta |\n|---|---|\n| plain-8-32-32 | +11.6% |\n";
        let html = render_html(&report, md);

        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("</html>"));
        assert!(html.contains("<svg"));
        assert!(html.contains("A/B Comparison"));
        assert!(html.contains("plain-8-32-32"));
        assert!(html.contains("tls-4-16-16"));
        assert!(html.contains("FASTER"));
        assert!(html.contains("SLOWER"));
        assert!(html.contains("WARNINGS"));
        assert!(html.contains("load_drift"));
        assert!(html.contains("tls_regression"));
        assert!(html.contains("dirty"));
        assert!(html.contains("Copy Markdown"));
        assert!(html.contains("id=\"markdown-source\""));
        assert!(html.contains("| plain-8-32-32 | +11.6% |"));
        assert!(html.contains("hatch-base-sys"));
        assert!(html.contains("hatch-cand-sys"));
        assert_no_bad_svg_floats(&html);
    }

    #[test]
    fn renders_single_and_direct_reports() {
        let single_case = CaseSingleResult {
            spec: sample_spec("plain-1-1-1", TransportMode::Plain, 1),
            direct: false,
            load_before: [0.1, 0.1, 0.1],
            load_after: [0.15, 0.12, 0.1],
            runs: vec![sample_run(1, "target", 1250.0, 1.1, 1.9)],
            throughput: MetricStats {
                median: 1250.0,
                min: 1250.0,
                max: 1250.0,
            },
            proxy_cpu: MetricStats {
                median: 3.0,
                min: 3.0,
                max: 3.0,
            },
            proxy_user_cpu: MetricStats {
                median: 1.1,
                min: 1.1,
                max: 1.1,
            },
            proxy_sys_cpu: MetricStats {
                median: 1.9,
                min: 1.9,
                max: 1.9,
            },
            efficiency: MetricStats {
                median: 416.7,
                min: 416.7,
                max: 416.7,
            },
            proxy_rss_kib: MetricStats {
                median: 32_768.0,
                min: 32_768.0,
                max: 32_768.0,
            },
            bad_total: 0,
            warnings: Vec::new(),
        };

        let single_report = BenchmarkReport {
            schema_version: REPORT_SCHEMA_VERSION,
            timestamp_utc: "2026-12-26T16:10:00Z".to_owned(),
            command: "cargo bench-e2e run HEAD --suite plain".to_owned(),
            host: sample_host(),
            pinning: CpuPinning::default(),
            nntpbench: sample_nntpbench(),
            warnings: Vec::new(),
            payload: ReportPayload::Single {
                target: Some(sample_prov("HEAD", "cccc777788889999", false)),
                direct: false,
                cases: vec![single_case.clone()],
            },
        };
        let html_single = render_html(&single_report, "# Single");
        assert!(html_single.contains("Single Run"));
        assert!(html_single.contains("PASS"));
        assert!(html_single.contains("plain-1-1-1"));
        assert!(html_single.contains("1,250.0"));
        assert_no_bad_svg_floats(&html_single);

        let mut direct_case = single_case;
        direct_case.direct = true;
        direct_case.proxy_cpu = MetricStats {
            median: 0.0,
            min: 0.0,
            max: 0.0,
        };
        direct_case.proxy_user_cpu = direct_case.proxy_cpu;
        direct_case.proxy_sys_cpu = direct_case.proxy_cpu;
        direct_case.efficiency = direct_case.proxy_cpu;
        let direct_report = BenchmarkReport {
            payload: ReportPayload::Single {
                target: None,
                direct: true,
                cases: vec![direct_case],
            },
            ..single_report
        };
        let html_direct = render_html(&direct_report, "# Direct");
        assert!(html_direct.contains("Direct Ceiling"));
        assert!(html_direct.contains("CEILING"));
        assert!(html_direct.contains("Direct generator ceiling"));
        assert!(html_direct.contains("bypasses nntp-proxy"));
        assert_no_bad_svg_floats(&html_direct);
    }

    #[test]
    fn escapes_html_and_handles_edge_cases() {
        let payload = "<script>alert(\"x\")</script> & 'quoted'";
        assert_eq!(
            escape_html(payload),
            "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp; &#x27;quoted&#x27;"
        );

        let mut host = sample_host();
        host.cpu_model = format!("CPU {payload}");
        host.hostname = format!("host-{payload}");

        let report = BenchmarkReport {
            schema_version: REPORT_SCHEMA_VERSION,
            timestamp_utc: "2026-12-26T16:20:00Z".to_owned(),
            command: format!("bench {payload}"),
            host,
            pinning: CpuPinning::default(),
            nntpbench: sample_nntpbench(),
            warnings: vec![Warning {
                severity: WarningSeverity::Error,
                code: "xss_check".to_owned(),
                message: payload.to_owned(),
            }],
            payload: ReportPayload::Compare {
                base: sample_prov(payload, "1234", false),
                cand: sample_prov("cand", "5678", false),
                cases: vec![CaseCompareResult {
                    spec: sample_spec(payload, TransportMode::Plain, 1),
                    load_before: [f64::NAN, 0.0, f64::INFINITY],
                    load_after: [0.0, f64::NEG_INFINITY, 0.0],
                    base_runs: vec![sample_run(1, "base", f64::NAN, 0.0, 0.0)],
                    cand_runs: vec![sample_run(1, "cand", 0.0, f64::INFINITY, 0.0)],
                    base_throughput: MetricStats {
                        median: f64::NAN,
                        min: 0.0,
                        max: f64::INFINITY,
                    },
                    cand_throughput: MetricStats {
                        median: 0.0,
                        min: 0.0,
                        max: 0.0,
                    },
                    throughput_delta_pct: f64::NAN,
                    paired_ratios: Vec::new(),
                    paired_ratio_median: f64::NAN,
                    base_cpu: MetricStats {
                        median: 0.0,
                        min: 0.0,
                        max: 0.0,
                    },
                    cand_cpu: MetricStats {
                        median: f64::INFINITY,
                        min: 0.0,
                        max: 0.0,
                    },
                    base_user_cpu: MetricStats {
                        median: 0.0,
                        min: 0.0,
                        max: 0.0,
                    },
                    cand_user_cpu: MetricStats {
                        median: f64::NAN,
                        min: 0.0,
                        max: 0.0,
                    },
                    base_sys_cpu: MetricStats {
                        median: 0.0,
                        min: 0.0,
                        max: 0.0,
                    },
                    cand_sys_cpu: MetricStats {
                        median: 0.0,
                        min: 0.0,
                        max: 0.0,
                    },
                    cpu_delta_pct: f64::NEG_INFINITY,
                    base_efficiency: MetricStats {
                        median: 0.0,
                        min: 0.0,
                        max: 0.0,
                    },
                    cand_efficiency: MetricStats {
                        median: f64::NAN,
                        min: 0.0,
                        max: 0.0,
                    },
                    efficiency_delta_pct: f64::INFINITY,
                    base_rss_kib: MetricStats {
                        median: 0.0,
                        min: 0.0,
                        max: 0.0,
                    },
                    cand_rss_kib: MetricStats {
                        median: 0.0,
                        min: 0.0,
                        max: 0.0,
                    },
                    base_bad_total: 0,
                    cand_bad_total: 0,
                    verdict: Verdict::Invalid,
                    warnings: Vec::new(),
                }],
            },
        };

        let html = render_html(&report, payload);
        assert!(!html.contains("<script>alert("));
        assert!(html.contains("&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;"));
        assert!(html.contains("INVALID"));
        assert_no_bad_svg_floats(&html);

        // Empty cases list must render cleanly without panics
        let empty_report = BenchmarkReport {
            payload: ReportPayload::Single {
                target: None,
                direct: false,
                cases: Vec::new(),
            },
            warnings: Vec::new(),
            ..report
        };
        let html_empty = render_html(&empty_report, "");
        assert!(html_empty.contains("No benchmark cases"));
        assert!(html_empty.contains("PASS"));
        assert_no_bad_svg_floats(&html_empty);
    }
}
