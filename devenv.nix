{ config, pkgs, lib, ... }:

let
  linux = pkgs.stdenv.hostPlatform.isLinux;
  rustToolchain = config.languages.rust.toolchainPackage;
  llvmTools = "${rustToolchain}/lib/rustlib/${pkgs.stdenv.hostPlatform.rust.rustcTarget}/bin";
  # Nixpkgs' compiler and profiling runtime disagree; use one complete toolchain.
  cargoLlvmCov = (pkgs.cargo-llvm-cov.override {
    rustPlatform = pkgs.makeRustPlatform {
      cargo = rustToolchain;
      rustc = rustToolchain;
    };
  }).overrideAttrs (old: {
    env = old.env // {
      LLVM_COV = "${llvmTools}/llvm-cov";
      LLVM_PROFDATA = "${llvmTools}/llvm-profdata";
    };
  });
in
{
  languages.rust = {
    enable = true;
    toolchainFile = ./rust-toolchain.toml;
    clangLinker.enable = false;
    mold.enable = linux;
  };

  packages = with pkgs;
    [
      cargo-deny
      cargo-audit
      cargo-hack
      cargo-shear
      cargo-vet
      cargo-nextest
      cargo-msrv
      cargo-mutants
      cargo-careful
      cargo-outdated
      cargoLlvmCov
      shellcheck
      actionlint
      zizmor
      typos
      jq
    ]
    ++ lib.optionals linux [ perf heaptrack ];

  env = {
    CARGO_TERM_COLOR = "always";
    GH_PAGER = "cat";
    NIX_HARDENING_DISABLE = "fortify";
  };

  tasks."project:quality-fast".exec = ''
    mapfile -t shell_scripts < <(
      find scripts -maxdepth 1 -type f \( -name '*.sh' -o -perm -111 \) | sort
    )

    cargo fmt --check
    cargo clippy --all-targets --all-features -- -D warnings
    shellcheck -S warning "''${shell_scripts[@]}"
    scripts/check-guardrails.sh
    actionlint
    zizmor .github/workflows
    typos
  '';

  tasks."project:quality-pr".exec = ''
    devenv tasks run project:quality-fast
    cargo llvm-cov nextest --workspace --profile ci --lcov --output-path lcov.info
    cargo deny check
    cargo audit
    cargo shear

    if [ -d supply-chain ]; then
      cargo vet
    fi
  '';

  tasks."project:audit-advisories".exec = "scripts/audit-advisories";

  # Install the hook when the shell activates; the hook invokes the devenv
  # task only for commits, never during shell activation.
  git-hooks.hooks."nntp-proxy-quality-fast" = {
    enable = true;
    name = "nntp-proxy quality-fast";
    entry = "devenv tasks run project:quality-fast";
    language = "system";
    pass_filenames = false;
    always_run = true;
    stages = [ "commit" ];
  };

  # `git-hooks:run` belongs to `devenv test`, not ordinary shell entry.
  tasks."devenv:git-hooks:run".before = lib.mkForce [ ];

  enterShell = ''
    export RUSTFLAGS="''${RUSTFLAGS:-} -C target-cpu=native"
  '';
}
