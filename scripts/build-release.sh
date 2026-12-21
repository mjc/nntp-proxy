#!/usr/bin/env bash
set -euo pipefail

# ============================================================================
# NNTP Proxy Release Build Script
# ============================================================================
# Builds cross-platform release artifacts for Linux, Windows, and macOS.
#
# Usage:
#   ./scripts/build-release.sh [--macos-only] [--macos-arch ARCH] [VERSION]
#
# Options:
#   --macos-only         Build only macOS artifact(s) on a macOS host without
#                        entering `nix develop .#cross`.
#   --macos-arch ARCH    macOS architecture: aarch64 or x86_64 (defaults to host arch).
#   -h, --help           Show this help text.
#
# Cross-compilation strategy:
#   - Linux (x86_64, aarch64): cargo-zigbuild with Zig linker
#   - Windows (x86_64): cargo-zigbuild with Zig linker + ring crypto
#   - macOS (native arch): sanitized host build using Apple's Xcode/CLT SDK and
#                          /usr/bin/clang (no Nix NIX_LDFLAGS/SDKROOT or devenv
#                          RUSTFLAGS="-C target-cpu=native").
#
# All targets use rustls with ring, which requires a C toolchain.
# ============================================================================

MACOS_ONLY=false
MACOS_ARCH=""
VERSION=""

usage() {
    cat <<'EOF'
Usage: ./scripts/build-release.sh [--macos-only] [--macos-arch ARCH] [VERSION]

Options:
  --macos-only       Build only macOS artifact on a macOS host without
                     entering `nix develop .#cross`.
  --macos-arch ARCH  macOS architecture: aarch64 or x86_64 (defaults to host arch).
  -h, --help         Show this help text.
EOF
}

ORIG_ARGS=("$@")
while [ $# -gt 0 ]; do
    case "$1" in
        --macos-only)
            MACOS_ONLY=true
            shift
            ;;
        --macos-arch)
            if [ $# -lt 2 ]; then
                echo "Error: --macos-arch requires a value (aarch64 or x86_64)." >&2
                exit 1
            fi
            MACOS_ARCH="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            break
            ;;
        -*)
            echo "Error: Unknown option '$1'." >&2
            usage >&2
            exit 1
            ;;
        *)
            if [ -n "$VERSION" ]; then
                echo "Error: Unexpected extra argument '$1'." >&2
                usage >&2
                exit 1
            fi
            VERSION="$1"
            shift
            ;;
    esac
done

if [ $# -gt 0 ]; then
    if [ -n "$VERSION" ] || [ $# -gt 1 ]; then
        echo "Error: Expected at most one VERSION argument." >&2
        usage >&2
        exit 1
    fi
    VERSION="$1"
fi

if [ -n "$MACOS_ARCH" ]; then
    case "$MACOS_ARCH" in
        aarch64|x86_64) ;;
        *)
            echo "Error: Invalid --macos-arch '$MACOS_ARCH'. Expected aarch64 or x86_64." >&2
            exit 1
            ;;
    esac
fi

# Check for jq if version argument is not provided
if [ -z "$VERSION" ]; then
    if ! command -v jq &> /dev/null; then
        echo "Error: jq is required but not installed. Please install jq to continue." >&2
        exit 1
    fi
    VERSION=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].version')
fi

# Validate VERSION to prevent directory traversal attacks
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([+-][a-zA-Z0-9._-]+)?$ ]]; then
    echo "Error: Invalid version format '$VERSION'. Expected semver format (e.g., 1.0.0)." >&2
    exit 1
fi

# Detect host platform
HOST_OS=$(uname -s | tr '[:upper:]' '[:lower:]')
HOST_ARCH=$(uname -m)

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

# ============================================================================
# Helper Functions
# ============================================================================

log_info() {
    echo -e "${BLUE}ℹ${NC} $1"
}

log_success() {
    echo -e "${GREEN}✅${NC} $1"
}

log_warn() {
    echo -e "${YELLOW}⚠️${NC}  $1"
}

log_error() {
    echo -e "${RED}❌${NC} $1"
}

BUILT_ARTIFACTS=()

build_linux_target() {
    local target=$1
    local arch=$2
    local artifact_path="release/v$VERSION/nntp-proxy-v$VERSION-$arch-linux.tar.gz"

    log_info "Building for $target..."
    $BUILD_CMD build --release --locked --target "$target" --bin nntp-proxy
    tar -czf "$artifact_path" \
        -C "target/$target/release" nntp-proxy
    BUILT_ARTIFACTS+=("$artifact_path")
    log_success "Built $arch Linux artifact"
}

build_windows_target() {
    local target=$1
    local arch=$2
    local artifact_path="release/v$VERSION/nntp-proxy-v$VERSION-$arch-windows.zip"

    log_info "Building for $target..."
    $BUILD_CMD build --release --locked --target "$target" --bin nntp-proxy
    (cd "target/$target/release" && \
     zip "../../../$artifact_path" \
         nntp-proxy.exe)
    BUILT_ARTIFACTS+=("$artifact_path")
    log_success "Built $arch Windows artifact"
}

verify_macos_binary() {
    local binary=$1
    local otool_libs otool_load nix_dylibs nix_rpaths

    otool_libs=$(/usr/bin/otool -arch all -L "$binary")
    nix_dylibs=$(printf '%s\n' "$otool_libs" | awk '$1 ~ /^\/nix\/store\// {print $1}')
    if [ -n "$nix_dylibs" ]; then
        log_error "macOS binary links against /nix/store dylib(s):"
        echo "$nix_dylibs" >&2
        exit 1
    fi

    otool_load=$(/usr/bin/otool -arch all -l "$binary")
    nix_rpaths=$(printf '%s\n' "$otool_load" | awk '
        /cmd LC_RPATH/ { in_rpath = 1; next }
        in_rpath && $1 == "path" {
            if ($2 ~ /^\/nix\/store\//) print $2
            in_rpath = 0
        }
    ')
    if [ -n "$nix_rpaths" ]; then
        log_error "macOS binary contains /nix/store LC_RPATH entry/entries:"
        echo "$nix_rpaths" >&2
        exit 1
    fi
}

build_macos_target() {
    local target=$1
    local cargo_bin rustc_bin sysroot developer_dir sdkroot deploy_target
    local -a clean_env

    cargo_bin=$(command -v cargo)
    rustc_bin=$(command -v rustc)
    sysroot=$("$rustc_bin" --print sysroot)

    if [ ! -d "$sysroot/lib/rustlib/$target/lib" ]; then
        log_error "Rust target '$target' is not installed in $rustc_bin."
        log_info "Install it with 'rustup target add $target', run without --macos-only to enter 'nix develop .#cross', or pass --macos-arch."
        exit 1
    fi

    # Resolve Xcode/CLT paths with Nix SDK overrides cleared so -liconv binds
    # to Apple's libiconv.tbd (/usr/lib/libiconv.2.dylib) instead of Nix's store.
    developer_dir=$(env -u DEVELOPER_DIR -u SDKROOT /usr/bin/xcode-select -p)
    sdkroot=$(env -u DEVELOPER_DIR -u SDKROOT /usr/bin/xcrun --show-sdk-path)
    if [ ! -e "$sdkroot/usr/lib/libiconv.tbd" ]; then
        log_error "Apple SDK at '$sdkroot' does not provide usr/lib/libiconv.tbd."
        exit 1
    fi

    deploy_target="${MACOSX_DEPLOYMENT_TARGET:-14.0}"

    clean_env=(
        "HOME=$HOME"
        "TMPDIR=${TMPDIR:-/tmp}"
        "TERM=${TERM:-xterm}"
        "CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}"
        "RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}"
        "CARGO_TERM_COLOR=${CARGO_TERM_COLOR:-auto}"
        "PATH=/usr/bin:/bin:/usr/sbin:/sbin"
        "DEVELOPER_DIR=$developer_dir"
        "SDKROOT=$sdkroot"
        "MACOSX_DEPLOYMENT_TARGET=$deploy_target"
        "RUSTC=$rustc_bin"
        "CC=/usr/bin/clang"
        "CXX=/usr/bin/clang++"
        "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=/usr/bin/clang"
        "CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER=/usr/bin/clang"
    )
    if [ -n "${USER:-}" ]; then
        clean_env+=("USER=$USER")
    fi

    # Build under env -i so devenv's RUSTFLAGS="-C target-cpu=native", flake's
    # mingw RUSTFLAGS, NIX_LDFLAGS, and Nix compiler wrappers cannot leak in.
    log_info "Building for $target with Apple SDK ($sdkroot, minos $deploy_target)..."
    env -i "${clean_env[@]}" "$cargo_bin" build --release --locked --target "$target" --bin nntp-proxy
    verify_macos_binary "target/$target/release/nntp-proxy"
}

build_macos_artifacts() {
    local arch="$MACOS_ARCH"
    if [ -z "$arch" ]; then
        case "$HOST_ARCH" in
            arm64|aarch64) arch="aarch64" ;;
            x86_64) arch="x86_64" ;;
            *)
                log_error "Unsupported macOS host architecture '$HOST_ARCH'; pass --macos-arch aarch64 or x86_64."
                exit 1
                ;;
        esac
    fi

    local target="${arch}-apple-darwin"
    local output_bin="target/$target/release/nntp-proxy"
    local archive_name="nntp-proxy-v$VERSION-$arch-darwin.tar.gz"

    log_info "Building macOS $arch artifact..."
    build_macos_target "$target"

    if { [ "$arch" = "aarch64" ] && { [ "$HOST_ARCH" = "arm64" ] || [ "$HOST_ARCH" = "aarch64" ]; }; } || \
       { [ "$arch" = "x86_64" ] && [ "$HOST_ARCH" = "x86_64" ]; }; then
        local verified_version
        verified_version="$("$output_bin" --version)"
        log_info "Verified binary version: $verified_version"
    fi

    local artifact_path="release/v$VERSION/$archive_name"
    tar -czf "$artifact_path" \
        -C "$(dirname "$output_bin")" "$(basename "$output_bin")"
    BUILT_ARTIFACTS+=("$artifact_path")

    log_success "Built macOS $arch artifact"
}

# ============================================================================
# Main Build Process
# ============================================================================

echo "════════════════════════════════════════════════════════════════════════"
echo "  NNTP Proxy Release Build"
echo "  Version: $VERSION"
echo "  Host: $HOST_OS-$HOST_ARCH"
echo "════════════════════════════════════════════════════════════════════════"
echo ""

if [ "$MACOS_ONLY" = true ] && [ "$HOST_OS" != "darwin" ]; then
    log_error "--macos-only requires a macOS host."
    exit 1
fi

# Enter cross-compilation environment if needed (Linux/Windows targets).
# Clear inherited dev-shell RUSTFLAGS (e.g. -C target-cpu=native) so release
# binaries stay portable.
if [ "$MACOS_ONLY" = false ]; then
    if [ -z "${NNTP_PROXY_CROSS_SHELL:-}" ] || [ ! -f "/tmp/.in-nix-cross-env" ]; then
        log_info "Entering Nix cross-compilation environment..."
        touch /tmp/.in-nix-cross-env
        exec env -u RUSTFLAGS -u CARGO_BUILD_RUSTFLAGS \
            -u CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS \
            -u CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS \
            -u CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS \
            -u CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER \
            -u CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER \
            -u LIBRARY_PATH \
            nix develop .#cross -c "$0" ${ORIG_ARGS[@]+"${ORIG_ARGS[@]}"}
    fi
fi

log_info "Using Rust toolchain: $(rustc --version)"
echo ""

# Create release directory
mkdir -p "release/v$VERSION"

if [ "$MACOS_ONLY" = false ]; then
    # Determine build command
    if command -v cargo-zigbuild &> /dev/null; then
        BUILD_CMD="cargo-zigbuild"
        log_info "Using cargo-zigbuild for cross-compilation"
    else
        BUILD_CMD="cargo"
        log_warn "cargo-zigbuild not found, using regular cargo (may fail for cross-compilation)"
    fi
    echo ""

    # ========================================================================
    # Build Targets
    # ========================================================================

    # Linux targets (always build with cargo-zigbuild)
    build_linux_target "x86_64-unknown-linux-gnu" "x86_64"
    build_linux_target "aarch64-unknown-linux-gnu" "aarch64"

    # Windows target (cargo-zigbuild with ring crypto)
    build_windows_target "x86_64-pc-windows-gnu" "x86_64"
fi

# macOS targets (only on macOS host, using sanitized Apple SDK + /usr/bin/clang)
if [[ "$HOST_OS" == "darwin" ]]; then
    build_macos_artifacts
else
    echo ""
    log_warn "Skipping macOS targets (require macOS host for native compilation)"
    log_info "To build macOS binaries, run this script on a macOS machine."
fi

# ============================================================================
# Summary
# ============================================================================

echo ""
echo "════════════════════════════════════════════════════════════════════════"
log_success "Release build complete!"
echo ""
echo "  Version: $VERSION"
echo "  Output directory: release/v$VERSION/"
echo ""
echo "Built artifacts (this run):"
if [ "${#BUILT_ARTIFACTS[@]}" -eq 0 ]; then
    echo "  • (none)"
else
    for artifact in "${BUILT_ARTIFACTS[@]}"; do
        artifact_size=$(ls -lh "$artifact" | awk '{print $5}')
        printf "  • %s (%s)\n" "$artifact" "$artifact_size"
    done
fi
echo "════════════════════════════════════════════════════════════════════════"

# Clean up the cross-env marker if this run entered it
if [ "$MACOS_ONLY" = false ]; then
    rm -f /tmp/.in-nix-cross-env
fi
