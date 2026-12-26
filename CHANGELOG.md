# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.7.0] - 2026-12-26

### Added

- Linux zero-copy `splice` + `tee` passthrough for large multiline `ARTICLE`/`BODY`/`HEAD` responses on plain TCP connections, with automatic fallback when `splice` is unsupported or denied.
- Sharded per-core `current_thread` Tokio workers on Linux (enabled at `>= 4` backend connections per worker) with least-connections accept dispatch, blocking-pool CPU affinity exclusion, and single-thread pinning scoped to `RuntimeConfig::block_on`.
- Idle stateful connection lending (#178), allowing idle pinned backend connections to be reused by other clients.
- Lazy backend `CAPABILITIES` probing without adding a connect RTT, caching definitive `OVER`/`HDR` support atomically across `Stateful` and `Hybrid` modes (#200).
- `SharedProxyState` re-exported from the library root (`src/lib.rs`).
- Service-time-weighted late-binding least-loaded backend dispatch, coalesced capacity-refusal canary gating, and bounded equal-jitter exponential backoff (`SetupRefusalGate`) for repeated backend setup refusals.
- Typed backend setup error variants (`ConnectionError::SetupTimeout`, `ServiceUnavailable`, `SetupRejected`) with `SetupTimeoutStage` and `SetupRefusalStage` enums (#207).
- Expanded property-based test suites covering protocol parsing, auth sequencing, framing, pooling, caching, routing, and streaming resilience (#182, #183, #184, #185, #200).
- `--macos-only` and `--macos-arch <aarch64|x86_64>` options in `scripts/build-release.sh`.

### Changed

- **Breaking (library API)**:
  - `BackendStore`, `UserMetrics`, and `MetricsStore` replace public `AtomicU64` counter fields with `CachePadded` per-thread striped storage and method accessors; `UserMetrics::new` is no longer `const`.
  - `MetricsStore::user_metrics` stores `Arc<UserMetrics>`; `UserMetrics` no longer implements `Clone` and changes its connection field types.
  - `Server` adds three required fields (`backend_pipelining`, `pipeline_queue_depth`, `pipeline_batch_size`) with TOML defaults `true`, `1000`, and `4`. Cross-client backend pipelining is enabled by default and excluded in stateful mode.
  - `DashboardState::new` was removed in favor of struct construction followed by `.normalized()`.
- **Breaking (Cargo features / API)**: Removed `tokio-console` / `console-subscriber` and the optional `hotlap-tokio` git dependency (along with `runtime::flush_hotlap_tokio`).
- **Breaking (disk cache format)**: Writes cache format `V10` (removing the stored article number). `V6`–`V9` entries remain readable on upgrade, but **downgrading to `v0.6.0` rejects `V10` entries**.
- **Breaking (config validation)**: Startup rejects duplicate backend names, duplicate credential-overlay entries, invalid numeric/boolean environment values, and pool sizes above `65,536`. (`NNTP_SERVER_<N>_USERNAME` env vars still trim edge whitespace, unlike `PASSWORD`.)
- **Breaking (wire codes / protocol behavior, #200)**:
  - `BACKEND_ERROR` changed from `503` to `403`.
  - `MODE` is classified as `Stateful` rather than `Stateless`: `MODE READER` is answered locally (`201` before auth, `502` after auth); `MODE STREAM`, `IHAVE`, `CHECK`, and `TAKETHIS` return `500`.
  - `STARTTLS` returns `502` both before and after authentication; `AUTHINFO` returns `502` when authentication is disabled.
  - `Username` and `Password` no longer trim leading, trailing, or Unicode whitespace (`sanitize(trim)` removed); credential bytes are preserved verbatim.
  - `CAPABILITIES` advertises `AUTHINFO USER` (dropping invalid `PASS`), omits `READER`/`OVER`/`HDR` in `PerCommand` mode, and only advertises `OVER`/`HDR` in `Stateful`/`Hybrid` when lazy probing confirms backend support.
  - Message-ID cache hits always emit article number `0`.
- **Release & packaging**:
  - Dropped macOS universal (`lipo`) builds from `scripts/build-release.sh`; macOS releases now build native host arch (`aarch64` or `x86_64`) in a sanitized Apple SDK + `/usr/bin/clang` environment with `otool -arch all -L/-l` verification that rejects `/nix/store/` dylibs and `LC_RPATH` entries, fail packaging if the host `--version` smoke check exits non-zero, and report only current-run built artifacts in the summary.
  - Cleared inherited dev-shell `RUSTFLAGS`, `LINKER`, and `LIBRARY_PATH` env vars before cross-builds, passed `--locked` to all release builds (`scripts/build-release.sh` and `Dockerfile`), and scoped MinGW-w64 libs to `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS` in `flake.nix`.
  - Removed `basicNativeBuildInputs` from `devShells.cross` (fixing `cargo-llvm-cov` `0.9.0` build failure against `llvm-22.1.8` in nixpkgs) and fell back to `package.repository` for `meta.homepage` in `nix/package.nix`.
  - Excluded `/docs/profiles/**` from crates.io packages via negated include pattern in `Cargo.toml` (reducing package size from `358.7 MiB` to `6.4 MiB` / `1.1 MiB` compressed) and removed stale `allow-git` / `RUSTSEC-2026-0542` entries from `deny.toml`.
- Splice passthrough keeps a persistent `64 KiB` L2-resident `p2` scan mirror across pipelined responses (#199), budgets live splice pipes across `48 MiB` (`1 MiB` down to `64 KiB` per pipe, keeping `1 MiB` for up to 17 concurrent pairs), bypasses splice setup for TLS backends, and hands incomplete pooled pending prefixes directly to `splice`.
- Simplified backend TLS transport back to `tokio_rustls::client::TlsStream<RecordTrackedTcp>` (keeping the `ring` provider, no `aws-lc-rs`, restoring the `pub use tokio_rustls::client::TlsStream;` re-export, and tracking 5-byte TLS record boundaries to detect partial deframer ciphertext, #209) with a `64 KiB` per-`poll_read` cap in `ConnectionStream::poll_read` (`poll_read_capped`), removing ~3,800 lines of custom `UnbufferedTlsStream` / TLS passthrough framing code while improving throughput and CPU at higher TLS concurrency.
- Multiline framing uses a folded AVX2 CR-mask terminator filter on x86-64 and a NEON `find_folded_neon` scanner on AArch64 (`8x16B` `vceqq_u8` OR-fold + `vextq_u8::<3>` + `vmaxvq_u32`, 124-byte step, replacing `find_or::<128, 0, b'\r'>`), and removes `PackedPendingBytesPolicy::AllowIfStatusPrefix` terminator demotion so malformed pipelined replies are never absorbed into the preceding article (#200).
- Regular `BufferPool` buffers, `>= 4 KiB` capture buffers, and `SplicePipePair::scan_buf` are now 4096-byte pointer-aligned (`split_to`/`split_off` and `#[repr(C, align(4096))]` storage) to avoid glibc `mmap()+0x10` 4K-aliasing penalties on Zen 3 ERMS `rep movsb` paths.
- Skipped full-tail buffer compaction in `read_packed_window_responses` and `append_to_retained_prefix_if_writable` when the retained prefix exceeds `16 KiB`, flushing directly instead of running large `memmove`s.
- On macOS, `threads = 0` (`ThreadCount::num_cpus()`) now defaults to the P-core count (`hw.perflevel0.physicalcpu`, falling back to `available_parallelism()`), and default `socket_recv_buffer_size` / `socket_send_buffer_size` are capped at `1 MiB` (matching `buffer_pool_size`) instead of `16 MiB` (which exceeded `kern.ipc.maxsockbuf = 8 MiB`). `scripts/bench-release-cache-miss-e2e.sh` matches the `1 MiB` Darwin default.
- Replaced `chrono` with `time` for RFC 3339 timestamps, migrated profiling scripts to Hot Lap (#196), moved `yenc` to optional behind `framing-bench`, and updated the pinned Rust toolchain to `1.100.1`.
- Enabled stricter Clippy denials (`string_slice`, `panicking_unwrap`, `unnecessary_unwrap`, `checked_conversions`, `mem_forget`, `float_cmp`, `lossy_float_literal`, `fallible_impl_from`, `unnecessary_fallible_conversions`).
- `connection_keepalive = 0` (`Duration::ZERO`) now disables periodic backend health checks cleanly instead of spawning a zero-delay loop or emitting a low-keepalive warning (#205).
- Hybrid cache mutations now use per-key async locks instead of 16-shard locks (keeping `foyer` on `psync`), router slot wakeups are scoped per tier instead of globally, and precheck cache upserts return stored entries directly (#206).
- Backend setup refusals are classified semantically (`400`/`502` capacity-text replies trip capacity gating; out-of-sequence `482` classifies as `SetupRejected` rather than `ConnectionLimitExceeded`) (#207).
- Deduplicated `SessionError::Backend` logging to a single structured entry per failure (`client`, `session_id`, `backend`, `error`) while keeping `ClientDisconnect` silent (including non-disconnect stateful setup errors without charging backend error metrics), and rate-limited Linux thread CPU-pinning failure warnings to once per process (demoting repeat failures and successful pins to `debug`).
- Updated dependencies (`Cargo.lock`, `flake.lock`, `devenv.lock`): `tokio` `1.54.1 -> 1.55.0`, `nutype` `0.8.0 -> 0.8.1`, `smallvec` `1.16.4 -> 1.16.7`, `tracing` `0.1.44 -> 0.1.45`, `tracing-appender` `0.2.5 -> 0.2.6`, `tracing-subscriber` `0.3.23 -> 0.3.24`, `libc` `0.2.191 -> 0.2.192`, `zlib-rs` `0.6.8 -> 0.6.10`, `rustls` `0.23.46 -> 0.23.49`, `rustls-webpki` `0.103.16 -> 0.103.17`, `rustls-pki-types` `1.15.1 -> 1.16.0`, `webpki-roots` `1.0.11 -> 1.0.12`, `crc32fast` `1.5.4 -> 1.5.6`, `postcard` `1.1.3 -> 1.2.0`, `hickory-resolver` `0.26.3 -> 0.26.4`, `uuid` `1.29.0 -> 1.29.3`, `clap` `4.6.7 -> 4.6.10`, `toml` `1.2.0 -> 1.2.3`, and `rustix` `1.1` with `pipe`.

### Performance

- Compared to `v0.6.0` (`b01f3323`, `nntpbench@85d37534`, `n=5` interleaved pairs, `per-command`, `least-loaded`, `pipeline_depth=32`, `article_bytes=786432`; percentages computed from unrounded medians):
  - **AMD Ryzen 5 8600G (Zen 4, Linux `7.3.9`, `target-cpu=native` AVX-512BW)**:
    - Plain TCP (`b01f3323 -> 3e23c790`): `1/1/1` (`10 GiB`) `4,889.1 -> 10,132.0 MiB/s` (**`+107.2%`**, total CPU `1.75 -> 0.80s`, **`-54.3%`**); `4/16/16` (`20 GiB`) `19,843.4 -> 30,652.4 MiB/s` (**`+54.5%`**, CPU `3.43 -> 2.08s`, **`-39.4%`**); `4/16/64` (`20 GiB`) `19,351.9 -> 26,416.9 MiB/s` (**`+36.5%`**, CPU `3.61 -> 2.41s`, **`-33.2%`**); `8/32/32` (`50 GiB`) `16,029.1 -> 32,415.9 MiB/s` (**`+102.2%`**, CPU `19.09 -> 6.94s`, **`-63.6%`**). Post-TLS-simplification `8/32/32` (`50 GiB`, `n=3`): `15,757.2 -> 32,337.1 MiB/s` (**`+105.2%`**, CPU `19.29 -> 6.95s`, **`-64.0%`**).
    - TLS (`tokio-rustls`, `64 KiB` read cap): `1/1/1` (`10 GiB`) `2,829.4 -> 2,849.4 MiB/s` (**`+0.7%`**, `usr 1.52 -> 1.23s`, `sys 1.74 -> 1.87s`, total `3.24 -> 3.10s`, **`-4.3%`**); `4/16/16` (`10 GiB`) `6,629.8 -> 7,524.4 MiB/s` (**`+13.5%`**, `usr 2.41 -> 1.79s`, `sys 3.15 -> 2.91s`, total `5.52 -> 4.66s`, **`-15.6%`**); `8/32/32` (`10 GiB`) `5,577.1 -> 7,735.6 MiB/s` (**`+38.7%`**, `usr 4.78 -> 2.54s`, `sys 6.49 -> 4.42s`, total `11.31 -> 7.02s`, **`-37.9%`**); `1/1/1` (`pipeline_depth=1`, `2 GiB`) `2,514.8 -> 2,438.4 MiB/s` (`-3.0%`, total `0.64 -> 0.64s`, `0.0%`).
  - **AMD Ryzen 9 5950X (Zen 3, Linux `6.18.67`, `target-cpu=native`)**:
    - Plain TCP (`b01f3323 -> 3e23c790`, interleaved under background CPU load): `1/1/1` (`10 GiB`) `3,684.4 -> 4,042.5 MiB/s` (**`+9.7%`**, CPU `2.12 -> 1.30s`, **`-38.7%`**); `4/16/16` (`20 GiB`) `7,483.7 -> 8,989.7 MiB/s` (**`+20.1%`**, CPU `9.40 -> 7.02s`, **`-25.3%`**); `4/16/64` (`20 GiB`) `7,443.8 -> 8,760.9 MiB/s` (**`+17.7%`**, CPU `9.96 -> 7.76s`, **`-22.1%`**); `8/32/32` (`50 GiB`) `6,668.1 -> 7,267.0 MiB/s` (**`+9.0%`**, CPU `54.26 -> 45.71s`, **`-15.8%`**). Idle post-TLS-simplification `8/32/32` (`100 GiB`, `n=3`): `13,228.9 -> 35,773.8 MiB/s` (**`+170.4%`**, CPU `51.08 -> 17.40s`, **`-65.9%`**).
    - TLS (`tokio-rustls`, `64 KiB` read cap, idle): `1/1/1` (`10 GiB`) `2,436.2 -> 2,278.8 MiB/s` (`-6.5%`, `usr 1.71 -> 1.42s`, `sys 2.02 -> 2.26s`, total `3.73 -> 3.65s`, **`-2.1%`**); `4/16/16` (`10 GiB`) `5,409.1 -> 5,729.9 MiB/s` (**`+5.9%`**, `usr 2.48 -> 1.88s`, `sys 4.41 -> 4.31s`, total `6.98 -> 6.22s`, **`-10.9%`**); `8/32/32` (`10 GiB`) `5,340.7 -> 5,969.0 MiB/s` (**`+11.8%`**, `usr 4.31 -> 2.76s`, `sys 10.16 -> 9.43s`, total `14.43 -> 12.13s`, **`-15.9%`**); `1/1/1` (`pipeline_depth=1`, `2 GiB`) `2,119.2 -> 1,991.7 MiB/s` (`-6.0%`, total `0.72 -> 0.75s`, `+4.2%`).
  - **Apple M1 (`4P+4E`, macOS `27.3`, `10 GiB`, interleaved under background load)**:
    - Default settings (`threads=0, default socket buffer` — `v0.6.0` all cores / `16 MiB` vs `0.7.0` P-cores / `1 MiB`): `4/16/16` `2,966.6 -> 3,471.4 MiB/s` (**`+17.0%`**, CPU `7.44 -> 6.51s`, **`-12.5%`**); `8/32/32` `2,505.7 -> 3,132.2 MiB/s` (**`+25.0%`**, CPU `7.29 -> 5.81s`, **`-20.2%`**).
    - Held `1 MiB` socket buffers: `1/1/1` `4,287.3 -> 4,261.3 MiB/s` (`-0.6%`, `usr 0.42 -> 0.30s`, **`-28.6%`**, total `2.13 -> 2.06s`); `4/16/16` `3,479.8 -> 3,269.3 MiB/s` (`-6.0%`, `usr 0.87 -> 0.73s`, total `6.15 -> 5.28s`, **`-14.1%`**); `4/16/64` `3,476.7 -> 3,537.2 MiB/s` (`+1.7%`, total `5.33 -> 5.81s`).
    - User-space CPU profiler shares (`1/1/1`, `fd96af0c -> 60120c86`): `exact_pair_match::<128, 0, 13>` `3.79% -> 0.00%`, `_platform_memmove` `12.02% -> 3.58%`, `BufferStorage::compact_visible` `10.35% -> 0.16%`. Standalone `find_folded_neon` microbenchmark on an `811,472 B` yEnc body measured `1.76x–2.47x` faster than `find_or::<128, 0, b'\r'>` on P-cores (`32.05 -> 56.30 GiB/s` release; `23.80 -> 58.71 GiB/s` native) and `1.50x` on E-cores (`8.91 -> 13.34 GiB/s`).
- Eliminated client starvation under 64-client / 16-connection contention (#198): `timed_out_connections` `48 -> 0`, `incomplete_requests` `1,536 -> 0`, median `sched_ms` `567.6 -> 27.7 ms`, single-poll `p99` `3.70 -> 0.371 ms`, `p99.9` `7.79 -> 0.632 ms`, and `>= 5 ms` polls `488 -> 2`.
- Eliminated the `has_pending_bytes()` buffered-mode fallback trap on pipelined `768 KiB` articles: `splice` CPU share rose `89.2% -> 94.4%` (`4/16/64`) and `93.1% -> 97.4%` (`8/32/32`), dropping `clear_page_erms` from `1.54–1.65%` to `0.06%`.
- Cut hot-path overhead with per-thread striped counters, batched packed-window accounting, LIFO buffer pool reuse, and retained clean backend leases across batches.

### Fixed

- **Docker build**: kept `rust-toolchain.toml` in `.dockerignore`, fixed double-escaped `sed` quoting in `Dockerfile` (with `--profile minimal --no-self-update`), and added `--locked` to `cargo build`. Verified with `podman build` (`101 MB` image, `nntp-proxy 0.7.0`).
- **NNTP / RFC compliance (#200)**:
  - Enforced 512-octet wire and 497-octet argument caps, CRLF-only framing with no embedded CR/LF/NUL, and NNTP `SP`/`HTAB` separators instead of `is_ascii_whitespace`/`trim`.
  - Validated `CAPABILITIES [keyword]` (RFC 3977 §9.8) and included `218` (`XINDEX`) in response-body statuses.
  - Distinguished `381` from `480` when continuing `AUTHINFO PASS`; cleared cached username on `481`; rejected repeated `AUTHINFO USER` with `482`; validated `AUTHINFO` sequencing before rejecting undecodable usernames; replaced the single `pending_auth_publication` slot with a FIFO `VecDeque`.
  - Sent `MODE READER` before `AUTHINFO` during backend setup (RFC 4643 §2.2), stopped caching temporary `4xx` `COMPRESS DEFLATE` failures, replied `205` on unauthenticated stateful `QUIT`, and delayed the stateful greeting until backend checkout succeeds.
  - Accepted empty-header `220 ARTICLE`; rejected leading blank lines in `221 HEAD`, blank lines inside headers, whitespace-only folded continuations (RFC 5322 §2.2.3), bare trailing CR, and garbage before `<message-id>`; trimmed trailing blank lines when merging `221` + `222`.
  - Rejected invalid hex `crc32`/`pcrc32` and bare LF/CR in yEnc while still accepting a final `=yend` line whose trailing CRLF was stripped by response capture.
  - Recorded lazy `CAPABILITIES` probe cooldowns on write/flush/timeout/read errors and treated all session-fatal replies (`400`, `480..=483`, `502`) as errors so callers retire the connection.
  - Fixed `OVER MSGID` capability parsing and removed a Linux-only `splice_tests::test_pool` dependency from an unconditional unit test.
- **Routing, pooling, and timeouts**:
  - Rejected late pool slot releases for expired waiters (#195).
  - Fixed stalled pipeline sibling blocking (#190), unbounded pool slot waits (#191), nonretryable backend retries (#192), lost TLS handshake EOF retries (#193), stale retry availability (#194), eligible article fetch resumption (#189), and pipeline lookup timeouts (#188).
  - Failed over message-ID lookup refusals within tier across direct, article-window, and backend-pipeline paths; clamped status waits and retries to shared article deadlines; enforced minimum-progress upstream body-read timeouts.
  - Yielded contested batch leases and bounded article window polls (#198).
  - Stopped dispatching duplicate lower-tier `STAT` prefetches, removed `SO_LINGER` from accepted client sockets, and survived transient/`EMFILE` accept errors while exiting cleanly on permanent/fatal accept errors (`EBADF`, `EINVAL`, `ENOTSOCK`, `EOPNOTSUPP`/`ENOTSUP`, `InvalidInput`, `Unsupported`) across client, sharded, and dashboard listeners (#205).
  - Fixed stateful metrics double-counting, hybrid handoff gaps, and cache usage reporting (#187); protected active users during metrics pruning.
  - Fixed `DecompressStream::poll_write` byte reporting, uninspected TLS `rx_partial` reads, earliest overlapping/spanning multiline terminator selection, and router backpressure TOCTOU (#180).
  - Fixed stateful `QUIT` cooldown (#179) and `pin-project-lite` update (#181).
  - Drained client tasks and ran shutdown on fatal ingress errors; hardened sharded worker stack size and shutdown cleanup.
- **Byte accounting (#203)**:
  - Tracked exact backend-read and client-written byte progress across buffered, packed-window, direct TLS, and Linux `splice` passthrough paths, including partial writes, client flush failures, and status-line read failures.
  - Recorded packed-window completions after write and flush succeed (with saturating totals), excluded packed trailing bytes from `StreamingResponse::bytes_received`, and preserved original wire byte counts when borrowed-stateful rewriting shrinks status lines.
  - Separated stateful backend-read bytes from client-delivered bytes, flushed stateful byte deltas via drop guard on cancellation/error, recorded upstream `CAPABILITIES` probe exchanges and failed precheck/`STAT`/pipeline-worker attempts, charged unanswered sent window requests once, avoided double-counting `client_to_backend_bytes` on lookup-refusal retries, and recorded commands only after send succeeds.
- **Pool lifecycle, cooldowns, and error attribution (#204, #205)**:
  - Prevented client disconnects/write/flush errors, local `splice`-pipe errors, cancellation drops, trailing buffered bytes, and non-fatal NNTP status replies (including `430` in `NntpClient`) from shrinking healthy backend pools, applying replacement cooldowns, or charging backend error metrics and suppressions (#204).
  - Returned clean parked batch leases via `complete_success()`, retired dirty/incomplete leases and stateful sessions on the client side without cooling backends, kept `ConnectionError::IoError` classified as `SessionError::Backend` regardless of error kind, and retried stateful and hybrid handoff checkouts across eligible backends and tiers before replying `400 BACKEND_UNAVAILABLE` (#204).
  - Aborted abandoned foreground `STAT` probes and cancelled prewarm dial tasks (`JoinSet`), bounded concurrent connection-salvage tasks (`16`), stopped cooling backend addresses on setup cancellation or post-shrink rejection, evicted excess idle connections on checkout after pool shrinks to prevent deadlocks, restored cooldowns safely outside a Tokio runtime, and skipped stale-pool clearing when a backend has no idle connections (#205).
- **Timeouts, refusal classification, and stalls (#206, #207)**:
  - Capped retry `STAT` probe exchanges to the precheck query timeout (bounded by the lookup budget) instead of the 20s article-lookup budget, probed uncached hybrid extension capabilities concurrently with bounded checkout/probe timeouts, registered backpressure waits during tier-slot waits, and avoided blocking in `BatchLeaseReuse::PreferIdlePool` when a healthy held lease is available (#206); filtered already-expired entries (e.g., zero-TTL caches) to `None` in returning cache upserts.
  - Preserved typed `StatusLineTimeout` across direct TLS, spliced passthrough, `CAPABILITIES` probes, and stateful reads; walked full error chains (`anyhow` and nested `io::Error`) so precheck/`STAT` timeouts and `StatusLineTimeout`/`TimedOut`/`ConnectionRefused` skip same-backend retries instead of double-stalling; failed fast on `SetupTimeout`/`ServiceUnavailable`/`SetupRejected`; disarmed `AddrSetupGuard` once TCP+TLS succeed so protocol/auth/capacity refusals do not cool reachable IPs; emitted typed precheck malformed and session-fatal status errors; and stopped counting `PoolExhausted`/`PoolClosed` pipeline-worker checkouts as connection failures (#207).
- **Authoritative `430` preservation**:
  - Preserved authoritative `430` availability facts when retiring dirty `STAT` probe connections, on stopped/active pipeline-worker waiters (recording directly into `UnifiedCache`), across same-batch post-`430` TLS passthrough errors, and when merging late sibling `430` bits after a racing precheck fallback.
- **Framing, reuse, timeout, and soundness fixes (#209)**:
  - Fixed a non-Linux compile error by moving `StatusLineDeadline` to an unconditional import in `pipeline_worker.rs`, and flushed `AUTHINFO USER`/`PASS` writes via `send_to`.
  - Marked consumed TLS `close_notify`, incomplete ciphertext retained in `rustls`'s deframer buffer (`RecordTrackedTcp` / `TlsRecordScan`), and pending decoded compression output (`DecompressStream::has_pending_output`, ignoring pure flush padding) as non-reusable across connection-reuse and health-check paths.
  - Guarded pipeline reuse on dirty splice cursors, pending bytes, or buffered transport bytes; preserved the backend guard on status-deadline timeouts so outer-deadline expirations retire for the client without cooling the backend; handled client disconnects during local `430` writes with unanswered-request accounting.
  - Rejected unexpected `3xx` continuation statuses on direct, packed-window, and pipeline message-ID lookups before delivery without recording them as backend facts, retiring unconsumed exchanges via `fail_backend()` and passing `0` for command bytes on packed-window retries to avoid double-counting.
  - Wrapped packed-window retained appends and post-status Linux `splice` body reads in `BodyReadProgress` timeouts, and capped stateful upstream pipeline depth at `MAX_UPSTREAM_PIPELINE_DEPTH` while flushing queued backend writes before pausing client reads.
  - Added token and refusal-generation ownership to `CapacityLimitGate` and `SetupRefusalGate` so late unowned refusals cannot clear active canaries and stale canary successes cannot clear newer refusals.
  - Treated failed racing precheck joins as `QueryResult::Error` instead of declaring the tier exhausted, and updated `prop_command_grammar_and_framing_oracle` to validate trailing whitespace and argument length on the assembled command body.
  - Clamped `BufferStorage::read_from` to spare capacity (preserving page alignment) and switched it to `AsyncReadExt::read_buf` on `(&mut self.bytes).limit(read_len)`; changed `SplicePipePair` pipe reads to accept `B: BufMut` and advance next to `rustix::io::read`'s initialized prefix slice (removing all `unsafe` from `src/pool/buffer.rs`); asserted `ReadBuf` backing-slice address and bounds in `poll_read_capped`.

### Security

- Redacted usernames and passwords in `Debug` output, backend setup logs, TOML parse errors, and client auth/disconnect logs (#186).
- Kept raw backend setup refusal reply text redacted out of logs and errors (#207).

### Upgrade notes

- Update dependent library callers for the breaking API changes in `BackendStore`, `UserMetrics`, `MetricsStore`, `Server` (three new pipelining fields), and `DashboardState`.
- Disk cache upgrades automatically to `V10` (`V6`–`V9` remain readable); rolling back to `v0.6.0` will reject `V10` entries.
- Backend pipelining is now enabled by default (`backend_pipelining = true`, `pipeline_queue_depth = 1000` per connection of the shared backend queue, `pipeline_batch_size = 4` concurrent in-flight commands per connection). Set `backend_pipelining = false` per server to opt out.
- Check configs for duplicate backend names, duplicate credential-overlay entries, invalid numeric/boolean environment values, or pool sizes above `65,536`, which are now rejected at startup.
- Remove `--features tokio-console` from any custom builds.
- Expect `403` (previously `503`) for backend errors, `502` for `STARTTLS` and disabled `AUTHINFO`, local `201`/`502` for `MODE READER`, `500` for `MODE STREAM`/`IHAVE`/`CHECK`/`TAKETHIS`, and preserved whitespace (including Unicode spaces) in `AUTHINFO` usernames and passwords.
- Setting `connection_keepalive = 0` disables periodic backend health checks without triggering a low-keepalive warning.
- On macOS, `threads = 0` now selects the P-core count (`hw.perflevel0.physicalcpu`) instead of all logical CPUs, and `socket_recv_buffer_size` / `socket_send_buffer_size` default to `1 MiB` instead of `16 MiB`. Set them explicitly to override.
- Minimum supported Rust version remains `1.95` (verified with `cargo-msrv 0.19.6`).

### Docs

- Documented in `docs/operator/tcp-tuning.md` why `SO_LINGER` is intentionally left unset on accepted client sockets (`TCP_USER_TIMEOUT` handles dead peers asynchronously without blocking Tokio workers on `close()`).

## [0.6.0] - 2026-11-05

### Added

- Optional per-backend `stat_missing` probes for backends that answer with an authoritative `430`. A probe can skip a known miss, and it can record availability from a fallback tier while the primary request continues.
- Queue-pressure routing controls under `[routing.queue.backpressure]`.
- Provider slots for availability tracking. Entries with the same canonical hostname share recorded article misses across transport, account, and resolved address.
- An availability index with a fixed capacity and exact message-ID checks. A fingerprint collision cannot mark a different article missing. Rotation and replacement can drop an old miss, and that article can be tried again.
- `FramedArticle`, `ValidatedArticle`, and `ArticleView`. Framing stays separate from validation, and a validated article can be read again without a copy.
- Gungraun benchmarks, with reproducible fixtures for framing, the cache, retained buffers, and end-to-end runs.

### Changed

- Multiline framing uses safe Rust autovectorized scans on AArch64 and on x86-64 builds that target AVX2 or AVX-512BW. A generic x86 build keeps the cached `memchr` finder and runtime CPU dispatch.
- The multiline framer owns response continuation, packed-response suffixes, and completion. Ordinary `ARTICLE`, `BODY`, and `HEAD` forwarding borrows pooled bytes directly.
- A backend connection is reusable only after its response is fully consumed and no bytes are still pending. Cancellation and an incomplete exchange retire the connection.
- The backend pool accepts a connection only after greeting, authentication, `MODE READER`, and compression negotiation have finished.
- A retained-buffer read takes an append permission and returns a result bound to that buffer. The same storage can be reused across compaction and later reads, with fewer copies.
- Requests for the same backend can share an article window and pooled suffix bytes. A bounded stateful upstream window shortens eligible pipelines by cutting round trips and copying.
- A cached response section keeps its wire boundaries, including the final content CRLF and an empty multiline section.
- A request carries the shape of the response it expects, so a status such as `211` is read according to the command that produced it.
- `Headers::as_bytes()` remains the received wire bytes. `Headers::unfolded_bytes()` unfolds RFC 5322 continuations when they are read.
- Command classification produces a plan that keeps its payload through pipeline execution and hybrid handoff. An accepted command is not classified again.
- One reducer updates client authentication state, and the authenticated identity can be set only once. Password diagnostics are redacted. Password parsing and serialization are the same.
- `[proxy].response_write_metrics_secs` controls response-write metrics. They are off by default. Session, dashboard, and routing counters use typed metric values.
- Development and CI run through `devenv`. Crate visibility is narrower. Obsolete compatibility code and the unused large-transfer paths are gone.
- Runtime and development dependencies are current: `foyer` 0.22.6, `nutype` 0.8, Tokio 1.54.1, Hickory 0.26.3, `toml` 1.2, `uuid` 1.29, `bytes` 1.12, `smallvec` 1.16, `webpki-roots` 1.0.11, `bytesize` 2.7, and `sysinfo` 0.40.1.
- Gungraun and its Nix-packaged runner are 0.20. The old benchmark advisory exception is removed.

### Fixed

- Stateful forwarding survives cancellation. A client becoming ready does not cancel a backend write that has already started, and that connection is not treated as reusable.
- An explicit stateful session starts in stateful mode. In hybrid mode the session waits until the stateful handoff succeeds.
- Client `AUTHINFO` state changes only after its protocol response is written. A failed client write leaves that state as it was.
- The classified plan for a trailing pipelined command survives direct execution and stateful handoff.
- DNS lookups follow record TTLs. An IPv6-unreachable failure does not clear a usable IPv4 address.
- Availability facts follow the backend host and the exact message ID. A changed backend layout does not reuse another backend's miss.
- A cached body is not a complete article. A later article can replace it, and an availability probe still runs when the cache holds only a body.
- A cache update that keeps the stored payload leaves that entry's lifetime unchanged.
- A status-only update keeps a cached HEAD instead of replacing it with an availability marker.
- A HEAD and a BODY for the same message ID become one article.
- Message IDs must match RFC 3977. A backend whose username or password is incomplete is rejected.
- A framed ARTICLE or HEAD header that contains a NUL byte is rejected.
- Connection setup fails when it passes its deadline. The pool slot is released, and routing tries the next backend. A closed pool is reported as closed. Waiting for a free pool slot is reported as an empty pool.
- The hybrid cache counts the key and the cached record toward its memory budget.
- Active-session and dashboard counters agree. The TUI allocates less while rendering, and a prewarmed idle backend pool is cleared after its configured timeout.

### Security

- `rustls` is 0.23.46, `rustls-webpki` is 0.103.16, and `webpki-roots` is 1.0.11. That covers the certificate-validation advisories and refreshes the bundled CA roots.

### Upgrade notes

- Queue-pressure routing is on by default. The soft waiter threshold is 25%, the hard threshold is 50%, and the retry delay is 1 ms when every eligible backend in a tier is hard-saturated. These values are under `[routing.queue.backpressure]`.
- An availability fact is keyed by the configured hostname after ASCII case-folding and removal of one trailing DNS dot. That hostname shares one provider slot across ports, addresses, accounts, TLS settings, compression, tiers, and display names. DNS resolution and account names do not change provider identity.
- An availability-index snapshot from before hostnames and exact message IDs were recorded is ignored, and the proxy rebuilds the index. A hybrid-cache registry keeps its canonical-host slot assignments. Existing payload entries stay readable, and older payload-section boundaries are normalized while decoding.
- `NntpClient` article fetches return `FramedArticle` instead of a raw `PooledBuffer`. Validate that value for typed article access. Article validation and optional yEnc validation are separate.
- Other breaking Rust API changes: the low-level `compression` and `network` modules and `constants::duration_polyfill` are private or removed; `RequestContext` no longer implements `Clone`, which dropped payloads; `ModeState` construction and transition APIs changed; connection checkout and finalization use idle, active, complete, and reusable states.
- `Password` no longer implements `Display` or `Deref<str>`, and its `Debug` output is redacted. `AsRef<str>` remains where the cleartext is required.
- The `zlib-ng` Cargo feature is removed. RFC 8054 DEFLATE uses the `zlib-rs` backend.
- The minimum supported Rust version is 1.95. The pinned toolchain is 1.99.1.

### Docs

- Operator, development, configuration, and release-benchmark documentation covers the routing, cache, framing, and development-workflow changes.

## [0.5.2] - 2026-06-11

### Added

- Added per-backend `stat_missing` retry probing, so backends that correctly answer `STAT` with `430` can help retry missing articles faster.
- Runtime CPU pinning support is now available for multi-threaded workloads via a new `CpuPinning` runtime mode, using worker-thread startup hooks so pinned threads are the ones running proxy work.
- Linux CPU pinning now uses [`rustix`](https://docs.rs/rustix)-based affinity handling, so we can remove the direct `nix` pinning dependency path.
- Added TUI session/user-count lifecycle fixes so active sessions stay tied to the session-owned gauge instead of drifting or disappearing.

### Changed

- Wired response write metrics to runtime config and reduced response-metrics logging noise.
- Added queue backpressure routing configuration in `config.full.toml` and documented `[routing.queue.backpressure]` in operator configuration docs.
- Finalized v0.5.2 release metadata and config coverage, including response-write and client-writer lock contention interval settings.
- Removed legacy CLI compatibility aliases and aliases that are now obsolete after the cleanup pass: `--no-tui`, `--backend-strategy`, `--cache-capacity`, `--cache-ttl`, `--ttl-secs`, `--cache-articles`, `--store-articles`, and legacy `NNTP_PROXY_CACHE_*` env fallbacks.
- Removed the dead ordered large-transfer pipeline path and associated retry gate/feature code now that it is permanently disabled.
- Replaced visibility and internal API cleanup work from the Rust 1.88/private-first pass, including module privacy tightening and simplification of small conditional branches.
- Replaced `ResponseTransferError::into_anyhow` and `duration_polyfill` with idiomatic Rust 1.88-safe error and duration handling at call sites.
- Adopted private-first encapsulation by tightening crate module visibility where public re-exports already provide the intended external surface.
- Pushed the session-count model through typed metrics snapshots, dashboard conversions, and TUI rendering so count mixups become compile-time errors instead of runtime bugs.

### Fixed

- Backend DNS resolution now uses hickory’s TTL-aware caching behavior, with refreshed lookup handling that avoids unnecessary IPv4 cache clears on IPv6-unreachable failures.
- Tightened `unsafe` boundaries in the pooled-buffer and Windows file-replacement paths, and moved the old `review_claims` coverage into the RFC4643 auth/bypass and buffer test modules.
- Hardened retry-path routing and guard handling around pending counts, capacity-weighted initial article probing, and idle-pool preference.
- Fixed a user-active connection-count regression that could diverge from true active-session totals; the dashboard now consistently reports active sessions from typed user-metric counters.
- Migrated user/session metric collection to typed newtypes (including `ZERO` constructors) and arithmetic helpers so typed counters are incremented at source and cannot be accidentally mixed.
- Fixed metric and stats storage consistency by updating update paths to use typed metrics throughout collection, reducing drift in user gauges and totals.
- Reduced TUI render allocations by writing directly into the buffer, borrowing chart-label names, and using stack-backed formatting where possible.

### Docs

- Documented the `stat_missing` backend option and routing behavior in operator docs.
- Updated `docker-compose.yml`/`Dockerfile` examples and Nix module documentation to cover `stat_missing` deployment usage.
- Added release metadata/docs updates for v0.5.2 configuration fields such as response write and client-writer lock contention metric intervals.
- Added documentation for cleanup and migration context from the maintenance PR stack around private-first cleanup, deprecated options removal, and runtime pinning behavior.

## [0.5.1] - 2026-06-05

### Fixed

- Fixed `ARTICLE`/`BODY`/`HEAD` retry routing so a backend that returned `430` for an article is not retried for that article.
- Preserved tier semantics for article retries: higher tiers are only eligible after every eligible backend in the current tier has returned an authoritative article-missing response.
- Reworked article availability tracking to store only authoritative negative facts, keeping cache mutation and precheck behavior aligned with NNTP `430` semantics.
- Restored current routing mode help and startup reporting for `hybrid`, `per-command`, and `stateful` modes.

### Changed

- Added bounded backend-count handling for availability bitmaps and cleaned up availability-related metrics/tests around the supported backend limit.
- Cleaned up default runtime packaging by selecting `nntp-proxy` as the default Cargo run target and removing redundant Docker routing-mode overrides.

### Docs

- Reorganized operator documentation into focused getting-started, configuration, caching, operations, routing, and TCP tuning guides.
- Reworked example configs: `config.example.toml` is now the typical setup, `config.full.toml` is the full reference, and `config.cache.toml` replaces the old cache-focused example.

## [0.5.0] - 2026-05-26

### Added

- **Websocket-attached TUI for headless mode** ([#67](https://github.com/mjc/nntp-proxy/pull/67))
  - Added a headless dashboard publisher via `--tui-listen IP:PORT` and a read-only attached TUI client via `--tui-attach IP:PORT`.
  - Attached dashboards reconnect automatically, keep the last good snapshot on disconnect, and show proxy CPU/memory alongside local TUI CPU/memory.
  - Dashboard publish/attach mode is intended for localhost-only use and should not be exposed directly to a network. It uses a redacted dashboard payload instead of exposing full backend configuration.

- **RFC 8054 backend wire compression** ([#53](https://github.com/mjc/nntp-proxy/pull/53))
  - Added `COMPRESS DEFLATE` negotiation for proxy-to-backend links with configurable compression mode and level.
  - Backend responses can now be transparently compressed without changing client-side NNTP behavior.

- **TCP command pipelining** ([#55](https://github.com/mjc/nntp-proxy/pull/55))
  - Added backend pipeline workers and batched `ARTICLE`/`BODY`/`STAT`/`HEAD` execution to reduce round trips for sequential article fetches.
  - Added queued pipeline routing and leftover-response handling for pipelined backend connections.

- **Persistent proxy/TUI metrics** ([#57](https://github.com/mjc/nntp-proxy/pull/57))
  - Added versioned JSON metrics persistence and restore via `[proxy].stats_file` so cumulative dashboard stats survive restarts.

- **Typed request pipeline and availability-only cache index** ([#60](https://github.com/mjc/nntp-proxy/pull/60))
  - Added `RequestContext`-based request handling so validated request metadata can flow through routing, batching, cache lookup, and metrics without rebuilding ad-hoc command buffers.
  - Added a compact persisted availability-only index so exact 430 knowledge can be retained without storing article bodies.

- **NixOS flake module and package derivation**
  - Added `nixosModules.default` / `nixosModules.nntp-proxy` for declarative `services.nntp-proxy` deployments.
  - The module can render config from `services.nntp-proxy.settings`, use an existing `configFile`, open the listener firewall port, manage writable stats/cache paths, and pass a runtime `credentialsFile` overlay for secrets.
  - Added a shared Nix package derivation and TUI attach wrapper so flake packages and the NixOS module use the same packaged runtime.

### Changed

- **Breaking: article-body caching now defaults off**
  - `[cache].store_article_bodies` now defaults to `false`; backend availability is still tracked in the availability index.
  - Existing deployments with a `[cache]` section that omitted `store_article_bodies` will switch from full article-body caching to availability-only tracking after upgrade.
  - Operators who rely on memory or disk article-body cache hits should set `store_article_bodies = true` explicitly. `[cache.disk]` only stores article bodies when body caching is enabled.

- **Near-complete internal rewrite since 0.4.0**
  - Rebuilt the proxy internals around typed request contexts, request-scoped response metadata, explicit cache metadata, backend pipeline queues, framer-owned multiline response handling, pooled-buffer forwarding, persisted metrics, persisted availability state, and config migration helpers.
  - The public goal is still the same NNTP proxy, but the routing, caching, response forwarding, connection lifecycle, persistence, dashboard/runtime, and operator-facing configuration paths are substantially new compared to 0.4.0.

- **Configuration and CLI naming refresh**
  - Reorganized config around `[routing]`, `[memory]`, `[cache]`, and `[health_check]` with clearer canonical names such as `article_cache_capacity`, `article_cache_ttl_secs`, and `store_article_bodies`.
  - Config loading now migrates older layouts in place and CLI parsing keeps legacy flag aliases for compatibility.

- **Runtime binary presentation**
  - Current docs and release packaging describe a single `nntp-proxy` executable with selectable dashboard/headless UI behavior.
  - Historical entries below still mention older separate binaries where that reflected the release at the time.

- **Disk cache compression configuration** ([#56](https://github.com/mjc/nntp-proxy/pull/56))
  - Disk cache compression is now a selectable codec (`lz4`, `zstd`, or `none`) instead of a boolean toggle.

- **Typed cache and routing internals** ([#60](https://github.com/mjc/nntp-proxy/pull/60))
  - Reworked cache lookup, cache upsert, pipeline completion, backend response accounting, and metrics recording around typed request and cache metadata.
  - Reworked cache response generation and ingestion to use borrowed bytes and typed cache parts, reducing copying on cache hits.

- **Response forwarding and framing ownership** ([#69](https://github.com/mjc/nntp-proxy/pull/69), [#71](https://github.com/mjc/nntp-proxy/pull/71))
  - Reworked ARTICLE/BODY/HEAD forwarding around range-backed response views, framer-owned multiline response emission, and borrowed direct response writes.
  - Centralized multiline response boundary handling in `MultilineFramer` so callers no longer need to reason about terminator offsets or suffix bytes.
  - Reworked pooled response buffers and scratch buffers so large pass-through responses can stay on the borrowed-buffer path instead of being flattened into owned response objects.

### Fixed

- **Oversized article cache-retention handling**
  - Full article/body/head cache retention now stops owning payload data once a response exceeds the cache section size limit, streams the response through to the client, and skips cache insertion for that response.
  - Disk-cache section encoding now rejects sections above the same limit during writes as well as reads.

- **Article retry fallback behavior** ([#67](https://github.com/mjc/nntp-proxy/pull/67))
  - `ARTICLE`/`BODY` requests that are already known missing across eligible backends now return `430` instead of disconnecting the client.
  - This also fixes the pipelined batch path so cached-missing article requests fail with protocol responses instead of dropping the session.

- **Dashboard startup and connection handling** ([#67](https://github.com/mjc/nntp-proxy/pull/67))
  - Dashboard listener bind failures now fail startup clearly instead of leaving the proxy running without the requested dashboard endpoint.
  - Remote dashboard publishing and attach handling were hardened around shutdown, reconnects, and listener/test race conditions.

- **Backend connection state and multiline response framing** ([#58](https://github.com/mjc/nntp-proxy/pull/58), [#59](https://github.com/mjc/nntp-proxy/pull/59))
  - Fixed pooled-connection read-ahead handling so bytes past `\r\n.\r\n` are preserved for the next response instead of desynchronizing reused backend connections.
  - Direct per-command multiline responses are now fully buffered and terminator-validated before being forwarded, preventing partial-response corruption.

- **RFC 3977 / RFC 4643 protocol compliance**
  - Fixed greeting and authentication behavior to return RFC-correct `201`, `482`, `502`, and `501` responses where appropriate.
  - Added `MODE READER` negotiation support and return `503` for unsupported commands that must be rejected explicitly.

- **Retry and recovery behavior** ([#52](https://github.com/mjc/nntp-proxy/pull/52), [#57](https://github.com/mjc/nntp-proxy/pull/57))
  - Added jittered retry backoff for stale pooled connections to avoid synchronized retry storms after backend disruption.
  - Improved connection draining, health checks, and graceful-shutdown timeouts so broken or half-read connections are less likely to be reused.

- **Typed request/cache correctness** ([#60](https://github.com/mjc/nntp-proxy/pull/60))
  - Fixed availability-only 430 retention so missing-article knowledge can be reused without a cached payload.
  - Tightened message-ID routing to require a single exact validated token and restored multiline fallback for unknown extension commands.
  - Routed full-buffer multiline terminator detection through `MultilineFramer` and guarded availability bit generation with `BackendId::availability_bit()`.

- **Large-transfer forwarding, retry cleanup, and remote TUI history** ([#68](https://github.com/mjc/nntp-proxy/pull/68), [#71](https://github.com/mjc/nntp-proxy/pull/71))
  - Restored shared large-transfer pipelining and stabilized pipelined response forwarding.
  - Fixed ordered retry cleanup accounting and tightened connection retirement/state tracking around backend lifecycle transitions.
  - Fixed remote TUI startup and graph history so attached clients accumulate their own history instead of depending on server-side graph state.

### Performance

- Large cache-miss forwarding borrows pooled buffers to avoid retaining a full response during pass-through. See [development guide](docs/development.md) for the measurement workflow. Historical results may differ from current performance.
- Per-command direct forwarding and cache-hit serving are now built around borrowed buffers and vectored writes, so the steady-state hot path is intended to be allocation-free after buffer-pool warmup when configured pools have capacity. Stateful mode, payload retention/cache ingest, connection setup, logging, metrics snapshots, pool exhaustion, and oversized-retention fallbacks can still allocate.
- Sequential article fetches benefit from backend command pipelining, response batching, fewer request re-parses, and reduced connection churn.

### Testing

- Expanded regression coverage for pipelining, leftover-response handling, terminator detection, config migration, typed request parsing, availability-only caching, and RFC 3977 / RFC 4643 compliance.

### Docs

- Rewrote `README.md` and refreshed example configs to match the current routing, cache, memory, and health-check layout, including canonical config names and availability-only cache behavior.
- Added updated performance notes documenting the cache hot path and current benchmark methodology.

## [0.4.0] - 2026-01-27

### Added

- **Backend Server Tiering** ([#48](https://github.com/mjc/nntp-proxy/pull/48))
  - Servers can be assigned tier levels (0=primary, higher=backup/archive)
  - Tier-aware selection ensures lower-tier backends are prioritized for article requests
  - Configuration via file-based `tier = N` or environment `NNTP_SERVER_N_TIER=N`
  - Backwards compatible: servers without tier assignment default to tier 0

- **Tier-Aware Cache TTL** ([#48](https://github.com/mjc/nntp-proxy/pull/48))
  - Exponential TTL scaling: `effective_ttl = base_ttl * 2^tier`
  - Higher-tier backends (backups/archives) get exponentially longer cache retention
  - Dramatically reduces expensive queries to slow backup servers
  - Examples with 1-hour base TTL:
    - Tier 0 (primary): 1 hour
    - Tier 5 (backup): 32 hours (~1.3 days)
    - Tier 10 (archive): 1024 hours (~42.7 days)
    - Tier 15: ~1365 days (~3.7 years)

- **Hybrid Disk Cache** ([#47](https://github.com/mjc/nntp-proxy/pull/47))
  - New two-tier cache: memory + disk backing using foyer
  - Memory tier for hot articles, disk tier for larger capacity
  - Automatic LRU promotion for frequently accessed disk entries
  - LZ4 compression reduces disk usage by ~60%
  - Configuration via `[cache.disk]` section with path and capacity

- **Adaptive Precheck for STAT/HEAD** ([#46](https://github.com/mjc/nntp-proxy/pull/46))
  - Concurrent backend queries for STAT/HEAD commands
  - Returns first successful response immediately
  - Background task updates full backend availability
  - Reduces latency for article metadata lookups

### Changed

- **⚠️ Breaking: Default Backend Selection Strategy** ([#47](https://github.com/mjc/nntp-proxy/pull/47))
  - Default changed from `WeightedRoundRobin` to `LeastLoaded`
  - Existing deployments relying on previous default should explicitly set `backend_selection = "WeightedRoundRobin"` in config

- **Metrics Always Enabled** ([#47](https://github.com/mjc/nntp-proxy/pull/47)) - Metrics collection is no longer optional for better observability

- **⚠️ Breaking: Disk Cache Format** ([#48](https://github.com/mjc/nntp-proxy/pull/48)) - Existing disk cache will be discarded on upgrade due to format changes for tier-aware TTL

- **Release Binary Optimization** - Enabled aggressive binary size optimizations (strip, LTO, single codegen-unit) reducing release artifacts by ~90% (4.5-4.9M vs 41-43M). Release builds now take ~10x longer due to full LTO, but significantly faster downloads and lower disk usage for deployments.

### Fixed

- **Windows Cross-Compilation with TUI** - Fixed build failures when cross-compiling for Windows from non-Windows hosts. The TUI binary's dependencies (ratatui, crossterm, sysinfo) pull windows-sys 0.61+ which requires Windows library stubs during cross-compilation. Now properly links against mingw-w64 libraries from nixpkgs in the flake-based build environment.
- **Stale Connection Handling** ([#46](https://github.com/mjc/nntp-proxy/pull/46)) - Fixed "overnight 430" bug where pooled connections become stale after idle periods, causing false article-not-found errors
- **Critical Pending Count Leak** - Fixed pending request count not being properly decremented in precheck path
- **Precheck Performance** - Fixed precheck stalling at 53k cache entries by using atomic moka APIs
- **Disk Cache Errors** - Improved error messages and handling for disk full scenarios

## [0.3.0] - 2025-11-21

### Added

- **Terminal User Interface (TUI)** ([#38](https://github.com/mjc/nntp-proxy/pull/38), [#40](https://github.com/mjc/nntp-proxy/pull/40))
  - New `nntp-proxy-tui` binary with real-time monitoring dashboard
  - Live metrics: connections, throughput, backend health, user activity
  - System resource monitoring: CPU usage, memory usage, peak tracking
  - Interactive log viewer with fullscreen mode ('L' hotkey)
  - Per-user statistics tracking with article counts
  - Per-backend statistics with load balancing visualization
  - Connection statistics and pool utilization graphs
  - Built with ratatui for responsive terminal UI

- **Comprehensive Metrics System**
  - Lock-free metrics collection using DashMap for zero-allocation recording
  - Modular metrics architecture: `MetricsCollector`, `MetricsSnapshot`
  - Backend statistics: bytes transferred, command counts, error tracking
  - User statistics: active users, commands per user, article tracking
  - Connection statistics: pool utilization, connection lifecycle tracking
  - Directional byte tracking: separate client-to-backend and backend-to-client metrics
  - Snapshot-based metrics export for TUI consumption (zero-copy)

- **Property-Based Testing** ([#40](https://github.com/mjc/nntp-proxy/pull/40))
  - Comprehensive proptest integration for all newtype wrappers
  - Reusable test macros: `test_nonzero_newtype_full!`, `test_validated_string!`
  - 10,000+ generated test cases covering edge cases (0, MAX, overflow)
  - Code reduction: 26% fewer test lines (571 lines) with 100x more coverage
  - Integration property tests for routing modes and session handling

- **Massive Test Coverage Improvements**
  - Overall coverage: 74% → 85%+ across codebase
  - 500+ new tests added across 30+ modules
  - Module-specific improvements:
    - `pool/buffer.rs`: 0% → 100% (+21 tests)
    - `session/mod.rs`: 62.5% → 100% (+15 tests)
    - `cache/article.rs`: 69% → 98.7% (+12 tests)
    - `config/types.rs`: 31% → 99.8% (+35 tests)
    - `types/protocol.rs`: 52% → 91% (+18 tests)
    - `pool/deadpool_connection.rs`: 54.5% → 78.7% (+24 tests)
  - New test suites: routing modes, session handling, metrics, cache helpers

- **API Improvements**
  - Shared CLI args module (`args.rs`) with `CommonArgs` and `CacheArgs`
  - `PooledBuffer::as_mut_slice()` for better API discoverability
  - `BufferPool::acquire()` replacing `get_buffer()` for clearer semantics
  - Type-safe directional byte tracking (`BytesSentToBackend`, `BytesReceivedFromBackend`)
  - Anonymous user constant centralization (`ANONYMOUS_USER`)

### Changed

- **Routing Mode Rename** - `RoutingMode::Standard` → `RoutingMode::Stateful` for clarity
- **API Renames for Clarity**
  - `CommandHandler::handle_command()` → `classify()`
  - `NntpCommand::classify()` → `parse()`
  - `ResponseCode` → `Response` (matches RFC 3977 terminology)
  - `DeadpoolConnectionProviderBuilder` → `Builder`
  - Removed `get_` prefixes, `_sync` suffixes from method names
  - Removed redundant `Config` suffix from config types

- **Code Quality & Refactoring**
  - Integrated caching directly into `ClientSession` - eliminated `CachingSession` duplication
  - Consolidated per-command routing handlers and shutdown signal handling
  - Extracted testable pure functions from session handlers
  - Functional style refactoring in cache logic
  - AuthResult changed from struct to enum for better type safety
  - Removed conditionals from match guards - pure pattern matching
  - Eliminated duplicate command parsing in cache path
  - Removed verbose debug logging to reduce code bloat (~200 lines)

- **Configuration Enhancements**
  - Added proxy config section with threading model configuration
  - Environment variable support for all configuration options
  - Extended timeout configuration options
  - Enhanced validation with better error messages

### Fixed

- **Test Infrastructure**
  - Fixed flaky tests and dead code warnings
  - Added missing `#[tokio::test]` attribute to async tests
  - Improved test isolation with random port allocation

### Performance

- **Lock-Free Metrics** - Zero-allocation metrics recording using atomic operations and DashMap
- **TUI Optimizations** - Eliminated snapshot cloning, optimized data conversions
- **Buffer Tuning** - Optimized for real-world article sizes (724KB average)

### Technical Details

- **Test Infrastructure**: Reusable test macros, property-based testing, MockNntpServer builder
- **Metrics Architecture**: Modular design with snapshot isolation, lock-free recording
- **TUI Stack**: ratatui + crossterm, system stats via sysinfo crate
- **Code Reduction**: 571 lines of test code eliminated while increasing coverage 100x
- **New Files**: 25+ new modules (metrics, TUI, test infrastructure)
- **Total Changes**: 24,591 insertions, 3,038 deletions across 112 files

## [0.2.3] - 2025-11-12

### Added

- **Domain Types Refactoring** ([#35](https://github.com/mjc/nntp-proxy/pull/35))
  - Comprehensive newtype pattern implementation across codebase
  - Type-safe newtypes for all domain values:
    - `Username`, `Password` - Validated authentication credentials
    - `StatusCode` - NNTP response status codes
    - `TransferMetrics` - Replaces (u64, u64) tuples
    - `AuthResult`, `QuitStatus` - Return value newtypes
    - `Timeout` newtypes for type-safe duration handling
    - Connection pool metrics: `AvailableConnections`, `CreatedConnections`, `InUseConnections`
  - Comprehensive config validation tests (25 new tests)
  - `MockNntpServer` builder pattern to eliminate test duplication
  - Test factory functions reducing boilerplate by ~800 lines
  - GitHub Actions CI workflow with cargo-nextest (7x faster)
  - **Fixes**: [#31](https://github.com/mjc/nntp-proxy/issues/31) - Config field naming inconsistencies
  - **Fixes**: [#33](https://github.com/mjc/nntp-proxy/issues/33) - Client auth appearing to be required

- **Docker Support** ([#36](https://github.com/mjc/nntp-proxy/pull/36))
  - Multi-stage Docker build with Rust nightly (for let-chains feature)
  - Environment variable configuration for containerized deployments
  - Backend server configuration via indexed env vars: `NNTP_SERVER_N_*`
  - Full TLS configuration support via environment variables
  - Health check configuration: max per cycle, pool timeout
  - Connection keepalive duration configuration
  - Docker Compose examples with .env.example pattern
  - Secure credential management (no hardcoded defaults)
  - **Fixes**: [#32](https://github.com/mjc/nntp-proxy/pull/32) - Docker build issues

### Fixed

- **Critical: Greeting Flush Bug** ([#37](https://github.com/mjc/nntp-proxy/pull/37))
  - Fixed connection resets for NNTP clients that send commands immediately after connecting
  - Root cause: greetings buffered in TCP send buffer without flush
  - Added `flush()` immediately after all greeting writes
  - Affects per-command and hybrid routing modes
  
- **223 Response Code Handling**
  - Backends commonly return 223 for missing articles (even on message-ID requests)
  - Changed log level from WARN to DEBUG for 223 responses
  - Added integration test demonstrating real-world backend behavior

- **Docker Build Issues**
  - Fixed empty NNTP_PROXY_THREADS env var causing parse errors
  - Fixed Duration type conversions from u64 environment variables
  - Fixed health check variable expansion in docker-compose
  - Improved error messages with specific variable names

- **Security Improvements**
  - Removed insecure credential defaults from docker-compose
  - Fail-fast behavior when required credentials missing

### Changed

- **Domain Types Code Quality** ([#35](https://github.com/mjc/nntp-proxy/pull/35))
  - Comprehensive newtype pattern across codebase for type safety
  - Consolidated config/pool/protocol types with macros
  - Code reduction: ~1,840 lines while improving type safety
  - Refactored integration tests: -800 lines of boilerplate
  - Improved Rust idioms: const fn, #[must_use], #[inline]
  - Extracted common auth and QUIT handling

- **Documentation**
  - Clarified greeting flow in code comments
  - Updated function documentation for greeting handling

### Technical Details

- **Greeting Flow**: Backend greetings consumed when connections created in pool; proxy sends own greeting with immediate flush to client
- **Type Safety**: All domain values now use validated newtypes (Username, Password, StatusCode, TransferMetrics, etc.)
- **Testing**: Added MockNntpServer builder, cargo-nextest CI, 25 config validation tests, random ports for parallel execution

## [0.2.2] - 2025-11-07

### Added

- **Client Authentication System** ([#29](https://github.com/mjc/nntp-proxy/pull/29))
  - Config-file based client authentication support
  - Credential validation against configured users
  - Authentication caching for improved performance
  - RFC-compliant NNTP response codes (480, 481, 482)
  - Comprehensive authentication security tests (bypass prevention, integration, security)
  - **Closes**: [#28](https://github.com/mjc/nntp-proxy/issues/28) - Basic user auth/permissions
  
### Changed

- **Performance Optimizations**
  - Introduced `PooledBuffer` type to eliminate repeated 64KB Vec allocations
  - Optimized authentication hot path to restore 80MB/s throughput
  - Eliminated Vec allocations in streaming functions
  - Reduced buffer allocation overhead with smarter initialization tracking
  
- **Code Quality**
  - Made `AuthHandler` more idiomatic Rust
  - Extracted `route_command_with_error_handling` helper to reduce duplication
  - Simplified `PooledBuffer` API to prevent undefined behavior
  - Removed unused macro parameters from `validated_string!`

### Fixed

- **Response Parsing**
  - Fixed bug in `has_spanning_terminator` with comprehensive test coverage
  - Proper tracking of initialized bytes in `PooledBuffer` to prevent reading uninitialized memory

### Improved

- **Test Coverage**
  - Added comprehensive authentication tests (bypass prevention, integration, security scenarios)
  - Added tests for RFC-compliant response codes
  - Added tests proving authentication design correctness
  - Overall test suite expanded significantly for authentication features

## [0.2.1] - 2025-10-27

### Fixed

- **Error handling and logging improvements** ([#24](https://github.com/mjc/nntp-proxy/pull/24))
  - Fixed spurious "broken pipe" error logs that masked real issues like authentication failures
  - Client disconnects after successful data transfer now correctly log at DEBUG level instead of ERROR/WARN
  - Authentication failures now prominently visible in logs with full context (backend name, host, port, username, server response)

### Changed

- **Code quality and maintainability**
  - Refactored per-command routing handler to eliminate nested helper functions
  - Reduced `per_command.rs` from 620 to 550 lines (-11%)
  - Flattened main command loop from 4-5 nesting levels to 2 maximum
  - Simplified error handling with inline logic instead of jumping between functions
  - Added `ErrorClassifier` utility for consistent error classification across codebase
  - Enhanced `ConnectionError` with classification methods (`is_client_disconnect()`, `is_authentication_error()`, `is_network_error()`)

- **Streaming improvements**
  - Refactored `handle_client_write_error()` to distinguish complete vs incomplete chunk disconnects
  - Complete chunk disconnects now log at DEBUG (normal behavior)
  - Incomplete chunk disconnects log at WARN (unusual but handled)

### Added

- **Test coverage**
  - Added 8 tests for ConnectionError classification
  - Added 7 tests for ErrorClassifier functionality
  - Added 3 tests for streaming error scenarios
  - Added 10 tests for message ID extraction
  - All 378 tests passing with 74.08% overall coverage

## [0.2.0] - 2025-10-09

### Added

- **SSL/TLS Support**
  - Full SSL/TLS implementation for secure connections
  - Configurable certificate validation
  - Stream abstraction layer to support both plain and TLS connections
  
- **Enhanced TCP Tuning**
  - Cross-platform TCP optimization with platform-specific features
  - Configurable socket buffer sizes
  - TCP_NODELAY support for reduced latency
  - Platform-specific optimizations (TCP_QUICKACK on Linux, TCP_NOPUSH on BSD/macOS)
  
- **Caching Proxy**
  - Article caching support to reduce backend bandwidth
  - Configurable cache capacity
  - LRU eviction policy
  - Bandwidth optimization for frequently accessed articles
  
- **Health Checking System**
  - Fast TCP-level health checks instead of expensive DATE commands
  - Configurable health check intervals and failure thresholds
  - Automatic backend recovery tracking
  - Health metrics for monitoring

- **Builder Patterns**
  - `ServerConfigBuilder` for cleaner test code
  - `ClientSessionBuilder` for flexible session creation
  - `DeadpoolConnectionProviderBuilder` for connection provider setup

### Changed

- **Architecture improvements**
  - Split session handlers into routing mode modules (standard, per-command, hybrid)
  - Reorganized types/config into focused submodules
  - Modularized codebase for better maintainability
  - Consolidated constants into dedicated module

- **Performance optimizations**
  - Line buffer reuse in streaming to avoid allocations
  - Optimized cache session memory operations
  - Capacity hints for allocations
  - Inline hints for frequently-called functions
  - Iterator combinators instead of manual loops

- **Configuration**
  - Added environment variable support for CLI and backend servers
  - Comprehensive configuration validation with error messages
  - Removed duplicate buffer constants

### Fixed

- **Per-command routing fixes**
  - Fixed multiline response detection
  - Removed unnecessary flush calls
  - Fixed duplicate greeting in per-command routing mode
  - Fixed QUIT command broken pipe errors

- **Connection management**
  - Fixed connection pool exhaustion by using correct pooled connection method
  - Fixed TCP stream corruption in connection recycling
  - Proper handling of fresh vs pooled connections

### Improved

- **Code quality**
  - Applied clippy suggestions for idiomatic Rust
  - Added comprehensive documentation with `#[must_use]` attributes
  - Improved error types with detailed context
  - Thread-safe environment variable tests
  - Reduced cloning overhead with `from_server_config` constructor

## [0.1.0] - 2025-09-05

### Added

- **Core NNTP Proxy Functionality**
  - High-performance NNTP proxy server
  - Connection pooling with deadpool
  - Multiple routing modes (standard, per-command, hybrid)
  - Round-robin load balancing across backend servers
  - Stateful and stateless connection modes

- **Authentication**
  - Client authentication interception
  - Backend authentication handling
  - Credential management
  
- **Connection Management**
  - Deadpool-based connection pooling
  - Connection prewarming
  - Graceful shutdown support
  - Signal handling (SIGTERM, SIGINT)
  
- **Performance Features**
  - High-throughput TCP optimizations
  - Efficient buffer management with buffer pools
  - Zero-copy operations where possible
  - Per-request connection provider trait
  
- **Configuration**
  - TOML-based configuration
  - Configurable buffer sizes
  - Pool size and timeout settings
  - Backend server configuration
  
- **Testing**
  - Comprehensive test coverage
  - Mock server infrastructure
  - Integration tests
  - Test helpers and utilities
  
- **Development Tools**
  - Git hooks for code quality
  - Nix flake for reproducible builds
  - Docker support
  - Development documentation

[0.7.0]: https://github.com/mjc/nntp-proxy/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/mjc/nntp-proxy/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/mjc/nntp-proxy/compare/v0.5.0...v0.5.1
[0.5.2]: https://github.com/mjc/nntp-proxy/compare/v0.5.1...v0.5.2
[0.5.0]: https://github.com/mjc/nntp-proxy/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/mjc/nntp-proxy/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/mjc/nntp-proxy/compare/v0.2.3...v0.3.0
[0.2.3]: https://github.com/mjc/nntp-proxy/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/mjc/nntp-proxy/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/mjc/nntp-proxy/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/mjc/nntp-proxy/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/mjc/nntp-proxy/releases/tag/v0.1.0
