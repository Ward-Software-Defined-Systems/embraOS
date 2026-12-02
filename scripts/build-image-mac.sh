#!/bin/bash
# The embraOS image on a Mac: the build runs in a Linux container.
#
# Usage:
#   ./scripts/build-image-mac.sh <x86_64|aarch64> --storage-engine <fjall|rocksdb>
#   ./scripts/build-image-mac.sh <x86_64|aarch64> --buildroot-only
#
# The image's programs link against its own glibc with the toolchain that
# Buildroot builds first, so cargo runs where Buildroot runs: in Docker's
# ubuntu:24.04 container, which runs scripts/build-image.sh (x86_64) or
# scripts/build-image-aarch64.sh (aarch64). The web console's bundle is
# built here first, with trunk: wasm is the same on any host, the container
# has no trunk, and the bundle is read back here for this Mac's directories
# (EMBRA_WEB_UI_BUILT=1 tells the image script it is built). Docker's
# platform is the Mac's own: linux/amd64 on an Intel Mac, linux/arm64 on
# Apple Silicon.
#
# The checkout is bind-mounted at /work; the images land in output/images.
# A checkout that is a git worktree has a file for .git, which names its
# repository's directory outside the checkout: that directory is mounted
# too, at its own path, or git finds no repository in /work and the release
# stamp no commit.
# Four named volumes keep what the build writes on the Docker VM's own
# filesystem (on the bind mount, a Buildroot tree exhausts the macOS file
# provider's descriptors, "Too many open files"): the Buildroot tree
# (embraos-br-<arch>), cargo's target directory (embraos-target-<arch>),
# and cargo's and rustup's homes (embraos-cargo, embraos-rustup).
#
# Needs: Docker (OrbStack or Docker Desktop), and for the bundle rustup with
# the wasm32-unknown-unknown target and trunk (`cargo install trunk --locked`).
# JOBS=<n> reaches the container's build (the Buildroot parallelism).
#
# Written for macOS's /bin/bash 3.2.

set -euo pipefail

usage() {
    echo "Usage: $0 <x86_64|aarch64> --storage-engine <fjall|rocksdb>" >&2
    echo "       $0 <x86_64|aarch64> --buildroot-only" >&2
    exit 2
}

[ $# -ge 1 ] || usage
ARCH="$1"
shift
case "$ARCH" in
    x86_64) SCRIPT=build-image.sh ;;
    aarch64) SCRIPT=build-image-aarch64.sh ;;
    *) echo "ERROR: unknown architecture: $ARCH (x86_64 or aarch64)" >&2; usage ;;
esac
BUILDROOT_ONLY=false
for arg in ${1+"$@"}; do
    [ "$arg" = --buildroot-only ] && BUILDROOT_ONLY=true
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
GIT_COMMON=""
if [ -f "$ROOT/.git" ]; then
    GIT_COMMON="$(git -C "$ROOT" rev-parse --path-format=absolute --git-common-dir)"
fi

command -v docker >/dev/null 2>&1 || {
    echo "ERROR: docker not found: the build runs in a Linux container." >&2
    echo "  Install OrbStack (https://orbstack.dev) or Docker Desktop, and start it." >&2
    exit 1
}

# shellcheck source=scripts/lib/image-common.sh
source "$ROOT/scripts/lib/image-common.sh"

if [ "$BUILDROOT_ONLY" = false ]; then
    # The build host's directories stay out of the web bundle: rustc is
    # handed a stand-in for each (scripts/lib/build-paths.sh), and the
    # bundle is read back here, the one place that knows this Mac's
    # directories.
    export_builder_path_remaps "$ROOT"
    echo "=== Step 0.5: Build embra-web frontend (Trunk → WASM), on the Mac ==="
    if ! command -v trunk >/dev/null 2>&1; then
        echo "ERROR: trunk not found (needed for the embra-web frontend)" >&2
        echo "  Install it with:" >&2
        echo "    rustup target add wasm32-unknown-unknown" >&2
        echo "    cargo install trunk --locked" >&2
        exit 1
    fi
    rustup target add wasm32-unknown-unknown
    # --locked: the frontend has a lockfile of its own
    # (crates/embra-web-ui/Cargo.lock).
    (cd crates/embra-web-ui && trunk build --release --locked)
    assert_bundle_names_no_builder_dir "$ROOT" crates/embra-web-ui/dist
fi

# The container's side: Ubuntu's build packages (docs/BUILD/QUICK-START.md),
# rustup once into its volume (the checkout's rust-toolchain.toml then
# installs the pinned compiler), git told that the bind-mounted checkout,
# owned by the Mac's user, is safe to read (the release stamp names its
# commit), and the image script.
INNER='set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y build-essential gcc g++ unzip xz-utils bc cpio rsync wget curl ca-certificates \
    python3 file git protobuf-compiler clang libclang-dev qemu-utils dosfstools libcrypt-dev \
    libelf-dev libssl-dev openssl genext2fs
export PATH="/root/.cargo/bin:$PATH"
if [ ! -x /root/.cargo/bin/rustup ]; then
    curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
fi
git config --global --add safe.directory /work
git config --global --add safe.directory /work/buildroot-src
script="$1"
shift
exec "./scripts/$script" ${1+"$@"}'

echo "=== The build, in a Linux container (ubuntu:24.04) ==="
docker run --rm \
    -v "$ROOT":/work -w /work \
    ${GIT_COMMON:+-v "$GIT_COMMON:$GIT_COMMON"} \
    -v "embraos-br-$ARCH":/work/buildroot-src \
    -v "embraos-target-$ARCH":/work/target \
    -v embraos-cargo:/root/.cargo \
    -v embraos-rustup:/root/.rustup \
    -e EMBRA_WEB_UI_BUILT=1 -e FORCE_UNSAFE_CONFIGURE=1 -e "JOBS=${JOBS:-}" \
    ubuntu:24.04 bash -c "$INNER" build "$SCRIPT" ${1+"$@"}

echo "=== Done: the images are in $ROOT/output/images ==="
