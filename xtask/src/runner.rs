use crate::model::{
    BinaryProvenance, CaseCompareResult, CaseSingleResult, CaseSpec, CpuPinning, HostInfo,
    NntpbenchInfo, RunSample, TransportMode, VerificationPolicy,
};
use crate::proc_metrics::{CpuTimes, read_loadavg, read_proc_cpu, read_proc_rss_kib};
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const GIB_BYTES: u64 = 1024 * 1024 * 1024;
const MIB_BYTES: f64 = 1024.0 * 1024.0;
const PORT_WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const PORT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const UPSTREAM_MAX_CONNECTIONS: usize = 4096;
const UPSTREAM_MAX_PIPELINE_DEPTH: usize = 1024;
const WARMUP_MAX_CONNECTIONS: usize = 16;

pub struct RunContext<'a> {
    pub host: &'a HostInfo,
    pub pinning: &'a CpuPinning,
    pub nntpbench: &'a NntpbenchInfo,
    pub work_dir: &'a Path,
}

struct ChildGuard {
    child: Child,
    label: String,
}

impl ChildGuard {
    fn new(child: Child, label: impl Into<String>) -> Self {
        Self {
            child,
            label: label.into(),
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn stop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(unix)]
        {
            let pid = self.child.id() as libc::pid_t;
            // SAFETY: sending SIGTERM to our own live child process PID.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + GRACEFUL_STOP_TIMEOUT;
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ProxyConfigParams<'a> {
    port: u16,
    upstream_port: u16,
    spec: &'a CaseSpec,
    socket_buffer_bytes: usize,
    stats_file: &'a Path,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ClientCsvMetrics {
    requests: u64,
    bytes: u64,
    elapsed_secs: f64,
    client_cpu_secs: f64,
    client_rss_kib: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ClientStderrCounts {
    incomplete_requests: u64,
    timed_out_connections: u64,
}

struct ClientRunParams<'a> {
    port: u16,
    spec: &'a CaseSpec,
    connections: usize,
    transfer_bytes: u64,
    verification: VerificationPolicy,
}

pub fn run_compare_case(
    ctx: &RunContext<'_>,
    spec: &CaseSpec,
    base: &BinaryProvenance,
    cand: &BinaryProvenance,
) -> Result<CaseCompareResult> {
    validate_case_prerequisites(ctx, spec)?;
    std::fs::create_dir_all(ctx.work_dir)
        .with_context(|| format!("failed to create work dir {}", ctx.work_dir.display()))?;

    let (upstream_port, mut upstream) = start_upstream(ctx, spec)?;
    let load_before = read_loadavg();

    let mut base_runs = Vec::with_capacity(spec.default_pairs);
    let mut cand_runs = Vec::with_capacity(spec.default_pairs);

    for pair in 1..=spec.default_pairs {
        let order = if pair % 2 == 1 {
            [("base", base), ("cand", cand)]
        } else {
            [("cand", cand), ("base", base)]
        };

        for (side, binary) in order {
            let (proxy_port, mut proxy) =
                start_proxy(ctx, spec, upstream_port, binary, side, pair)?;
            run_warmup_if_needed(ctx, spec, proxy_port)?;

            let cpu0 = read_proc_cpu(proxy.pid())?;
            let sample = run_measured_transfer(
                ctx,
                spec,
                proxy_port,
                pair,
                side,
                Some((proxy.pid(), cpu0)),
            )?;
            proxy.stop();

            print_progress(spec, pair, &sample);
            if side == "base" {
                base_runs.push(sample);
            } else {
                cand_runs.push(sample);
            }
        }
    }

    upstream.stop();
    let load_after = read_loadavg();

    Ok(crate::stats::summarize_compare_case(
        spec.clone(),
        ctx.host,
        load_before,
        load_after,
        base_runs,
        cand_runs,
    ))
}

pub fn run_single_case(
    ctx: &RunContext<'_>,
    spec: &CaseSpec,
    target: Option<&BinaryProvenance>,
    direct: bool,
) -> Result<CaseSingleResult> {
    validate_case_prerequisites(ctx, spec)?;
    if !direct && target.is_none() {
        bail!("target binary provenance is required for non-direct single benchmark runs");
    }
    std::fs::create_dir_all(ctx.work_dir)
        .with_context(|| format!("failed to create work dir {}", ctx.work_dir.display()))?;

    let (upstream_port, mut upstream) = start_upstream(ctx, spec)?;
    let load_before = read_loadavg();
    let mut runs = Vec::with_capacity(spec.default_pairs);

    if direct {
        for pair in 1..=spec.default_pairs {
            let sample = run_measured_transfer(ctx, spec, upstream_port, pair, "direct", None)?;
            print_progress(spec, pair, &sample);
            runs.push(sample);
        }
    } else {
        let target_bin = target.context("missing target binary")?;
        let (proxy_port, mut proxy) =
            start_proxy(ctx, spec, upstream_port, target_bin, "single", 0)?;
        run_warmup_if_needed(ctx, spec, proxy_port)?;

        for pair in 1..=spec.default_pairs {
            let cpu0 = read_proc_cpu(proxy.pid())?;
            let sample = run_measured_transfer(
                ctx,
                spec,
                proxy_port,
                pair,
                target_bin.label.as_str(),
                Some((proxy.pid(), cpu0)),
            )?;
            print_progress(spec, pair, &sample);
            runs.push(sample);
        }
        proxy.stop();
    }

    upstream.stop();
    let load_after = read_loadavg();

    Ok(crate::stats::summarize_single_case(
        spec.clone(),
        direct,
        ctx.host,
        load_before,
        load_after,
        runs,
    ))
}

fn validate_case_prerequisites(ctx: &RunContext<'_>, spec: &CaseSpec) -> Result<()> {
    if spec.default_pairs == 0 {
        bail!("case '{}' must specify at least 1 pair", spec.name);
    }
    if spec.transport == TransportMode::Tls && !ctx.nntpbench.supports_tls {
        bail!(
            "nntpbench at {} does not support TLS; required for case '{}'",
            ctx.nntpbench.path.display(),
            spec.name
        );
    }
    if spec.verification == VerificationPolicy::Full && !ctx.nntpbench.supports_verification_policy
    {
        bail!(
            "nntpbench at {} does not support --verification-policy; required for full verification in case '{}'",
            ctx.nntpbench.path.display(),
            spec.name
        );
    }
    Ok(())
}

fn free_port() -> Result<u16> {
    let listener =
        TcpListener::bind("127.0.0.1:0").context("failed to bind ephemeral loopback port")?;
    Ok(listener
        .local_addr()
        .context("failed to inspect bound loopback address")?
        .port())
}

fn wait_port(port: u16, timeout: Duration, child: &mut ChildGuard, log_path: &Path) -> Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("failed to poll status for {}", child.label))?
        {
            let tail = read_log_tail(log_path);
            bail!(
                "{} exited early with status {status} before opening {addr}{tail}",
                child.label
            );
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let tail = read_log_tail(log_path);
            bail!("timed out waiting for {} to open {addr}{tail}", child.label);
        }
        std::thread::sleep(PORT_POLL_INTERVAL);
    }
}

fn render_proxy_config(params: &ProxyConfigParams<'_>) -> String {
    let stats_escaped = escape_toml_basic_string(&params.stats_file.to_string_lossy());
    let use_tls = params.spec.transport == TransportMode::Tls;
    let mut out = format!(
        "[proxy]\n\
host = \"127.0.0.1\"\n\
port = {port}\n\
threads = {threads}\n\
log_file_level = \"warn\"\n\
stats_file = \"{stats_escaped}\"\n\
\n\
[routing]\n\
mode = \"per-command\"\n\
backend_selection = \"least-loaded\"\n\
adaptive_precheck = false\n\
\n\
[memory]\n\
socket_recv_buffer_size = {socket_buf}\n\
socket_send_buffer_size = {socket_buf}\n\
buffer_pool_size = 1048576\n\
buffer_pool_count = 128\n\
capture_pool_size = 1048576\n\
capture_pool_count = 64\n\
\n\
[[servers]]\n\
host = \"127.0.0.1\"\n\
port = {upstream_port}\n\
name = \"nntpbench-backend\"\n\
max_connections = {max_connections}\n\
tier = 0\n\
use_tls = {use_tls}\n",
        port = params.port,
        threads = params.spec.proxy_threads,
        socket_buf = params.socket_buffer_bytes,
        upstream_port = params.upstream_port,
        max_connections = params.spec.backend_connections,
    );
    if use_tls {
        out.push_str("tls_verify_cert = false\n");
    }
    out
}

fn escape_toml_basic_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn build_command(program: &Path, cpu_list: Option<&str>) -> Command {
    #[cfg(target_os = "linux")]
    if let Some(list) = cpu_list
        && !list.is_empty()
    {
        let mut cmd = Command::new("taskset");
        cmd.arg("-c").arg(list).arg(program);
        return cmd;
    }
    let _ = cpu_list;
    Command::new(program)
}

fn start_upstream(ctx: &RunContext<'_>, spec: &CaseSpec) -> Result<(u16, ChildGuard)> {
    let port = free_port()?;
    let log_path = ctx
        .work_dir
        .join(format!("upstream-{}.log", sanitize_filename(&spec.name)));
    let (stdout_file, stderr_file) = create_stdio_pair(&log_path)?;

    let mut cmd = build_command(&ctx.nntpbench.path, ctx.pinning.upstream.as_deref());
    cmd.arg("server")
        .arg("--listen")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--body-bytes")
        .arg(spec.article_bytes.to_string())
        .arg("--article-bytes")
        .arg(spec.article_bytes.to_string())
        .arg("--max-connections")
        .arg(UPSTREAM_MAX_CONNECTIONS.to_string())
        .arg("--threads")
        .arg(spec.upstream_threads.to_string())
        .arg("--max-pipeline-depth")
        .arg(UPSTREAM_MAX_PIPELINE_DEPTH.to_string())
        .arg("--socket-recv-buffer")
        .arg(ctx.host.socket_buffer_bytes.to_string())
        .arg("--socket-send-buffer")
        .arg(ctx.host.socket_buffer_bytes.to_string())
        .arg("--stats-interval-secs")
        .arg("0")
        .stdout(stdout_file)
        .stderr(stderr_file);
    if ctx.nntpbench.supports_nodelay {
        cmd.arg("--nodelay");
    }
    if spec.transport == TransportMode::Tls {
        cmd.arg("--tls-self-signed");
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn nntpbench server for case '{}'", spec.name))?;
    let mut guard = ChildGuard::new(child, format!("nntpbench server ({})", spec.name));
    wait_port(port, PORT_WAIT_TIMEOUT, &mut guard, &log_path)?;
    Ok((port, guard))
}

fn start_proxy(
    ctx: &RunContext<'_>,
    spec: &CaseSpec,
    upstream_port: u16,
    binary: &BinaryProvenance,
    side: &str,
    pair: usize,
) -> Result<(u16, ChildGuard)> {
    let port = free_port()?;
    let stem = format!(
        "{}-{}-pair{pair}",
        sanitize_filename(&spec.name),
        sanitize_filename(side)
    );
    let config_path: PathBuf = ctx.work_dir.join(format!("{stem}.toml"));
    let stats_path: PathBuf = ctx.work_dir.join(format!("{stem}-stats.json"));
    let log_path: PathBuf = ctx.work_dir.join(format!("{stem}.log"));

    let config_text = render_proxy_config(&ProxyConfigParams {
        port,
        upstream_port,
        spec,
        socket_buffer_bytes: ctx.host.socket_buffer_bytes,
        stats_file: &stats_path,
    });
    let mut cfg = File::create(&config_path)
        .with_context(|| format!("failed to create proxy config {}", config_path.display()))?;
    cfg.write_all(config_text.as_bytes())
        .with_context(|| format!("failed to write proxy config {}", config_path.display()))?;

    let (stdout_file, stderr_file) = create_stdio_pair(&log_path)?;
    let mut cmd = build_command(&binary.path, ctx.pinning.measured.as_deref());
    cmd.arg("--config")
        .arg(&config_path)
        .arg("--ui")
        .arg("headless")
        .stdout(stdout_file)
        .stderr(stderr_file);

    let child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn proxy {} ({side}) for case '{}'",
            binary.path.display(),
            spec.name
        )
    })?;
    let mut guard = ChildGuard::new(child, format!("nntp-proxy {} ({side})", spec.name));
    wait_port(port, PORT_WAIT_TIMEOUT, &mut guard, &log_path)?;
    Ok((port, guard))
}

fn run_warmup_if_needed(ctx: &RunContext<'_>, spec: &CaseSpec, port: u16) -> Result<()> {
    if spec.warmup_gib == 0 {
        return Ok(());
    }
    let warmup_conns = spec.clients.clamp(1, WARMUP_MAX_CONNECTIONS);
    let _ = run_client(
        ctx,
        &ClientRunParams {
            port,
            spec,
            connections: warmup_conns,
            transfer_bytes: spec.warmup_gib.saturating_mul(GIB_BYTES),
            verification: VerificationPolicy::None,
        },
    )
    .with_context(|| format!("warmup failed for case '{}'", spec.name))?;
    Ok(())
}

fn run_measured_transfer(
    ctx: &RunContext<'_>,
    spec: &CaseSpec,
    port: u16,
    pair: usize,
    side: &str,
    proxy_sample: Option<(u32, CpuTimes)>,
) -> Result<RunSample> {
    let (csv, stderr_counts) = run_client(
        ctx,
        &ClientRunParams {
            port,
            spec,
            connections: spec.clients,
            transfer_bytes: spec.transfer_gib.saturating_mul(GIB_BYTES),
            verification: spec.verification,
        },
    )
    .with_context(|| {
        format!(
            "client transfer failed for case '{}' ({side} pair {pair})",
            spec.name
        )
    })?;

    let (cpu_delta, proxy_rss_kib) = if let Some((pid, cpu0)) = proxy_sample {
        let cpu1 = read_proc_cpu(pid)?;
        let rss = read_proc_rss_kib(pid);
        (cpu1.delta(cpu0), rss)
    } else {
        (CpuTimes::default(), 0)
    };

    let mib = csv.bytes as f64 / MIB_BYTES;
    let mib_per_sec = if csv.elapsed_secs > 0.0 {
        mib / csv.elapsed_secs
    } else {
        0.0
    };
    let proxy_cpu_secs = cpu_delta.total();
    let mib_per_cpu_sec = if proxy_cpu_secs > 0.0 {
        mib / proxy_cpu_secs
    } else {
        0.0
    };

    Ok(RunSample {
        pair,
        side: side.to_owned(),
        requests: csv.requests,
        bytes: csv.bytes,
        elapsed_secs: csv.elapsed_secs,
        mib_per_sec,
        proxy_user_secs: cpu_delta.user_secs,
        proxy_sys_secs: cpu_delta.sys_secs,
        proxy_cpu_secs,
        mib_per_cpu_sec,
        client_cpu_secs: csv.client_cpu_secs,
        proxy_rss_kib,
        incomplete_requests: stderr_counts.incomplete_requests,
        timed_out_connections: stderr_counts.timed_out_connections,
    })
}

fn run_client(
    ctx: &RunContext<'_>,
    params: &ClientRunParams<'_>,
) -> Result<(ClientCsvMetrics, ClientStderrCounts)> {
    let mut cmd = build_command(&ctx.nntpbench.path, ctx.pinning.client.as_deref());
    cmd.arg("client")
        .arg("--connect")
        .arg(format!("127.0.0.1:{}", params.port))
        .arg("--threads")
        .arg(params.spec.client_threads.to_string())
        .arg("--connections")
        .arg(params.connections.to_string())
        .arg("--pipeline-depth")
        .arg(params.spec.pipeline_depth.to_string())
        .arg("--command-mix")
        .arg(&params.spec.command_mix)
        .arg("--transfer-bytes")
        .arg(params.transfer_bytes.to_string())
        .arg("--stats-interval-secs")
        .arg("0")
        .arg("--socket-recv-buffer")
        .arg(ctx.host.socket_buffer_bytes.to_string())
        .arg("--socket-send-buffer")
        .arg(ctx.host.socket_buffer_bytes.to_string())
        .arg("--csv")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if ctx.nntpbench.supports_nodelay {
        cmd.arg("--nodelay");
    }
    if ctx.nntpbench.supports_verification_policy {
        cmd.arg("--verification-policy")
            .arg(params.verification.as_str());
    }

    let output = cmd.output().context("failed to execute nntpbench client")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let tail: String = stderr
            .chars()
            .rev()
            .take(600)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        bail!(
            "nntpbench client exited with status {}: {}",
            output.status,
            tail.trim()
        );
    }

    let csv = parse_nntpbench_csv(&stdout)?;
    let counts = parse_nntpbench_stderr(&stderr);
    Ok((csv, counts))
}

fn parse_nntpbench_csv(stdout: &str) -> Result<ClientCsvMetrics> {
    let line = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .context("nntpbench client produced empty CSV output")?;
    let parts: Vec<&str> = line.split(',').map(str::trim).collect();
    if parts.len() != 5 {
        bail!(
            "expected 5 CSV columns from nntpbench client, got {}: '{line}'",
            parts.len()
        );
    }
    let requests: u64 = parts[0]
        .parse()
        .with_context(|| format!("invalid requests column '{}'", parts[0]))?;
    let bytes: u64 = parts[1]
        .parse()
        .with_context(|| format!("invalid bytes column '{}'", parts[1]))?;
    let elapsed_secs: f64 = parts[2]
        .parse()
        .with_context(|| format!("invalid elapsed_s column '{}'", parts[2]))?;
    if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 {
        bail!("invalid elapsed_s value: {elapsed_secs}");
    }
    let client_cpu_secs: f64 = parts[3]
        .parse()
        .with_context(|| format!("invalid client_cpu_s column '{}'", parts[3]))?;
    let client_rss_kib: u64 = parts[4]
        .parse()
        .with_context(|| format!("invalid client_rss_kib column '{}'", parts[4]))?;
    Ok(ClientCsvMetrics {
        requests,
        bytes,
        elapsed_secs,
        client_cpu_secs,
        client_rss_kib,
    })
}

fn parse_nntpbench_stderr(stderr: &str) -> ClientStderrCounts {
    ClientStderrCounts {
        incomplete_requests: extract_last_key_u64(stderr, "incomplete_requests="),
        timed_out_connections: extract_last_key_u64(stderr, "timed_out_connections="),
    }
}

fn extract_last_key_u64(text: &str, key: &str) -> u64 {
    let mut found = 0u64;
    let mut offset = 0;
    while let Some(rel) = text[offset..].find(key) {
        let start = offset + rel;
        let boundary_ok = start == 0
            || !text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let value_start = start + key.len();
        if boundary_ok {
            let digits_end = text[value_start..]
                .find(|c: char| !c.is_ascii_digit())
                .map_or(text.len(), |n| value_start + n);
            if digits_end > value_start
                && let Ok(val) = text[value_start..digits_end].parse::<u64>()
            {
                found = val;
            }
        }
        offset = value_start;
    }
    found
}

fn create_stdio_pair(path: &Path) -> Result<(Stdio, Stdio)> {
    let stdout = File::create(path)
        .with_context(|| format!("failed to create log file {}", path.display()))?;
    let stderr = stdout
        .try_clone()
        .with_context(|| format!("failed to clone log handle {}", path.display()))?;
    Ok((Stdio::from(stdout), Stdio::from(stderr)))
}

fn read_log_tail(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(400)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("\n--- log tail ({}) ---\n{tail}", path.display())
}

fn sanitize_filename(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn print_progress(spec: &CaseSpec, pair: usize, sample: &RunSample) {
    let bad = sample.incomplete_requests + sample.timed_out_connections;
    eprintln!(
        "[{}] pair {}/{} {:<6} {:8.1} MiB/s ({:5.2} GiB/s) | cpu {:5.2}s ({:7.1} MiB/cpu-s) | rss {:6.1} MiB | bad {bad}",
        spec.name,
        pair,
        spec.default_pairs,
        sample.side,
        sample.mib_per_sec,
        sample.mib_per_sec / 1024.0,
        sample.proxy_cpu_secs,
        sample.mib_per_cpu_sec,
        sample.proxy_rss_kib as f64 / 1024.0,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_spec(transport: TransportMode) -> CaseSpec {
        CaseSpec {
            name: "plain-8-32-32".to_owned(),
            transport,
            proxy_threads: 8,
            backend_connections: 32,
            clients: 32,
            upstream_threads: 8,
            client_threads: 8,
            pipeline_depth: 32,
            article_bytes: 786_432,
            transfer_gib: 10,
            warmup_gib: 1,
            default_pairs: 3,
            verification: VerificationPolicy::None,
            command_mix: "article".to_owned(),
        }
    }

    #[test]
    fn parses_nntpbench_csv_valid_and_invalid() {
        let parsed = parse_nntpbench_csv("1000,786432000,1.25,2.5,42000\n").unwrap();
        assert_eq!(
            parsed,
            ClientCsvMetrics {
                requests: 1000,
                bytes: 786_432_000,
                elapsed_secs: 1.25,
                client_cpu_secs: 2.5,
                client_rss_kib: 42_000,
            }
        );

        let with_header = parse_nntpbench_csv(
            "requests,bytes,elapsed_s,client_cpu_s,client_rss_kib\n50,1024,0.5,0.1,100\n\n",
        )
        .unwrap();
        assert_eq!(with_header.requests, 50);

        assert!(parse_nntpbench_csv("").is_err());
        assert!(parse_nntpbench_csv("1,2,3,4").is_err());
        assert!(parse_nntpbench_csv("1,2,0.0,0.1,10").is_err());
        assert!(parse_nntpbench_csv("abc,2,1.0,0.1,10").is_err());
    }

    #[test]
    fn parses_nntpbench_stderr_counts() {
        assert_eq!(
            parse_nntpbench_stderr(""),
            ClientStderrCounts {
                incomplete_requests: 0,
                timed_out_connections: 0,
            }
        );

        assert_eq!(
            parse_nntpbench_stderr("summary: incomplete_requests=0 timed_out_connections=0\n"),
            ClientStderrCounts {
                incomplete_requests: 0,
                timed_out_connections: 0,
            }
        );

        assert_eq!(
            parse_nntpbench_stderr(
                "warn: incomplete_requests=3\nfoo_incomplete_requests=999 timed_out_connections=7, ok\n"
            ),
            ClientStderrCounts {
                incomplete_requests: 3,
                timed_out_connections: 7,
            }
        );
    }

    #[test]
    fn renders_proxy_config_plain_and_tls() {
        let plain_spec = test_spec(TransportMode::Plain);
        let plain = render_proxy_config(&ProxyConfigParams {
            port: 12345,
            upstream_port: 54321,
            spec: &plain_spec,
            socket_buffer_bytes: 16_777_216,
            stats_file: Path::new("/tmp/stats.json"),
        });
        assert!(plain.contains("port = 12345"));
        assert!(plain.contains("threads = 8"));
        assert!(plain.contains("log_file_level = \"warn\""));
        assert!(plain.contains("stats_file = \"/tmp/stats.json\""));
        assert!(plain.contains("mode = \"per-command\""));
        assert!(plain.contains("backend_selection = \"least-loaded\""));
        assert!(plain.contains("adaptive_precheck = false"));
        assert!(plain.contains("socket_recv_buffer_size = 16777216"));
        assert!(plain.contains("socket_send_buffer_size = 16777216"));
        assert!(plain.contains("buffer_pool_size = 1048576"));
        assert!(plain.contains("buffer_pool_count = 128"));
        assert!(plain.contains("capture_pool_size = 1048576"));
        assert!(plain.contains("capture_pool_count = 64"));
        assert!(plain.contains("port = 54321"));
        assert!(plain.contains("name = \"nntpbench-backend\""));
        assert!(plain.contains("max_connections = 32"));
        assert!(plain.contains("tier = 0"));
        assert!(plain.contains("use_tls = false"));
        assert!(!plain.contains("tls_verify_cert"));

        let tls_spec = test_spec(TransportMode::Tls);
        let tls = render_proxy_config(&ProxyConfigParams {
            port: 22222,
            upstream_port: 33333,
            spec: &tls_spec,
            socket_buffer_bytes: 1_048_576,
            stats_file: Path::new("/tmp/tls stats.json"),
        });
        assert!(tls.contains("use_tls = true"));
        assert!(tls.contains("tls_verify_cert = false"));
    }

    #[test]
    fn free_port_returns_non_zero_port() {
        let port = free_port().unwrap();
        assert!(port > 0);
    }

    #[test]
    fn child_guard_stops_process_on_drop() {
        let child = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        {
            let _guard = ChildGuard::new(child, "sleep-test");
        }
        #[cfg(unix)]
        {
            // SAFETY: kill with signal 0 only checks whether the process exists.
            let exists = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
            assert!(!exists, "child process {pid} should be reaped after drop");
        }
    }
}
