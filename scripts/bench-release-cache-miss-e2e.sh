#!/usr/bin/env bash
set -euo pipefail

# End-to-end profiling-profile benchmark for large article cache-miss performance.
#
# Topology:
#   nntpbench client -> measured nntp-proxy -> nntpbench mock NNTP server
#
# The client and backend both come from nntpbench. The harness always feeds the
# client a synthetic segments file by default so ARTICLE/BODY requests stay on
# comparable message-ID paths across nntpbench revisions. The measured proxy
# has no [cache] section: payload caching is disabled, but the default
# availability index can answer repeated missing-article requests.

RESULT_DIR=${RESULT_DIR:-"target/bench-results"}
WORK_DIR=${WORK_DIR:-"$RESULT_DIR/release-cache-miss-e2e-work"}
TIMESTAMP=$(date -u +"%Y%m%dT%H%M%SZ")
RESULT_FILE=${RESULT_FILE:-"$RESULT_DIR/release-cache-miss-e2e-$TIMESTAMP.csv"}

TARGET_ARTICLE_BYTES=${TARGET_ARTICLE_BYTES:-${DATASET_BYTES:-10737418240}}
TRANSFER_REPEAT_FACTOR=${TRANSFER_REPEAT_FACTOR:-${SEGMENT_REPEAT_FACTOR:-1}}
TRANSFER_BYTES_PER_SCENARIO=${TRANSFER_BYTES_PER_SCENARIO:-0}
REQUESTS_PER_SCENARIO=${REQUESTS_PER_SCENARIO:-0}

NNTPBENCH_FLAKE_REF=${NNTPBENCH_FLAKE_REF:-"git+https://github.com/mjc/nntpbench.git?rev=7fff51efd15e924c4f9967f3ca624e0407e7033a"}
NNTPBENCH_OUT_LINK=${NNTPBENCH_OUT_LINK:-"$WORK_DIR/nix-nntpbench"}
NNTPBENCH_BIN=${NNTPBENCH_BIN:-"$NNTPBENCH_OUT_LINK/bin/nntpbench"}
NNTPBENCH_ARTICLE_BYTES=${NNTPBENCH_ARTICLE_BYTES:-786432}
NNTPBENCH_BODY_BYTES=${NNTPBENCH_BODY_BYTES:-$NNTPBENCH_ARTICLE_BYTES}
NNTPBENCH_MAX_CONNECTIONS=${NNTPBENCH_MAX_CONNECTIONS:-4096}
NNTPBENCH_MAX_PIPELINE_DEPTH=${NNTPBENCH_MAX_PIPELINE_DEPTH:-1024}
NNTPBENCH_START_ID=${NNTPBENCH_START_ID:-1}
# Optional indexed corpus: an empty directory makes every article return 430,
# exercising negative-index insertion and subsequent routing-cache hits.
NNTPBENCH_ARTICLE_DIR=${NNTPBENCH_ARTICLE_DIR:-""}
PROXY_BIN=${PROXY_BIN:-""}
NNTPBENCH_SEGMENTS_MODE=${NNTPBENCH_SEGMENTS_MODE:-always}
NNTPBENCH_SEGMENT_COUNT=${NNTPBENCH_SEGMENT_COUNT:-65536}
NNTPBENCH_SEGMENTS_FILE=${NNTPBENCH_SEGMENTS_FILE:-"$WORK_DIR/nntpbench-synthetic-segments.tsv"}

SKIP_BUILDS=${SKIP_BUILDS:-0}
THREADS_MATRIX=${THREADS_MATRIX:-"1 2 4 8"}
CONNECTIONS_MATRIX=${CONNECTIONS_MATRIX:-"1 2 4 8 16 32 64"}
CLIENTS_MATRIX=${CLIENTS_MATRIX:-"1 4 8 16"}
CLIENT_PROCESSES=${CLIENT_PROCESSES:-1}
UPSTREAM_THREADS=${UPSTREAM_THREADS:-8}
CLIENT_THREADS=${CLIENT_THREADS:-8}
UPSTREAM_NODELAY=${UPSTREAM_NODELAY:-1}
CLIENT_NODELAY=${CLIENT_NODELAY:-1}
CLIENT_PIPELINE_DEPTH=${CLIENT_PIPELINE_DEPTH:-32}
CLIENT_COMMAND_MIX=${CLIENT_COMMAND_MIX:-article}
NNTPBENCH_VERIFICATION_POLICY=${NNTPBENCH_VERIFICATION_POLICY:-full}
case "$(uname -s)" in
    Darwin)
        DEFAULT_SOCKET_BUFFER_SIZE=1048576
        ;;
    *)
        DEFAULT_SOCKET_BUFFER_SIZE=16777216
        ;;
esac
CLIENT_SOCKET_RECV_BUFFER=${CLIENT_SOCKET_RECV_BUFFER:-$DEFAULT_SOCKET_BUFFER_SIZE}
CLIENT_SOCKET_SEND_BUFFER=${CLIENT_SOCKET_SEND_BUFFER:-$DEFAULT_SOCKET_BUFFER_SIZE}
UPSTREAM_SOCKET_RECV_BUFFER=${UPSTREAM_SOCKET_RECV_BUFFER:-$DEFAULT_SOCKET_BUFFER_SIZE}
UPSTREAM_SOCKET_SEND_BUFFER=${UPSTREAM_SOCKET_SEND_BUFFER:-$DEFAULT_SOCKET_BUFFER_SIZE}
PROXY_SOCKET_RECV_BUFFER_SIZE=${PROXY_SOCKET_RECV_BUFFER_SIZE:-$DEFAULT_SOCKET_BUFFER_SIZE}
PROXY_SOCKET_SEND_BUFFER_SIZE=${PROXY_SOCKET_SEND_BUFFER_SIZE:-$DEFAULT_SOCKET_BUFFER_SIZE}
REPEAT_COUNT=${REPEAT_COUNT:-1}
PROFILE_UPSTREAM=${PROFILE_UPSTREAM:-0}
PROFILE_MEASURED=${PROFILE_MEASURED:-0}
PROFILE_MEASURED_HEAP=${PROFILE_MEASURED_HEAP:-0}
PROFILE_EVENT=${PROFILE_EVENT:-cpu-clock}
PROFILE_FREQ=${PROFILE_FREQ:-997}
PROFILE_CALL_GRAPH=${PROFILE_CALL_GRAPH:-dwarf}
SHARDED_MEASURED_INSTANCES=${SHARDED_MEASURED_INSTANCES:-1}
DIRECT_UPSTREAM=${DIRECT_UPSTREAM:-0}
PROXY_CLI_MODE=${PROXY_CLI_MODE:-current}
HOST=${HOST:-127.0.0.1}
UPSTREAM_TASKSET=${UPSTREAM_TASKSET:-""}
MEASURED_TASKSET=${MEASURED_TASKSET:-""}
CLIENT_TASKSET=${CLIENT_TASKSET:-""}
BENCH_CCD_PLACEMENT=${BENCH_CCD_PLACEMENT:-custom}
METADATA_FILE=${METADATA_FILE:-""}

BENCH_SYSFS_CPU_DIR=${BENCH_SYSFS_CPU_DIR:-"/sys/devices/system/cpu"}
BENCH_PROC_CMDLINE_PATH=${BENCH_PROC_CMDLINE_PATH:-"/proc/cmdline"}
BENCH_PROC_CONFIG_GZ_PATH=${BENCH_PROC_CONFIG_GZ_PATH:-"/proc/config.gz"}

CARGO_PROFILE=${CARGO_PROFILE:-profiling}

UPSTREAM_LOG="$WORK_DIR/upstream.log"
MEASURED_LOG="$WORK_DIR/measured.log"

MEASURED_PIDS=()
MEASURED_WRAPPER_PIDS=()
MEASURED_PORTS=()
MEASURED_SHARD_TASKSETS=()
UPSTREAM_PID=""
MEASURED_PID=""

should_use_nntpbench_segments() {
    case "$NNTPBENCH_SEGMENTS_MODE" in
        always|on|true|1)
            return 0
            ;;
        never|off|false|0)
            return 1
            ;;
        auto)
            return 0
            ;;
        *)
            echo "NNTPBENCH_SEGMENTS_MODE must be one of: auto, always, never" >&2
            exit 1
            ;;
    esac
}

ensure_nntpbench_segments_file() {
    if ! should_use_nntpbench_segments; then
        return
    fi

    echo "Using synthetic nntpbench segments file at $NNTPBENCH_SEGMENTS_FILE"

    python3 - "$NNTPBENCH_SEGMENTS_FILE" "$NNTPBENCH_SEGMENT_COUNT" "$NNTPBENCH_ARTICLE_BYTES" <<'PY'
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
count = int(sys.argv[2])
size = int(sys.argv[3])

path.parent.mkdir(parents=True, exist_ok=True)
with path.open("w", encoding="utf-8") as fh:
    for idx in range(count):
        fh.write(f"{size}\tbench.segment.{idx}@nntpbench.local\n")
PY
}

reserve_port() {
    python3 - <<'PY'
import socket

s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

wait_for_port() {
    python3 - "$1" "$2" "$3" <<'PY'
import socket
import sys
import time

host = sys.argv[1]
port = int(sys.argv[2])
timeout = float(sys.argv[3])
deadline = time.monotonic() + timeout

while time.monotonic() < deadline:
    try:
        with socket.create_connection((host, port), timeout=0.25):
            raise SystemExit(0)
    except OSError:
        time.sleep(0.05)

raise SystemExit(f"timeout waiting for {host}:{port}")
PY
}

sum_proc_ticks() {
    python3 - "$@" <<'PY'
import pathlib
import sys

total = 0
for pid in sys.argv[1:]:
    task_dir = pathlib.Path("/proc") / pid / "task"
    try:
        stat_paths = list(task_dir.glob("*/stat"))
    except OSError:
        stat_paths = []

    if not stat_paths:
        stat_paths = [pathlib.Path("/proc") / pid / "stat"]

    for stat_path in stat_paths:
        try:
            stat = stat_path.read_text(encoding="utf-8")
        except OSError:
            continue
        rest = stat[stat.rfind(") ") + 2 :].split()
        total += int(rest[11]) + int(rest[12])

print(total)
PY
}

sum_proc_rss() {
    python3 - "$@" <<'PY'
import sys

total = 0
for pid in sys.argv[1:]:
    try:
        for line in open(f"/proc/{pid}/status", "r", encoding="utf-8"):
            if line.startswith("VmRSS:"):
                total += int(line.split()[1])
                break
    except OSError:
        pass

print(total)
PY
}

calc_mib_per_sec() {
    python3 - "$1" "$2" <<'PY'
import sys

print(float(sys.argv[1]) / 1024 / 1024 / float(sys.argv[2]))
PY
}

calc_articles_per_sec() {
    python3 - "$1" "$2" <<'PY'
import sys

print(float(sys.argv[1]) / float(sys.argv[2]))
PY
}

HOTLAP_STARTED_PID=""

require_hotlap() {
    if ! command -v hotlap >/dev/null 2>&1; then
        echo "hotlap is required on PATH when PROFILE_UPSTREAM, PROFILE_MEASURED, or PROFILE_MEASURED_HEAP is 1" >&2
        exit 1
    fi
}

find_descendant_pid() {
    local root_pid="$1"
    local exe_name="$2"
    local required_arg1="${3:-}"
    local -a queue=("$root_pid")
    local idx=0

    while [ "$idx" -lt "${#queue[@]}" ]; do
        local current="${queue[$idx]}"
        idx=$((idx + 1))

        local child
        while read -r child; do
            [ -n "$child" ] || continue
            local -a argv=()
            if [ -r "/proc/$child/cmdline" ]; then
                mapfile -d '' -t argv <"/proc/$child/cmdline" 2>/dev/null || true
            fi
            local exe_base="${argv[0]:-}"
            exe_base="${exe_base##*/}"
            if [ "$exe_base" = "$exe_name" ] || [ "$exe_base" = ".${exe_name}-wrapped" ]; then
                if [ -z "$required_arg1" ] || [ "${argv[1]:-}" = "$required_arg1" ]; then
                    echo "$child"
                    return 0
                fi
            fi
            queue+=("$child")
        done < <(pgrep -P "$current" 2>/dev/null || true)
    done

    return 1
}

start_hotlap_cpu() {
    local target_pid="$1"
    local out_dir="$2"
    local log_file="$3"

    rm -rf "$out_dir"
    mkdir -p "$(dirname "$out_dir")"
    hotlap cpu \
        --event "$PROFILE_EVENT" \
        --frequency "$PROFILE_FREQ" \
        --call-graph "$PROFILE_CALL_GRAPH" \
        --threads-of-pid "$target_pid" \
        --out "$out_dir" \
        --json >"$log_file" 2>&1 &
    local hotlap_pid=$!

    local perf_pid=""
    for _ in $(seq 1 50); do
        if ! kill -0 "$hotlap_pid" 2>/dev/null; then
            echo "hotlap cpu exited early while attaching to PID $target_pid; see $log_file" >&2
            wait "$hotlap_pid" 2>/dev/null || true
            return 1
        fi
        perf_pid=$(find_descendant_pid "$hotlap_pid" "perf" "record" || true)
        if [ -n "$perf_pid" ]; then
            break
        fi
        sleep 0.1
    done
    if [ -z "$perf_pid" ]; then
        echo "Timed out waiting for hotlap perf recorder child (hotlap PID $hotlap_pid); see $log_file" >&2
        kill -INT "$hotlap_pid" 2>/dev/null || true
        wait "$hotlap_pid" 2>/dev/null || true
        return 1
    fi

    HOTLAP_STARTED_PID="$hotlap_pid"
}

finish_hotlap_cpu() {
    local hotlap_pid="$1"
    local out_dir="$2"
    local label="$3"

    if [ -z "$hotlap_pid" ]; then
        return
    fi

    local perf_pid
    perf_pid=$(find_descendant_pid "$hotlap_pid" "perf" "record" || true)
    if [ -n "$perf_pid" ]; then
        kill -INT "$perf_pid" 2>/dev/null || true
    else
        kill -INT "$hotlap_pid" 2>/dev/null || true
    fi
    wait "$hotlap_pid" 2>/dev/null || true
    echo "$label hotlap run: $out_dir"
    if [ -f "$out_dir/flamegraph.svg" ]; then
        echo "$label flamegraph: $out_dir/flamegraph.svg"
    fi
    if [ -f "$out_dir/summary.txt" ]; then
        echo "$label summary: $out_dir/summary.txt"
    fi
}

run_with_optional_taskset() {
    local cpu_list="$1"
    shift

    if [ -n "$cpu_list" ]; then
        taskset -c "$cpu_list" "$@"
    else
        "$@"
    fi
}

run_with_optional_taskset_exec() {
    local cpu_list="$1"
    shift

    if [ -n "$cpu_list" ]; then
        exec taskset -c "$cpu_list" "$@"
    else
        exec "$@"
    fi
}

# Expand a Linux CPU list (single CPUs, commas, and A-B ranges) into unique
# CPU IDs, one per line, preserving order.
expand_cpu_list() {
    local cpu_list="$1"
    local -a parts=()
    local -a expanded=()
    local part existing cpu

    IFS=',' read -r -a parts <<<"$cpu_list"
    for part in "${parts[@]}"; do
        part="${part//[[:space:]]/}"
        if [ -z "$part" ]; then
            continue
        fi

        local -a candidates=()
        if [[ "$part" =~ ^([0-9]+)-([0-9]+)(:([0-9]+))?$ ]]; then
            local start=$((10#${BASH_REMATCH[1]}))
            local end=$((10#${BASH_REMATCH[2]}))
            local step=$((10#${BASH_REMATCH[4]:-1}))
            if [ "$step" -le 0 ]; then
                echo "Invalid CPU range step '$step' in '$cpu_list'" >&2
                return 1
            fi
            if [ "$start" -le "$end" ]; then
                for ((cpu = start; cpu <= end; cpu += step)); do
                    candidates+=("$cpu")
                done
            else
                for ((cpu = start; cpu >= end; cpu -= step)); do
                    candidates+=("$cpu")
                done
            fi
        elif [[ "$part" =~ ^[0-9]+$ ]]; then
            candidates+=("$((10#$part))")
        else
            echo "Invalid CPU list entry '$part' in '$cpu_list'" >&2
            return 1
        fi

        for cpu in "${candidates[@]}"; do
            local seen=0
            if [ "${#expanded[@]}" -gt 0 ]; then
                for existing in "${expanded[@]}"; do
                    if [ "$existing" = "$cpu" ]; then
                        seen=1
                        break
                    fi
                done
            fi
            if [ "$seen" -eq 0 ]; then
                expanded+=("$cpu")
            fi
        done
    done

    if [ "${#expanded[@]}" -gt 0 ]; then
        printf '%s\n' "${expanded[@]}"
    fi
}

# Assign disjoint CPU slices from MEASURED_TASKSET across shards when running
# multiple measured instances, or fall back to the full mask with a warning.
resolve_measured_shard_tasksets() {
    local shard_count="$1"
    MEASURED_SHARD_TASKSETS=()

    local shard_index
    if [ -z "$MEASURED_TASKSET" ] || [ "$shard_count" -le 1 ]; then
        for ((shard_index = 0; shard_index < shard_count; shard_index++)); do
            MEASURED_SHARD_TASKSETS+=("$MEASURED_TASKSET")
        done
        return 0
    fi

    local expanded_raw
    if ! expanded_raw=$(expand_cpu_list "$MEASURED_TASKSET"); then
        echo "Warning: could not parse MEASURED_TASKSET '$MEASURED_TASKSET'; sharing full taskset across all $shard_count shards" >&2
        for ((shard_index = 0; shard_index < shard_count; shard_index++)); do
            MEASURED_SHARD_TASKSETS+=("$MEASURED_TASKSET")
        done
        return 0
    fi

    local -a cpus=()
    local cpu
    while IFS= read -r cpu; do
        if [ -n "$cpu" ]; then
            cpus+=("$cpu")
        fi
    done <<<"$expanded_raw"

    local total_cpus="${#cpus[@]}"
    if [ "$total_cpus" -lt "$shard_count" ]; then
        echo "Warning: MEASURED_TASKSET '$MEASURED_TASKSET' has only $total_cpus CPUs for $shard_count shards; sharing full taskset across all shards" >&2
        for ((shard_index = 0; shard_index < shard_count; shard_index++)); do
            MEASURED_SHARD_TASKSETS+=("$MEASURED_TASKSET")
        done
        return 0
    fi

    local base=$((total_cpus / shard_count))
    local extra=$((total_cpus % shard_count))
    for ((shard_index = 0; shard_index < shard_count; shard_index++)); do
        local count="$base"
        local offset=$((shard_index * base))
        if [ "$shard_index" -lt "$extra" ]; then
            count=$((count + 1))
            offset=$((offset + shard_index))
        else
            offset=$((offset + extra))
        fi

        local -a slice=("${cpus[@]:offset:count}")
        local shard_taskset
        shard_taskset=$(IFS=,; echo "${slice[*]}")
        MEASURED_SHARD_TASKSETS+=("$shard_taskset")
    done
}

resolve_transfer_bytes_per_scenario() {
    if [ "$TRANSFER_BYTES_PER_SCENARIO" -gt 0 ]; then
        echo "$TRANSFER_BYTES_PER_SCENARIO"
    else
        echo $((TARGET_ARTICLE_BYTES * TRANSFER_REPEAT_FACTOR))
    fi
}

compute_shard_quota() {
    local total="$1"
    local total_clients="$2"
    local offset="$3"
    local shard_clients="$4"

    if [ "$total" -le 0 ] || [ "$total_clients" -le 0 ] || [ "$shard_clients" -le 0 ]; then
        echo 0
        return
    fi

    local per_client=$((total / total_clients))
    local extra_clients=$((total % total_clients))
    local quota=$((shard_clients * per_client))

    if [ "$offset" -lt "$extra_clients" ]; then
        local shard_end=$((offset + shard_clients))
        local extra_for_shard="$shard_clients"
        if [ "$shard_end" -gt "$extra_clients" ]; then
            extra_for_shard=$((extra_clients - offset))
        fi
        quota=$((quota + extra_for_shard))
    fi

    echo "$quota"
}

build_proxy_binary() {
    local build_rustflags="${RUSTFLAGS:-}"

    echo "Building $CARGO_PROFILE binary"
    if [ "$SKIP_BUILDS" = "0" ]; then
        if [ "$CARGO_PROFILE" = "release" ]; then
            RUSTFLAGS="$build_rustflags" cargo build --release --bin nntp-proxy
        else
            RUSTFLAGS="$build_rustflags" cargo build --profile "$CARGO_PROFILE" --bin nntp-proxy
        fi
    fi

    BIN="${PROXY_BIN:-./target/$CARGO_PROFILE/nntp-proxy}"
}

build_nntpbench_binary() {
    echo "Building pinned nntpbench package from flake ref $NNTPBENCH_FLAKE_REF"
    if [ "$SKIP_BUILDS" = "0" ] || [ ! -x "$NNTPBENCH_BIN" ]; then
        nix build --out-link "$NNTPBENCH_OUT_LINK" "$NNTPBENCH_FLAKE_REF"
    fi
}

start_upstream() {
    UPSTREAM_PORT=$(reserve_port)
    local -a upstream_args=(
        --listen "$HOST:$UPSTREAM_PORT"
        --body-bytes "$NNTPBENCH_BODY_BYTES"
        --article-bytes "$NNTPBENCH_ARTICLE_BYTES"
        --max-connections "$NNTPBENCH_MAX_CONNECTIONS"
        --threads "$UPSTREAM_THREADS"
        --max-pipeline-depth "$NNTPBENCH_MAX_PIPELINE_DEPTH"
        --socket-recv-buffer "$UPSTREAM_SOCKET_RECV_BUFFER"
        --socket-send-buffer "$UPSTREAM_SOCKET_SEND_BUFFER"
        --stats-interval-secs 0
    )
    if [ "$UPSTREAM_NODELAY" = "1" ]; then
        upstream_args+=(--nodelay)
    fi
    if [ -n "$NNTPBENCH_ARTICLE_DIR" ]; then
        upstream_args+=(--article-dir "$NNTPBENCH_ARTICLE_DIR")
    fi

    echo "Using flake-provided nntpbench backend at $NNTPBENCH_BIN"
    run_with_optional_taskset_exec "$UPSTREAM_TASKSET" "$NNTPBENCH_BIN" server \
        "${upstream_args[@]}" \
        >"$UPSTREAM_LOG" 2>&1 &
    UPSTREAM_PID=$!

    wait_for_port "$HOST" "$UPSTREAM_PORT" 60
    echo "Using nntpbench backend on $HOST:$UPSTREAM_PORT"
    echo "nntpbench_article_bytes=$NNTPBENCH_ARTICLE_BYTES nntpbench_max_connections=$NNTPBENCH_MAX_CONNECTIONS nntpbench_max_pipeline_depth=$NNTPBENCH_MAX_PIPELINE_DEPTH upstream_threads=$UPSTREAM_THREADS upstream_nodelay=$UPSTREAM_NODELAY"
}

stop_measured_processes() {
    if [ "${#MEASURED_PIDS[@]}" -gt 0 ]; then
        kill "${MEASURED_PIDS[@]}" 2>/dev/null || true
        if [ "${#MEASURED_WRAPPER_PIDS[@]}" -eq 0 ]; then
            wait "${MEASURED_PIDS[@]}" 2>/dev/null || true
        fi
    fi
    if [ "${#MEASURED_WRAPPER_PIDS[@]}" -gt 0 ]; then
        wait "${MEASURED_WRAPPER_PIDS[@]}" 2>/dev/null || true
    fi
    MEASURED_PIDS=()
    MEASURED_WRAPPER_PIDS=()
    MEASURED_PORTS=()
    MEASURED_SHARD_TASKSETS=()
    MEASURED_PID=""
}

cleanup() {
    set +e
    stop_measured_processes
    if [ -n "$UPSTREAM_PID" ]; then
        kill "$UPSTREAM_PID" 2>/dev/null || true
        wait "$UPSTREAM_PID" 2>/dev/null || true
    fi
}

write_measured_config() {
    local threads="$1"
    local backend_connections="$2"
    local clients="$3"
    local repeat_index="$4"
    local shard_index="$5"
    local shard_port="$6"
    local config_path="$7"

    cat > "$config_path" <<EOF
[proxy]
host = "$HOST"
port = $shard_port
threads = $threads
log_file_level = "warn"
stats_file = "$WORK_DIR/measured-$threads-$backend_connections-$clients-repeat-$repeat_index-shard-$shard_index-stats.json"

[routing]
mode = "per-command"
backend_selection = "least-loaded"
adaptive_precheck = false

[memory]
socket_recv_buffer_size = $PROXY_SOCKET_RECV_BUFFER_SIZE
socket_send_buffer_size = $PROXY_SOCKET_SEND_BUFFER_SIZE
buffer_pool_size = 1048576
buffer_pool_count = 128
capture_pool_size = 1048576
capture_pool_count = 64

[[servers]]
host = "$HOST"
port = $UPSTREAM_PORT
name = "nntpbench-backend"
max_connections = $backend_connections
tier = 0
use_tls = false
EOF
}

start_measured_shards() {
    local threads="$1"
    local backend_connections="$2"
    local clients="$3"
    local repeat_index="$4"

    MEASURED_PIDS=()
    MEASURED_WRAPPER_PIDS=()
    MEASURED_PORTS=()
    MEASURED_SHARD_TASKSETS=()

    if [ "$SHARDED_MEASURED_INSTANCES" -gt 1 ]; then
        if [ "$PROFILE_MEASURED" = "1" ]; then
            echo "PROFILE_MEASURED is not supported with SHARDED_MEASURED_INSTANCES > 1" >&2
            exit 1
        fi
        if [ "$PROFILE_MEASURED_HEAP" = "1" ]; then
            echo "PROFILE_MEASURED_HEAP is not supported with SHARDED_MEASURED_INSTANCES > 1" >&2
            exit 1
        fi

        local _
        for _ in $(seq 1 "$SHARDED_MEASURED_INSTANCES"); do
            MEASURED_PORTS+=("$(reserve_port)")
        done
    else
        if [ -z "${MEASURED_PORT:-}" ]; then
            MEASURED_PORT=$(reserve_port)
        fi
        MEASURED_PORTS=("$MEASURED_PORT")
    fi

    resolve_measured_shard_tasksets "${#MEASURED_PORTS[@]}"

    local shard_index
    for shard_index in "${!MEASURED_PORTS[@]}"; do
        local shard_port="${MEASURED_PORTS[$shard_index]}"
        local shard_taskset="${MEASURED_SHARD_TASKSETS[$shard_index]:-}"
        local shard_log="$WORK_DIR/measured-$threads-$backend_connections-$clients-repeat-$repeat_index-shard-$shard_index.log"
        local config_path="$WORK_DIR/measured-$threads-$backend_connections-$clients-repeat-$repeat_index-shard-$shard_index.toml"
        local -a measured_env=()
        local -a proxy_cmd

        if [ "$SHARDED_MEASURED_INSTANCES" -eq 1 ]; then
            shard_log="$MEASURED_LOG"
        fi

        write_measured_config \
            "$threads" \
            "$backend_connections" \
            "$clients" \
            "$repeat_index" \
            "$shard_index" \
            "$shard_port" \
            "$config_path"

        proxy_cmd=("$BIN" --config "$config_path")
        if [ "$PROXY_CLI_MODE" != "legacy" ]; then
            proxy_cmd+=(--ui headless)
        fi
        if [ "$PROFILE_MEASURED_HEAP" = "1" ]; then
            local heap_out_dir="$WORK_DIR/hotlap/measured-heap-$threads-$backend_connections-$clients-repeat-$repeat_index-shard-$shard_index"
            rm -rf "$heap_out_dir"
            mkdir -p "$(dirname "$heap_out_dir")"
            proxy_cmd=(hotlap memory --out "$heap_out_dir" --json -- "${proxy_cmd[@]}")
            echo "Measured heap hotlap run: $heap_out_dir"
        fi

        if [ "${#measured_env[@]}" -gt 0 ]; then
            (
                export "${measured_env[@]}"
                run_with_optional_taskset_exec "$shard_taskset" "${proxy_cmd[@]}"
            ) >"$shard_log" 2>&1 &
        else
            run_with_optional_taskset_exec "$shard_taskset" "${proxy_cmd[@]}" >"$shard_log" 2>&1 &
        fi
        local launched_pid="$!"
        if [ "$PROFILE_MEASURED_HEAP" = "1" ]; then
            MEASURED_WRAPPER_PIDS+=("$launched_pid")
        else
            MEASURED_PIDS+=("$launched_pid")
        fi
    done

    local shard_port
    for shard_port in "${MEASURED_PORTS[@]}"; do
        wait_for_port "$HOST" "$shard_port" 60
    done

    if [ "$PROFILE_MEASURED_HEAP" = "1" ]; then
        local wrapper_pid
        for wrapper_pid in "${MEASURED_WRAPPER_PIDS[@]}"; do
            local child_pid=""
            for _ in $(seq 1 50); do
                child_pid=$(find_descendant_pid "$wrapper_pid" "nntp-proxy" || true)
                if [ -n "$child_pid" ]; then
                    break
                fi
                sleep 0.1
            done
            if [ -z "$child_pid" ]; then
                echo "Could not find nntp-proxy descendant process for hotlap memory wrapper $wrapper_pid" >&2
                exit 1
            fi
            MEASURED_PIDS+=("$child_pid")
        done
    fi
    MEASURED_PID="${MEASURED_PIDS[0]}"
}

run_client_load() {
    local port="$1"
    local ports="$2"
    local clients="$3"
    local requests="$4"
    local transfer_bytes="$5"
    local client_offset="${6:-0}"
    local total_clients="${7:-$clients}"
    local run_dir="${8:-$WORK_DIR/client-load-$$-$RANDOM}"
    local process_count="$CLIENT_PROCESSES"

    if [ "$process_count" -le 1 ] || [ "$clients" -le 1 ]; then
        local -a cmd=("$NNTPBENCH_BIN" client --connect "$HOST:$port")
        if [ -n "$ports" ]; then
            cmd+=(--ports "$ports")
        fi
        if should_use_nntpbench_segments; then
            cmd+=(--segments "$NNTPBENCH_SEGMENTS_FILE")
        fi
        cmd+=(
            --requests "$requests"
            --transfer-bytes "$transfer_bytes"
            --start-id "$((NNTPBENCH_START_ID + client_offset))"
            --connections "$clients"
            --threads "$CLIENT_THREADS"
            --pipeline-depth "$CLIENT_PIPELINE_DEPTH"
            --command-mix "$CLIENT_COMMAND_MIX"
            --verification-policy "$NNTPBENCH_VERIFICATION_POLICY"
            --socket-recv-buffer "$CLIENT_SOCKET_RECV_BUFFER"
            --socket-send-buffer "$CLIENT_SOCKET_SEND_BUFFER"
            --stats-interval-secs 0
            --csv
        )
        if [ "$CLIENT_NODELAY" = "1" ]; then
            cmd+=(--nodelay)
        fi
        if [ "$total_clients" -gt 0 ]; then
            cmd+=(--total-clients "$total_clients")
        fi
        if [ "$client_offset" -gt 0 ]; then
            cmd+=(--client-offset "$client_offset")
        fi
        run_with_optional_taskset "$CLIENT_TASKSET" "${cmd[@]}"
        return
    fi

    if [ "$process_count" -gt "$clients" ]; then
        process_count="$clients"
    fi

    mkdir -p "$run_dir"

    local start
    start=$(python3 - <<'PY'
import time
print(time.perf_counter())
PY
)

    local -a pids=()
    local offset=0
    local process_idx
    for process_idx in $(seq 0 $((process_count - 1))); do
        local process_clients=$((clients / process_count))
        if [ "$process_idx" -lt $((clients % process_count)) ]; then
            process_clients=$((process_clients + 1))
        fi

        local process_requests
        local process_transfer_bytes
        process_requests=$(compute_shard_quota "$requests" "$clients" "$offset" "$process_clients")
        process_transfer_bytes=$(compute_shard_quota "$transfer_bytes" "$clients" "$offset" "$process_clients")

        local -a cmd=("$NNTPBENCH_BIN" client --connect "$HOST:$port")
        if [ -n "$ports" ]; then
            cmd+=(--ports "$ports")
        fi
        if should_use_nntpbench_segments; then
            cmd+=(--segments "$NNTPBENCH_SEGMENTS_FILE")
        fi
        cmd+=(
            --requests "$process_requests"
            --transfer-bytes "$process_transfer_bytes"
            --start-id "$((NNTPBENCH_START_ID + offset))"
            --connections "$process_clients"
            --threads "$CLIENT_THREADS"
            --pipeline-depth "$CLIENT_PIPELINE_DEPTH"
            --client-offset "$offset"
            --total-clients "$clients"
            --command-mix "$CLIENT_COMMAND_MIX"
            --verification-policy "$NNTPBENCH_VERIFICATION_POLICY"
            --socket-recv-buffer "$CLIENT_SOCKET_RECV_BUFFER"
            --socket-send-buffer "$CLIENT_SOCKET_SEND_BUFFER"
            --stats-interval-secs 0
            --csv
        )
        if [ "$CLIENT_NODELAY" = "1" ]; then
            cmd+=(--nodelay)
        fi
        run_with_optional_taskset_exec "$CLIENT_TASKSET" "${cmd[@]}" >"$run_dir/client-$process_idx.csv" &
        pids+=("$!")
        offset=$((offset + process_clients))
    done

    local status=0
    local pid
    for pid in "${pids[@]}"; do
        if ! wait "$pid"; then
            status=1
        fi
    done
    if [ "$status" -ne 0 ]; then
        return "$status"
    fi

    python3 - "$run_dir" "$start" <<'PY'
import glob
import os
import sys
import time

run_dir = sys.argv[1]
start = float(sys.argv[2])
requests = 0
bytes_ = 0
cpu = 0.0
rss = 0

for path in glob.glob(os.path.join(run_dir, "client-*.csv")):
    line = open(path, "r", encoding="utf-8").read().strip()
    if not line:
        continue
    req, size, _elapsed, proc_cpu, proc_rss = line.split(",")
    requests += int(req)
    bytes_ += int(size)
    cpu += float(proc_cpu)
    rss += int(proc_rss)

elapsed = time.perf_counter() - start
print(f"{requests},{bytes_},{elapsed:.9f},{cpu:.9f},{rss}", flush=True)
PY
}

run_direct_upstream_matrix() {
    local requests="$1"
    local transfer_bytes="$2"

    local clients
    for clients in $CLIENTS_MATRIX; do
        local hotlap_upstream_pid=""
        local hotlap_upstream_dir="$WORK_DIR/hotlap/upstream-direct-$clients"

        if [ "$PROFILE_UPSTREAM" = "1" ]; then
            start_hotlap_cpu "$UPSTREAM_PID" "$hotlap_upstream_dir" "$WORK_DIR/upstream-direct-hotlap.log"
            hotlap_upstream_pid="$HOTLAP_STARTED_PID"
            HOTLAP_STARTED_PID=""
        fi

        local result
        local result_status=0
        result=$(run_client_load "$UPSTREAM_PORT" "" "$clients" "$requests" "$transfer_bytes" 0 "$clients") || result_status=$?

        finish_hotlap_cpu "$hotlap_upstream_pid" "$hotlap_upstream_dir" "Upstream direct"
        if [ "$result_status" -ne 0 ]; then
            return "$result_status"
        fi

        IFS=, read -r reqs bytes elapsed client_cpu client_rss <<<"$result"
        local mib_s
        local articles_s
        mib_s=$(calc_mib_per_sec "$bytes" "$elapsed")
        articles_s=$(calc_articles_per_sec "$reqs" "$elapsed")
        echo "direct,0,$clients,1,$reqs,$bytes,$elapsed,$client_cpu,$client_rss,0,0,$mib_s,$articles_s" | tee -a "$RESULT_FILE"
    done

    echo "Results: $RESULT_FILE"
    echo "Metadata: $METADATA_FILE"
    echo "Logs: $WORK_DIR"
}

run_measured_scenario() {
    local threads="$1"
    local backend_connections="$2"
    local clients="$3"
    local repeat_index="$4"
    local requests="$5"
    local transfer_bytes="$6"

    start_measured_shards "$threads" "$backend_connections" "$clients" "$repeat_index"

    local before_ticks
    before_ticks=$(sum_proc_ticks "${MEASURED_PIDS[@]}")

    local hotlap_upstream_pid=""
    local hotlap_upstream_dir="$WORK_DIR/hotlap/upstream-$threads-$backend_connections-$clients-repeat-$repeat_index"
    if [ "$PROFILE_UPSTREAM" = "1" ]; then
        start_hotlap_cpu "$UPSTREAM_PID" "$hotlap_upstream_dir" "$WORK_DIR/upstream-hotlap.log"
        hotlap_upstream_pid="$HOTLAP_STARTED_PID"
        HOTLAP_STARTED_PID=""
    fi

    local hotlap_measured_pid=""
    local hotlap_measured_dir="$WORK_DIR/hotlap/measured-$threads-$backend_connections-$clients-repeat-$repeat_index"
    if [ "$PROFILE_MEASURED" = "1" ]; then
        start_hotlap_cpu "$MEASURED_PID" "$hotlap_measured_dir" "$WORK_DIR/measured-hotlap.log"
        hotlap_measured_pid="$HOTLAP_STARTED_PID"
        HOTLAP_STARTED_PID=""
    fi

    local result
    local result_status=0
    result=$(run_client_load \
        "${MEASURED_PORTS[0]}" \
        "$(IFS=,; echo "${MEASURED_PORTS[*]}")" \
        "$clients" \
        "$requests" \
        "$transfer_bytes" \
        0 \
        "$clients" \
        "$WORK_DIR/client-load-$threads-$backend_connections-$clients-repeat-$repeat_index") || result_status=$?

    finish_hotlap_cpu "$hotlap_upstream_pid" "$hotlap_upstream_dir" "Upstream"
    finish_hotlap_cpu "$hotlap_measured_pid" "$hotlap_measured_dir" "Measured"
    if [ "$result_status" -ne 0 ]; then
        stop_measured_processes
        return "$result_status"
    fi

    local after_ticks
    after_ticks=$(sum_proc_ticks "${MEASURED_PIDS[@]}")
    local proxy_cpu
    proxy_cpu=$(python3 - "$before_ticks" "$after_ticks" <<'PY'
import sys

print((int(sys.argv[2]) - int(sys.argv[1])) / 100.0)
PY
)
    local proxy_rss
    proxy_rss=$(sum_proc_rss "${MEASURED_PIDS[@]}")

    IFS=, read -r reqs bytes elapsed client_cpu client_rss <<<"$result"
    local mib_s
    local articles_s
    mib_s=$(calc_mib_per_sec "$bytes" "$elapsed")
    articles_s=$(calc_articles_per_sec "$reqs" "$elapsed")
    echo "$threads,$backend_connections,$clients,$repeat_index,$reqs,$bytes,$elapsed,$client_cpu,$client_rss,$proxy_cpu,$proxy_rss,$mib_s,$articles_s" | tee -a "$RESULT_FILE"

    stop_measured_processes
}

resolve_metadata_file() {
    if [ -n "$METADATA_FILE" ]; then
        echo "$METADATA_FILE"
    elif [[ "$RESULT_FILE" == *.csv ]]; then
        echo "${RESULT_FILE%.csv}.meta.json"
    else
        echo "${RESULT_FILE}.meta.json"
    fi
}

discover_l3_topology_json() {
    local lscpu_output=""
    if [ "${BENCH_LSCPU_OUTPUT+set}" = "set" ]; then
        lscpu_output="$BENCH_LSCPU_OUTPUT"
    elif command -v lscpu >/dev/null 2>&1; then
        lscpu_output=$(lscpu -e=CPU,CORE,SOCKET,NODE,CACHE 2>/dev/null || true)
    fi

    python3 - "$lscpu_output" "$BENCH_SYSFS_CPU_DIR" <<'PY'
import json
import pathlib
import re
import sys

lscpu_output = sys.argv[1]
sysfs_cpu_dir = pathlib.Path(sys.argv[2])


def expand_cpu_list(cpu_list: str) -> list[int]:
    cpus: list[int] = []
    seen: set[int] = set()
    for raw_part in cpu_list.split(","):
        part = raw_part.strip()
        if not part:
            continue
        match = re.fullmatch(r"(\d+)-(\d+)(?::(\d+))?", part)
        if match:
            start = int(match.group(1))
            end = int(match.group(2))
            step = int(match.group(3) or "1")
            if step <= 0:
                continue
            seq = range(start, end + 1, step) if start <= end else range(start, end - 1, -step)
            for cpu in seq:
                if cpu not in seen:
                    seen.add(cpu)
                    cpus.append(cpu)
        elif part.isdigit():
            cpu = int(part)
            if cpu not in seen:
                seen.add(cpu)
                cpus.append(cpu)
    return cpus


def parse_lscpu(text: str):
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    if len(lines) < 2:
        return None

    headers = lines[0].split()
    header_map = {name.upper(): idx for idx, name in enumerate(headers)}
    cpu_idx = header_map.get("CPU")
    core_idx = header_map.get("CORE")
    socket_idx = header_map.get("SOCKET")
    node_idx = header_map.get("NODE")
    cache_idx = header_map.get("CACHE")
    l3_sub_idx = 3

    if cache_idx is None:
        for idx, name in enumerate(headers):
            if ":" in name or "L3" in name.upper():
                cache_idx = idx
                parts = [p.upper() for p in name.split(":")]
                if "L3" in parts:
                    l3_sub_idx = parts.index("L3")
                break

    if cpu_idx is None:
        return None

    rows = []
    for line in lines[1:]:
        parts = line.split()
        if cpu_idx >= len(parts) or not parts[cpu_idx].isdigit():
            continue
        cpu = int(parts[cpu_idx])
        core = parts[core_idx] if core_idx is not None and core_idx < len(parts) and parts[core_idx] != "-" else str(cpu)
        socket = parts[socket_idx] if socket_idx is not None and socket_idx < len(parts) and parts[socket_idx] != "-" else "0"
        node = parts[node_idx] if node_idx is not None and node_idx < len(parts) else "-"
        l3 = ""
        if cache_idx is not None and cache_idx < len(parts):
            cache_parts = parts[cache_idx].split(":")
            if l3_sub_idx < len(cache_parts) and cache_parts[l3_sub_idx] not in ("", "-"):
                l3 = cache_parts[l3_sub_idx]
        rows.append((cpu, core, socket, node, l3))

    if not rows:
        return None

    l3_rows = [row for row in rows if row[4] != ""]
    if not l3_rows:
        return {
            "logical_cpu_count": len({row[0] for row in rows}),
            "physical_core_count": len({(row[2], row[1]) for row in rows}),
            "domains": [],
        }

    domain_groups: dict[tuple[str, str], dict] = {}
    for cpu, core, socket, node, l3 in l3_rows:
        key = (socket, l3)
        entry = domain_groups.setdefault(
            key,
            {"socket": socket, "l3": l3, "nodes": set(), "cores": {}, "logical": set()},
        )
        if node and node != "-":
            entry["nodes"].add(node)
        entry["cores"].setdefault((socket, core), set()).add(cpu)
        entry["logical"].add(cpu)

    domains = []
    for key, entry in sorted(domain_groups.items(), key=lambda kv: min(kv[1]["logical"])):
        core_groups = sorted(sorted(cpus) for cpus in entry["cores"].values())
        physical_cores = [group[0] for group in core_groups]
        logical_cpus = sorted(entry["logical"])
        nodes = sorted(entry["nodes"], key=lambda v: (0, int(v)) if v.isdigit() else (1, v))
        domains.append(
            {
                "id": f"socket{entry['socket']}:l3_{entry['l3']}",
                "socket": entry["socket"],
                "l3": entry["l3"],
                "node": ",".join(nodes) if nodes else "-",
                "physical_cores": physical_cores,
                "core_groups": core_groups,
                "logical_cpus": logical_cpus,
            }
        )

    return {
        "logical_cpu_count": len({row[0] for row in rows}),
        "physical_core_count": len({(row[2], row[1]) for row in rows}),
        "domains": domains,
    }


def parse_sysfs(cpu_root: pathlib.Path):
    if not cpu_root.is_dir():
        return None

    cpu_dirs = []
    for entry in cpu_root.iterdir():
        match = re.fullmatch(r"cpu(\d+)", entry.name)
        if match and entry.is_dir():
            cpu_dirs.append((int(match.group(1)), entry))
    cpu_dirs.sort(key=lambda item: item[0])

    online_cpus = []
    siblings_by_cpu: dict[int, set[int]] = {}
    socket_by_cpu: dict[int, str] = {}
    node_by_cpu: dict[int, str] = {}
    l3_shared_by_cpu: dict[int, frozenset[int]] = {}

    for cpu, cpu_dir in cpu_dirs:
        online_file = cpu_dir / "online"
        if online_file.is_file():
            try:
                if online_file.read_text(encoding="utf-8").strip() == "0":
                    continue
            except OSError:
                pass
        online_cpus.append(cpu)

        siblings_text = ""
        for rel in ("topology/thread_siblings_list", "topology/core_cpus_list"):
            path = cpu_dir / rel
            if path.is_file():
                try:
                    siblings_text = path.read_text(encoding="utf-8").strip()
                    if siblings_text:
                        break
                except OSError:
                    pass
        siblings = set(expand_cpu_list(siblings_text)) if siblings_text else {cpu}
        siblings_by_cpu[cpu] = siblings or {cpu}

        socket_val = "0"
        pkg_path = cpu_dir / "topology/physical_package_id"
        if pkg_path.is_file():
            try:
                raw_pkg = pkg_path.read_text(encoding="utf-8").strip()
                if raw_pkg:
                    socket_val = raw_pkg
            except OSError:
                pass
        socket_by_cpu[cpu] = socket_val

        node_val = "-"
        try:
            for sub in cpu_dir.iterdir():
                m = re.fullmatch(r"node(\d+)", sub.name)
                if m:
                    node_val = m.group(1)
                    break
        except OSError:
            pass
        node_by_cpu[cpu] = node_val

        cache_dir = cpu_dir / "cache"
        if cache_dir.is_dir():
            for idx_dir in sorted(cache_dir.glob("index*")):
                level_file = idx_dir / "level"
                shared_file = idx_dir / "shared_cpu_list"
                if level_file.is_file() and shared_file.is_file():
                    try:
                        if level_file.read_text(encoding="utf-8").strip() == "3":
                            shared = frozenset(expand_cpu_list(shared_file.read_text(encoding="utf-8").strip()))
                            if shared:
                                l3_shared_by_cpu[cpu] = shared
                                break
                    except OSError:
                        pass

    if not online_cpus:
        return None

    online_set = set(online_cpus)
    core_groups: set[frozenset[int]] = {
        frozenset(siblings_by_cpu[cpu] & online_set) or frozenset({cpu}) for cpu in online_cpus
    }

    if not l3_shared_by_cpu:
        return {
            "logical_cpu_count": len(online_cpus),
            "physical_core_count": len(core_groups),
            "domains": [],
        }

    domains_map: dict[frozenset[int], list[int]] = {}
    for cpu, shared in l3_shared_by_cpu.items():
        active_shared = frozenset(shared & online_set)
        if active_shared:
            domains_map.setdefault(active_shared, []).append(cpu)

    domains = []
    socket_l3_counters: dict[str, int] = {}
    for _, cpus in sorted(domains_map.items(), key=lambda kv: min(kv[1])):
        logical_cpus = sorted(set(cpus))
        domain_set = set(logical_cpus)
        domain_core_groups: set[frozenset[int]] = {
            frozenset(siblings_by_cpu[cpu] & domain_set) or frozenset({cpu}) for cpu in logical_cpus
        }
        core_groups_list = sorted(sorted(group) for group in domain_core_groups)
        physical_cores = [group[0] for group in core_groups_list]
        socket = socket_by_cpu.get(logical_cpus[0], "0")
        l3_num = socket_l3_counters.get(socket, 0)
        socket_l3_counters[socket] = l3_num + 1
        nodes = sorted(
            {node_by_cpu[cpu] for cpu in logical_cpus if node_by_cpu.get(cpu, "-") != "-"},
            key=lambda v: (0, int(v)) if v.isdigit() else (1, v),
        )
        domains.append(
            {
                "id": f"socket{socket}:l3_{l3_num}",
                "socket": socket,
                "l3": str(l3_num),
                "node": ",".join(nodes) if nodes else "-",
                "physical_cores": physical_cores,
                "core_groups": core_groups_list,
                "logical_cpus": logical_cpus,
            }
        )

    return {
        "logical_cpu_count": len(online_cpus),
        "physical_core_count": len(core_groups),
        "domains": domains,
    }


lscpu_parsed = parse_lscpu(lscpu_output)
source = "unavailable"
logical_cpu_count = 0
physical_core_count = 0
domains = []

if lscpu_parsed and lscpu_parsed["domains"]:
    source = "lscpu"
    logical_cpu_count = lscpu_parsed["logical_cpu_count"]
    physical_core_count = lscpu_parsed["physical_core_count"]
    domains = lscpu_parsed["domains"]
else:
    sysfs_parsed = parse_sysfs(sysfs_cpu_dir)
    if sysfs_parsed and sysfs_parsed["domains"]:
        source = "sysfs"
        logical_cpu_count = sysfs_parsed["logical_cpu_count"]
        physical_core_count = sysfs_parsed["physical_core_count"]
        domains = sysfs_parsed["domains"]
    elif lscpu_parsed:
        logical_cpu_count = lscpu_parsed["logical_cpu_count"]
        physical_core_count = lscpu_parsed["physical_core_count"]
    elif sysfs_parsed:
        logical_cpu_count = sysfs_parsed["logical_cpu_count"]
        physical_core_count = sysfs_parsed["physical_core_count"]

print(
    json.dumps(
        {
            "source": source,
            "logical_cpu_count": logical_cpu_count,
            "physical_core_count": physical_core_count,
            "l3_domain_count": len(domains),
            "domains": domains,
            "lscpu_extended": lscpu_output.strip() or None,
        }
    )
)
PY
}

resolve_ccd_placement() {
    case "$BENCH_CCD_PLACEMENT" in
        custom)
            return 0
            ;;
        same-ccd|cross-ccd)
            ;;
        *)
            echo "BENCH_CCD_PLACEMENT must be one of: custom, same-ccd, cross-ccd (got '$BENCH_CCD_PLACEMENT')" >&2
            return 1
            ;;
    esac

    local topology_json="${1:-}"
    if [ -z "$topology_json" ]; then
        topology_json=$(discover_l3_topology_json)
    fi

    local resolved
    if ! resolved=$(python3 - "$BENCH_CCD_PLACEMENT" "$UPSTREAM_TASKSET" "$CLIENT_TASKSET" "$MEASURED_TASKSET" "$DIRECT_UPSTREAM" "$topology_json" <<'PY'
import json
import re
import sys

placement = sys.argv[1]
explicit_upstream = sys.argv[2].strip()
explicit_client = sys.argv[3].strip()
explicit_measured = sys.argv[4].strip()
direct_upstream = sys.argv[5] == "1"
topology = json.loads(sys.argv[6])

domains = topology.get("domains", [])
if not domains:
    sys.stderr.write(
        f"Error: BENCH_CCD_PLACEMENT='{placement}' requires Linux L3/CCD topology, "
        "but no L3 cache domains were detected (use BENCH_CCD_PLACEMENT=custom or set *_TASKSET explicitly).\n"
    )
    raise SystemExit(1)


def expand_cpu_list(cpu_list: str) -> list[int]:
    cpus: list[int] = []
    seen: set[int] = set()
    for raw_part in cpu_list.split(","):
        part = raw_part.strip()
        if not part:
            continue
        match = re.fullmatch(r"(\d+)-(\d+)(?::(\d+))?", part)
        if match:
            start = int(match.group(1))
            end = int(match.group(2))
            step = int(match.group(3) or "1")
            if step <= 0:
                raise ValueError(f"Invalid step in CPU list '{cpu_list}'")
            seq = range(start, end + 1, step) if start <= end else range(start, end - 1, -step)
            for cpu in seq:
                if cpu not in seen:
                    seen.add(cpu)
                    cpus.append(cpu)
        elif part.isdigit():
            cpu = int(part)
            if cpu not in seen:
                seen.add(cpu)
                cpus.append(cpu)
        else:
            raise ValueError(f"Invalid CPU list entry '{part}' in '{cpu_list}'")
    return cpus


def format_cpu_list(cpus: list[int]) -> str:
    return ",".join(str(cpu) for cpu in cpus)


# Map each physical core representative in each domain to its SMT siblings so
# explicit sibling tasksets also count as occupying that physical core.
domain_core_siblings: list[dict[int, set[int]]] = []
for dom in domains:
    phys = sorted(dom["physical_cores"])
    sib_map: dict[int, set[int]] = {c: {c} for c in phys}
    core_groups = dom.get("core_groups")
    if isinstance(core_groups, list):
        for group in core_groups:
            group_cpus = sorted(int(cpu) for cpu in group)
            if not group_cpus:
                continue
            rep = next((c for c in group_cpus if c in sib_map), group_cpus[0])
            sib_map.setdefault(rep, set()).update(group_cpus)
    domain_core_siblings.append(sib_map)


def touched_domain_indices(cpus: set[int]) -> list[int]:
    return [i for i, dom in enumerate(domains) if cpus & set(dom["logical_cpus"])]


def used_physical_cores_in_domain(dom_idx: int, cpus: set[int]) -> set[int]:
    used = set()
    for phys_core, sibs in domain_core_siblings[dom_idx].items():
        if cpus & sibs:
            used.add(phys_core)
    # Also exclude any physical core ID present directly in cpus
    used |= cpus & set(domains[dom_idx]["physical_cores"])
    return used


explicit_map = {
    "upstream": explicit_upstream,
    "client": explicit_client,
    "measured": explicit_measured,
}
parsed_explicit: dict[str, set[int]] = {}
for role, raw in explicit_map.items():
    if raw:
        try:
            parsed_explicit[role] = set(expand_cpu_list(raw))
        except ValueError as exc:
            sys.stderr.write(f"Error: invalid {role.upper()}_TASKSET '{raw}': {exc}\n")
            raise SystemExit(1)
    else:
        parsed_explicit[role] = set()

active_roles = ["upstream", "client"] if direct_upstream else ["upstream", "client", "measured"]
unset_roles = [role for role in active_roles if not explicit_map[role]]

if not unset_roles:
    if placement == "cross-ccd" and not direct_upstream:
        up_doms = set(touched_domain_indices(parsed_explicit["upstream"]))
        cl_doms = set(touched_domain_indices(parsed_explicit["client"]))
        ms_doms = set(touched_domain_indices(parsed_explicit["measured"]))
        if ms_doms & (up_doms | cl_doms):
            sys.stderr.write(
                "Warning: explicit *_TASKSET variables share L3 domain(s) between traffic and measured proxy; "
                "BENCH_CCD_PLACEMENT=cross-ccd will not override explicit tasksets.\n"
            )
    elif placement == "same-ccd":
        all_doms = set()
        for role in active_roles:
            all_doms.update(touched_domain_indices(parsed_explicit[role]))
        if len(all_doms) > 1:
            sys.stderr.write(
                "Warning: explicit *_TASKSET variables span multiple L3 domains; "
                "BENCH_CCD_PLACEMENT=same-ccd will not override explicit tasksets.\n"
            )
    raise SystemExit(0)

assigned: dict[str, str] = {}

if placement == "same-ccd":
    explicit_dom_indices: list[int] = []
    for role in ("measured", "upstream", "client"):
        for idx in touched_domain_indices(parsed_explicit[role]):
            if idx not in explicit_dom_indices:
                explicit_dom_indices.append(idx)

    if len(explicit_dom_indices) > 1:
        sys.stderr.write(
            "Warning: explicit *_TASKSET variables span multiple L3 domains; "
            "BENCH_CCD_PLACEMENT=same-ccd will not override explicit tasksets and will place unset roles on "
            f"{domains[explicit_dom_indices[0]]['id']}.\n"
        )
        target_idx = explicit_dom_indices[0]
    elif len(explicit_dom_indices) == 1:
        target_idx = explicit_dom_indices[0]
    else:
        target_idx = max(range(len(domains)), key=lambda i: (len(domains[i]["physical_cores"]), -i))

    target_dom = domains[target_idx]
    target_cores = list(target_dom["physical_cores"])
    if not target_cores:
        sys.stderr.write(f"Error: L3 domain {target_dom['id']} has no online physical cores.\n")
        raise SystemExit(1)

    explicit_all_cpus = set().union(*(parsed_explicit[r] for r in active_roles))
    used_cores = used_physical_cores_in_domain(target_idx, explicit_all_cpus)
    free_cores = [c for c in target_cores if c not in used_cores]

    if len(free_cores) >= len(unset_roles):
        if set(unset_roles) == {"upstream", "client", "measured"}:
            n = len(free_cores)
            measured_n = max(1, n // 2)
            rest_n = n - measured_n
            upstream_n = max(1, rest_n // 2)
            client_n = rest_n - upstream_n
            assigned["upstream"] = format_cpu_list(free_cores[:upstream_n])
            assigned["client"] = format_cpu_list(free_cores[upstream_n : upstream_n + client_n])
            assigned["measured"] = format_cpu_list(free_cores[upstream_n + client_n :])
        elif "measured" in unset_roles and len(unset_roles) == 2:
            other = [r for r in unset_roles if r != "measured"][0]
            n = len(free_cores)
            measured_n = (n + 1) // 2
            other_n = n - measured_n
            assigned[other] = format_cpu_list(free_cores[:other_n])
            assigned["measured"] = format_cpu_list(free_cores[other_n:])
        elif len(unset_roles) == 2:
            n = len(free_cores)
            first_n = n // 2
            assigned[unset_roles[0]] = format_cpu_list(free_cores[:first_n])
            assigned[unset_roles[1]] = format_cpu_list(free_cores[first_n:])
        else:
            assigned[unset_roles[0]] = format_cpu_list(free_cores)
    else:
        sys.stderr.write(
            f"Warning: L3 domain {target_dom['id']} has only {len(free_cores)} available physical core(s) "
            f"for {len(unset_roles)} unset role(s); sharing cores within {target_dom['id']}.\n"
        )
        if len(target_cores) == 2 and set(unset_roles) == {"upstream", "client", "measured"}:
            assigned["upstream"] = format_cpu_list([target_cores[0]])
            assigned["client"] = format_cpu_list([target_cores[1]])
            assigned["measured"] = format_cpu_list(target_cores)
        elif len(target_cores) >= len(unset_roles):
            prioritized_cores = free_cores + [c for c in target_cores if c not in free_cores]
            for idx, role in enumerate(unset_roles):
                assigned[role] = format_cpu_list([prioritized_cores[idx % len(prioritized_cores)]])
        else:
            for role in unset_roles:
                assigned[role] = format_cpu_list(target_cores)

elif placement == "cross-ccd":
    if len(domains) < 2:
        sys.stderr.write(
            f"Error: BENCH_CCD_PLACEMENT=cross-ccd requires at least 2 L3/CCD domains, "
            f"but only {len(domains)} was detected.\n"
        )
        raise SystemExit(1)

    if direct_upstream:
        sys.stderr.write(
            "Warning: DIRECT_UPSTREAM=1 does not run a measured proxy; "
            "BENCH_CCD_PLACEMENT=cross-ccd places upstream and client on the first L3 domain.\n"
        )

    up_doms = touched_domain_indices(parsed_explicit["upstream"])
    cl_doms = touched_domain_indices(parsed_explicit["client"])
    ms_doms = touched_domain_indices(parsed_explicit["measured"])

    if explicit_measured:
        if set(ms_doms) >= set(range(len(domains))):
            sys.stderr.write(
                f"Error: explicit MEASURED_TASKSET '{explicit_measured}' spans all available L3 domains; "
                "cannot isolate upstream/client on a separate L3/CCD domain for cross-ccd.\n"
            )
            raise SystemExit(1)
        traffic_candidates = [i for i in range(len(domains)) if i not in ms_doms]
        if not traffic_candidates:
            sys.stderr.write(
                "Error: could not find an L3 domain separate from explicit MEASURED_TASKSET.\n"
            )
            raise SystemExit(1)
        explicit_traffic_doms = [i for i in (up_doms + cl_doms) if i in traffic_candidates]
        traffic_idx = (
            explicit_traffic_doms[0]
            if explicit_traffic_doms
            else max(traffic_candidates, key=lambda i: (len(domains[i]["physical_cores"]), -i))
        )
        if set(ms_doms) & set(up_doms + cl_doms):
            sys.stderr.write(
                "Warning: explicit UPSTREAM_TASKSET/CLIENT_TASKSET overlaps MEASURED_TASKSET's L3 domain; "
                "BENCH_CCD_PLACEMENT=cross-ccd will not override explicit tasksets.\n"
            )
    else:
        explicit_traffic_doms = []
        for idx in up_doms + cl_doms:
            if idx not in explicit_traffic_doms:
                explicit_traffic_doms.append(idx)
        if len(explicit_traffic_doms) > 1:
            sys.stderr.write(
                "Warning: explicit UPSTREAM_TASKSET/CLIENT_TASKSET span multiple L3 domains; "
                "BENCH_CCD_PLACEMENT=cross-ccd will not override explicit tasksets.\n"
            )
        traffic_idx = explicit_traffic_doms[0] if explicit_traffic_doms else 0
        if not direct_upstream:
            excluded_traffic_doms = set(explicit_traffic_doms) if explicit_traffic_doms else {traffic_idx}
            measured_candidates = [i for i in range(len(domains)) if i not in excluded_traffic_doms]
            if not measured_candidates:
                sys.stderr.write(
                    "Error: explicit UPSTREAM_TASKSET/CLIENT_TASKSET span all available L3 domains; "
                    "cannot isolate MEASURED_TASKSET on a separate L3/CCD domain for cross-ccd.\n"
                )
                raise SystemExit(1)
            measured_idx = max(measured_candidates, key=lambda i: (len(domains[i]["physical_cores"]), -i))
            measured_cores = list(domains[measured_idx]["physical_cores"])
            if not measured_cores:
                sys.stderr.write(f"Error: L3 domain {domains[measured_idx]['id']} has no online physical cores.\n")
                raise SystemExit(1)
            assigned["measured"] = format_cpu_list(measured_cores)

    traffic_dom = domains[traffic_idx]
    traffic_cores = list(traffic_dom["physical_cores"])
    if not traffic_cores:
        sys.stderr.write(f"Error: L3 domain {traffic_dom['id']} has no online physical cores.\n")
        raise SystemExit(1)

    used_traffic = used_physical_cores_in_domain(
        traffic_idx, parsed_explicit["upstream"] | parsed_explicit["client"]
    )
    free_traffic = [c for c in traffic_cores if c not in used_traffic]
    unset_traffic = [r for r in ("upstream", "client") if not explicit_map[r]]

    if len(unset_traffic) == 2:
        if len(free_traffic) >= 2:
            up_n = len(free_traffic) // 2
            assigned["upstream"] = format_cpu_list(free_traffic[:up_n])
            assigned["client"] = format_cpu_list(free_traffic[up_n:])
        else:
            sys.stderr.write(
                f"Warning: traffic L3 domain {traffic_dom['id']} has only {len(traffic_cores)} physical core(s); "
                f"upstream and client will share cores on {traffic_dom['id']}.\n"
            )
            assigned["upstream"] = format_cpu_list(traffic_cores)
            assigned["client"] = format_cpu_list(traffic_cores)
    elif len(unset_traffic) == 1:
        role = unset_traffic[0]
        if free_traffic:
            assigned[role] = format_cpu_list(free_traffic)
        else:
            sys.stderr.write(
                f"Warning: no unallocated physical cores left on {traffic_dom['id']} for {role}; "
                f"sharing cores on {traffic_dom['id']}.\n"
            )
            assigned[role] = format_cpu_list(traffic_cores)

for role in ("upstream", "client", "measured"):
    if role in assigned:
        print(f"{role.upper()}_TASKSET\t{assigned[role]}")
PY
    ); then
        return 1
    fi

    local key val
    while IFS=$'\t' read -r key val; do
        case "$key" in
            UPSTREAM_TASKSET)
                if [ -z "$UPSTREAM_TASKSET" ]; then
                    UPSTREAM_TASKSET="$val"
                fi
                ;;
            CLIENT_TASKSET)
                if [ -z "$CLIENT_TASKSET" ]; then
                    CLIENT_TASKSET="$val"
                fi
                ;;
            MEASURED_TASKSET)
                if [ -z "$MEASURED_TASKSET" ]; then
                    MEASURED_TASKSET="$val"
                fi
                ;;
        esac
    done <<<"$resolved"
}

detect_kernel_memory_init_json() {
    python3 - "$BENCH_PROC_CMDLINE_PATH" "$BENCH_PROC_CONFIG_GZ_PATH" <<'PY'
import gzip
import json
import os
import pathlib
import sys

cmdline_path = pathlib.Path(sys.argv[1])
config_gz_path = pathlib.Path(sys.argv[2])

cmdline = ""
cmdline_readable = False
try:
    cmdline = cmdline_path.read_text(encoding="utf-8", errors="replace").strip()
    cmdline_readable = True
except OSError:
    pass

cmdline_init_on_alloc = None
for token in cmdline.split():
    if token.startswith("init_on_alloc="):
        val = token.split("=", 1)[1].lower()
        if val in ("1", "on", "true", "yes", "y", "t"):
            cmdline_init_on_alloc = "1"
        elif val in ("0", "off", "false", "no", "n", "f"):
            cmdline_init_on_alloc = "0"
        else:
            cmdline_init_on_alloc = val

config_default = "unknown"
try:
    with gzip.open(config_gz_path, "rt", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            stripped = line.strip()
            if stripped == "CONFIG_INIT_ON_ALLOC_DEFAULT_ON=y":
                config_default = "y"
                break
            if stripped in ("# CONFIG_INIT_ON_ALLOC_DEFAULT_ON is not set", "CONFIG_INIT_ON_ALLOC_DEFAULT_ON=n"):
                config_default = "n"
                break
except OSError:
    config_default = "unknown"

if not cmdline_readable:
    effective = "unknown"
    source = "unknown"
elif cmdline_init_on_alloc in ("0", "1"):
    effective = cmdline_init_on_alloc
    source = "cmdline"
elif cmdline_init_on_alloc is None and config_default == "y":
    effective = "1"
    source = "kernel_config"
elif cmdline_init_on_alloc is None and config_default == "n":
    effective = "0"
    source = "kernel_config"
else:
    effective = "unknown"
    source = "unknown"

uname_info = os.uname()
uname_str = f"{uname_info.sysname} {uname_info.nodename} {uname_info.release} {uname_info.version} {uname_info.machine}"

print(
    json.dumps(
        {
            "uname": uname_str,
            "cmdline": cmdline if cmdline_readable else None,
            "init_on_alloc": effective,
            "init_on_alloc_source": source,
            "init_on_alloc_cmdline": cmdline_init_on_alloc,
            "config_init_on_alloc_default_on": config_default,
        }
    )
)
PY
}

evaluate_l3_sharing_json() {
    local topology_json="${1:-}"
    if [ -z "$topology_json" ]; then
        topology_json=$(discover_l3_topology_json)
    fi

    python3 - "$topology_json" "$UPSTREAM_TASKSET" "$MEASURED_TASKSET" "$CLIENT_TASKSET" "$DIRECT_UPSTREAM" <<'PY'
import json
import re
import sys

topology = json.loads(sys.argv[1])
upstream_ts = sys.argv[2].strip()
measured_ts = sys.argv[3].strip()
client_ts = sys.argv[4].strip()
direct_upstream = sys.argv[5] == "1"


def expand_cpu_list(cpu_list: str) -> set[int]:
    cpus: set[int] = set()
    for raw_part in cpu_list.split(","):
        part = raw_part.strip()
        if not part:
            continue
        match = re.fullmatch(r"(\d+)-(\d+)(?::(\d+))?", part)
        if match:
            start = int(match.group(1))
            end = int(match.group(2))
            step = int(match.group(3) or "1")
            if step <= 0:
                continue
            seq = range(start, end + 1, step) if start <= end else range(start, end - 1, -step)
            cpus.update(seq)
        elif part.isdigit():
            cpus.add(int(part))
    return cpus


domains = topology.get("domains", [])
if not domains:
    print(
        json.dumps(
            {
                "l3_sharing_status": "unknown",
                "all_roles_single_shared_l3": None,
                "upstream_l3_domains": [],
                "measured_l3_domains": [],
                "client_l3_domains": [],
                "upstream_proxy_client_l3_intersection": [],
                "upstream_proxy_share_l3": None,
                "proxy_client_share_l3": None,
                "upstream_client_share_l3": None,
            }
        )
    )
    raise SystemExit(0)

all_domain_ids = [d["id"] for d in domains]
tasksets = {
    "upstream": upstream_ts,
    "measured": measured_ts,
    "client": client_ts,
}
role_domains: dict[str, list[str]] = {}
role_pinned: dict[str, bool] = {}

for role, ts in tasksets.items():
    if not ts:
        role_domains[role] = list(all_domain_ids)
        role_pinned[role] = False
    else:
        cpus = expand_cpu_list(ts)
        role_domains[role] = [d["id"] for d in domains if cpus & set(d["logical_cpus"])]
        role_pinned[role] = True

active_roles = ["upstream", "client"] if direct_upstream else ["upstream", "measured", "client"]
all_pinned = all(role_pinned[r] for r in active_roles)
has_unknown_pinned_role = any(role_pinned[r] and not role_domains[r] for r in active_roles)
all_single = all(len(role_domains[r]) == 1 for r in active_roles)
common = [
    dom_id
    for dom_id in all_domain_ids
    if all(dom_id in role_domains[r] for r in active_roles)
]

all_roles_single_shared_l3 = bool(all_single and len(common) == 1)
upstream_client_share = bool(set(role_domains["upstream"]) & set(role_domains["client"]))
if direct_upstream:
    upstream_proxy_share = None
    proxy_client_share = None
else:
    upstream_proxy_share = bool(set(role_domains["upstream"]) & set(role_domains["measured"]))
    proxy_client_share = bool(set(role_domains["measured"]) & set(role_domains["client"]))

if has_unknown_pinned_role:
    status = "unknown"
elif all_roles_single_shared_l3:
    status = "same-domain" if all_pinned else "same-domain-unpinned"
elif not all_pinned:
    status = "unpinned"
elif direct_upstream and not upstream_client_share:
    status = "disjoint"
elif not direct_upstream and not (set(role_domains["measured"]) & (set(role_domains["upstream"]) | set(role_domains["client"]))):
    status = "disjoint"
else:
    status = "partial-overlap"

print(
    json.dumps(
        {
            "l3_sharing_status": status,
            "all_roles_single_shared_l3": all_roles_single_shared_l3,
            "upstream_l3_domains": role_domains["upstream"],
            "measured_l3_domains": [] if direct_upstream else role_domains["measured"],
            "client_l3_domains": role_domains["client"],
            "upstream_proxy_client_l3_intersection": common,
            "upstream_proxy_share_l3": upstream_proxy_share,
            "proxy_client_share_l3": proxy_client_share,
            "upstream_client_share_l3": upstream_client_share,
        }
    )
)
PY
}

write_benchmark_metadata() {
    local metadata_path="$1"
    local topology_json="$2"
    local kernel_json="$3"
    local sharing_json="$4"

    mkdir -p "$(dirname "$metadata_path")"

    python3 - \
        "$metadata_path" \
        "$TIMESTAMP" \
        "$RESULT_FILE" \
        "$WORK_DIR" \
        "$BENCH_CCD_PLACEMENT" \
        "$UPSTREAM_TASKSET" \
        "$MEASURED_TASKSET" \
        "$CLIENT_TASKSET" \
        "$DIRECT_UPSTREAM" \
        "$SHARDED_MEASURED_INSTANCES" \
        "$CARGO_PROFILE" \
        "$THREADS_MATRIX" \
        "$CONNECTIONS_MATRIX" \
        "$CLIENTS_MATRIX" \
        "$CLIENT_PROCESSES" \
        "$UPSTREAM_THREADS" \
        "$CLIENT_THREADS" \
        "$UPSTREAM_NODELAY" \
        "$CLIENT_NODELAY" \
        "$CLIENT_PIPELINE_DEPTH" \
        "$CLIENT_COMMAND_MIX" \
        "$NNTPBENCH_ARTICLE_BYTES" \
        "$NNTPBENCH_BODY_BYTES" \
        "$NNTPBENCH_VERIFICATION_POLICY" \
        "$REPEAT_COUNT" \
        "$topology_json" \
        "$kernel_json" \
        "$sharing_json" <<'PY'
import json
import pathlib
import sys

(
    metadata_path,
    timestamp,
    result_file,
    work_dir,
    placement_preset,
    upstream_ts,
    measured_ts,
    client_ts,
    direct_upstream,
    sharded_instances,
    cargo_profile,
    threads_matrix,
    connections_matrix,
    clients_matrix,
    client_processes,
    upstream_threads,
    client_threads,
    upstream_nodelay,
    client_nodelay,
    client_pipeline_depth,
    client_command_mix,
    article_bytes,
    body_bytes,
    verification_policy,
    repeat_count,
    topology_raw,
    kernel_raw,
    sharing_raw,
) = sys.argv[1:]

topology = json.loads(topology_raw)
kernel = json.loads(kernel_raw)
sharing = json.loads(sharing_raw)

placement = {
    "bench_ccd_placement": placement_preset,
    "upstream_taskset": upstream_ts or None,
    "measured_taskset": measured_ts or None,
    "client_taskset": client_ts or None,
    "direct_upstream": direct_upstream == "1",
    "sharded_measured_instances": int(sharded_instances),
}
placement.update(sharing)

manifest = {
    "timestamp": timestamp,
    "result_file": result_file,
    "work_dir": work_dir,
    "placement": placement,
    "topology": topology,
    "kernel": kernel,
    "benchmark_config": {
        "cargo_profile": cargo_profile,
        "threads_matrix": threads_matrix,
        "connections_matrix": connections_matrix,
        "clients_matrix": clients_matrix,
        "client_processes": int(client_processes),
        "upstream_threads": int(upstream_threads),
        "client_threads": int(client_threads),
        "upstream_nodelay": upstream_nodelay == "1",
        "client_nodelay": client_nodelay == "1",
        "client_pipeline_depth": int(client_pipeline_depth),
        "client_command_mix": client_command_mix,
        "nntpbench_article_bytes": int(article_bytes),
        "nntpbench_body_bytes": int(body_bytes),
        "nntpbench_verification_policy": verification_policy,
        "repeat_count": int(repeat_count),
    },
}

pathlib.Path(metadata_path).write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

domains_desc = ", ".join(
    f"{d['id']}=phys[{','.join(str(c) for c in d['physical_cores'])}]"
    for d in topology.get("domains", [])
) or "none"
print(
    f"Placement: preset={placement_preset} "
    f"upstream={upstream_ts or 'unpinned'} "
    f"measured={measured_ts or 'unpinned'} "
    f"client={client_ts or 'unpinned'} "
    f"l3_sharing={sharing['l3_sharing_status']}"
)
print(
    f"Topology: source={topology['source']} "
    f"logical_cpus={topology['logical_cpu_count']} "
    f"physical_cores={topology['physical_core_count']} "
    f"l3_domains={topology['l3_domain_count']} ({domains_desc})"
)
print(
    f"Kernel: init_on_alloc={kernel['init_on_alloc']} "
    f"(source={kernel['init_on_alloc_source']}, config_default={kernel['config_init_on_alloc_default_on']}) "
    f"cmdline={json.dumps(kernel['cmdline'])}"
)
print(f"Metadata: {metadata_path}")
PY
}

main() {
    if [ "$TARGET_ARTICLE_BYTES" -le 0 ]; then
        echo "TARGET_ARTICLE_BYTES must be greater than zero" >&2
        exit 1
    fi

    if [ "$TRANSFER_REPEAT_FACTOR" -le 0 ]; then
        echo "TRANSFER_REPEAT_FACTOR must be greater than zero" >&2
        exit 1
    fi

    if [ "$UPSTREAM_THREADS" -le 0 ]; then
        echo "UPSTREAM_THREADS must be greater than zero" >&2
        exit 1
    fi

    if [ "$CLIENT_THREADS" -le 0 ]; then
        echo "CLIENT_THREADS must be greater than zero" >&2
        exit 1
    fi

    case "$UPSTREAM_NODELAY" in
        0|1) ;;
        *)
            echo "UPSTREAM_NODELAY must be 0 or 1" >&2
            exit 1
            ;;
    esac

    case "$CLIENT_NODELAY" in
        0|1) ;;
        *)
            echo "CLIENT_NODELAY must be 0 or 1" >&2
            exit 1
            ;;
    esac

    if [ "$PROFILE_UPSTREAM" = "1" ] || [ "$PROFILE_MEASURED" = "1" ] || [ "$PROFILE_MEASURED_HEAP" = "1" ]; then
        require_hotlap
    fi

    mkdir -p "$RESULT_DIR" "$WORK_DIR"
    trap cleanup EXIT

    METADATA_FILE=$(resolve_metadata_file)

    local topology_json
    local kernel_json
    local sharing_json
    topology_json=$(discover_l3_topology_json)
    resolve_ccd_placement "$topology_json"
    kernel_json=$(detect_kernel_memory_init_json)
    sharing_json=$(evaluate_l3_sharing_json "$topology_json")

    UPSTREAM_PORT=""
    MEASURED_PORT="$(reserve_port)"
    SCENARIO_TRANSFER_BYTES="$(resolve_transfer_bytes_per_scenario)"

    echo "Scenario target: requests=${REQUESTS_PER_SCENARIO:-0} transfer_bytes=$SCENARIO_TRANSFER_BYTES repeat_factor=$TRANSFER_REPEAT_FACTOR"
    echo "nntpbench_verification_policy=$NNTPBENCH_VERIFICATION_POLICY client_pipeline_depth=$CLIENT_PIPELINE_DEPTH upstream_threads=$UPSTREAM_THREADS client_threads=$CLIENT_THREADS upstream_nodelay=$UPSTREAM_NODELAY client_nodelay=$CLIENT_NODELAY"
    write_benchmark_metadata "$METADATA_FILE" "$topology_json" "$kernel_json" "$sharing_json"

    build_proxy_binary
    build_nntpbench_binary
    ensure_nntpbench_segments_file
    start_upstream

    echo "Writing results to $RESULT_FILE"
    echo "threads,backend_connections,clients,repeat,requests,response_bytes,elapsed_s,client_cpu_s,client_rss_kib,measured_proxy_cpu_s,measured_proxy_rss_kib,mib_s,articles_s" > "$RESULT_FILE"

    if [ "$DIRECT_UPSTREAM" = "1" ]; then
        run_direct_upstream_matrix "$REQUESTS_PER_SCENARIO" "$SCENARIO_TRANSFER_BYTES"
        exit 0
    fi

    local -a threads_values=()
    local -a backend_values=()
    local -a client_values=()
    read -r -a threads_values <<<"$THREADS_MATRIX"
    read -r -a backend_values <<<"$CONNECTIONS_MATRIX"
    read -r -a client_values <<<"$CLIENTS_MATRIX"

    local threads backend_connections clients repeat_index
    for threads in "${threads_values[@]}"; do
        for backend_connections in "${backend_values[@]}"; do
            for clients in "${client_values[@]}"; do
                for repeat_index in $(seq 1 "$REPEAT_COUNT"); do
                    run_measured_scenario \
                        "$threads" \
                        "$backend_connections" \
                        "$clients" \
                        "$repeat_index" \
                        "$REQUESTS_PER_SCENARIO" \
                        "$SCENARIO_TRANSFER_BYTES"
                done
            done
        done
    done

    echo "Results: $RESULT_FILE"
    echo "Metadata: $METADATA_FILE"
    echo "Logs: $WORK_DIR"
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    main "$@"
fi
