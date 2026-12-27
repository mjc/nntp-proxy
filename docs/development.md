# Development

The crate's minimum supported Rust version is 1.95. Use `devenv` for local
development and validation. Use the Nix flake for packaging and cross-compilation.

## Common commands

Build:

```bash
devenv shell cargo build
```

Format, lint, and test:

```bash
devenv shell cargo fmt --check
devenv shell cargo clippy --all-features -- -D warnings
devenv shell cargo nextest run
```

Use `cargo test` when you need doctests, exact filtering, or `-- --nocapture` debugging output.

Check the public API examples and build the documentation with warnings treated
as errors:

```bash
devenv shell cargo test --doc
devenv shell env RUSTDOCFLAGS='-D warnings' cargo doc --workspace --all-features --no-deps
```

Dependency and advisory triage:

```bash
devenv tasks run project:audit-advisories
```

See [security-advisories.md](security-advisories.md) for ignore policy and
revisit expectations.

## Quality checks

Entering the devenv shell installs the managed pre-commit hook. The hook runs
the `project:quality-fast` devenv task only when creating a commit; shell activation
itself does not run Clippy or any other checks. Run the quality gate explicitly
when needed:

```bash
devenv tasks run project:quality-fast
```

Run the full PR-equivalent quality gate with:

```bash
devenv tasks run project:quality-pr
```

## Development environment and packaging

The local development environment is managed by devenv:

```bash
devenv shell
```

The existing Nix flake remains the packaging and cross-compilation interface.

Build the packaged binary with Nix:

```bash
nix build .#default
```

Build cross-platform release artifacts with the pinned cross-compilation shell:

```bash
./scripts/build-release.sh <version>
```

The release script enters the flake's `cross` shell automatically. Use devenv
for local builds and quality checks; use the flake only for packaging and
cross-compilation.

## Response Handling Work

Use RFC 3977 and RFC 4643 when protocol behavior is unclear. In this codebase,
response shape is request-scoped: check `RequestContext::has_response_body(status)`
instead of inferring multiline behavior from a status code alone.

See the [response contract map](protocol-contract.md) for the framing,
ownership, coordinate, and validation invariants shared with nntpbench.

Keep multiline response boundary logic in `src/session/multiline_framing.rs`.
Benchmarks and tests should import production framing and request-classification
code instead of reimplementing terminator scanners or local command parsers.

See [AGENTS.md](../AGENTS.md) for the canonical repository rules.

Current response responsibilities:

- `src/protocol/request.rs` owns `RequestContext`, route classes, response-body
  expectations, and request-scoped response/cache metadata.
- `src/protocol/response.rs` owns three-digit status parsing.
- `src/protocol/responses.rs` owns local single-line response constants and
  small formatting helpers.
- `src/session/multiline_framing.rs` owns all response-boundary detection,
  packed-next-response preservation, ordered response emission, capture,
  observe, and write operations.
- `src/session/backend.rs` is the facade over backend execution and
  framer-owned operations.
- `src/session/response_transfer.rs` maps transfer outcomes to backend
  connection reuse decisions.
- `src/cache/article.rs` and `src/cache/hybrid_codec.rs` store semantic article
  payload sections and render cache-hit responses back to NNTP wire bytes.

## Benchmarks

### Response ownership contracts

`StreamingResponse` keeps the request's response shape, scanner, current window,
backend and pool together inside `multiline_framing.rs`. Write, observe and
capture consume this operation. `IsolatedMultilineResponse` owns the same
continuation relationship but rejects packed suffixes. Neither operation lends
an independently usable continuation to a handler.

The scanner returns `ChunkConsumed`, a count relative to the latest push.
`FrameEnd` is an exclusive position in the current logical response window,
not its physical allocation. Translation occurs inside the framer, including
after compaction. Coordinates do not establish buffer identity: the
operation's exclusive borrow and the storage-owned `AppendedRead` establish
that association.

Storage does not classify responses. `RetainedAppendPermit::read` consumes one
permission and returns either EOF or an append result bound to the same buffer.
Logical exhaustion cannot create a permit; it is not EOF. Compaction policy and
pooled allocation reuse are unchanged. Ordinary forwarding borrows current
pooled bytes; only intentional capture/cache paths retain entire responses.

nntpbench uses the same framing-versus-validation distinction and consuming
mutable operations, but freezes completed prefixes into immutable owners.
Its typed article accessor reuses validated layout and transformation metadata;
proxy pass-through does not manufacture that semantic guarantee.

Cancellation may preserve bytes but does not prove a completed exchange. An
unreleased `ConnectionGuard` retires its connection on drop in every build mode.

Explicit compiler-contract checks exercise real private types, with successful
controls and checked diagnostic codes:

```bash
devenv shell bash scripts/check-response-contracts.sh
```

### Measurement

Divan measures elapsed time in microbenchmarks. Gungraun uses Callgrind for
deterministic instruction, branch, and cache measurements on supported Linux
targets. All Callgrind benchmarks in this repository use Gungraun.

Run a Divan benchmark through the managed environment:

```bash
devenv shell cargo bench --bench response_parsing
devenv shell cargo bench --features framing-bench --bench multiline_framing
```

Run a Gungraun benchmark on Linux x86_64 or aarch64:

```bash
devenv shell cargo bench --bench request_classifier_callgrind
devenv shell cargo bench --features framing-bench --bench multiline_framing_callgrind
```

Feature-gated targets must be enabled explicitly. Use the benchmark name from
`Cargo.toml`; `cargo check --benches` excludes targets whose required features
are disabled.

To verify every benchmark target without running a measurement:

```bash
devenv shell cargo bench --no-run --all-features
```

Record published benchmark results with the tested commit, workload, machine
class, and toolchain in the release benchmark record. The archived workflow
description documents how to run measurements.

When you want fresh numbers:

- microbenchmarks live under `benches/`
- end-to-end cache-miss benchmarking uses `cargo bench-e2e`
- profiling uses Hot Lap (`hotlap` / `cargo hotlap`) with `perf` and `heaptrack` on `PATH`

### End-to-end cache-miss benchmarking

`cargo bench-e2e` runs the pure-Rust `xtask` harness in release mode. Built-in
suites are `quick`, `standard`, `full`, `plain`, and `tls`. Reports are written
under `target/bench-results/<run-id>/report.html` alongside the saved JSON and
Markdown outputs.

```bash
cargo bench-e2e compare main HEAD --suite standard
cargo bench-e2e run HEAD --suite quick
cargo bench-e2e run --direct --suite plain
cargo bench-e2e report target/bench-results/<run-id>/summary.json --markdown
cargo bench-e2e clean
```

### Profiling with Hot Lap

Use a distinct `--out` directory per capture and keep `--profile profiling` for DWARF debug info:

```bash
cargo hotlap --profile profiling cpu --json --out hotlap-runs/before -- --config path/to/config.toml --ui headless
hotlap plumbing summarize hotlap-runs/before --json
hotlap analyze hotlap-runs/before top --self --limit 10 --json
hotlap analyze hotlap-runs/before search foyer --json
hotlap analyze hotlap-runs/before summary --json
```

Compare matched captures with `hotlap analyze hotlap-runs/before diff hotlap-runs/after --self --json` (deltas are percentage-point share shifts, not speedups; verify wall-time changes with unprofiled runs). Use `cargo hotlap memory`, `latency`, `offcpu`, or `async` for follow-up measurements, and `hotlap plumbing fold` / `flamegraph` / `parse perf summary` to replay existing `perf.data` files.

#### Tokio instrumentation (`hotlap-tokio`)

- **Stable runtime metrics (no `RUSTFLAGS`):** build with `--features hotlap-tokio` and set `HOTLAP_RUNTIME_METRICS_LOG=/path/to/runtime-metrics.jsonl` to sample Tokio runtime and worker metrics (`num_workers`, `num_alive_tasks`, `global_queue_depth`, per-worker busy time and park counts) every 250 ms and flush on exit.
- **Runtime-wide poll hooks:** build with `RUSTFLAGS="--cfg tokio_unstable"` and `--features hotlap-tokio,hotlap-tokio/runtime-hooks`, and set `HOTLAP_STITCH_LOG=/path/to/stitch.hstl` to record `(os_tid, start_ticks, end_ticks, task_id, label)` poll intervals in HSTL v2 format across the proxy, sharded worker, control, and foyer disk I/O runtimes. Set `HOTLAP_STITCH_MODE=summary` for zero-disk per-task duration sketches flushed on exit.

Do not treat old README benchmark values as current project guarantees.

## Manual smoke test

```bash
telnet localhost 8119
HELP
QUIT
```
