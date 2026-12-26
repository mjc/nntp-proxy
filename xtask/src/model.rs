use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const REPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    Plain,
    Tls,
}

impl TransportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Tls => "tls",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum VerificationPolicy {
    None,
    Full,
}

impl VerificationPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum PinMode {
    None,
    SameCcd,
    CrossCcd,
}

impl PinMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SameCcd => "same-ccd",
            Self::CrossCcd => "cross-ccd",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum SuiteName {
    Quick,
    Standard,
    Full,
    Plain,
    Tls,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseSpec {
    pub name: String,
    pub transport: TransportMode,
    pub proxy_threads: usize,
    pub backend_connections: usize,
    pub clients: usize,
    pub upstream_threads: usize,
    pub client_threads: usize,
    pub pipeline_depth: usize,
    pub article_bytes: usize,
    pub transfer_gib: u64,
    pub warmup_gib: u64,
    pub default_pairs: usize,
    pub verification: VerificationPolicy,
    pub command_mix: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryProvenance {
    pub label: String,
    pub git_rev: Option<String>,
    pub dirty: Option<bool>,
    pub path: PathBuf,
    pub sha256: String,
    pub profile: String,
    pub rustflags: String,
    pub rustc_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NntpbenchInfo {
    pub path: PathBuf,
    pub sha256: String,
    pub source: String,
    pub git_rev: Option<String>,
    pub supports_tls: bool,
    pub supports_nodelay: bool,
    pub supports_verification_policy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L3Domain {
    pub id: String,
    pub physical_cores: Vec<usize>,
    pub logical_cpus: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuPinning {
    pub mode: PinMode,
    pub upstream: Option<String>,
    pub measured: Option<String>,
    pub client: Option<String>,
}

impl Default for CpuPinning {
    fn default() -> Self {
        Self {
            mode: PinMode::None,
            upstream: None,
            measured: None,
            client: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub arch: String,
    pub cpu_model: String,
    pub logical_cpus: usize,
    pub physical_cores: usize,
    pub socket_buffer_bytes: usize,
    pub rmem_max: Option<u64>,
    pub wmem_max: Option<u64>,
    pub l3_domains: Vec<L3Domain>,
    pub load_start: [f64; 3],
    pub load_end: Option<[f64; 3]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSample {
    pub pair: usize,
    pub side: String,
    pub requests: u64,
    pub bytes: u64,
    pub elapsed_secs: f64,
    pub mib_per_sec: f64,
    pub proxy_user_secs: f64,
    pub proxy_sys_secs: f64,
    pub proxy_cpu_secs: f64,
    pub mib_per_cpu_sec: f64,
    pub client_cpu_secs: f64,
    pub proxy_rss_kib: u64,
    pub incomplete_requests: u64,
    pub timed_out_connections: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningSeverity {
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Warning {
    pub severity: WarningSeverity,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MetricStats {
    pub median: f64,
    pub min: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Faster,
    Slower,
    Noise,
    Invalid,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Faster => "FASTER",
            Self::Slower => "SLOWER",
            Self::Noise => "NOISE",
            Self::Invalid => "INVALID",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseSingleResult {
    pub spec: CaseSpec,
    pub direct: bool,
    pub load_before: [f64; 3],
    pub load_after: [f64; 3],
    pub runs: Vec<RunSample>,
    pub throughput: MetricStats,
    pub proxy_cpu: MetricStats,
    pub proxy_user_cpu: MetricStats,
    pub proxy_sys_cpu: MetricStats,
    pub efficiency: MetricStats,
    pub proxy_rss_kib: MetricStats,
    pub bad_total: u64,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseCompareResult {
    pub spec: CaseSpec,
    pub load_before: [f64; 3],
    pub load_after: [f64; 3],
    pub base_runs: Vec<RunSample>,
    pub cand_runs: Vec<RunSample>,
    pub base_throughput: MetricStats,
    pub cand_throughput: MetricStats,
    pub throughput_delta_pct: f64,
    pub paired_ratios: Vec<f64>,
    pub paired_ratio_median: f64,
    pub base_cpu: MetricStats,
    pub cand_cpu: MetricStats,
    pub base_user_cpu: MetricStats,
    pub cand_user_cpu: MetricStats,
    pub base_sys_cpu: MetricStats,
    pub cand_sys_cpu: MetricStats,
    pub cpu_delta_pct: f64,
    pub base_efficiency: MetricStats,
    pub cand_efficiency: MetricStats,
    pub efficiency_delta_pct: f64,
    pub base_rss_kib: MetricStats,
    pub cand_rss_kib: MetricStats,
    pub base_bad_total: u64,
    pub cand_bad_total: u64,
    pub verdict: Verdict,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ReportPayload {
    Compare {
        base: BinaryProvenance,
        cand: BinaryProvenance,
        cases: Vec<CaseCompareResult>,
    },
    Single {
        target: Option<BinaryProvenance>,
        direct: bool,
        cases: Vec<CaseSingleResult>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub schema_version: u32,
    pub timestamp_utc: String,
    pub command: String,
    pub host: HostInfo,
    pub pinning: CpuPinning,
    pub nntpbench: NntpbenchInfo,
    pub payload: ReportPayload,
    pub warnings: Vec<Warning>,
}
