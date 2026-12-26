use crate::model::{CpuPinning, HostInfo, L3Domain, PinMode};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Debug, Clone, Copy, Default)]
pub struct CpuTimes {
    pub user_secs: f64,
    pub sys_secs: f64,
}

impl CpuTimes {
    pub fn delta(self, earlier: Self) -> Self {
        Self {
            user_secs: (self.user_secs - earlier.user_secs).max(0.0),
            sys_secs: (self.sys_secs - earlier.sys_secs).max(0.0),
        }
    }

    pub fn total(self) -> f64 {
        self.user_secs + self.sys_secs
    }
}

pub fn collect_host_info() -> HostInfo {
    platform::collect_host_info()
}

pub fn read_loadavg() -> [f64; 3] {
    platform::read_loadavg()
}

pub fn read_proc_cpu(pid: u32) -> Result<CpuTimes> {
    platform::read_proc_cpu(pid)
}

pub fn read_proc_rss_kib(pid: u32) -> u64 {
    platform::read_proc_rss_kib(pid)
}

pub fn resolve_pinning(host: &HostInfo, mode: PinMode, direct: bool) -> Result<CpuPinning> {
    match mode {
        PinMode::None => Ok(CpuPinning::default()),
        PinMode::SameCcd => {
            let domain = host
                .l3_domains
                .iter()
                .max_by_key(|d| (d.physical_cores.len(), d.logical_cpus.len()))
                .context("same-ccd pinning requires at least 1 L3 cache domain")?;
            let cores = domain_cores(domain);
            if direct {
                if cores.len() < 2 {
                    bail!(
                        "same-ccd direct pinning requires at least 2 cores in L3 domain '{}', found {}",
                        domain.id,
                        cores.len()
                    );
                }
                let mid = cores.len() / 2;
                let (upstream, client) = cores.split_at(mid);
                Ok(CpuPinning {
                    mode,
                    upstream: Some(format_cpu_list(upstream)),
                    measured: None,
                    client: Some(format_cpu_list(client)),
                })
            } else {
                if cores.len() < 3 {
                    bail!(
                        "same-ccd pinning requires at least 3 cores in L3 domain '{}', found {}",
                        domain.id,
                        cores.len()
                    );
                }
                let (upstream, measured, client) = split_three(cores);
                Ok(CpuPinning {
                    mode,
                    upstream: Some(format_cpu_list(upstream)),
                    measured: Some(format_cpu_list(measured)),
                    client: Some(format_cpu_list(client)),
                })
            }
        }
        PinMode::CrossCcd => {
            if host.l3_domains.len() < 2 {
                bail!(
                    "cross-ccd pinning requires at least 2 L3 cache domains, found {}",
                    host.l3_domains.len()
                );
            }
            let mut domains: Vec<&L3Domain> = host.l3_domains.iter().collect();
            domains
                .sort_by_key(|d| std::cmp::Reverse((d.physical_cores.len(), d.logical_cpus.len())));
            let measured_domain = domains[0];
            let peer_domain = domains[1];
            let measured_cores = domain_cores(measured_domain);
            let peer_cores = domain_cores(peer_domain);

            if measured_cores.is_empty() {
                bail!(
                    "cross-ccd pinning found no usable cores in L3 domain '{}'",
                    measured_domain.id
                );
            }

            if direct {
                if peer_cores.is_empty() {
                    bail!(
                        "cross-ccd direct pinning found no usable cores in L3 domain '{}'",
                        peer_domain.id
                    );
                }
                Ok(CpuPinning {
                    mode,
                    upstream: Some(format_cpu_list(measured_cores)),
                    measured: None,
                    client: Some(format_cpu_list(peer_cores)),
                })
            } else {
                if peer_cores.len() < 2 {
                    bail!(
                        "cross-ccd pinning requires at least 2 cores in peer L3 domain '{}', found {}",
                        peer_domain.id,
                        peer_cores.len()
                    );
                }
                let mid = peer_cores.len() / 2;
                let (upstream, client) = peer_cores.split_at(mid);
                Ok(CpuPinning {
                    mode,
                    upstream: Some(format_cpu_list(upstream)),
                    measured: Some(format_cpu_list(measured_cores)),
                    client: Some(format_cpu_list(client)),
                })
            }
        }
    }
}

fn domain_cores(domain: &L3Domain) -> &[usize] {
    if domain.physical_cores.is_empty() {
        &domain.logical_cpus
    } else {
        &domain.physical_cores
    }
}

fn split_three(cores: &[usize]) -> (&[usize], &[usize], &[usize]) {
    let n = cores.len();
    let upstream_len = n / 3 + usize::from(n % 3 >= 2);
    let measured_len = n / 3 + usize::from(n % 3 >= 1);
    let (upstream, rest) = cores.split_at(upstream_len);
    let (measured, client) = rest.split_at(measured_len);
    (upstream, measured, client)
}

fn format_cpu_list(cpus: &[usize]) -> String {
    cpus.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_stat(content: &str, clk_tck: f64) -> Result<CpuTimes> {
    if !clk_tck.is_finite() || clk_tck <= 0.0 {
        bail!("invalid clock tick rate: {clk_tck}");
    }
    let idx = content
        .rfind(") ")
        .context("malformed /proc/<pid>/stat: missing ') ' delimiter")?;
    let fields: Vec<&str> = content[idx + 2..].split_whitespace().collect();
    if fields.len() <= 12 {
        bail!(
            "malformed /proc/<pid>/stat: expected at least 13 fields after comm, got {}",
            fields.len()
        );
    }
    let utime: u64 = fields[11]
        .parse()
        .with_context(|| format!("invalid utime field '{}'", fields[11]))?;
    let stime: u64 = fields[12]
        .parse()
        .with_context(|| format!("invalid stime field '{}'", fields[12]))?;
    Ok(CpuTimes {
        user_secs: utime as f64 / clk_tck,
        sys_secs: stime as f64 / clk_tck,
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_status_rss_kib(content: &str) -> u64 {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(val) = rest.split_whitespace().next()
            && let Ok(kib) = val.parse::<u64>()
        {
            return kib;
        }
    }
    0
}

#[cfg(any(target_os = "linux", test))]
fn parse_loadavg_text(content: &str) -> [f64; 3] {
    let mut out = [0.0; 3];
    let mut iter = content.split_whitespace();
    for slot in &mut out {
        if let Some(tok) = iter.next()
            && let Ok(val) = tok.parse::<f64>()
            && val.is_finite()
        {
            *slot = val;
        }
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn parse_cpu_list(spec: &str) -> Vec<usize> {
    let mut cpus = BTreeSet::new();
    for part in spec.trim().split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = part.split_once('-') {
            if let (Ok(start), Ok(end)) = (
                start_s.trim().parse::<usize>(),
                end_s.trim().parse::<usize>(),
            ) && start <= end
            {
                for cpu in start..=end {
                    cpus.insert(cpu);
                }
            }
        } else if let Ok(cpu) = part.parse::<usize>() {
            cpus.insert(cpu);
        }
    }
    cpus.into_iter().collect()
}

#[cfg(any(target_os = "linux", test))]
fn parse_cpu_topology_from_sysfs(cpu_root: &Path) -> (usize, Vec<L3Domain>) {
    let Ok(entries) = std::fs::read_dir(cpu_root) else {
        return (0, Vec::new());
    };

    let mut cpu_ids = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(suffix) = name_str.strip_prefix("cpu")
            && !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && let Ok(id) = suffix.parse::<usize>()
        {
            cpu_ids.push(id);
        }
    }
    cpu_ids.sort_unstable();

    let mut all_physical_cores = BTreeSet::new();
    let mut domains: BTreeMap<Vec<usize>, (BTreeSet<usize>, BTreeSet<usize>)> = BTreeMap::new();

    for cpu_id in cpu_ids {
        let cpu_dir = cpu_root.join(format!("cpu{cpu_id}"));
        let siblings_path = cpu_dir.join("topology/thread_siblings_list");
        let phys_core = std::fs::read_to_string(siblings_path)
            .ok()
            .and_then(|s| parse_cpu_list(&s).into_iter().next())
            .unwrap_or(cpu_id);
        all_physical_cores.insert(phys_core);

        let cache_dir = cpu_dir.join("cache");
        let Ok(cache_entries) = std::fs::read_dir(cache_dir) else {
            continue;
        };
        for entry in cache_entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("index") {
                continue;
            }
            let index_dir = entry.path();
            let Ok(level) = std::fs::read_to_string(index_dir.join("level")) else {
                continue;
            };
            if level.trim() != "3" {
                continue;
            }
            let Ok(shared_text) = std::fs::read_to_string(index_dir.join("shared_cpu_list")) else {
                continue;
            };
            let shared_cpus = parse_cpu_list(&shared_text);
            if shared_cpus.is_empty() {
                continue;
            }
            let entry = domains.entry(shared_cpus).or_default();
            entry.0.insert(phys_core);
            entry.1.insert(cpu_id);
            break;
        }
    }

    let l3_domains = domains
        .into_iter()
        .enumerate()
        .map(|(idx, (_shared, (phys, logical)))| L3Domain {
            id: format!("l3-{idx}"),
            physical_cores: phys.into_iter().collect(),
            logical_cpus: logical.into_iter().collect(),
        })
        .collect();

    (all_physical_cores.len(), l3_domains)
}

#[cfg(unix)]
fn read_uname() -> (String, String, String) {
    use std::ffi::CStr;
    use std::mem::MaybeUninit;

    let mut uts = MaybeUninit::<libc::utsname>::zeroed();
    // SAFETY: `uts` is a valid, zero-initialized pointer to `libc::utsname`.
    let rc = unsafe { libc::uname(uts.as_mut_ptr()) };
    if rc != 0 {
        return (
            "unknown".to_owned(),
            "unknown".to_owned(),
            "unknown".to_owned(),
        );
    }
    // SAFETY: `libc::uname` returned 0, so `uts` is initialized with NUL-terminated C strings.
    let uts = unsafe { uts.assume_init() };
    let to_str = |buf: &[libc::c_char]| -> String {
        // SAFETY: kernel fills `utsname` arrays with NUL-terminated strings.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    };
    (
        to_str(&uts.sysname),
        to_str(&uts.release),
        to_str(&uts.machine),
    )
}

#[cfg(unix)]
fn read_hostname() -> String {
    use std::ffi::CStr;

    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc == 0 {
        buf[buf.len() - 1] = 0;
        // SAFETY: we ensured the final byte is NUL.
        let name = unsafe { CStr::from_ptr(buf.as_ptr().cast::<libc::c_char>()) }
            .to_string_lossy()
            .trim()
            .to_owned();
        if !name.is_empty() {
            return name;
        }
    }
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{
        CpuTimes, parse_cpu_topology_from_sysfs, parse_linux_proc_stat,
        parse_linux_proc_status_rss_kib, parse_loadavg_text, read_hostname, read_uname,
    };
    use crate::model::HostInfo;
    use anyhow::{Context, Result, bail};
    use std::path::Path;

    const DEFAULT_SOCKET_BUFFER_BYTES: usize = 16 * 1024 * 1024;

    pub fn collect_host_info() -> HostInfo {
        let hostname = read_hostname();
        let (os, kernel, arch) = read_uname();
        let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let (detected_physical, l3_domains) =
            parse_cpu_topology_from_sysfs(Path::new("/sys/devices/system/cpu"));
        let physical_cores = if detected_physical > 0 {
            detected_physical
        } else {
            logical_cpus
        };
        let cpu_model = read_cpu_model().unwrap_or_else(|| arch.clone());
        let rmem_max = read_sys_u64("/proc/sys/net/core/rmem_max");
        let wmem_max = read_sys_u64("/proc/sys/net/core/wmem_max");
        let load_start = read_loadavg();

        HostInfo {
            hostname,
            os,
            kernel,
            arch,
            cpu_model,
            logical_cpus,
            physical_cores,
            socket_buffer_bytes: DEFAULT_SOCKET_BUFFER_BYTES,
            rmem_max,
            wmem_max,
            l3_domains,
            load_start,
            load_end: None,
        }
    }

    pub fn read_loadavg() -> [f64; 3] {
        std::fs::read_to_string("/proc/loadavg").map_or([0.0; 3], |text| parse_loadavg_text(&text))
    }

    pub fn read_proc_cpu(pid: u32) -> Result<CpuTimes> {
        let path = format!("/proc/{pid}/stat");
        let content =
            std::fs::read_to_string(&path).with_context(|| format!("failed to read {path}"))?;
        // SAFETY: `sysconf(_SC_CLK_TCK)` is thread-safe and takes no pointers.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks <= 0 {
            bail!("sysconf(_SC_CLK_TCK) returned invalid value {ticks}");
        }
        parse_linux_proc_stat(&content, ticks as f64)
    }

    pub fn read_proc_rss_kib(pid: u32) -> u64 {
        let path = format!("/proc/{pid}/status");
        std::fs::read_to_string(path).map_or(0, |content| parse_linux_proc_status_rss_kib(&content))
    }

    fn read_cpu_model() -> Option<String> {
        let content = std::fs::read_to_string("/proc/cpuinfo").ok()?;
        for key in ["model name", "Model", "Hardware", "Processor"] {
            for line in content.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim() == key
                {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                }
            }
        }
        None
    }

    fn read_sys_u64(path: &str) -> Option<u64> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{CpuTimes, read_hostname, read_uname};
    use crate::model::HostInfo;
    use anyhow::{Result, bail};
    use std::ffi::{CString, c_int, c_void};
    use std::mem::size_of;

    const DEFAULT_SOCKET_BUFFER_BYTES: usize = 1024 * 1024;
    const PROC_PIDTASKINFO: c_int = 4;

    #[repr(C)]
    #[derive(Default)]
    struct ProcTaskInfo {
        pti_virtual_size: u64,
        pti_resident_size: u64,
        pti_total_user: u64,
        pti_total_system: u64,
        pti_threads_user: u64,
        pti_threads_system: u64,
        pti_policy: i32,
        pti_faults: i32,
        pti_pageins: i32,
        pti_cow_faults: i32,
        pti_messages_sent: i32,
        pti_messages_received: i32,
        pti_syscalls_mach: i32,
        pti_syscalls_unix: i32,
        pti_csw: i32,
        pti_threadnum: i32,
        pti_numrunning: i32,
        pti_priority: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct MachTimebaseInfo {
        numerator: u32,
        denominator: u32,
    }

    unsafe extern "C" {
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
    }

    pub fn collect_host_info() -> HostInfo {
        let hostname = read_hostname();
        let (os, kernel, arch) = read_uname();
        let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let physical_cores = sysctl_u64("hw.perflevel0.physicalcpu")
            .or_else(|| sysctl_u64("hw.physicalcpu"))
            .map_or(logical_cpus, |v| (v as usize).max(1));
        let cpu_model = sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| arch.clone());
        let maxsockbuf = sysctl_u64("kern.ipc.maxsockbuf");
        let load_start = read_loadavg();

        HostInfo {
            hostname,
            os,
            kernel,
            arch,
            cpu_model,
            logical_cpus,
            physical_cores,
            socket_buffer_bytes: DEFAULT_SOCKET_BUFFER_BYTES,
            rmem_max: maxsockbuf,
            wmem_max: maxsockbuf,
            l3_domains: Vec::new(),
            load_start,
            load_end: None,
        }
    }

    pub fn read_loadavg() -> [f64; 3] {
        let mut avg = [0.0f64; 3];
        // SAFETY: `avg` holds 3 writable `f64` elements matching the count argument.
        let count = unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) };
        if count <= 0 {
            return [0.0; 3];
        }
        avg
    }

    pub fn read_proc_cpu(pid: u32) -> Result<CpuTimes> {
        let info = query_task_info(pid)?;
        let mut tb = MachTimebaseInfo::default();
        // SAFETY: `tb` is a valid writable `MachTimebaseInfo`.
        let rc = unsafe { mach_timebase_info(&mut tb) };
        if rc != 0 || tb.denominator == 0 {
            bail!(
                "mach_timebase_info failed (rc={rc}, denominator={})",
                tb.denominator
            );
        }
        let scale = f64::from(tb.numerator) / f64::from(tb.denominator) / 1_000_000_000.0;
        Ok(CpuTimes {
            user_secs: info.pti_total_user as f64 * scale,
            sys_secs: info.pti_total_system as f64 * scale,
        })
    }

    pub fn read_proc_rss_kib(pid: u32) -> u64 {
        query_task_info(pid).map_or(0, |info| info.pti_resident_size / 1024)
    }

    fn query_task_info(pid: u32) -> Result<ProcTaskInfo> {
        let mut info = ProcTaskInfo::default();
        let buf_size = size_of::<ProcTaskInfo>() as c_int;
        // SAFETY: `info` is valid for writes of `buf_size` bytes.
        let ret = unsafe {
            proc_pidinfo(
                pid as c_int,
                PROC_PIDTASKINFO,
                0,
                (&mut info as *mut ProcTaskInfo).cast::<c_void>(),
                buf_size,
            )
        };
        if ret < buf_size {
            bail!("proc_pidinfo(PROC_PIDTASKINFO, {pid}) returned {ret} (expected {buf_size})");
        }
        Ok(info)
    }

    fn sysctl_string(name: &str) -> Option<String> {
        let cname = CString::new(name).ok()?;
        let mut len: usize = 0;
        // SAFETY: querying required buffer size with null output pointer.
        let rc = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len == 0 {
            return None;
        }
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` is allocated with `len` writable bytes.
        let rc = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr().cast::<c_void>(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        if let Some(nul) = buf.iter().position(|&b| b == 0) {
            buf.truncate(nul);
        }
        let s = String::from_utf8_lossy(&buf).trim().to_owned();
        if s.is_empty() { None } else { Some(s) }
    }

    fn sysctl_u64(name: &str) -> Option<u64> {
        let cname = CString::new(name).ok()?;
        let mut value: u64 = 0;
        let mut len = size_of::<u64>();
        // SAFETY: `value` is valid for writes of `len` bytes.
        let rc = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                (&mut value as *mut u64).cast::<c_void>(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 { Some(value) } else { None }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::CpuTimes;
    use crate::model::HostInfo;
    use anyhow::{Result, bail};

    pub fn collect_host_info() -> HostInfo {
        let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        HostInfo {
            hostname: "unknown".to_owned(),
            os: std::env::consts::OS.to_owned(),
            kernel: "unknown".to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            cpu_model: std::env::consts::ARCH.to_owned(),
            logical_cpus,
            physical_cores: logical_cpus,
            socket_buffer_bytes: 1024 * 1024,
            rmem_max: None,
            wmem_max: None,
            l3_domains: Vec::new(),
            load_start: [0.0; 3],
            load_end: None,
        }
    }

    pub fn read_loadavg() -> [f64; 3] {
        [0.0; 3]
    }

    pub fn read_proc_cpu(_pid: u32) -> Result<CpuTimes> {
        bail!("process CPU metrics are not supported on this platform")
    }

    pub fn read_proc_rss_kib(_pid: u32) -> u64 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_host(domains: Vec<L3Domain>) -> HostInfo {
        HostInfo {
            hostname: "test-host".to_owned(),
            os: "Linux".to_owned(),
            kernel: "6.0".to_owned(),
            arch: "x86_64".to_owned(),
            cpu_model: "Test CPU".to_owned(),
            logical_cpus: 32,
            physical_cores: 16,
            socket_buffer_bytes: 16 * 1024 * 1024,
            rmem_max: None,
            wmem_max: None,
            l3_domains: domains,
            load_start: [0.1, 0.2, 0.3],
            load_end: None,
        }
    }

    #[test]
    fn parses_linux_proc_stat_with_spaces_in_comm() {
        // comm contains spaces and parentheses; fields after ") " start at state (index 0).
        // indices: 0=S 1..10=0 11=utime(250) 12=stime(125)
        let stat = "1234 (nntp (proxy) worker) S 1 1 1 0 -1 0 0 0 0 0 250 125 0 0 20 0 8 0 100";
        let times = parse_linux_proc_stat(stat, 100.0).unwrap();
        assert!((times.user_secs - 2.5).abs() < 1e-9);
        assert!((times.sys_secs - 1.25).abs() < 1e-9);

        let scaled = parse_linux_proc_stat(stat, 250.0).unwrap();
        assert!((scaled.user_secs - 1.0).abs() < 1e-9);
        assert!((scaled.sys_secs - 0.5).abs() < 1e-9);
    }

    #[test]
    fn parses_linux_proc_stat_rejects_invalid_inputs() {
        assert!(parse_linux_proc_stat("broken", 100.0).is_err());
        assert!(parse_linux_proc_stat("1 (a) S 0 0", 100.0).is_err());
        assert!(parse_linux_proc_stat("1 (a) S 1 1 1 0 -1 0 0 0 0 0 10 20", 0.0).is_err());
    }

    #[test]
    fn parses_linux_proc_status_and_loadavg() {
        let status = "Name:\tnntp-proxy\nVmSize:\t100000 kB\nVmRSS:\t  4096 kB\nThreads:\t8\n";
        assert_eq!(parse_linux_proc_status_rss_kib(status), 4096);
        assert_eq!(parse_linux_proc_status_rss_kib("Name:\tfoo\n"), 0);

        let load = parse_loadavg_text("1.23 2.34 3.45 2/512 12345\n");
        assert!((load[0] - 1.23).abs() < 1e-9);
        assert!((load[1] - 2.34).abs() < 1e-9);
        assert!((load[2] - 3.45).abs() < 1e-9);
    }

    #[test]
    fn parses_cpu_list_ranges() {
        assert_eq!(parse_cpu_list("0-3, 8, 10-11"), vec![0, 1, 2, 3, 8, 10, 11]);
        assert_eq!(parse_cpu_list(""), Vec::<usize>::new());
    }

    #[test]
    fn resolve_pinning_none_same_and_cross_ccd() {
        let single_ccd = sample_host(vec![L3Domain {
            id: "l3-0".to_owned(),
            physical_cores: (0..8).collect(),
            logical_cpus: (0..16).collect(),
        }]);

        let none = resolve_pinning(&single_ccd, PinMode::None, false).unwrap();
        assert_eq!(none.mode, PinMode::None);
        assert!(none.upstream.is_none());
        assert!(none.measured.is_none());
        assert!(none.client.is_none());

        let same = resolve_pinning(&single_ccd, PinMode::SameCcd, false).unwrap();
        assert_eq!(same.upstream.as_deref(), Some("0,1,2"));
        assert_eq!(same.measured.as_deref(), Some("3,4,5"));
        assert_eq!(same.client.as_deref(), Some("6,7"));

        let same_direct = resolve_pinning(&single_ccd, PinMode::SameCcd, true).unwrap();
        assert_eq!(same_direct.upstream.as_deref(), Some("0,1,2,3"));
        assert!(same_direct.measured.is_none());
        assert_eq!(same_direct.client.as_deref(), Some("4,5,6,7"));

        let err = resolve_pinning(&single_ccd, PinMode::CrossCcd, false).unwrap_err();
        assert!(err.to_string().contains("at least 2 L3 cache domains"));

        let dual_ccd = sample_host(vec![
            L3Domain {
                id: "l3-0".to_owned(),
                physical_cores: (0..8).collect(),
                logical_cpus: (0..8).chain(16..24).collect(),
            },
            L3Domain {
                id: "l3-1".to_owned(),
                physical_cores: (8..16).collect(),
                logical_cpus: (8..16).chain(24..32).collect(),
            },
        ]);

        let cross = resolve_pinning(&dual_ccd, PinMode::CrossCcd, false).unwrap();
        assert_eq!(cross.measured.as_deref(), Some("0,1,2,3,4,5,6,7"));
        assert_eq!(cross.upstream.as_deref(), Some("8,9,10,11"));
        assert_eq!(cross.client.as_deref(), Some("12,13,14,15"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn live_process_metrics_work() {
        let pid = std::process::id();
        let cpu = read_proc_cpu(pid).unwrap();
        assert!(cpu.user_secs >= 0.0);
        assert!(cpu.sys_secs >= 0.0);
        assert!(cpu.total().is_finite());

        let rss = read_proc_rss_kib(pid);
        assert!(rss > 0, "expected positive RSS for current process");

        let load = read_loadavg();
        for val in load {
            assert!(val.is_finite() && val >= 0.0);
        }

        let host = collect_host_info();
        assert_ne!(host.hostname, "");
        assert!(host.logical_cpus >= 1);
        assert!(host.physical_cores >= 1);
    }
}
