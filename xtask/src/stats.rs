use crate::model::{
    BenchmarkReport, CaseCompareResult, CaseSingleResult, CaseSpec, HostInfo, MetricStats,
    RunSample, Warning,
};

pub fn compute_metric_stats(_values: &[f64]) -> MetricStats {
    todo!("implement compute_metric_stats")
}

pub fn summarize_single_case(
    _spec: CaseSpec,
    _direct: bool,
    _host: &HostInfo,
    _load_before: [f64; 3],
    _load_after: [f64; 3],
    _runs: Vec<RunSample>,
) -> CaseSingleResult {
    todo!("implement summarize_single_case")
}

pub fn summarize_compare_case(
    _spec: CaseSpec,
    _host: &HostInfo,
    _load_before: [f64; 3],
    _load_after: [f64; 3],
    _base_runs: Vec<RunSample>,
    _cand_runs: Vec<RunSample>,
) -> CaseCompareResult {
    todo!("implement summarize_compare_case")
}

pub fn diff_single_reports(
    _base: &BenchmarkReport,
    _cand: &BenchmarkReport,
) -> anyhow::Result<BenchmarkReport> {
    todo!("implement diff_single_reports")
}

pub fn collect_report_warnings(_report: &BenchmarkReport) -> Vec<Warning> {
    todo!("implement collect_report_warnings")
}
