use crate::model::{CpuPinning, HostInfo, PinMode};
use anyhow::Result;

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
    todo!("implement collect_host_info")
}

pub fn read_loadavg() -> [f64; 3] {
    todo!("implement read_loadavg")
}

pub fn read_proc_cpu(_pid: u32) -> Result<CpuTimes> {
    todo!("implement read_proc_cpu")
}

pub fn read_proc_rss_kib(_pid: u32) -> u64 {
    todo!("implement read_proc_rss_kib")
}

pub fn resolve_pinning(_host: &HostInfo, _mode: PinMode, _direct: bool) -> Result<CpuPinning> {
    todo!("implement resolve_pinning")
}
