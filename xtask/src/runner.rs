use crate::model::{
    BinaryProvenance, CaseCompareResult, CaseSingleResult, CaseSpec, CpuPinning, HostInfo,
    NntpbenchInfo,
};
use anyhow::Result;
use std::path::Path;

pub struct RunContext<'a> {
    pub host: &'a HostInfo,
    pub pinning: &'a CpuPinning,
    pub nntpbench: &'a NntpbenchInfo,
    pub work_dir: &'a Path,
}

pub fn run_compare_case(
    _ctx: &RunContext<'_>,
    _spec: &CaseSpec,
    _base: &BinaryProvenance,
    _cand: &BinaryProvenance,
) -> Result<CaseCompareResult> {
    todo!("implement run_compare_case")
}

pub fn run_single_case(
    _ctx: &RunContext<'_>,
    _spec: &CaseSpec,
    _target: Option<&BinaryProvenance>,
    _direct: bool,
) -> Result<CaseSingleResult> {
    todo!("implement run_single_case")
}
