#!/bin/bash
# Full build: Rust binaries → initramfs → Buildroot → disk image
#
# Usage:
#   ./scripts/build-image.sh [--arch <x86_64|aarch64>] --storage-engine <fjall|rocksdb>
#   ./scripts/build-image.sh [--arch <x86_64|aarch64>] --buildroot-only
#
# --arch names the image's architecture: x86_64 without it.
# scripts/build-image-aarch64.sh is this script with --arch aarch64.
#
# --storage-engine selects the WardSONDB backend baked into the embrad binary.
# The choice is locked into the DATA partition on first boot via WardSONDB's
# .engine marker file — switching engines later requires wiping DATA.
#
# The whole build runs on Linux: Buildroot builds its toolchain first (Step
# 0.7), and that toolchain links the Rust programs against the image's glibc
# (Step 1). On a Mac this script builds the web console's bundle and hands
# the rest to a Linux container, with the same command line
# (build_in_linux_container, scripts/lib/mac-container.sh).
# EMBRA_BUILD_IN_CONTAINER=1 does the same on Linux.
#
# libelf-dev is needed for the kernel's tools/objtool (ORC unwinder + stack
# validation, mostly x86_64). A typical dev Ubuntu host has it system-wide,
# which is why the canonical Linux build never tripped on it; a fresh
# ubuntu:24.04 container doesn't, so it has to be in the apt-get list.
#
# Up to the hand-off this file is read by macOS's /bin/bash 3.2.

set -euo pipefail

# The image's architectures, a row each. Everything below that differs
# between them reads this table and tests no architecture:
#   RUST_TARGET           the image's Rust target: every program of the OS is
#                         built for it, the in-OS toolchain is staged for it,
#                         and the initramfs and Buildroot's recipes read its
#                         release directory (buildroot/external.mk names it too)
#   BUILDROOT_DEFCONFIG   the configuration under buildroot/configs/
#   KERNEL_NAME           the kernel's file among Buildroot's images (arm64's
#                         is the flat Image, x86's the boot wrapper bzImage)
#   KERNEL_FRAGMENTS      the kernel fragments the defconfig merges
#   RECIPES_CLEANED       the recipes that build again from their source when
#                         they change, in order; `a:b` builds b again with a
#   MODULES_AFTER_KERNEL  the packages whose kernel modules are built for one
#                         build of the kernel
#   LAUNCHER              the script that starts the image under QEMU
image_arch() {
    case "$1" in
        x86_64)
            RUST_TARGET="x86_64-unknown-linux-gnu"
            BUILDROOT_DEFCONFIG="embraos_x86_64_defconfig"
            KERNEL_NAME="bzImage"
            KERNEL_FRAGMENTS="buildroot/board/embraos/linux.fragment buildroot/board/embraos/linux-x86_64.fragment"
            RECIPES_CLEANED="embra-llama-cpp embra-shaderc:embra-llama-cpp embra-cuda:embra-llama-cpp embra-mt7922-firmware embra-intel-microcode embra-amd-microcode embra-nvidia"
            MODULES_AFTER_KERNEL="embra-nvidia"
            LAUNCHER="./scripts/run-qemu.sh"
            ;;
        aarch64)
            RUST_TARGET="aarch64-unknown-linux-gnu"
            BUILDROOT_DEFCONFIG="embraos_aarch64_defconfig"
            KERNEL_NAME="Image"
            KERNEL_FRAGMENTS="buildroot/board/embraos/linux.fragment buildroot/board/embraos/linux-aarch64.fragment"
            RECIPES_CLEANED="embra-llama-cpp embra-shaderc:embra-llama-cpp embra-cuda:embra-llama-cpp embra-mt7922-firmware embra-nvidia"
            MODULES_AFTER_KERNEL="embra-nvidia"
            LAUNCHER="./scripts/run-qemu-aarch64.sh"
            ;;
        *)
            return 1
            ;;
    esac
}

usage() {
    [ $# -eq 0 ] || echo "ERROR: $1" >&2
    echo "Usage: $0 [--arch <x86_64|aarch64>] --storage-engine <fjall|rocksdb> [--buildroot-only]" >&2
    exit 2
}

ARCH=x86_64
BUILDROOT_ONLY=false
STORAGE_ENGINE=""
while [ $# -gt 0 ]; do
    case "$1" in
        --buildroot-only)
            BUILDROOT_ONLY=true
            shift
            ;;
        --storage-engine)
            # A flag without its value is said: `shift 2` on one word ends a
            # script under `set -e` without a line.
            [ $# -ge 2 ] || usage "--storage-engine needs its value: fjall or rocksdb"
            STORAGE_ENGINE="$2"
            shift 2
            ;;
        --arch)
            [ $# -ge 2 ] || usage "--arch needs its value: x86_64 or aarch64"
            ARCH="$2"
            shift 2
            ;;
        *)
            usage "unknown argument: $1"
            ;;
    esac
done
image_arch "$ARCH" || usage "unknown architecture: $ARCH (x86_64 or aarch64)"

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
    echo "=== embraOS build: $ARCH, storage engine = $STORAGE_ENGINE ==="
elif [ -n "$STORAGE_ENGINE" ]; then
    echo "WARNING: --storage-engine ignored with --buildroot-only (Rust not rebuilt;" >&2
    echo "         engine taken from the previously-baked embrad binary)" >&2
fi

# The build runs on Linux: Buildroot builds the toolchain that links the Rust
# programs against the image's C library (Step 0.7), then the kernel and the
# root filesystem. A Mac hands the build to a Linux container here, with what
# was asked on this command line, and so does any host under
# EMBRA_BUILD_IN_CONTAINER=1 (scripts/lib/mac-container.sh). Nothing below
# this block runs on a Mac.
if [ "$(uname)" = "Darwin" ] || [ "${EMBRA_BUILD_IN_CONTAINER:-}" = 1 ]; then
    # shellcheck source=scripts/lib/mac-container.sh
    source "$(cd "$(dirname "$0")" && pwd)/lib/mac-container.sh"
    build_in_linux_container "$ARCH" "$BUILDROOT_ONLY" "$STORAGE_ENGINE"
    exit 0
fi

# What follows runs on Linux. The pins and the parallelism are read here, after
# the hand-off: a knob the operator did not set is the container's own default,
# never this host's (a Mac's count of processors is not its Docker VM's).

# Parallel build jobs for Buildroot. Defaults to all cores. Lower it on a
# memory-constrained host: Buildroot's GCC + glibc toolchain bootstrap can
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
# cargo is told the same count (CARGO_BUILD_JOBS), for the image's programs
# and for trunk's build of the web console's bundle: left to itself it runs
# one compiler a processor whatever JOBS says.
# Pass through Docker with:  docker run -e JOBS=4 ...
JOBS="${JOBS:-$(nproc)}"
export CARGO_BUILD_JOBS="$JOBS"

# Buildroot takes its download directory from this variable where it is set.
# It checks no hash for a kernel of a version of one's own, and the scripts
# check the pinned one's tarball in Buildroot's own dl/ (stage_kernel_tarball):
# one from another directory would be built unread.
if [ -n "${BR2_DL_DIR:-}" ]; then
    echo "ERROR: BR2_DL_DIR is set ($BR2_DL_DIR), and Buildroot would take the kernel's tarball from there without a check." >&2
    echo "       Run the build without it: env -u BR2_DL_DIR $0 ..." >&2
    exit 1
fi

# The pins and the post-Buildroot checks (#43).
# shellcheck source=scripts/lib/image-common.sh
source "$(cd "$(dirname "$0")" && pwd)/lib/image-common.sh"
# Buildroot's release and its commit (scripts/lib/buildroot-tree.sh). The tree
# builds on this release alone: the firmware family check, the kernel-headers
# series the defconfigs name and the patches under buildroot/patches/ are
# written for it. BUILDROOT_VERSION names another one, for a port, with its
# commit in BUILDROOT_COMMIT where that is to be held as well; no release is
# signed from such a build.
if [ -n "${BUILDROOT_VERSION:-}" ] && [ "$BUILDROOT_VERSION" != "$BUILDROOT_PINNED_VERSION" ]; then
    BUILDROOT_COMMIT="${BUILDROOT_COMMIT:-}"
elif [ "${BUILDROOT_COMMIT:-$BUILDROOT_PINNED_COMMIT}" != "$BUILDROOT_PINNED_COMMIT" ]; then
    echo "ERROR: BUILDROOT_COMMIT=$BUILDROOT_COMMIT names no release: BUILDROOT_VERSION goes with it." >&2
    echo "       $BUILDROOT_PINNED_VERSION is pinned to $BUILDROOT_PINNED_COMMIT." >&2
    exit 1
else
    BUILDROOT_VERSION="$BUILDROOT_PINNED_VERSION"
    BUILDROOT_COMMIT="$BUILDROOT_PINNED_COMMIT"
fi
# The defconfig names the pinned kernel and its headers series, or the build
# stops here, before anything is compiled.
assert_kernel_pin_in_defconfig "buildroot/configs/$BUILDROOT_DEFCONFIG"
# The embedding model's name is the image's own (EMBED_MODEL_NAME_PIN,
# scripts/lib/image-common.sh), and another one from the environment stops
# the build here. It was taken for the finished image's check alone, which
# then looked for the model in a directory the recipe never writes: the
# build failed at its end, an hour in.
if [ -n "${EMBED_MODEL_NAME:-}" ] && [ "$EMBED_MODEL_NAME" != "$EMBED_MODEL_NAME_PIN" ]; then
    echo "ERROR: EMBED_MODEL_NAME=$EMBED_MODEL_NAME: the embedding model's name is not a knob." >&2
    echo "       The image carries $EMBED_MODEL_NAME_PIN: the recipe's directory, the brain's path and the" >&2
    echo "       pinned hashes are that model's. EMBED_MODEL_REPO names another repository that" >&2
    echo "       carries the same two files." >&2
    exit 1
fi
# The builder's own certificate authorities (Imported_CAs/) are checked here,
# before anything is compiled: a file that cannot be baked stops the build
# now, and what will be trusted is listed (scripts/lib/imported-cas.sh).
imported_cas_check "$(cd "$(dirname "$0")/.." && pwd)" "$(command -v openssl || true)"
# --buildroot-only reuses the binaries and the release stamp of the last full
# build; without the stamp post_build.sh would stop inside Buildroot.
if [ "$BUILDROOT_ONLY" = true ] && [ ! -f "target/$RUST_TARGET/release/embraos-release" ]; then
    echo "ERROR: --buildroot-only needs the release stamp of a full build:" >&2
    echo "       target/$RUST_TARGET/release/embraos-release (run with --storage-engine first)" >&2
    exit 1
fi
# And they are this build's Buildroot's, which is asked before a tree at another
# release is taken to it and loses its output/. A release that is named without
# its commit is the one its tag names in the tree that is there; where that is
# not known yet, it is asked once the tree has the release.
BUILDROOT_DIR="${BUILDROOT_DIR:-buildroot-src}"
if [ "$BUILDROOT_ONLY" = true ]; then
    NAMED_COMMIT="${BUILDROOT_COMMIT:-$(git -C "$BUILDROOT_DIR" rev-parse -q --verify "refs/tags/$BUILDROOT_VERSION^{commit}" 2>/dev/null || true)}"
    [ -z "$NAMED_COMMIT" ] || assert_stamp_of_this_buildroot "target/$RUST_TARGET/release/embraos-release" "$NAMED_COMMIT"
fi

if [ "$BUILDROOT_ONLY" = false ]; then
    # The build host's directories stay out of the programs and the web
    # bundle: rustc is handed a stand-in for each, by trunk's cargo and by
    # the cross-build alike (scripts/lib/build-paths.sh).
    export_builder_path_remaps "$(cd "$(dirname "$0")/.." && pwd)"

    # Build the Leptos/WASM frontend BEFORE the cargo cross-build so
    # embra-web can embed crates/embra-web-ui/dist via rust-embed. This
    # is host/CI-only (no Node in the image; assets ride inside the
    # embra-web binary, and wasm is the same on any host). The hand-off
    # above builds it on the Mac, reads it back there and runs this script
    # in a Linux container, which has no trunk: EMBRA_WEB_UI_BUILT=1.
    if [ "${EMBRA_WEB_UI_BUILT:-}" = 1 ]; then
        echo "=== Step 0.5: embra-web frontend built before this run (EMBRA_WEB_UI_BUILT=1) ==="
        [ -f crates/embra-web-ui/dist/index.html ] || {
            echo "ERROR: EMBRA_WEB_UI_BUILT=1 and no crates/embra-web-ui/dist/index.html" >&2
            exit 1
        }
    else
        echo "=== Step 0.5: Build embra-web frontend (Trunk → WASM) ==="
        require_trunk
        rustup target add wasm32-unknown-unknown
        # --locked: the frontend has a lockfile of its own
        # (crates/embra-web-ui/Cargo.lock). When it no longer matches its
        # manifest the build stops here; commit the lock first.
        (cd crates/embra-web-ui && trunk build --release --locked)
    fi
fi

echo "=== Step 0.7: Buildroot's tree and its toolchain ==="
# Buildroot's toolchain is built before cargo runs: it links the Rust
# programs against the image's glibc and libstdc++ (Step 1). Its kernel
# headers are the pinned kernel's, so the tarball is verified before it
# (Step 4a).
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

# An output built for the other architecture is another image's build: it is
# refused, and nothing is removed (scripts/lib/image-common.sh). Asked before
# the tree is taken to its pin, which removes an output of another release.
refuse_output_of_another_arch "$BUILDROOT_DIR" "$ARCH"
# Cloned when missing, at the pinned commit on every build, and with nothing
# in it that is not Buildroot's (take_buildroot, scripts/lib/buildroot-tree.sh).
take_buildroot "$BUILDROOT_DIR" "$BUILDROOT_VERSION" "$BUILDROOT_COMMIT"
if [ "$BUILDROOT_ONLY" = true ]; then
    assert_stamp_of_this_buildroot "target/$RUST_TARGET/release/embraos-release" "$(git -C "$BUILDROOT_DIR" rev-parse HEAD)"
else
    drop_programs_of_another_buildroot "$RUST_TARGET"
fi

# A defconfig that names another C library than the one the output's
# toolchain was built for: the output is removed (scripts/lib/image-common.sh).
clean_output_of_another_libc "$BUILDROOT_DIR" "buildroot/configs/$BUILDROOT_DEFCONFIG"
name_output "$BUILDROOT_DIR"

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
    for pkg in embrad embra-apid embra-trustd embra-brain embra-console embra-web embra-swarmd embra-qnmd wardsondb embra-update \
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
    embra-swarmd embra-qnmd wardsondb embra-update embra-rust-toolchain embra-embedding-model

# A package whose patches under buildroot/patches/ changed builds again from
# its tarball: Buildroot applies patches once, at extraction
# (clean_packages_with_changed_patches, scripts/lib/image-common.sh).
clean_packages_with_changed_patches "$BUILDROOT_DIR" "$(cd "$(dirname "$0")/.." && pwd)/buildroot/patches"

# A recipe of this tree that changed builds again from its source: the model
# server from its tarball (and with the two packages its GPU backends are
# built with, where the image has them), the MT7922's firmware and Intel's
# microcode from their files, NVIDIA's driver from its installer. Buildroot
# rebuilds nothing whose
# options changed (clean_package_with_changed_recipe,
# scripts/lib/image-common.sh). The architecture's row lists them.
for recipe in $RECIPES_CLEANED; do
    # shellcheck disable=SC2086  # `a:b` is two words: the recipe and what builds again with it
    clean_package_with_changed_recipe "$BUILDROOT_DIR" ${recipe//:/ }
done

# A kernel built before its build was told what to name in its banner names
# who built it: its build step runs again, a link
# (relink_kernel_that_names_its_builder, scripts/lib/image-common.sh).
relink_kernel_that_names_its_builder "$BUILDROOT_DIR"

# A package's kernel modules (NVIDIA's) are built for one build of the
# kernel: they build again after it when the kernel builds again in this
# run, or was built after them (clean_modules_built_before_the_kernel,
# scripts/lib/image-common.sh).
for package in $MODULES_AFTER_KERNEL; do
    # shellcheck disable=SC2086  # the fragments are a list of words
    clean_modules_built_before_the_kernel "$BUILDROOT_DIR" "$package" $KERNEL_FRAGMENTS
done

# The kernel tarball, verified against its pin before Buildroot runs: Buildroot
# checks no hash for a custom kernel version (scripts/lib/image-common.sh).
echo "=== Step 4a: Stage the Linux kernel $LINUX_KERNEL_VERSION (pinned) ==="
stage_kernel_tarball "$BUILDROOT_DIR"

# Configure, and build the toolchain alone.
(cd "$BUILDROOT_DIR" && \
    make BR2_EXTERNAL="$(pwd)/../buildroot" "$BUILDROOT_DEFCONFIG" && \
    make -j"$JOBS" BR2_JLEVEL="$JOBS" toolchain)

# Mesa, the LLVM it is built with, libdrm and libglvnd build again when their
# version, configure options or dependencies are not what they were built
# with: Buildroot rebuilds nothing whose options changed
# (clean_packages_with_changed_config, scripts/lib/image-common.sh).
clean_packages_with_changed_config "$BUILDROOT_DIR"

if [ "$BUILDROOT_ONLY" = false ]; then
    echo "=== Step 1: Build Rust binaries ($RUST_TARGET) ==="
    # The last build's stamp goes first: a build that stops in this step leaves
    # programs of two, which --buildroot-only would pack under it.
    rm -f "target/$RUST_TARGET/release/embraos-release"
    # Linked by Buildroot's toolchain (Step 0.7) against the image's own
    # glibc and libstdc++ (export_image_toolchain, scripts/lib/image-common.sh).
    export_image_toolchain "$RUST_TARGET"
    rustup target add "$RUST_TARGET"
    # --locked: the image is built from the committed Cargo.lock. A lock
    # that no longer matches a manifest stops the build instead of being
    # re-resolved here (the storage pins ride on it).
    cargo build --release --locked --target "$RUST_TARGET" --workspace --exclude embra-init
    # embra-init is the initramfs's /init, which runs before any loader or
    # library exists: linked static (crt-static; a static PIE under glibc),
    # alone, so that the flag reaches no other program.
    cargo rustc --release --locked --target "$RUST_TARGET" -p embra-init --bin embra-init -- -C target-feature=+crt-static
    # The stand-ins read back: no program and no file of the bundle names a
    # directory of this host, or the build stops here.
    assert_programs_name_no_builder_dir "$(cd "$(dirname "$0")/.." && pwd)" \
        "target/$RUST_TARGET/release" crates/embra-web-ui/dist
    # embra-init is the initramfs's /init: static, or the build stops here.
    assert_init_is_static "target/$RUST_TARGET/release/embra-init" "$RUST_TARGET"
    # The release stamp beside the binaries: /etc/embraos-release in the image
    # and GRUB's slot line come from it (scripts/lib/image-common.sh).
    write_release_file "$RUST_TARGET" "$STORAGE_ENGINE"
    # wardsondb is a workspace member (crates/wardsondb, vendored 2026-07-17)
    # and builds in Step 1 with the other binaries. The former Step 2
    # sibling-repo build/copy is gone; Buildroot's wardsondb.mk picks the
    # binary up from target/${RUST_TARGET}/release/ as before.
    # (Step numbering keeps the gap deliberately — Steps 3/3.5/4/5 are
    # referenced by name across the build guides.)
fi

# Runs unconditionally (also under --buildroot-only): a build of the other
# architecture writes the same file.
echo "=== Step 3: Create initramfs ==="
RUST_TARGET="$RUST_TARGET" ./scripts/create_initramfs.sh

# Runs unconditionally (also under --buildroot-only): Buildroot's local
# SITE rsync needs vendor/rust-toolchain present before Step 4.
echo "=== Step 3.5: Stage in-OS Rust toolchain (embra-guardian-v1) ==="
stage_rust_toolchain "$PWD/vendor/rust-toolchain" "$RUST_TARGET"

# SITE rsync needs vendor/embedding-model present before Step 4.
echo "=== Step 3.6: Stage the embedding model (KG-02) ==="
EMBED_MODEL_NAME="$EMBED_MODEL_NAME_PIN"
EMBED_MODEL_REPO="${EMBED_MODEL_REPO:-BAAI/bge-small-en-v1.5}"
EMBED_STAGE="$PWD/vendor/embedding-model"
# Pinned by sha256 (EMBED_ONNX_SHA, EMBED_TOKENIZER_SHA in
# scripts/lib/image-common.sh), like CI's Bootlin SDK: the payload is fetched,
# never committed, and a changed upstream file fails the build instead of
# silently shipping different weights.

if embedding_model_is_the_pinned "$EMBED_STAGE"; then
    # The directory goes into the image whole, and these two files are the
    # model: an earlier build staged a third, which no hash held.
    find "$EMBED_STAGE" -mindepth 1 ! -name model.onnx ! -name tokenizer.json -delete
    echo "embedding model already staged ($EMBED_MODEL_NAME) — skipping"
else
    EMBED_BASE="${EMBED_BASE:-https://huggingface.co}/${EMBED_MODEL_REPO}/resolve/main"
    EMBED_TMP="$(mktemp -d)"
    echo "  downloading $EMBED_MODEL_REPO (~133 MB)"
    curl -fSL --retry 3 -o "$EMBED_TMP/model.onnx" "$EMBED_BASE/onnx/model.onnx" \
        || { echo "ERROR: download of model.onnx failed" >&2; rm -rf "$EMBED_TMP"; exit 1; }
    curl -fSL --retry 3 -o "$EMBED_TMP/tokenizer.json" "$EMBED_BASE/tokenizer.json" \
        || { echo "ERROR: download of tokenizer.json failed" >&2; rm -rf "$EMBED_TMP"; exit 1; }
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
(cd "$BUILDROOT_DIR" && make -j"$JOBS" BR2_JLEVEL="$JOBS")

# The post-Buildroot checks, the same for both architectures
# (scripts/lib/image-common.sh): the embedding model, the in-OS toolchain at
# the pinned version and that version only, no SSH server, the slot's
# contents; then the partition layout of the image. A check that fails
# removes the image this build produced (reject_image).
assert_rootfs_invariants "$RUST_TARGET"
assert_image_layout "$BUILDROOT_DIR/output/images/embraos.img"

echo "=== Step 5: Copy outputs ==="
mkdir -p output/images
# What the last build left goes first: the files are written one after the
# other over some minutes, and a build that stops between them would leave a
# new slot image beside the older installer medium. Removed and not written
# over, so that a machine that runs the older disk image keeps its file.
rm -f output/images/embraos.img output/images/rootfs.squashfs output/images/embraos.iso "output/images/$KERNEL_NAME" \
    output/images/vmware/embraos.ova output/images/vmware/embraos.vmdk output/images/hyper-v/embraos.vhdx \
    output/images/parallels/embraos.vmx output/images/parallels/embraos.vmdk
cp "$BUILDROOT_DIR/output/images/embraos.img" output/images/
# The kernel serves the launcher's direct-kernel path (EMBRA_BOOT=direct);
# the squashfs is the slot image an OS update ships (scripts/release-update.sh).
cp "$BUILDROOT_DIR/output/images/$KERNEL_NAME" output/images/
cp "$BUILDROOT_DIR/output/images/rootfs.squashfs" output/images/
# The same disk for the other hypervisors, a folder each under output/images:
# vmware/ (embraos.ova, embraos.vmdk), hyper-v/ (embraos.vhdx) and parallels/
# (embraos.vmx with its VMDK); the raw image and the installer medium stay
# beside them (write_vm_images, scripts/lib/image-common.sh).
IMAGE_ENGINE="${STORAGE_ENGINE:-$(sed -n 's/^ENGINE=//p' "target/$RUST_TARGET/release/embraos-release")}"
write_vm_images output/images/embraos.img output/images "$ARCH" "$IMAGE_ENGINE"
# The installer medium for bare metal and the hypervisors: embraos.iso,
# the same build on a bootable ISO (write_installer_iso, image-common.sh).
write_installer_iso "$BUILDROOT_DIR" output/images "$ARCH" "$IMAGE_ENGINE"

echo ""
echo "Build complete! ($ARCH)"
echo "Run: $LAUNCHER"
