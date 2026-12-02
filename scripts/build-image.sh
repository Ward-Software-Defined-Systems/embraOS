#!/bin/bash
# Full build: Rust binaries → initramfs → Buildroot → disk image
#
# Usage:
#   ./scripts/build-image.sh --storage-engine <fjall|rocksdb>
#   ./scripts/build-image.sh --buildroot-only
#
# --storage-engine selects the WardSONDB backend baked into the embrad binary.
# The choice is locked into the DATA partition on first boot via WardSONDB's
# .engine marker file — switching engines later requires wiping DATA.
#
# NOTE: Steps 0.5-3.5 (frontend + Rust cross-compile + initramfs + in-OS Rust
#       toolchain stage) work on macOS. Step 4 (Buildroot) requires a Linux
#       host. On macOS (Intel or Apple Silicon — Apple Silicon uses the
#       parallel build-image-aarch64.sh flow), use Docker:
#
#   ./scripts/build-image.sh --storage-engine rocksdb   # outer call bakes engine
#   docker run --rm -v "$PWD":/work -v embraos-br-x86_64:/work/buildroot-src \
#     -w /work ubuntu:24.04 bash -c \
#     "apt-get update && apt-get install -y build-essential gcc g++ \
#      unzip bc cpio rsync wget curl xz-utils python3 file git dosfstools qemu-utils libelf-dev && \
#      FORCE_UNSAFE_CONFIGURE=1 ./scripts/build-image.sh --buildroot-only"
#
#   (The named volume keeps the Buildroot tree on the Docker VM's native
#    filesystem: building it on the bind mount exhausts the macOS file
#    provider's fd pool — "Too many open files".)
#
# libelf-dev is needed for the kernel's tools/objtool (ORC unwinder + stack
# validation, mostly x86_64). A typical dev Ubuntu host has it system-wide,
# which is why the canonical Linux build never tripped on it; a fresh
# ubuntu:24.04 container doesn't, so it has to be in the apt-get list.

set -euo pipefail

# Buildroot release pin. The tree builds on this release alone: the firmware
# family check, the kernel-headers series the defconfigs name and the patches
# under buildroot/patches/ are written for it. BUILDROOT_VERSION names another
# checkout, for a port to a newer release.
BUILDROOT_VERSION="${BUILDROOT_VERSION:-2026.02.1}"


# macOS-compatible nproc
nproc_compat() {
    if command -v nproc &>/dev/null; then
        nproc
    else
        sysctl -n hw.ncpu
    fi
}

# Parallel build jobs for Buildroot. Defaults to all cores. Lower it on a
# memory-constrained host: Buildroot's GCC + musl toolchain bootstrap can
# OOM with many concurrent compilers in a small Docker VM (e.g. OrbStack's
# 4 GB default), and WPE WebKit's compile is heavier still (a WebCore
# unified-source bundle compiles in a 3 GiB process, the heaviest in 5;
# the figures are in docs/BUILD/AARCH64-BUILD.md). The value reaches the
# make-based packages through make's jobserver and the cmake ones (WebKit,
# LLVM) through BR2_JLEVEL on the make line below: Buildroot runs a cmake
# package's ninja at -j$(PARALLEL_JOBS), which BR2_JLEVEL=0 in the .config
# sets to nproc+1 whatever the top-level -j says, and ninja ignores make
# 4.3's pipe-style jobserver. The meson packages (Mesa, libinput) run
# ninja at its own default, nproc+2; their compiles are small.
# Pass through Docker with:  docker run -e JOBS=4 ...
JOBS="${JOBS:-$(nproc_compat)}"

BUILDROOT_ONLY=false
STORAGE_ENGINE=""
while [ $# -gt 0 ]; do
    case "$1" in
        --buildroot-only)
            BUILDROOT_ONLY=true
            shift
            ;;
        --storage-engine)
            STORAGE_ENGINE="${2:-}"
            shift 2
            ;;
        *)
            echo "ERROR: unknown argument: $1" >&2
            echo "Usage: $0 --storage-engine <fjall|rocksdb> [--buildroot-only]" >&2
            exit 2
            ;;
    esac
done

if [ "$BUILDROOT_ONLY" = false ]; then
    if [ -z "$STORAGE_ENGINE" ]; then
        echo "ERROR: --storage-engine <fjall|rocksdb> is required" >&2
        exit 2
    fi
    case "$STORAGE_ENGINE" in
        fjall|rocksdb) ;;
        *)
            echo "ERROR: --storage-engine must be 'fjall' or 'rocksdb', got '$STORAGE_ENGINE'" >&2
            exit 2
            ;;
    esac
    export EMBRA_STORAGE_ENGINE="$STORAGE_ENGINE"
    echo "=== embraOS build: storage engine = $STORAGE_ENGINE ==="
elif [ -n "$STORAGE_ENGINE" ]; then
    echo "WARNING: --storage-engine ignored with --buildroot-only (Rust not rebuilt;" >&2
    echo "         engine taken from the previously-baked embrad binary)" >&2
fi

# What both image scripts share: the pins and the post-Buildroot checks (#43).
# shellcheck source=scripts/lib/image-common.sh
source "$(cd "$(dirname "$0")" && pwd)/lib/image-common.sh"
# The defconfig names the pinned kernel and its headers series, or the build
# stops here, before anything is compiled.
assert_kernel_pin_in_defconfig buildroot/configs/embraos_x86_64_defconfig
# The builder's own certificate authorities (Imported_CAs/) are checked here,
# before anything is compiled: a file that cannot be baked stops the build
# now, and what will be trusted is listed (scripts/lib/imported-cas.sh).
imported_cas_check "$(cd "$(dirname "$0")/.." && pwd)" "$(command -v openssl || true)"
# --buildroot-only reuses the binaries and the release stamp of the last full
# build; without the stamp post_build.sh would stop inside Buildroot.
if [ "$BUILDROOT_ONLY" = true ] && [ ! -f target/x86_64-unknown-linux-musl/release/embraos-release ]; then
    echo "ERROR: --buildroot-only needs the release stamp of a full build:" >&2
    echo "       target/x86_64-unknown-linux-musl/release/embraos-release (run with --storage-engine first)" >&2
    exit 1
fi

if [ "$BUILDROOT_ONLY" = false ]; then
    # Musl cross-toolchain. Ubuntu's musl-tools wraps the host gcc and pulls in
    # a glibc-linked libstdc++ that won't link against musl — we need the self-
    # contained musl.cc toolchain for both C and C++ compilation.
    MUSL_CROSS="${MUSL_CROSS:-/opt/x86_64-linux-musl-cross}"
    if [ ! -x "$MUSL_CROSS/bin/x86_64-linux-musl-gcc" ]; then
        echo "ERROR: musl cross-toolchain not found at $MUSL_CROSS" >&2
        echo "  Install it with:" >&2
        echo "    cd /tmp && curl -LO https://musl.cc/x86_64-linux-musl-cross.tgz" >&2
        echo "    sudo tar -xzf x86_64-linux-musl-cross.tgz -C /opt" >&2
        exit 1
    fi
    export PATH="$MUSL_CROSS/bin:$PATH"
    export CC_x86_64_unknown_linux_musl=x86_64-linux-musl-gcc
    export CXX_x86_64_unknown_linux_musl=x86_64-linux-musl-g++
    export AR_x86_64_unknown_linux_musl=x86_64-linux-musl-ar
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=x86_64-linux-musl-gcc
    # The build host's directories stay out of the programs and the web
    # bundle: rustc is handed a stand-in for each, by trunk's cargo and by
    # the cross-build alike (scripts/lib/build-paths.sh).
    export_builder_path_remaps "$(cd "$(dirname "$0")/.." && pwd)"

    # Build the Leptos/WASM frontend BEFORE the cargo cross-build so
    # embra-web can embed crates/embra-web-ui/dist via rust-embed. This
    # is host/CI-only (no Node in the image; assets ride inside the
    # static musl binary).
    echo "=== Step 0.5: Build embra-web frontend (Trunk → WASM) ==="
    if ! command -v trunk &>/dev/null; then
        echo "ERROR: trunk not found (needed for the embra-web frontend)" >&2
        echo "  Install it with:" >&2
        echo "    rustup target add wasm32-unknown-unknown" >&2
        echo "    cargo install trunk --locked" >&2
        exit 1
    fi
    rustup target add wasm32-unknown-unknown
    # --locked: the frontend has a lockfile of its own
    # (crates/embra-web-ui/Cargo.lock). When it no longer matches its
    # manifest the build stops here; commit the lock first.
    (cd crates/embra-web-ui && trunk build --release --locked)

    echo "=== Step 1: Build Rust binaries (musl static) ==="
    rustup target add x86_64-unknown-linux-musl
    # --locked: the image is built from the committed Cargo.lock. A lock
    # that no longer matches a manifest stops the build instead of being
    # re-resolved here (the storage pins ride on it).
    cargo build --release --locked --target x86_64-unknown-linux-musl
    # The stand-ins read back: no program and no file of the bundle names a
    # directory of this host, or the build stops here.
    assert_programs_name_no_builder_dir "$(cd "$(dirname "$0")/.." && pwd)" \
        target/x86_64-unknown-linux-musl/release crates/embra-web-ui/dist
    # embra-init is the initramfs's /init: static, or the build stops here.
    assert_init_is_static target/x86_64-unknown-linux-musl/release/embra-init x86_64-unknown-linux-musl
    # The release stamp beside the binaries: /etc/embraos-release in the image
    # and GRUB's slot line come from it (scripts/lib/image-common.sh).
    write_release_file x86_64-unknown-linux-musl "$STORAGE_ENGINE"
    # wardsondb is a workspace member (crates/wardsondb, vendored 2026-07-17)
    # and builds in Step 1 with the other binaries. The former Step 2
    # sibling-repo build/copy is gone; Buildroot's wardsondb.mk picks the
    # binary up from target/x86_64-unknown-linux-musl/release/ as before.
    # (Step numbering keeps the gap deliberately — Steps 3/3.5/4/5 are
    # referenced by name across the build guides.)

    echo "=== Step 3: Create initramfs ==="
    ./scripts/create_initramfs.sh
fi

# Runs unconditionally (also under --buildroot-only): Buildroot's local
# SITE rsync needs vendor/rust-toolchain present before Step 4.
echo "=== Step 3.5: Stage in-OS Rust toolchain (embra-guardian-v1) ==="
RUST_STAGE="$PWD/vendor/rust-toolchain"
if [ -x "$RUST_STAGE/bin/cargo" ] && \
   [ "$(cat "$RUST_STAGE/RUST_VERSION" 2>/dev/null || true)" = "$RUST_TOOLCHAIN_VERSION" ]; then
    echo "in-OS Rust toolchain already staged ($RUST_TOOLCHAIN_VERSION) — skipping"
else
    if ! command -v xz &>/dev/null; then
        echo "ERROR: xz is required to unpack the in-OS Rust toolchain" >&2
        exit 1
    fi
    RUST_DIST_BASE="${RUST_DIST_BASE:-https://static.rust-lang.org/dist}"
    RUST_HOST="rust-${RUST_TOOLCHAIN_VERSION}-x86_64-unknown-linux-musl"
    RUST_WASM="rust-std-${RUST_TOOLCHAIN_VERSION}-wasm32-unknown-unknown"
    RUST_TMP="$(mktemp -d)"
    trap 'rm -rf "$RUST_TMP"' EXIT
    for tb in "$RUST_HOST" "$RUST_WASM"; do
        echo "  downloading ${tb}.tar.xz"
        curl -fSL --retry 3 -o "$RUST_TMP/${tb}.tar.xz" \
            "$RUST_DIST_BASE/${tb}.tar.xz" \
            || { echo "ERROR: download of ${tb}.tar.xz failed" >&2; exit 1; }
        verify_toolchain_tarball "$tb" "$RUST_TMP"
        tar -xf "$RUST_TMP/${tb}.tar.xz" -C "$RUST_TMP" \
            || { echo "ERROR: extract of ${tb}.tar.xz failed" >&2; exit 1; }
    done
    rm -rf "$RUST_STAGE"
    mkdir -p "$RUST_STAGE"
    "$RUST_TMP/$RUST_HOST/install.sh" --prefix="$RUST_STAGE" \
        --disable-ldconfig --without=rust-docs >/dev/null \
        || { echo "ERROR: Rust host install failed" >&2; exit 1; }
    "$RUST_TMP/$RUST_WASM/install.sh" --prefix="$RUST_STAGE" \
        --disable-ldconfig >/dev/null \
        || { echo "ERROR: wasm32 std install failed" >&2; exit 1; }
    rm -rf "$RUST_STAGE/share/doc" "$RUST_STAGE/share/man" \
           "$RUST_STAGE/lib/rustlib/src" 2>/dev/null || true
    echo "$RUST_TOOLCHAIN_VERSION" > "$RUST_STAGE/RUST_VERSION"
    rm -rf "$RUST_TMP"; trap - EXIT
    echo "  staged Rust $RUST_TOOLCHAIN_VERSION ($(du -sh "$RUST_STAGE" 2>/dev/null | cut -f1)) → $RUST_STAGE"
fi

# SITE rsync needs vendor/embedding-model present before Step 4.
echo "=== Step 3.6: Stage the embedding model (KG-02) ==="
EMBED_MODEL_NAME="${EMBED_MODEL_NAME:-bge-small-en-v1.5}"
EMBED_MODEL_REPO="${EMBED_MODEL_REPO:-BAAI/bge-small-en-v1.5}"
EMBED_STAGE="$PWD/vendor/embedding-model"
# Pinned by sha256 (EMBED_ONNX_SHA, EMBED_TOKENIZER_SHA in
# scripts/lib/image-common.sh), like CI's Bootlin SDK: the payload is fetched,
# never committed, and a changed upstream file fails the build instead of
# silently shipping different weights.

if [ -s "$EMBED_STAGE/model.onnx" ] && [ -s "$EMBED_STAGE/tokenizer.json" ] && \
   echo "$EMBED_ONNX_SHA  $EMBED_STAGE/model.onnx" | sha256sum -c --status - 2>/dev/null; then
    echo "embedding model already staged ($EMBED_MODEL_NAME) — skipping"
else
    EMBED_BASE="${EMBED_BASE:-https://huggingface.co}/${EMBED_MODEL_REPO}/resolve/main"
    EMBED_TMP="$(mktemp -d)"
    echo "  downloading $EMBED_MODEL_REPO (~133 MB)"
    curl -fSL --retry 3 -o "$EMBED_TMP/model.onnx" "$EMBED_BASE/onnx/model.onnx" \
        || { echo "ERROR: download of model.onnx failed" >&2; rm -rf "$EMBED_TMP"; exit 1; }
    curl -fSL --retry 3 -o "$EMBED_TMP/tokenizer.json" "$EMBED_BASE/tokenizer.json" \
        || { echo "ERROR: download of tokenizer.json failed" >&2; rm -rf "$EMBED_TMP"; exit 1; }
    # config.json is not read at runtime; it is staged so an operator can see
    # what the baked model actually is without consulting this script.
    curl -fSL --retry 3 -o "$EMBED_TMP/config.json" "$EMBED_BASE/config.json" || true
    echo "$EMBED_ONNX_SHA  $EMBED_TMP/model.onnx" | sha256sum -c --status - \
        || { echo "ERROR: sha256 mismatch for model.onnx (upstream changed — verify before repinning)" >&2; rm -rf "$EMBED_TMP"; exit 1; }
    echo "$EMBED_TOKENIZER_SHA  $EMBED_TMP/tokenizer.json" | sha256sum -c --status - \
        || { echo "ERROR: sha256 mismatch for tokenizer.json" >&2; rm -rf "$EMBED_TMP"; exit 1; }
    rm -rf "$EMBED_STAGE"
    mkdir -p "$(dirname "$EMBED_STAGE")"
    mv "$EMBED_TMP" "$EMBED_STAGE"
    chmod -R a+rX "$EMBED_STAGE"
    echo "staged $EMBED_MODEL_NAME -> $EMBED_STAGE"
fi

echo "=== Step 4: Buildroot ==="
# Buildroot requires a Linux host (compiles Linux kernel, uses Linux-specific tools)
if [ "$(uname)" = "Darwin" ]; then
    echo "ERROR: Buildroot cannot build natively on macOS."
    echo ""
    echo "Steps 1-3 (Rust cross-compilation + initramfs) completed successfully."
    echo "Storage engine '${EMBRA_STORAGE_ENGINE:-<unset>}' was baked into the embrad binary."
    echo "To build the disk image, run Buildroot in Docker (no engine flag needed inside):"
    echo ""
    echo "  docker run --rm -v \"\$PWD\":/work -v embraos-br-x86_64:/work/buildroot-src \\"
    echo "    -w /work ubuntu:24.04 bash -c \\"
    echo "    \"apt-get update && apt-get install -y build-essential gcc g++ \\"
    echo "     unzip bc cpio rsync wget curl xz-utils python3 file git dosfstools qemu-utils libelf-dev && \\"
    echo "     FORCE_UNSAFE_CONFIGURE=1 ./scripts/build-image.sh --buildroot-only\""
    echo ""
    echo "(The named volume keeps the Buildroot tree on the Docker VM's filesystem:"
    echo " building it on the bind mount exhausts macOS file-provider fds — EMFILE.)"
    echo ""
    echo "Or run this script on a Linux machine."
    exit 1
fi

# fd preflight: raise the soft fd limit to the hard cap and report state.
# Docker containers (OrbStack: soft 20480 / hard 1048576) default well below
# what a full Buildroot build can demand. Per-process only — macOS-side
# virtiofs-provider fd exhaustion (EMFILE on bind-mount paths) is outside
# any in-container limit's reach.
FD_SOFT="$(ulimit -Sn)"
FD_HARD="$(ulimit -Hn)"
if [ "$FD_SOFT" != "unlimited" ]; then
    FD_RAISE="$FD_HARD"
    if [ "$FD_RAISE" = "unlimited" ]; then
        FD_RAISE=1048576
    fi
    if [ "$FD_SOFT" -lt "$FD_RAISE" ]; then
        ulimit -n "$FD_RAISE" 2>/dev/null \
            || echo "WARNING: could not raise fd soft limit (soft $FD_SOFT, hard $FD_HARD)" >&2
    fi
fi
echo "fd limits: soft $(ulimit -Sn) / hard $(ulimit -Hn); system-wide $(awk '{print $1 "/" $3}' /proc/sys/fs/file-nr 2>/dev/null || echo 'n/a')"
echo "Buildroot parallelism: -j${JOBS}, BR2_JLEVEL=${JOBS} (override: docker run -e JOBS=N ...)"

BUILDROOT_DIR="${BUILDROOT_DIR:-buildroot-src}"
# Clone when missing OR empty: if BUILDROOT_DIR is a mountpoint (e.g. a Docker
# named volume), the directory always exists — an empty one must still get the
# clone (git clones into an existing empty dir).
if [ ! -d "$BUILDROOT_DIR" ] || [ -z "$(ls -A "$BUILDROOT_DIR" 2>/dev/null)" ]; then
    git clone https://github.com/buildroot/buildroot.git "$BUILDROOT_DIR"
fi
# Ensure the clone is at the pinned version. Switching versions wipes
# output/ to avoid mixing stale Buildroot state across releases; refuse
# the switch if the user has local changes in $BUILDROOT_DIR.
(
    cd "$BUILDROOT_DIR"
    if ! git rev-parse --git-dir >/dev/null 2>&1; then
        echo "ERROR: $BUILDROOT_DIR exists but is not a git checkout (non-empty, no .git)." >&2
        echo "       Remove or empty it so this script can clone Buildroot fresh." >&2
        exit 1
    fi
    current=$(git describe --tags --exact-match 2>/dev/null || echo "")
    if [ "$current" != "$BUILDROOT_VERSION" ]; then
        if ! git diff-index --quiet HEAD --; then
            echo "ERROR: $BUILDROOT_DIR has local changes; refusing to switch to $BUILDROOT_VERSION." >&2
            echo "       Commit/stash them, or set BUILDROOT_VERSION=${current:-<your-version>} to pin to the current checkout." >&2
            exit 1
        fi
        echo "=== Buildroot: switching ${current:-unknown} -> $BUILDROOT_VERSION (wiping output/) ==="
        git fetch --tags
        git checkout "$BUILDROOT_VERSION"
        rm -rf output/
    fi
)

# A defconfig that names another C library than the one the output's
# toolchain was built for: the output is removed (scripts/lib/image-common.sh).
clean_output_of_another_libc "$BUILDROOT_DIR" buildroot/configs/embraos_x86_64_defconfig

# Clean stale Buildroot package caches so fresh binaries are picked up
# Includes embraOS packages AND upstream packages whose config may have changed.
# Then the target directory is repopulated from this configuration: Buildroot
# never removes what a deselected package installed and never rebuilds a
# cached package whose options changed, so a target directory that outlives
# a configuration ships the files of the configuration before it (the
# graphical experiment of 2026-05 rode in every image until 2026-11, 145 MiB
# of it). Removing the directory and the install stamps makes every package
# of this configuration reinstall from its build directory, with no
# recompilation (the target stamps alone: gcc-final's copy of libgcc and
# libstdc++ into the target is a target step of its own; re-running every
# host install instead re-linked a cached OpenSSL and raced on a symlink).
# assert_target_is_clean (image-common.sh) checks the result against the marker
# touched here.
# Before the directory goes it is read once more: a package whose file there
# names a directory of this host was built before the compiler was handed a
# stand-in, and builds again (clean_packages_that_name_the_builder).
clean_packages_that_name_the_builder "$BUILDROOT_DIR"
(cd "$BUILDROOT_DIR" && \
    for pkg in embrad embra-apid embra-trustd embra-brain embra-console embra-web wardsondb embra-update \
               embra-rust-toolchain embra-embedding-model git openssl libcurl openssh; do
        make "${pkg}-dirclean" 2>/dev/null || true
    done && \
    rm -rf output/target && \
    mkdir -p output/build && \
    find output/build -maxdepth 2 -name .stamp_target_installed -delete && \
    touch output/build/.embraos-target-reseeded && \
    rm -f output/images/rootfs.squashfs output/images/rootfs.tar output/images/embraos.img \
          output/images/boot.vfat output/images/esp.vfat)

# The packages of the loop above that are this tree's own are copies, each
# in a directory named after its recipe's version: one a former version left
# is not reached by the dirclean (remove_stale_package_dirs,
# scripts/lib/image-common.sh).
remove_stale_package_dirs "$BUILDROOT_DIR" embrad embra-apid embra-trustd embra-brain embra-console embra-web \
    wardsondb embra-update embra-rust-toolchain embra-embedding-model

# A package whose patches under buildroot/patches/ changed builds again from
# its tarball: Buildroot applies patches once, at extraction
# (clean_packages_with_changed_patches, scripts/lib/image-common.sh).
clean_packages_with_changed_patches "$BUILDROOT_DIR" "$(cd "$(dirname "$0")/.." && pwd)/buildroot/patches"

# The model server builds again from its tarball when its recipe changed,
# and the MT7922's firmware is taken again from its files: Buildroot rebuilds
# nothing whose options changed (clean_package_with_changed_recipe,
# scripts/lib/image-common.sh).
clean_package_with_changed_recipe "$BUILDROOT_DIR" embra-llama-cpp
clean_package_with_changed_recipe "$BUILDROOT_DIR" embra-mt7922-firmware

# A kernel built before its build was told what to name in its banner names
# who built it: its build step runs again, a link
# (relink_kernel_that_names_its_builder, scripts/lib/image-common.sh).
relink_kernel_that_names_its_builder "$BUILDROOT_DIR"

# The kernel tarball, verified against its pin before Buildroot runs: Buildroot
# checks no hash for a custom kernel version (scripts/lib/image-common.sh).
echo "=== Step 4a: Stage the Linux kernel $LINUX_KERNEL_VERSION (pinned) ==="
stage_kernel_tarball "$BUILDROOT_DIR"

# Configure and build
(cd "$BUILDROOT_DIR" && \
    make BR2_EXTERNAL="$(pwd)/../buildroot" embraos_x86_64_defconfig && \
    make -j"$JOBS" BR2_JLEVEL="$JOBS")

# The post-Buildroot checks, shared with the aarch64 script
# (scripts/lib/image-common.sh): the embedding model, the in-OS toolchain at
# the pinned version and that version only, no SSH server, the slot's
# contents; then the partition layout of the image. A check that fails
# removes the image this build produced (reject_image).
assert_rootfs_invariants x86_64-unknown-linux-musl
assert_image_layout "$BUILDROOT_DIR/output/images/embraos.img"

echo "=== Step 5: Copy outputs ==="
mkdir -p output/images
cp "$BUILDROOT_DIR/output/images/embraos.img" output/images/
# The kernel serves the direct-kernel path of run-qemu.sh (EMBRA_BOOT=direct);
# the squashfs is the slot image an OS update ships (scripts/release-update.sh).
cp "$BUILDROOT_DIR/output/images/bzImage" output/images/
cp "$BUILDROOT_DIR/output/images/rootfs.squashfs" output/images/
# The same disk for the other hypervisors, a folder each under output/images:
# vmware/ (embraos.ova, embraos.vmdk), hyper-v/ (embraos.vhdx) and parallels/
# (embraos.vmx with its VMDK); the raw image and the installer medium stay
# beside them (write_vm_images, scripts/lib/image-common.sh).
IMAGE_ENGINE="${STORAGE_ENGINE:-$(sed -n 's/^ENGINE=//p' target/x86_64-unknown-linux-musl/release/embraos-release)}"
write_vm_images output/images/embraos.img output/images x86_64 "$IMAGE_ENGINE"
# The installer medium for bare metal and the hypervisors: embraos.iso,
# the same build on a bootable ISO (write_installer_iso, image-common.sh).
write_installer_iso "$BUILDROOT_DIR" output/images x86_64 "$IMAGE_ENGINE"

echo ""
echo "Build complete!"
echo "Run: ./scripts/run-qemu.sh"
