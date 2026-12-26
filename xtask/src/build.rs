use crate::model::{BinaryProvenance, NntpbenchInfo};
use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub profile: String,
    pub target_cpu_native: bool,
    pub cache_dir: PathBuf,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            profile: "profiling".to_owned(),
            target_cpu_native: true,
            cache_dir: PathBuf::from("/tmp/nntp-bench-cache"),
        }
    }
}

pub fn repo_root() -> Result<PathBuf> {
    todo!("implement repo_root")
}

pub fn sha256_file(_path: &Path) -> Result<String> {
    todo!("implement sha256_file")
}

pub fn resolve_proxy_target(
    _repo_root: &Path,
    _target: &str,
    _opts: &BuildOptions,
) -> Result<BinaryProvenance> {
    todo!("implement resolve_proxy_target")
}

pub fn resolve_nntpbench(
    _repo_root: &Path,
    _explicit: Option<&Path>,
    _opts: &BuildOptions,
) -> Result<NntpbenchInfo> {
    todo!("implement resolve_nntpbench")
}

pub fn clean_artifacts(_repo_root: &Path, _cache_dir: &Path, _results_dir: &Path) -> Result<()> {
    todo!("implement clean_artifacts")
}
