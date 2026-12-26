use crate::model::{BinaryProvenance, NntpbenchInfo};
use anyhow::{Context, Result, bail};
use ring::digest::{Context as DigestContext, SHA256};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const NNTPBENCH_PINNED_REV: &str = "7fff51efd15e924c4f9967f3ca624e0407e7033a";
const NNTPBENCH_FLAKE_REF: &str =
    "git+https://github.com/mjc/nntpbench.git?rev=7fff51efd15e924c4f9967f3ca624e0407e7033a";
const STALE_WORKTREE_PREFIX: &str = "nntp-bench-wt-";
const HASH_CHUNK_BYTES: usize = 64 * 1024;

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NntpbenchCapabilities {
    supports_tls: bool,
    supports_nodelay: bool,
    supports_verification_policy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustflagsConfig {
    display: String,
    encoded_override: Option<String>,
}

struct DetachedWorktree {
    repo_root: PathBuf,
    path: PathBuf,
}

impl DetachedWorktree {
    fn create(repo_root: &Path, cache_dir: &Path, full_sha: &str, short_sha: &str) -> Result<Self> {
        fs::create_dir_all(cache_dir).with_context(|| {
            format!(
                "failed to create worktree cache directory {}",
                cache_dir.display()
            )
        })?;
        let seq = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = cache_dir.join(format!("{STALE_WORKTREE_PREFIX}{short_sha}-{pid}-{seq}"));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }

        let output = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&path)
            .arg(full_sha)
            .output()
            .with_context(|| {
                format!(
                    "failed to execute git worktree add for {short_sha} at {}",
                    path.display()
                )
            })?;

        if !output.status.success() {
            let _ = Command::new("git")
                .arg("-C")
                .arg(repo_root)
                .args(["worktree", "prune"])
                .output();
            let _ = fs::remove_dir_all(&path);
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "git worktree add --detach {} {full_sha} failed ({}): {}",
                path.display(),
                output.status,
                stderr.trim()
            );
        }

        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            path,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DetachedWorktree {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "prune"])
            .output();
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn repo_root() -> Result<PathBuf> {
    let output = run_cmd_stdout(
        Command::new("git").args(["rev-parse", "--show-toplevel"]),
        "git rev-parse --show-toplevel",
    )?;
    if output.is_empty() {
        bail!("git rev-parse --show-toplevel returned an empty path");
    }
    Ok(PathBuf::from(output))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut context = DigestContext::new(&SHA256);
    let mut buf = vec![0u8; HASH_CHUNK_BYTES];

    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => context.update(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed while reading {}", path.display()));
            }
        }
    }

    let digest = context.finish();
    let mut hex = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

pub fn resolve_proxy_target(
    repo_root: &Path,
    target: &str,
    opts: &BuildOptions,
) -> Result<BinaryProvenance> {
    let target_path = Path::new(target);
    if is_executable_file(target_path) {
        let resolved_path =
            fs::canonicalize(target_path).unwrap_or_else(|_| target_path.to_path_buf());
        let sha256 = sha256_file(&resolved_path)?;
        let rustc = rustc_version()?;
        return Ok(BinaryProvenance {
            label: target.to_owned(),
            git_rev: None,
            dirty: None,
            path: resolved_path,
            sha256,
            profile: "prebuilt".to_owned(),
            rustflags: String::new(),
            rustc_version: rustc,
        });
    }

    let git_ref = if target == "worktree" { "HEAD" } else { target };
    let full_sha = git_rev_parse_commit(repo_root, git_ref)?;
    let short_sha = git_short_sha(repo_root, &full_sha)?;
    let is_dirty = is_repo_tracked_dirty(repo_root)?;
    let build_live_worktree = target == "worktree" || (target == "HEAD" && is_dirty);

    if build_live_worktree {
        let target_dir = opts.cache_dir.join("target-dirty");
        let rustflags = resolve_rustflags(repo_root, opts.target_cpu_native);
        build_cargo_bin(
            repo_root,
            &target_dir,
            &opts.profile,
            "nntp-proxy",
            &rustflags,
        )?;
        let bin_path = built_binary_path(&target_dir, &opts.profile, "nntp-proxy");
        if !is_executable_file(&bin_path) {
            bail!(
                "expected built nntp-proxy binary at {}, but it is missing or not executable",
                bin_path.display()
            );
        }
        let sha256 = sha256_file(&bin_path)?;
        let rustc = rustc_version()?;
        return Ok(BinaryProvenance {
            label: target.to_owned(),
            git_rev: Some(short_sha),
            dirty: Some(true),
            path: bin_path,
            sha256,
            profile: opts.profile.clone(),
            rustflags: rustflags.display,
            rustc_version: rustc,
        });
    }

    let cache_path = opts.cache_dir.join("bins").join(proxy_cache_filename(
        &short_sha,
        &opts.profile,
        opts.target_cpu_native,
    ));

    let rustflags_display = if is_executable_file(&cache_path) {
        resolve_rustflags(repo_root, opts.target_cpu_native).display
    } else {
        let wt = DetachedWorktree::create(repo_root, &opts.cache_dir, &full_sha, &short_sha)?;
        let target_dir = opts.cache_dir.join("cargo-target");
        let rustflags = resolve_rustflags(wt.path(), opts.target_cpu_native);
        build_cargo_bin(
            wt.path(),
            &target_dir,
            &opts.profile,
            "nntp-proxy",
            &rustflags,
        )?;
        let built_path = built_binary_path(&target_dir, &opts.profile, "nntp-proxy");
        if !is_executable_file(&built_path) {
            bail!(
                "expected built nntp-proxy binary at {}, but it is missing or not executable",
                built_path.display()
            );
        }
        atomic_copy_file(&built_path, &cache_path)?;
        rustflags.display
    };

    let sha256 = sha256_file(&cache_path)?;
    let rustc = rustc_version()?;
    Ok(BinaryProvenance {
        label: target.to_owned(),
        git_rev: Some(short_sha),
        dirty: Some(false),
        path: cache_path,
        sha256,
        profile: opts.profile.clone(),
        rustflags: rustflags_display,
        rustc_version: rustc,
    })
}

pub fn resolve_nntpbench(
    repo_root: &Path,
    explicit: Option<&Path>,
    opts: &BuildOptions,
) -> Result<NntpbenchInfo> {
    let (path, source, git_rev) = if let Some(explicit_path) = explicit {
        if !is_executable_file(explicit_path) {
            bail!(
                "explicit nntpbench binary {} does not exist or is not executable",
                explicit_path.display()
            );
        }
        let resolved =
            fs::canonicalize(explicit_path).unwrap_or_else(|_| explicit_path.to_path_buf());
        (resolved, "explicit".to_owned(), None)
    } else if let Some(sibling_dir) = sibling_nntpbench_dir(repo_root) {
        let rev = git_short_sha(&sibling_dir, "HEAD")?;
        let cache_path = opts.cache_dir.join("bins").join(format!("nntpbench-{rev}"));
        if !is_executable_file(&cache_path) {
            let target_dir = opts.cache_dir.join("nntpbench-target");
            let rustflags = resolve_rustflags(&sibling_dir, opts.target_cpu_native);
            build_cargo_bin(
                &sibling_dir,
                &target_dir,
                "release",
                "nntpbench",
                &rustflags,
            )?;
            let built_path = built_binary_path(&target_dir, "release", "nntpbench");
            if !is_executable_file(&built_path) {
                bail!(
                    "expected built nntpbench binary at {}, but it is missing or not executable",
                    built_path.display()
                );
            }
            atomic_copy_file(&built_path, &cache_path)?;
        }
        (cache_path, "sibling".to_owned(), Some(rev))
    } else {
        let out_link = opts.cache_dir.join("nix-nntpbench");
        let bin_name = format!("nntpbench{}", std::env::consts::EXE_SUFFIX);
        let bin_path = out_link.join("bin").join(bin_name);
        if !is_executable_file(&bin_path) {
            fs::create_dir_all(&opts.cache_dir).with_context(|| {
                format!(
                    "failed to create cache directory {}",
                    opts.cache_dir.display()
                )
            })?;
            run_cmd_status(
                Command::new("nix")
                    .args(["build", "--out-link"])
                    .arg(&out_link)
                    .arg(NNTPBENCH_FLAKE_REF),
                "nix build nntpbench",
            )?;
            if !is_executable_file(&bin_path) {
                bail!(
                    "nix build succeeded, but {} is missing or not executable",
                    bin_path.display()
                );
            }
        }
        (
            bin_path,
            "nix".to_owned(),
            Some(NNTPBENCH_PINNED_REV.to_owned()),
        )
    };

    let server_help = run_help_probe(&path, "server")?;
    let client_help = run_help_probe(&path, "client")?;
    let caps = parse_nntpbench_capabilities(&server_help, &client_help);
    let sha256 = sha256_file(&path)?;

    Ok(NntpbenchInfo {
        path,
        sha256,
        source,
        git_rev,
        supports_tls: caps.supports_tls,
        supports_nodelay: caps.supports_nodelay,
        supports_verification_policy: caps.supports_verification_policy,
    })
}

pub fn clean_artifacts(repo_root: &Path, cache_dir: &Path, results_dir: &Path) -> Result<()> {
    let porcelain = run_cmd_stdout(
        Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "list", "--porcelain"]),
        "git worktree list --porcelain",
    )?;

    for wt_path in parse_stale_worktree_paths(&porcelain) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&wt_path)
            .output();
        if wt_path.exists() {
            let _ = fs::remove_dir_all(&wt_path);
        }
    }

    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "prune"])
        .output();

    if !cache_dir.as_os_str().is_empty() && cache_dir.exists() {
        fs::remove_dir_all(cache_dir)
            .with_context(|| format!("failed to remove cache directory {}", cache_dir.display()))?;
    }

    if !results_dir.as_os_str().is_empty() && results_dir.exists() {
        fs::remove_dir_all(results_dir).with_context(|| {
            format!(
                "failed to remove results directory {}",
                results_dir.display()
            )
        })?;
    }

    Ok(())
}

fn proxy_cache_filename(short_sha: &str, profile: &str, target_cpu_native: bool) -> String {
    let cpu_tag = if target_cpu_native {
        "native"
    } else {
        "portable"
    };
    format!("nntp-proxy-{short_sha}-{profile}-{cpu_tag}")
}

fn cargo_profile_dir(profile: &str) -> &str {
    match profile {
        "dev" | "test" => "debug",
        "bench" => "release",
        other => other,
    }
}

fn built_binary_path(target_dir: &Path, profile: &str, bin_name: &str) -> PathBuf {
    target_dir
        .join(cargo_profile_dir(profile))
        .join(format!("{bin_name}{}", std::env::consts::EXE_SUFFIX))
}

fn sibling_nntpbench_dir(repo_root: &Path) -> Option<PathBuf> {
    let candidate = repo_root.parent()?.join("mjc/nntpbench");
    if candidate.join("Cargo.toml").is_file() {
        Some(candidate)
    } else {
        None
    }
}

fn parse_nntpbench_capabilities(server_help: &str, client_help: &str) -> NntpbenchCapabilities {
    NntpbenchCapabilities {
        supports_tls: server_help.contains("--tls-self-signed"),
        supports_nodelay: server_help.contains("--nodelay") && client_help.contains("--nodelay"),
        supports_verification_policy: client_help.contains("--verification-policy"),
    }
}

fn parse_stale_worktree_paths(porcelain: &str) -> Vec<PathBuf> {
    porcelain
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(STALE_WORKTREE_PREFIX))
        })
        .collect()
}

fn should_preserve_mold_linker(build_dir: &Path) -> bool {
    if !cfg!(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )) {
        return false;
    }

    let Ok(config) = fs::read_to_string(build_dir.join(".cargo/config.toml")) else {
        return false;
    };

    config.lines().any(|line| {
        let trimmed = line.trim_start();
        !trimmed.starts_with('#') && trimmed.contains("fuse-ld=mold")
    })
}

fn has_target_cpu_flag(flags: &[String]) -> bool {
    flags.iter().any(|flag| flag.contains("target-cpu="))
}

fn build_rustflags_for_dir(
    build_dir: &Path,
    target_cpu_native: bool,
    env_encoded: Option<&str>,
    env_plain: Option<&str>,
) -> RustflagsConfig {
    let (mut flags, from_env) = if let Some(encoded) = env_encoded.filter(|v| !v.is_empty()) {
        (encoded.split('\x1f').map(ToOwned::to_owned).collect(), true)
    } else if let Some(plain) = env_plain.filter(|v| !v.is_empty()) {
        (
            plain
                .split_ascii_whitespace()
                .map(ToOwned::to_owned)
                .collect(),
            true,
        )
    } else if should_preserve_mold_linker(build_dir) {
        (
            vec!["-C".to_owned(), "link-arg=-fuse-ld=mold".to_owned()],
            false,
        )
    } else {
        (Vec::new(), false)
    };

    if target_cpu_native && !has_target_cpu_flag(&flags) {
        flags.push("-C".to_owned());
        flags.push("target-cpu=native".to_owned());
    }

    let display = flags.join(" ");
    let encoded_override = if target_cpu_native || from_env {
        Some(flags.join("\x1f"))
    } else {
        None
    };

    RustflagsConfig {
        display,
        encoded_override,
    }
}

fn resolve_rustflags(build_dir: &Path, target_cpu_native: bool) -> RustflagsConfig {
    let env_encoded = std::env::var("CARGO_ENCODED_RUSTFLAGS").ok();
    let env_plain = std::env::var("RUSTFLAGS").ok();
    build_rustflags_for_dir(
        build_dir,
        target_cpu_native,
        env_encoded.as_deref(),
        env_plain.as_deref(),
    )
}

fn build_cargo_bin(
    build_dir: &Path,
    target_dir: &Path,
    profile: &str,
    bin_name: &str,
    rustflags: &RustflagsConfig,
) -> Result<()> {
    fs::create_dir_all(target_dir).with_context(|| {
        format!(
            "failed to create cargo target directory {}",
            target_dir.display()
        )
    })?;

    let mut cmd = Command::new("cargo");
    cmd.current_dir(build_dir)
        .args(["build", "--profile", profile, "--bin", bin_name])
        .env("CARGO_TARGET_DIR", target_dir);

    if let Some(encoded) = &rustflags.encoded_override {
        cmd.env_remove("RUSTFLAGS")
            .env("CARGO_ENCODED_RUSTFLAGS", encoded);
    }

    let desc = format!(
        "cargo build --profile {profile} --bin {bin_name} in {}",
        build_dir.display()
    );
    run_cmd_status(&mut cmd, &desc)
}

fn atomic_copy_file(src: &Path, dst: &Path) -> Result<()> {
    let parent = dst
        .parent()
        .with_context(|| format!("destination path {} has no parent directory", dst.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let file_name = dst
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("binary");
    let seq = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let copy_result = (|| -> Result<()> {
        fs::copy(src, &tmp_path).with_context(|| {
            format!(
                "failed to copy {} to temporary file {}",
                src.display(),
                tmp_path.display()
            )
        })?;
        let file = File::open(&tmp_path).with_context(|| {
            format!(
                "failed to open temporary file {} for sync",
                tmp_path.display()
            )
        })?;
        file.sync_all()
            .with_context(|| format!("failed to sync temporary file {}", tmp_path.display()))?;
        fs::rename(&tmp_path, dst).with_context(|| {
            format!(
                "failed to rename {} to {}",
                tmp_path.display(),
                dst.display()
            )
        })?;
        Ok(())
    })();

    if copy_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    copy_result
}

fn git_rev_parse_commit(repo_root: &Path, git_ref: &str) -> Result<String> {
    let spec = format!("{git_ref}^{{commit}}");
    run_cmd_stdout(
        Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "--verify", &spec]),
        &format!("git rev-parse --verify {spec}"),
    )
}

fn git_short_sha(repo_root: &Path, git_ref: &str) -> Result<String> {
    run_cmd_stdout(
        Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["rev-parse", "--short", git_ref]),
        &format!("git rev-parse --short {git_ref}"),
    )
}

fn is_repo_tracked_dirty(repo_root: &Path) -> Result<bool> {
    let status = run_cmd_stdout(
        Command::new("git").arg("-C").arg(repo_root).args([
            "status",
            "--porcelain",
            "--untracked-files=no",
        ]),
        "git status --porcelain --untracked-files=no",
    )?;
    Ok(!status.is_empty())
}

fn rustc_version() -> Result<String> {
    run_cmd_stdout(Command::new("rustc").arg("--version"), "rustc --version")
}

fn run_help_probe(bin_path: &Path, subcommand: &str) -> Result<String> {
    let output = Command::new(bin_path)
        .args([subcommand, "--help"])
        .output()
        .with_context(|| format!("failed to run {} {subcommand} --help", bin_path.display()))?;
    let mut combined = String::new();
    combined.push_str(&String::from_utf8_lossy(&output.stdout));
    if !output.stderr.is_empty() {
        combined.push('\n');
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    Ok(combined)
}

fn run_cmd_stdout(cmd: &mut Command, description: &str) -> Result<String> {
    let output = cmd
        .output()
        .with_context(|| format!("failed to spawn {description}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{description} failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }
    let stdout = String::from_utf8(output.stdout)
        .with_context(|| format!("{description} output was not UTF-8"))?;
    Ok(stdout.trim().to_owned())
}

fn run_cmd_status(cmd: &mut Command, description: &str) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("failed to spawn {description}"))?;
    if !status.success() {
        bail!("{description} failed ({status})");
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let seq = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("xtask-build-test-{label}-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn sha256_file_matches_nist_vectors() {
        let dir = TestTempDir::new("sha256");

        let abc_path = dir.path().join("abc.txt");
        fs::write(&abc_path, b"abc").expect("write abc fixture");
        assert_eq!(
            sha256_file(&abc_path).expect("hash abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let empty_path = dir.path().join("empty.txt");
        fs::write(&empty_path, b"").expect("write empty fixture");
        assert_eq!(
            sha256_file(&empty_path).expect("hash empty"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn parse_nntpbench_capabilities_old_7fff51ef() {
        let server_help = "\
Run mock NNTP server

Usage: nntpbench server [OPTIONS]

Options:
      --bind <BIND>                Bind address [default: 127.0.0.1:119]
      --threads <THREADS>          Worker threads [default: 4]
      --max-connections <N>        Maximum concurrent connections
  -h, --help                       Print help
";
        let client_help = "\
Run NNTP benchmark client

Usage: nntpbench client [OPTIONS]

Options:
      --server <ADDR>              Server address
      --connections <N>            Concurrent connections
      --pipeline-depth <N>         Pipeline depth
  -h, --help                       Print help
";

        assert_eq!(
            parse_nntpbench_capabilities(server_help, client_help),
            NntpbenchCapabilities {
                supports_tls: false,
                supports_nodelay: false,
                supports_verification_policy: false,
            }
        );
    }

    #[test]
    fn parse_nntpbench_capabilities_new_85d37534() {
        let server_help = "\
Run mock NNTP server

Usage: nntpbench server [OPTIONS]

Options:
      --bind <BIND>                Bind address [default: 127.0.0.1:119]
      --threads <THREADS>          Worker threads [default: 8]
      --nodelay                    Enable TCP_NODELAY on accepted sockets
      --tls-self-signed            Serve TLS using an ephemeral self-signed certificate
  -h, --help                       Print help
";
        let client_help = "\
Run NNTP benchmark client

Usage: nntpbench client [OPTIONS]

Options:
      --server <ADDR>                    Server address
      --nodelay                          Enable TCP_NODELAY on client sockets
      --verification-policy <POLICY>     Body verification policy (none, full)
  -h, --help                             Print help
";

        assert_eq!(
            parse_nntpbench_capabilities(server_help, client_help),
            NntpbenchCapabilities {
                supports_tls: true,
                supports_nodelay: true,
                supports_verification_policy: true,
            }
        );
    }

    #[test]
    fn parse_nntpbench_capabilities_requires_nodelay_on_both_sides() {
        let server_help = "Options:\n      --tls-self-signed\n";
        let client_help = "Options:\n      --nodelay\n      --verification-policy <POLICY>\n";

        assert_eq!(
            parse_nntpbench_capabilities(server_help, client_help),
            NntpbenchCapabilities {
                supports_tls: true,
                supports_nodelay: false,
                supports_verification_policy: true,
            }
        );
    }

    #[test]
    fn cache_key_generation_and_profile_dirs() {
        assert_eq!(
            proxy_cache_filename("02e2b795", "profiling", true),
            "nntp-proxy-02e2b795-profiling-native"
        );
        assert_eq!(
            proxy_cache_filename("02e2b795", "profiling", false),
            "nntp-proxy-02e2b795-profiling-portable"
        );
        assert_eq!(
            proxy_cache_filename("deadbeef", "release", false),
            "nntp-proxy-deadbeef-release-portable"
        );

        assert_eq!(cargo_profile_dir("dev"), "debug");
        assert_eq!(cargo_profile_dir("test"), "debug");
        assert_eq!(cargo_profile_dir("bench"), "release");
        assert_eq!(cargo_profile_dir("release"), "release");
        assert_eq!(cargo_profile_dir("profiling"), "profiling");
    }

    #[test]
    fn resolve_proxy_target_handles_prebuilt_binary() {
        let dir = TestTempDir::new("prebuilt");
        let bin_path = dir.path().join("fake-nntp-proxy");
        let payload = b"#!/bin/true\n";
        fs::write(&bin_path, payload).expect("write fake binary");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&bin_path).expect("metadata").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin_path, perms).expect("chmod +x");
        }

        let opts = BuildOptions {
            cache_dir: dir.path().join("cache"),
            ..BuildOptions::default()
        };
        let label = bin_path.to_str().expect("utf8 path");
        let provenance = resolve_proxy_target(dir.path(), label, &opts).expect("resolve prebuilt");

        assert_eq!(provenance.label, label);
        assert_eq!(provenance.git_rev, None);
        assert_eq!(provenance.dirty, None);
        assert_eq!(provenance.profile, "prebuilt");
        assert_eq!(provenance.rustflags, "");
        assert_eq!(
            provenance.path,
            fs::canonicalize(&bin_path).expect("canonicalize")
        );
        assert_eq!(
            provenance.sha256,
            sha256_file(&bin_path).expect("sha256 fake bin")
        );
        assert_ne!(provenance.rustc_version, "");
    }

    #[test]
    fn parse_stale_worktree_paths_filters_only_bench_worktrees() {
        let porcelain = "\
worktree /repo/nntp-proxy
HEAD 02e2b7959b4802a555a617e2debf238c767716cb
branch refs/heads/main

worktree /tmp/nntp-bench-cache/nntp-bench-wt-02e2b795-123-0
HEAD 02e2b7959b4802a555a617e2debf238c767716cb
detached

worktree /repo/other-worktree
HEAD d472c358e1383733dfa2f2dac83e63478d69826d
detached
";
        assert_eq!(
            parse_stale_worktree_paths(porcelain),
            vec![PathBuf::from(
                "/tmp/nntp-bench-cache/nntp-bench-wt-02e2b795-123-0"
            )]
        );
    }

    #[test]
    fn rustflags_config_preserves_mold_and_avoids_duplicate_target_cpu() {
        let dir = TestTempDir::new("rustflags");
        let cargo_dir = dir.path().join(".cargo");
        fs::create_dir_all(&cargo_dir).expect("create .cargo");
        fs::write(
            cargo_dir.join("config.toml"),
            "[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\nrustflags = [\"-C\", \"link-arg=-fuse-ld=mold\"]\n",
        )
        .expect("write config.toml");

        let portable = build_rustflags_for_dir(dir.path(), false, None, None);
        assert_eq!(portable.encoded_override, None);

        let native = build_rustflags_for_dir(dir.path(), true, None, None);
        let encoded = native.encoded_override.expect("encoded override");
        assert!(encoded.contains("target-cpu=native"));
        if cfg!(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )) {
            assert!(encoded.contains("fuse-ld=mold"));
            assert_eq!(
                native.display,
                "-C link-arg=-fuse-ld=mold -C target-cpu=native"
            );
        }

        let explicit = build_rustflags_for_dir(
            dir.path(),
            true,
            None,
            Some("-C target-cpu=znver4 -C opt-level=3"),
        );
        assert_eq!(explicit.display, "-C target-cpu=znver4 -C opt-level=3");
        assert_eq!(
            explicit.encoded_override.as_deref(),
            Some("-C\x1ftarget-cpu=znver4\x1f-C\x1fopt-level=3")
        );
    }
}
