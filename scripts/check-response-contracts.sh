#!/usr/bin/env bash
# Compile the real private capability contracts and verify that the invalid
# programs fail for the intended ownership or coordinate rule.
set -euo pipefail
export CARGO_TERM_COLOR=never

cd "$(dirname "$0")/.."
log_dir=target/response-contracts
mkdir -p "$log_dir"

cargo rustc --lib -- --cfg response_contract --emit=metadata >"$log_dir/positive.log" 2>&1
echo "PASS: positive controls"

check_failure() {
    local name=$1
    local code=$2
    local needle=$3
    shift 3
    if cargo rustc --lib -- --cfg response_contract --cfg "response_contract=\"$name\"" --emit=metadata \
        >"$log_dir/$name.log" 2>&1; then
        echo "FAIL: $name unexpectedly compiled"
        exit 1
    fi
    test "$(rg -o "error\\[E[0-9]+\\]" "$log_dir/$name.log" | sort -u)" = "error[$code]"
    rg -q "$needle" "$log_dir/$name.log"
    echo "PASS: $name rejected with $code"
}

check_failure append_twice E0382 permit
check_failure append_alias E0499 buffer
check_failure response_twice E0502 response
check_failure exchange_twice E0382 exchange
check_failure classified_buffer_reuse E0382 buffer
check_failure chunk_coordinate E0308 ChunkConsumed
check_failure exchange_constructor E0624 'associated function `new` is private'
check_failure validated_view_mutation E0502 'cannot borrow `bytes` as mutable'
check_failure validated_storage_reuse E0505 'cannot move out of `article` because it is borrowed'
check_failure article_layout_rebind E0451 private
check_failure article_layout_message_id_rebind E0616 'field `message_id` of struct `.*ArticleLayout` is private'
check_failure availability_coordinate E0308 GlobalBlockIndex
check_failure pipeline_window_guard_move E0382 guard_a

# Compile misuse from a sibling of the real handlers. A failure elsewhere
# cannot satisfy the test. Each annotated expression needs its own diagnostic.
check_reader_access() {
    local source=src/session/handlers/reader_contracts.rs
    local log=$log_dir/reader_access.log
    local line code
    if cargo rustc --lib --message-format short -- --cfg response_contract \
        --cfg 'response_contract="reader_access"' --emit=metadata >"$log" 2>&1; then
        echo "FAIL: unframed reads unexpectedly compiled"
        exit 1
    fi
    awk -v host_os="$(uname -s)" '
        /\/\/~ E[0-9]+/ || (host_os == "Linux" && /\/\/~linux E[0-9]+/) {print NR, $NF}
    ' "$source" >"$log_dir/expected"
    test -s "$log_dir/expected"
    while read -r line code; do
        if ! grep -Eq "^$source:$line:[0-9]+: error\\[$code\\]" "$log"; then
            echo "FAIL: expected $code at $source:$line"
            cat "$log"
            exit 1
        fi
    done <"$log_dir/expected"
    echo "PASS: handler access rejected at every annotated expression"
}

check_reader_access
