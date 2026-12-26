use crate::model::{
    BinaryProvenance, CaseCompareResult, CaseSingleResult, CaseSpec, HostInfo, MetricStats,
    REPORT_SCHEMA_VERSION, ReportPayload, RunSample, Verdict, Warning, WarningSeverity,
};
use anyhow::bail;
use std::collections::{BTreeMap, HashSet};

const VERDICT_MIN_DELTA_PCT: f64 = 2.0;
const PAIR_FASTER_RATIO: f64 = 1.005;
const PAIR_SLOWER_RATIO: f64 = 0.995;
const GENERATOR_BOTTLENECK_MIN_THREADS: usize = 4;
const GENERATOR_BOTTLENECK_UTIL_THRESHOLD: f64 = 0.20;
const GENERATOR_BOTTLENECK_MIB_THRESHOLD: f64 = 20_000.0;
const NOISY_HOST_LOAD_FACTOR: f64 = 0.75;
const NOISY_HOST_SPREAD_THRESHOLD: f64 = 0.12;
const SHORT_SHA_LEN: usize = 12;

/// Computes exact median, min, and max for a slice of samples.
///
/// Empty slices return zeroed stats so callers can format missing data without
/// branching on `Option` or risking `NaN`.
pub fn compute_metric_stats(values: &[f64]) -> MetricStats {
    if values.is_empty() {
        return MetricStats {
            median: 0.0,
            min: 0.0,
            max: 0.0,
        };
    }

    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);

    let len = sorted.len();
    let mid = len / 2;
    let median = if len.is_multiple_of(2) {
        f64::midpoint(sorted[mid - 1], sorted[mid])
    } else {
        sorted[mid]
    };

    MetricStats {
        median,
        min: sorted[0],
        max: sorted[len - 1],
    }
}

pub fn summarize_single_case(
    spec: CaseSpec,
    direct: bool,
    host: &HostInfo,
    load_before: [f64; 3],
    load_after: [f64; 3],
    runs: Vec<RunSample>,
) -> CaseSingleResult {
    let throughput = metric_stats_of(&runs, |r| r.mib_per_sec);
    let proxy_cpu = metric_stats_of(&runs, |r| r.proxy_cpu_secs);
    let proxy_user_cpu = metric_stats_of(&runs, |r| r.proxy_user_secs);
    let proxy_sys_cpu = metric_stats_of(&runs, |r| r.proxy_sys_secs);
    let efficiency = metric_stats_of(&runs, |r| r.mib_per_cpu_sec);
    let proxy_rss_kib = metric_stats_of(&runs, |r| r.proxy_rss_kib as f64);
    let bad_total = sum_bad_requests(&runs);

    let mut warnings = Vec::new();
    if bad_total > 0 {
        warnings.push(Warning {
            severity: WarningSeverity::Error,
            code: "INCOMPLETE_REQUESTS".to_string(),
            message: format!("{bad_total} incomplete requests or timed-out connections"),
        });
    }

    if !direct && let Some(warning) = check_generator_bottleneck(&spec, &runs, throughput, None) {
        warnings.push(warning);
    }

    if let Some(warning) = check_noisy_host(host, load_before, load_after, &[("run", throughput)]) {
        warnings.push(warning);
    }

    CaseSingleResult {
        spec,
        direct,
        load_before,
        load_after,
        runs,
        throughput,
        proxy_cpu,
        proxy_user_cpu,
        proxy_sys_cpu,
        efficiency,
        proxy_rss_kib,
        bad_total,
        warnings,
    }
}

pub fn summarize_compare_case(
    spec: CaseSpec,
    host: &HostInfo,
    load_before: [f64; 3],
    load_after: [f64; 3],
    base_runs: Vec<RunSample>,
    cand_runs: Vec<RunSample>,
) -> CaseCompareResult {
    let base_throughput = metric_stats_of(&base_runs, |r| r.mib_per_sec);
    let cand_throughput = metric_stats_of(&cand_runs, |r| r.mib_per_sec);
    let throughput_delta_pct = pct_delta(base_throughput.median, cand_throughput.median);

    let paired_ratios = compute_paired_ratios(&base_runs, &cand_runs);
    let paired_ratio_median = compute_metric_stats(&paired_ratios).median;

    let base_cpu = metric_stats_of(&base_runs, |r| r.proxy_cpu_secs);
    let cand_cpu = metric_stats_of(&cand_runs, |r| r.proxy_cpu_secs);
    let base_user_cpu = metric_stats_of(&base_runs, |r| r.proxy_user_secs);
    let cand_user_cpu = metric_stats_of(&cand_runs, |r| r.proxy_user_secs);
    let base_sys_cpu = metric_stats_of(&base_runs, |r| r.proxy_sys_secs);
    let cand_sys_cpu = metric_stats_of(&cand_runs, |r| r.proxy_sys_secs);
    let cpu_delta_pct = pct_delta(base_cpu.median, cand_cpu.median);

    let base_efficiency = metric_stats_of(&base_runs, |r| r.mib_per_cpu_sec);
    let cand_efficiency = metric_stats_of(&cand_runs, |r| r.mib_per_cpu_sec);
    let efficiency_delta_pct = pct_delta(base_efficiency.median, cand_efficiency.median);

    let base_rss_kib = metric_stats_of(&base_runs, |r| r.proxy_rss_kib as f64);
    let cand_rss_kib = metric_stats_of(&cand_runs, |r| r.proxy_rss_kib as f64);

    let base_bad_total = sum_bad_requests(&base_runs);
    let cand_bad_total = sum_bad_requests(&cand_runs);

    let verdict = classify_verdict(
        base_runs.len(),
        cand_runs.len(),
        base_bad_total,
        cand_bad_total,
        &paired_ratios,
        paired_ratio_median,
    );

    let mut warnings = Vec::new();
    let total_bad = base_bad_total.saturating_add(cand_bad_total);
    if total_bad > 0 {
        warnings.push(Warning {
            severity: WarningSeverity::Error,
            code: "INCOMPLETE_REQUESTS".to_string(),
            message: format!(
                "{total_bad} incomplete requests or timed-out connections (base={base_bad_total}, cand={cand_bad_total})"
            ),
        });
    }

    let pairs = paired_ratios.len();
    if pairs == 1 {
        warnings.push(Warning {
            severity: WarningSeverity::Warn,
            code: "LOW_SAMPLES".to_string(),
            message: "only 1 paired sample (n=1 is insufficient to distinguish signal from noise)"
                .to_string(),
        });
    } else if pairs < 3 {
        warnings.push(Warning {
            severity: WarningSeverity::Warn,
            code: "LOW_SAMPLES".to_string(),
            message: format!("only {pairs} paired samples (recommend at least 3)"),
        });
    }

    if let Some(warning) =
        check_generator_bottleneck(&spec, &base_runs, base_throughput, Some("base")).or_else(|| {
            check_generator_bottleneck(&spec, &cand_runs, cand_throughput, Some("cand"))
        })
    {
        warnings.push(warning);
    }

    if let Some(warning) = check_noisy_host(
        host,
        load_before,
        load_after,
        &[("base", base_throughput), ("cand", cand_throughput)],
    ) {
        warnings.push(warning);
    }

    CaseCompareResult {
        spec,
        load_before,
        load_after,
        base_runs,
        cand_runs,
        base_throughput,
        cand_throughput,
        throughput_delta_pct,
        paired_ratios,
        paired_ratio_median,
        base_cpu,
        cand_cpu,
        base_user_cpu,
        cand_user_cpu,
        base_sys_cpu,
        cand_sys_cpu,
        cpu_delta_pct,
        base_efficiency,
        cand_efficiency,
        efficiency_delta_pct,
        base_rss_kib,
        cand_rss_kib,
        base_bad_total,
        cand_bad_total,
        verdict,
        warnings,
    }
}

pub fn diff_single_reports(
    base: &crate::model::BenchmarkReport,
    cand: &crate::model::BenchmarkReport,
) -> anyhow::Result<crate::model::BenchmarkReport> {
    let (base_target, base_direct, base_cases) = match &base.payload {
        ReportPayload::Single {
            target,
            direct,
            cases,
        } => (target.as_ref(), *direct, cases),
        ReportPayload::Compare { .. } => {
            bail!("base report must use single mode to diff two reports")
        }
    };
    let (cand_target, cand_direct, cand_cases) = match &cand.payload {
        ReportPayload::Single {
            target,
            direct,
            cases,
        } => (target.as_ref(), *direct, cases),
        ReportPayload::Compare { .. } => {
            bail!("candidate report must use single mode to diff two reports")
        }
    };

    let base_by_name: BTreeMap<&str, &CaseSingleResult> = base_cases
        .iter()
        .map(|case| (case.spec.name.as_str(), case))
        .collect();

    let mut compared_cases = Vec::new();
    for cand_case in cand_cases {
        if let Some(base_case) = base_by_name.get(cand_case.spec.name.as_str()) {
            compared_cases.push(summarize_compare_case(
                cand_case.spec.clone(),
                &cand.host,
                base_case.load_before,
                cand_case.load_after,
                base_case.runs.clone(),
                cand_case.runs.clone(),
            ));
        }
    }

    if compared_cases.is_empty() {
        bail!(
            "no matching benchmark cases between base ({} cases) and candidate ({} cases)",
            base_cases.len(),
            cand_cases.len()
        );
    }

    let mut warnings = vec![Warning {
        severity: WarningSeverity::Warn,
        code: "UNMATCHED_HISTORY_DIFF".to_string(),
        message: "runs were captured in separate sessions (not interleaved); thermal or background drift may bias comparisons".to_string(),
    }];

    if base.host.cpu_model != cand.host.cpu_model {
        warnings.push(Warning {
            severity: WarningSeverity::Warn,
            code: "HOST_MISMATCH".to_string(),
            message: format!(
                "CPU model differs between base ({}) and candidate ({})",
                base.host.cpu_model, cand.host.cpu_model
            ),
        });
    }

    if base.nntpbench.sha256 != cand.nntpbench.sha256 {
        warnings.push(Warning {
            severity: WarningSeverity::Warn,
            code: "NNTPBENCH_MISMATCH".to_string(),
            message: format!(
                "nntpbench sha256 differs between base ({}) and candidate ({})",
                short_prefix(&base.nntpbench.sha256, SHORT_SHA_LEN),
                short_prefix(&cand.nntpbench.sha256, SHORT_SHA_LEN),
            ),
        });
    }

    let base_prov = base_target
        .cloned()
        .unwrap_or_else(|| synthetic_provenance(base_direct, "base"));
    let cand_prov = cand_target
        .cloned()
        .unwrap_or_else(|| synthetic_provenance(cand_direct, "cand"));

    let command = format!("diff ({}) vs ({})", base.command, cand.command);

    Ok(crate::model::BenchmarkReport {
        schema_version: REPORT_SCHEMA_VERSION,
        timestamp_utc: cand.timestamp_utc.clone(),
        command,
        host: cand.host.clone(),
        pinning: cand.pinning.clone(),
        nntpbench: cand.nntpbench.clone(),
        payload: ReportPayload::Compare {
            base: base_prov,
            cand: cand_prov,
            cases: compared_cases,
        },
        warnings,
    })
}

pub fn collect_report_warnings(report: &crate::model::BenchmarkReport) -> Vec<Warning> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for warning in &report.warnings {
        let key = (
            severity_key(warning.severity),
            warning.code.clone(),
            warning.message.clone(),
        );
        if seen.insert(key) {
            out.push(warning.clone());
        }
    }

    match &report.payload {
        ReportPayload::Compare { cases, .. } => {
            for case in cases {
                push_case_warnings(&mut out, &mut seen, &case.spec.name, &case.warnings);
            }
        }
        ReportPayload::Single { cases, .. } => {
            for case in cases {
                push_case_warnings(&mut out, &mut seen, &case.spec.name, &case.warnings);
            }
        }
    }

    out
}

fn severity_key(severity: WarningSeverity) -> u8 {
    match severity {
        WarningSeverity::Warn => 0,
        WarningSeverity::Error => 1,
    }
}

fn push_case_warnings(
    out: &mut Vec<Warning>,
    seen: &mut HashSet<(u8, String, String)>,
    case_name: &str,
    warnings: &[Warning],
) {
    for warning in warnings {
        let message = format!("{case_name}: {}", warning.message);
        let key = (
            severity_key(warning.severity),
            warning.code.clone(),
            message.clone(),
        );
        if seen.insert(key) {
            out.push(Warning {
                severity: warning.severity,
                code: warning.code.clone(),
                message,
            });
        }
    }
}

fn metric_stats_of(runs: &[RunSample], f: impl Fn(&RunSample) -> f64) -> MetricStats {
    let values: Vec<f64> = runs.iter().map(f).collect();
    compute_metric_stats(&values)
}

fn sum_bad_requests(runs: &[RunSample]) -> u64 {
    runs.iter()
        .map(|r| {
            r.incomplete_requests
                .saturating_add(r.timed_out_connections)
        })
        .fold(0u64, u64::saturating_add)
}

fn pct_delta(base: f64, cand: f64) -> f64 {
    if base > 0.0 {
        (cand / base - 1.0) * 100.0
    } else {
        0.0
    }
}

fn compute_paired_ratios(base_runs: &[RunSample], cand_runs: &[RunSample]) -> Vec<f64> {
    if base_runs.is_empty() || cand_runs.is_empty() {
        return Vec::new();
    }

    let expected_pairs = base_runs.len().min(cand_runs.len());
    let mut base_by_pair = BTreeMap::new();
    let mut cand_by_pair = BTreeMap::new();

    for run in base_runs {
        base_by_pair.insert(run.pair, run);
    }
    for run in cand_runs {
        cand_by_pair.insert(run.pair, run);
    }

    let unique_pair_ids =
        base_by_pair.len() == base_runs.len() && cand_by_pair.len() == cand_runs.len();
    if unique_pair_ids {
        let matched: Vec<(&RunSample, &RunSample)> = base_by_pair
            .iter()
            .filter_map(|(pair, base)| cand_by_pair.get(pair).map(|cand| (*base, *cand)))
            .collect();
        if matched.len() == expected_pairs {
            return matched
                .into_iter()
                .map(|(base, cand)| pair_ratio(base, cand))
                .collect();
        }
    }

    base_runs
        .iter()
        .zip(cand_runs.iter())
        .map(|(base, cand)| pair_ratio(base, cand))
        .collect()
}

fn pair_ratio(base: &RunSample, cand: &RunSample) -> f64 {
    if base.mib_per_sec > 0.0 {
        cand.mib_per_sec / base.mib_per_sec
    } else {
        0.0
    }
}

fn classify_verdict(
    base_len: usize,
    cand_len: usize,
    base_bad_total: u64,
    cand_bad_total: u64,
    paired_ratios: &[f64],
    paired_ratio_median: f64,
) -> Verdict {
    if base_bad_total > 0 || cand_bad_total > 0 || base_len == 0 || cand_len == 0 {
        return Verdict::Invalid;
    }

    let n = paired_ratios.len();
    if n == 0 {
        return Verdict::Invalid;
    }
    if n == 1 {
        return Verdict::Noise;
    }

    let delta_pct = (paired_ratio_median - 1.0) * 100.0;
    if delta_pct.abs() < VERDICT_MIN_DELTA_PCT {
        return Verdict::Noise;
    }

    let required = if n >= 5 { (4 * n).div_ceil(5) } else { n };

    if delta_pct > 0.0 {
        let agreeing = paired_ratios
            .iter()
            .filter(|&&ratio| ratio > PAIR_FASTER_RATIO)
            .count();
        if agreeing >= required {
            Verdict::Faster
        } else {
            Verdict::Noise
        }
    } else {
        let agreeing = paired_ratios
            .iter()
            .filter(|&&ratio| ratio < PAIR_SLOWER_RATIO)
            .count();
        if agreeing >= required {
            Verdict::Slower
        } else {
            Verdict::Noise
        }
    }
}

fn check_generator_bottleneck(
    spec: &CaseSpec,
    runs: &[RunSample],
    throughput: MetricStats,
    side_label: Option<&str>,
) -> Option<Warning> {
    if spec.proxy_threads < GENERATOR_BOTTLENECK_MIN_THREADS
        || runs.is_empty()
        || throughput.median >= GENERATOR_BOTTLENECK_MIB_THRESHOLD
    {
        return None;
    }

    let utils: Vec<f64> = runs
        .iter()
        .filter(|r| r.elapsed_secs > 0.0)
        .map(|r| r.proxy_cpu_secs / (r.elapsed_secs * spec.proxy_threads as f64))
        .collect();
    if utils.is_empty() {
        return None;
    }

    let median_util = compute_metric_stats(&utils).median;
    if median_util >= GENERATOR_BOTTLENECK_UTIL_THRESHOLD {
        return None;
    }

    let cores_used = median_util * spec.proxy_threads as f64;
    let prefix = side_label.map_or_else(String::new, |s| format!("{s}: "));
    Some(Warning {
        severity: WarningSeverity::Warn,
        code: "GENERATOR_BOTTLENECK".to_string(),
        message: format!(
            "{prefix}proxy used {cores_used:.2} of {} cores ({:.0}% util) at {:.1} MiB/s; likely generator/upstream bottleneck",
            spec.proxy_threads,
            median_util * 100.0,
            throughput.median,
        ),
    })
}

fn check_noisy_host(
    host: &HostInfo,
    load_before: [f64; 3],
    load_after: [f64; 3],
    throughputs: &[(&str, MetricStats)],
) -> Option<Warning> {
    let peak_load = load_before[0].max(load_after[0]);
    let load_limit = host.physical_cores as f64 * NOISY_HOST_LOAD_FACTOR;
    let high_load = host.physical_cores > 0 && peak_load > load_limit;

    let high_spread = throughputs.iter().find_map(|(label, stats)| {
        if stats.median > 0.0 {
            let spread = (stats.max - stats.min) / stats.median;
            if spread > NOISY_HOST_SPREAD_THRESHOLD {
                return Some((*label, spread));
            }
        }
        None
    });

    match (high_load, high_spread) {
        (true, Some((label, spread))) => Some(Warning {
            severity: WarningSeverity::Warn,
            code: "NOISY_HOST".to_string(),
            message: format!(
                "1m load {peak_load:.2} exceeds {load_limit:.2} ({} physical cores) and {label} throughput spread is {:.1}%",
                host.physical_cores,
                spread * 100.0,
            ),
        }),
        (true, None) => Some(Warning {
            severity: WarningSeverity::Warn,
            code: "NOISY_HOST".to_string(),
            message: format!(
                "1m load {peak_load:.2} exceeds {load_limit:.2} (75% of {} physical cores)",
                host.physical_cores,
            ),
        }),
        (false, Some((label, spread))) => Some(Warning {
            severity: WarningSeverity::Warn,
            code: "NOISY_HOST".to_string(),
            message: format!(
                "{label} throughput spread is {:.1}% (exceeds {:.0}% threshold)",
                spread * 100.0,
                NOISY_HOST_SPREAD_THRESHOLD * 100.0,
            ),
        }),
        (false, None) => None,
    }
}

fn synthetic_provenance(direct: bool, fallback_label: &str) -> BinaryProvenance {
    let label = if direct { "direct" } else { fallback_label };
    BinaryProvenance {
        label: label.to_string(),
        git_rev: None,
        dirty: None,
        path: std::path::PathBuf::new(),
        sha256: String::new(),
        profile: String::new(),
        rustflags: String::new(),
        rustc_version: String::new(),
    }
}

fn short_prefix(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        BenchmarkReport, CpuPinning, NntpbenchInfo, PinMode, TransportMode, VerificationPolicy,
    };
    use std::path::PathBuf;

    fn sample_host(physical_cores: usize) -> HostInfo {
        HostInfo {
            hostname: "test-host".to_string(),
            os: "linux".to_string(),
            kernel: "6.12.0".to_string(),
            arch: "x86_64".to_string(),
            cpu_model: "AMD Ryzen 9 9950X".to_string(),
            logical_cpus: physical_cores * 2,
            physical_cores,
            socket_buffer_bytes: 262_144,
            rmem_max: Some(16_777_216),
            wmem_max: Some(16_777_216),
            l3_domains: Vec::new(),
            load_start: [0.5, 0.4, 0.3],
            load_end: Some([0.6, 0.4, 0.3]),
        }
    }

    fn sample_spec(name: &str, proxy_threads: usize) -> CaseSpec {
        CaseSpec {
            name: name.to_string(),
            transport: TransportMode::Plain,
            proxy_threads,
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

    fn sample_run(
        pair: usize,
        side: &str,
        mib_per_sec: f64,
        elapsed_secs: f64,
        proxy_user_secs: f64,
        proxy_sys_secs: f64,
        incomplete_requests: u64,
    ) -> RunSample {
        let proxy_cpu_secs = proxy_user_secs + proxy_sys_secs;
        let mib_per_cpu_sec = if proxy_cpu_secs > 0.0 {
            (mib_per_sec * elapsed_secs) / proxy_cpu_secs
        } else {
            0.0
        };
        RunSample {
            pair,
            side: side.to_string(),
            requests: 10_000,
            bytes: (mib_per_sec * elapsed_secs * 1024.0 * 1024.0) as u64,
            elapsed_secs,
            mib_per_sec,
            proxy_user_secs,
            proxy_sys_secs,
            proxy_cpu_secs,
            mib_per_cpu_sec,
            client_cpu_secs: elapsed_secs * 2.0,
            proxy_rss_kib: 42_000,
            incomplete_requests,
            timed_out_connections: 0,
        }
    }

    fn sample_provenance(label: &str, rev: &str) -> BinaryProvenance {
        BinaryProvenance {
            label: label.to_string(),
            git_rev: Some(rev.to_string()),
            dirty: Some(false),
            path: PathBuf::from(format!("/tmp/{label}")),
            sha256: format!("sha-{label}"),
            profile: "profiling".to_string(),
            rustflags: "-C target-cpu=native".to_string(),
            rustc_version: "rustc 1.88.0".to_string(),
        }
    }

    fn single_report(
        label: &str,
        cpu_model: &str,
        nntpbench_sha: &str,
        cases: Vec<CaseSingleResult>,
    ) -> BenchmarkReport {
        let mut host = sample_host(16);
        host.cpu_model = cpu_model.to_string();
        BenchmarkReport {
            schema_version: REPORT_SCHEMA_VERSION,
            timestamp_utc: "2026-04-01T12:00:00Z".to_string(),
            command: format!("run {label}"),
            host,
            pinning: CpuPinning {
                mode: PinMode::None,
                upstream: None,
                measured: None,
                client: None,
            },
            nntpbench: NntpbenchInfo {
                path: PathBuf::from("/usr/local/bin/nntpbench"),
                sha256: nntpbench_sha.to_string(),
                source: "pinned".to_string(),
                git_rev: Some("deadbeef".to_string()),
                supports_tls: true,
                supports_nodelay: true,
                supports_verification_policy: true,
            },
            payload: ReportPayload::Single {
                target: Some(sample_provenance(label, label)),
                direct: false,
                cases,
            },
            warnings: Vec::new(),
        }
    }

    #[test]
    fn metric_stats_handles_odd_even_single_and_empty() {
        let empty = compute_metric_stats(&[]);
        assert_eq!(empty.median, 0.0);
        assert_eq!(empty.min, 0.0);
        assert_eq!(empty.max, 0.0);

        let single = compute_metric_stats(&[42.5]);
        assert_eq!(single.median, 42.5);
        assert_eq!(single.min, 42.5);
        assert_eq!(single.max, 42.5);

        let odd = compute_metric_stats(&[30.0, 10.0, 20.0]);
        assert_eq!(odd.median, 20.0);
        assert_eq!(odd.min, 10.0);
        assert_eq!(odd.max, 30.0);

        let even = compute_metric_stats(&[40.0, 10.0, 30.0, 20.0]);
        assert_eq!(even.median, 25.0);
        assert_eq!(even.min, 10.0);
        assert_eq!(even.max, 40.0);
    }

    #[test]
    fn verdict_faster_slower_noise_and_invalid() {
        let host = sample_host(16);
        let spec = sample_spec("plain-8t", 8);

        let faster = summarize_compare_case(
            spec.clone(),
            &host,
            [0.4, 0.3, 0.2],
            [0.5, 0.3, 0.2],
            vec![
                sample_run(1, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
                sample_run(2, "base", 22_100.0, 1.0, 2.0, 2.0, 0),
                sample_run(3, "base", 21_900.0, 1.0, 2.0, 2.0, 0),
            ],
            vec![
                sample_run(1, "cand", 24_068.0, 1.0, 1.8, 1.9, 0),
                sample_run(2, "cand", 24_177.0, 1.0, 1.8, 1.9, 0),
                sample_run(3, "cand", 23_958.0, 1.0, 1.8, 1.9, 0),
            ],
        );
        assert_eq!(faster.verdict, Verdict::Faster);
        assert!(faster.paired_ratio_median > 1.09);

        let slower = summarize_compare_case(
            spec.clone(),
            &host,
            [0.4, 0.3, 0.2],
            [0.5, 0.3, 0.2],
            vec![
                sample_run(1, "base", 24_000.0, 1.0, 2.0, 2.0, 0),
                sample_run(2, "base", 24_100.0, 1.0, 2.0, 2.0, 0),
                sample_run(3, "base", 23_900.0, 1.0, 2.0, 2.0, 0),
            ],
            vec![
                sample_run(1, "cand", 22_000.0, 1.0, 2.2, 2.2, 0),
                sample_run(2, "cand", 22_100.0, 1.0, 2.2, 2.2, 0),
                sample_run(3, "cand", 21_900.0, 1.0, 2.2, 2.2, 0),
            ],
        );
        assert_eq!(slower.verdict, Verdict::Slower);

        let crossing = summarize_compare_case(
            spec.clone(),
            &host,
            [0.4, 0.3, 0.2],
            [0.5, 0.3, 0.2],
            vec![
                sample_run(1, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
                sample_run(2, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
                sample_run(3, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
            ],
            vec![
                sample_run(1, "cand", 23_000.0, 1.0, 2.0, 2.0, 0),
                sample_run(2, "cand", 21_500.0, 1.0, 2.0, 2.0, 0),
                sample_run(3, "cand", 22_600.0, 1.0, 2.0, 2.0, 0),
            ],
        );
        assert_eq!(crossing.verdict, Verdict::Noise);

        let small_move = summarize_compare_case(
            spec.clone(),
            &host,
            [0.4, 0.3, 0.2],
            [0.5, 0.3, 0.2],
            vec![
                sample_run(1, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
                sample_run(2, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
                sample_run(3, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
            ],
            vec![
                sample_run(1, "cand", 22_200.0, 1.0, 2.0, 2.0, 0),
                sample_run(2, "cand", 22_200.0, 1.0, 2.0, 2.0, 0),
                sample_run(3, "cand", 22_200.0, 1.0, 2.0, 2.0, 0),
            ],
        );
        assert_eq!(small_move.verdict, Verdict::Noise);

        let single_pair = summarize_compare_case(
            spec.clone(),
            &host,
            [0.4, 0.3, 0.2],
            [0.5, 0.3, 0.2],
            vec![sample_run(1, "base", 22_000.0, 1.0, 2.0, 2.0, 0)],
            vec![sample_run(1, "cand", 26_000.0, 1.0, 1.8, 1.8, 0)],
        );
        assert_eq!(single_pair.verdict, Verdict::Noise);
        assert!(
            single_pair
                .warnings
                .iter()
                .any(|w| w.code == "LOW_SAMPLES" && w.message.contains("n=1"))
        );

        let invalid = summarize_compare_case(
            spec,
            &host,
            [0.4, 0.3, 0.2],
            [0.5, 0.3, 0.2],
            vec![sample_run(1, "base", 22_000.0, 1.0, 2.0, 2.0, 0)],
            vec![sample_run(1, "cand", 26_000.0, 1.0, 1.8, 1.8, 3)],
        );
        assert_eq!(invalid.verdict, Verdict::Invalid);
        assert!(
            invalid
                .warnings
                .iter()
                .any(|w| w.code == "INCOMPLETE_REQUESTS" && w.severity == WarningSeverity::Error)
        );
    }

    #[test]
    fn five_pairs_allows_four_of_five_agreement() {
        let host = sample_host(16);
        let spec = sample_spec("plain-8t", 8);
        let base = (1..=5)
            .map(|p| sample_run(p, "base", 20_000.0, 1.0, 2.0, 2.0, 0))
            .collect();
        let cand = vec![
            sample_run(1, "cand", 21_000.0, 1.0, 2.0, 2.0, 0),
            sample_run(2, "cand", 21_200.0, 1.0, 2.0, 2.0, 0),
            sample_run(3, "cand", 21_100.0, 1.0, 2.0, 2.0, 0),
            sample_run(4, "cand", 21_300.0, 1.0, 2.0, 2.0, 0),
            sample_run(5, "cand", 19_900.0, 1.0, 2.0, 2.0, 0),
        ];
        let result = summarize_compare_case(spec, &host, [0.5; 3], [0.5; 3], base, cand);
        assert_eq!(result.verdict, Verdict::Faster);
    }

    #[test]
    fn detects_generator_bottleneck_and_noisy_host() {
        let host = sample_host(8);
        let spec = sample_spec("plain-8t-starved", 8);
        // 6.2 GiB/s = 6348.8 MiB/s with 0.91 total CPU-seconds per elapsed second on 8 threads.
        let starved = summarize_single_case(
            spec.clone(),
            false,
            &host,
            [0.5, 0.4, 0.3],
            [0.6, 0.4, 0.3],
            vec![
                sample_run(1, "run", 6_348.8, 10.0, 3.1, 6.0, 0),
                sample_run(2, "run", 6_320.0, 10.0, 3.0, 6.1, 0),
            ],
        );
        assert!(
            starved
                .warnings
                .iter()
                .any(|w| w.code == "GENERATOR_BOTTLENECK")
        );

        let direct = summarize_single_case(
            spec.clone(),
            true,
            &host,
            [0.5, 0.4, 0.3],
            [0.6, 0.4, 0.3],
            vec![sample_run(1, "direct", 6_348.8, 10.0, 0.0, 0.0, 0)],
        );
        assert!(
            !direct
                .warnings
                .iter()
                .any(|w| w.code == "GENERATOR_BOTTLENECK")
        );

        let high_load = summarize_single_case(
            spec.clone(),
            false,
            &host,
            [7.5, 4.0, 2.0],
            [6.2, 4.0, 2.0],
            vec![sample_run(1, "run", 25_000.0, 1.0, 3.0, 3.0, 0)],
        );
        assert!(high_load.warnings.iter().any(|w| w.code == "NOISY_HOST"));

        let high_spread = summarize_single_case(
            spec,
            false,
            &host,
            [0.5, 0.4, 0.3],
            [0.5, 0.4, 0.3],
            vec![
                sample_run(1, "run", 20_000.0, 1.0, 3.0, 3.0, 0),
                sample_run(2, "run", 25_000.0, 1.0, 3.0, 3.0, 0),
                sample_run(3, "run", 30_000.0, 1.0, 3.0, 3.0, 0),
            ],
        );
        assert!(high_spread.warnings.iter().any(|w| w.code == "NOISY_HOST"));
    }

    #[test]
    fn diff_single_reports_adds_history_and_mismatch_warnings() {
        let host = sample_host(16);
        let spec = sample_spec("plain-8t", 8);
        let base_case = summarize_single_case(
            spec.clone(),
            false,
            &host,
            [0.4; 3],
            [0.5; 3],
            vec![
                sample_run(1, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
                sample_run(2, "base", 22_000.0, 1.0, 2.0, 2.0, 0),
            ],
        );
        let cand_case = summarize_single_case(
            spec,
            false,
            &host,
            [0.4; 3],
            [0.5; 3],
            vec![
                sample_run(1, "cand", 24_000.0, 1.0, 1.9, 1.9, 0),
                sample_run(2, "cand", 24_000.0, 1.0, 1.9, 1.9, 0),
            ],
        );

        let base = single_report(
            "ec96e528",
            "AMD Ryzen 9 7950X",
            "aaaa111122223333",
            vec![base_case],
        );
        let cand = single_report(
            "4e481198",
            "AMD Ryzen 9 9950X",
            "bbbb444455556666",
            vec![cand_case],
        );

        let diff = diff_single_reports(&base, &cand).expect("diff should succeed");
        let codes: Vec<&str> = diff.warnings.iter().map(|w| w.code.as_str()).collect();
        assert!(codes.contains(&"UNMATCHED_HISTORY_DIFF"));
        assert!(codes.contains(&"HOST_MISMATCH"));
        assert!(codes.contains(&"NNTPBENCH_MISMATCH"));

        let aggregated = collect_report_warnings(&diff);
        assert!(
            aggregated
                .iter()
                .any(|w| w.code == "UNMATCHED_HISTORY_DIFF")
        );
        assert!(aggregated.iter().any(|w| w.code == "LOW_SAMPLES"));

        let err = diff_single_reports(&diff, &cand);
        assert!(err.is_err());
    }
}
