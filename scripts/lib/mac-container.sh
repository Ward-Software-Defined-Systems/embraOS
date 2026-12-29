#!/bin/bash
# The image build handed to a Linux container: what scripts/build-image.sh
# does on a Mac, and on any host under EMBRA_BUILD_IN_CONTAINER=1.
#
# build_in_linux_container <arch> <buildroot only: true|false> <storage engine, or empty>
#
# The image's programs link against its own glibc with the toolchain that
# Buildroot builds first, so cargo runs where Buildroot runs: in Docker's
# ubuntu:24.04 container, which runs scripts/build-image.sh again with what
# was asked. The web console's bundle is built here first, with trunk: wasm is
# the same on any host, the container has no trunk, and the bundle is read
# back here for this host's directories (EMBRA_WEB_UI_BUILT=1 tells the image
# script it is built). Docker's platform is the host's own: linux/amd64 on an
# Intel Mac, linux/arm64 on Apple Silicon.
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
# The build's knobs that are set here reach the container's build
# (CONTAINER_KNOBS). BUILDROOT_DIR does not: the container's tree is its
# volume.
#
# Needs: Docker (OrbStack or Docker Desktop), and for the bundle rustup with
# the wasm32-unknown-unknown target and trunk (`cargo install trunk --locked`).
#
# Written for macOS's /bin/bash 3.2, and it sources scripts/lib/build-paths.sh
# alone.

# The knobs scripts/build-image.sh and scripts/lib/image-common.sh read from
# the environment, each handed to the container when it is set here.
CONTAINER_KNOBS="JOBS BUILDROOT_VERSION BUILDROOT_COMMIT LINUX_KERNEL_VERSION RUST_TOOLCHAIN_VERSION KERNEL_MIRROR RUST_DIST_BASE EMBED_BASE EMBED_MODEL_REPO EMBED_MODEL_NAME"

build_in_linux_container() {
    local arch="$1" buildroot_only="$2" engine="$3" root git_common="" only="" knob is_set inner
    local knobs=()
    root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
    cd "$root"
    if [ -f "$root/.git" ]; then
        git_common="$(git -C "$root" rev-parse --path-format=absolute --git-common-dir)"
    fi

    command -v docker >/dev/null 2>&1 || {
        echo "ERROR: docker not found: the build runs in a Linux container." >&2
        echo "  Install OrbStack (https://orbstack.dev) or Docker Desktop, and start it." >&2
        exit 1
    }

    # shellcheck source=scripts/lib/build-paths.sh
    source "$root/scripts/lib/build-paths.sh"

    if [ "$buildroot_only" = false ]; then
        # The build host's directories stay out of the web bundle: rustc is
        # handed a stand-in for each (scripts/lib/build-paths.sh), and the
        # bundle is read back here, the one place that knows this host's
        # directories.
        export_builder_path_remaps "$root"
        echo "=== Step 0.5: Build embra-web frontend (Trunk → WASM), on this host ==="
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
        assert_bundle_names_no_builder_dir "$root" crates/embra-web-ui/dist
    else
        only=1
    fi

    for knob in $CONTAINER_KNOBS; do
        eval "is_set=\${$knob+set}"
        if [ -n "$is_set" ]; then
            eval "knobs+=(-e \"$knob=\${$knob}\")"
        fi
    done

    # The container's side: Ubuntu's build packages (docs/BUILD/QUICK-START.md),
    # rustup once into its volume (the checkout's rust-toolchain.toml then
    # installs the pinned compiler), git told that the bind-mounted checkout,
    # owned by this host's user, is safe to read (the release stamp names its
    # commit), and the image script.
    inner='set -euo pipefail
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
exec ./scripts/build-image.sh ${1+"$@"}'

    echo "=== The build, in a Linux container (ubuntu:24.04) ==="
    docker run --rm \
        -v "$root":/work -w /work \
        ${git_common:+-v "$git_common:$git_common"} \
        -v "embraos-br-$arch":/work/buildroot-src \
        -v "embraos-target-$arch":/work/target \
        -v embraos-cargo:/root/.cargo \
        -v embraos-rustup:/root/.rustup \
        -e EMBRA_WEB_UI_BUILT=1 -e FORCE_UNSAFE_CONFIGURE=1 \
        ${knobs[@]+"${knobs[@]}"} \
        ubuntu:24.04 bash -c "$inner" build --arch "$arch" \
        ${only:+--buildroot-only} ${engine:+--storage-engine "$engine"}

    echo "=== Done: the images are in $root/output/images ==="
}
