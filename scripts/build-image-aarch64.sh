#!/bin/bash
# Full build: Rust binaries → initramfs → Buildroot → disk image (aarch64)
#
# Apple Silicon native build — produces an ARM64 embraOS image that runs
# under qemu-system-aarch64 with HVF hardware acceleration (near-native speed).
#
# Usage:
#   ./scripts/build-image-aarch64.sh --storage-engine <fjall|rocksdb>
#   ./scripts/build-image-aarch64.sh --buildroot-only
#
# --storage-engine selects the WardSONDB backend baked into the embrad binary.
# The choice is locked into the DATA partition on first boot via WardSONDB's
# .engine marker file — switching engines later requires wiping DATA.
#
# NOTE: Steps 0.5-3 (Leptos/WASM frontend + Rust cross-compilation + initramfs)
#       work on macOS. Step 0.5 needs the Trunk WASM bundler on the host:
#         rustup target add wasm32-unknown-unknown && cargo install trunk --locked
#       Step 3.5 (in-OS Rust toolchain) and Step 4 (Buildroot) require a Linux
#       host; on Apple Silicon, use Docker:
#
#   ./scripts/build-image-aarch64.sh --storage-engine rocksdb   # outer call bakes engine
#
#   # No per-arch patching needed: the Buildroot tree is arch-parameterized
#   # (external.mk EMBRAOS_RUST_TARGET + genimage.cfg.in). The aarch64
#   # defconfig (BR2_aarch64=y) drives both.
#
#   docker run --rm -v "$PWD":/work -v embraos-br-aarch64:/work/buildroot-src \
#     -w /work ubuntu:24.04 bash -c \
#     "apt-get update && apt-get install -y build-essential gcc g++ \
#      unzip bc cpio rsync wget curl xz-utils python3 file git dosfstools qemu-utils && \
#      FORCE_UNSAFE_CONFIGURE=1 ./scripts/build-image-aarch64.sh --buildroot-only"
#
#   (Docker defaults to linux/arm64 on Apple Silicon — host tools run natively,
#    Buildroot cross-compiles the kernel and packages for aarch64. The named
#    volume keeps the Buildroot tree on the Docker VM's native filesystem:
#    building it on the bind mount exhausts the macOS file provider's fd pool
#    — "Too many open files".)

set -euo pipefail

RUST_TARGET="aarch64-unknown-linux-musl"
BUILDROOT_DEFCONFIG="embraos_aarch64_defconfig"
# ARM64 kernel binary is "Image" (flat binary), not "bzImage" (x86 boot wrapper)
KERNEL_NAME="Image"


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

# Parallel build jobs for Buildroot. Defaults to all cores (canonical
# behavior — unchanged from the x86_64 build). Lower it on a memory-
# constrained host: Buildroot's GCC + musl toolchain bootstrap can OOM
# with many concurrent compilers in a small Docker VM (e.g. OrbStack's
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
    echo "=== embraOS build: storage engine = $STORAGE_ENGINE (aarch64) ==="
elif [ -n "$STORAGE_ENGINE" ]; then
    echo "WARNING: --storage-engine ignored with --buildroot-only (Rust not rebuilt;" >&2
    echo "         engine taken from the previously-baked embrad binary)" >&2
fi

# What both image scripts share: the pins and the post-Buildroot checks (#43).
# shellcheck source=scripts/lib/image-common.sh
source "$(cd "$(dirname "$0")" && pwd)/lib/image-common.sh"
# The defconfig names the pinned kernel and its headers series, or the build
# stops here, before anything is compiled (on a Mac as well: the check is a
# grep).
assert_kernel_pin_in_defconfig buildroot/configs/embraos_aarch64_defconfig
# The builder's own certificate authorities (Imported_CAs/) are checked here,
# before anything is compiled, on the Mac and again inside the Docker pass: a
# file that cannot be baked stops the build now, and what will be trusted is
# listed (scripts/lib/imported-cas.sh).
imported_cas_check "$(cd "$(dirname "$0")/.." && pwd)" "$(command -v openssl || true)"
# --buildroot-only reuses the binaries and the release stamp of the last full
# build; without the stamp post_build.sh would stop inside Buildroot.
if [ "$BUILDROOT_ONLY" = true ] && [ ! -f "target/$RUST_TARGET/release/embraos-release" ]; then
    echo "ERROR: --buildroot-only needs the release stamp of a full build:" >&2
    echo "       target/$RUST_TARGET/release/embraos-release (run with --storage-engine first)" >&2
    exit 1
fi

if [ "$BUILDROOT_ONLY" = false ]; then
    # Musl cross-toolchain. On macOS the toolchain comes from Homebrew's
    # musl-cross package (covers both C and C++); on Linux use the self-
    # contained musl.cc toolchain for both C and C++ compilation.
    MUSL_SYSROOT=""
    if [ "$(uname)" = "Darwin" ]; then
        # Homebrew musl-cross — auto-detect path (Apple Silicon vs Intel prefix)
        MUSL_CROSS_BIN=""
        MUSL_CROSS_ROOT=""
        for prefix in /opt/homebrew/Cellar/musl-cross /usr/local/Cellar/musl-cross; do
            for dir in "$prefix"/*/libexec/bin; do
                if [ -x "$dir/aarch64-linux-musl-gcc" ]; then
                    MUSL_CROSS_BIN="$dir"
                    MUSL_CROSS_ROOT="$(dirname "$dir")"
                    break 2
                fi
            done
        done
        if [ -z "$MUSL_CROSS_BIN" ]; then
            echo "ERROR: musl-cross aarch64 toolchain not found in Homebrew" >&2
            echo "  Install it with:  brew install filosottile/musl-cross/musl-cross" >&2
            exit 1
        fi
        export PATH="$MUSL_CROSS_BIN:$PATH"
        # Sysroot for bindgen/clang (needed by rust-librocksdb-sys, the crate that runs bindgen)
        # Homebrew layout: libexec/aarch64-linux-musl/ is sibling of libexec/bin/
        if [ -d "$MUSL_CROSS_ROOT/aarch64-linux-musl" ]; then
            MUSL_SYSROOT="$MUSL_CROSS_ROOT/aarch64-linux-musl"
        fi
    else
        # Linux — expect the self-contained aarch64 musl toolchain from musl.cc
        MUSL_CROSS="${MUSL_CROSS:-/opt/aarch64-linux-musl-cross}"
        if [ ! -x "$MUSL_CROSS/bin/aarch64-linux-musl-gcc" ]; then
            echo "ERROR: musl cross-toolchain not found at $MUSL_CROSS" >&2
            echo "  Install it with:" >&2
            echo "    cd /tmp && curl -LO https://musl.cc/aarch64-linux-musl-cross.tgz" >&2
            echo "    sudo tar -xzf aarch64-linux-musl-cross.tgz -C /opt" >&2
            exit 1
        fi
        export PATH="$MUSL_CROSS/bin:$PATH"
        # musl.cc layout: sysroot is at <MUSL_CROSS>/aarch64-linux-musl
        if [ -d "$MUSL_CROSS/aarch64-linux-musl" ]; then
            MUSL_SYSROOT="$MUSL_CROSS/aarch64-linux-musl"
        fi
    fi

    export CC_aarch64_unknown_linux_musl=aarch64-linux-musl-gcc
    export CXX_aarch64_unknown_linux_musl=aarch64-linux-musl-g++
    export AR_aarch64_unknown_linux_musl=aarch64-linux-musl-ar
    export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-musl-gcc

    # Plain AR/RANLIB for dependencies whose build.rs invokes configure/make
    # directly (e.g., tikv-jemalloc-sys). Without these, jemalloc's ./configure
    # picks up macOS's BSD ar, which produces empty archives that pass the build
    # step silently — you then hit undefined references to _rjem_malloc etc. at
    # link time. See Troubleshooting in docs/BUILD/AARCH64-BUILD.md.
    export AR=aarch64-linux-musl-ar
    export RANLIB=aarch64-linux-musl-ranlib
    export RANLIB_aarch64_unknown_linux_musl=aarch64-linux-musl-ranlib

    # Tell bindgen/clang to use the musl sysroot instead of Xcode's macOS SDK.
    # Without this, rust-librocksdb-sys's build script fails with:
    #   fatal error: 'stddef.h' file not found
    # because clang picks up Xcode's stddef.h which pulls in macOS headers.
    if [ -n "$MUSL_SYSROOT" ]; then
        export BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_musl="--sysroot=${MUSL_SYSROOT} -I${MUSL_SYSROOT}/include"
        echo "  musl sysroot: $MUSL_SYSROOT"
    else
        echo "WARNING: could not locate musl sysroot — bindgen-based crates may fail" >&2
    fi

    # The build host's directories stay out of the programs and the web
    # bundle: rustc is handed a stand-in for each, by trunk's cargo and by
    # the cross-build alike (scripts/lib/build-paths.sh).
    export_builder_path_remaps "$(cd "$(dirname "$0")/.." && pwd)"

    # Build the Leptos/WASM frontend BEFORE the cargo cross-build so
    # embra-web can embed crates/embra-web-ui/dist via rust-embed. This
    # is host/CI-only (no Node in the image; assets ride inside the
    # static musl binary). wasm32 output is host-arch-agnostic — same
    # on x86_64 and aarch64 hosts.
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

    echo "=== Step 1: Build Rust binaries (aarch64 musl static) ==="
    rustup target add "$RUST_TARGET"
    # --locked: the image is built from the committed Cargo.lock. A lock
    # that no longer matches a manifest stops the build instead of being
    # re-resolved here (the storage pins ride on it).
    cargo build --release --locked --target "$RUST_TARGET"
    # The stand-ins read back: no program and no file of the bundle names a
    # directory of this host, or the build stops here. On a Mac this is the
    # one place that knows the Mac's directories: the Buildroot pass runs in
    # a container.
    assert_programs_name_no_builder_dir "$(cd "$(dirname "$0")/.." && pwd)" \
        "target/$RUST_TARGET/release" crates/embra-web-ui/dist
    # embra-init is the initramfs's /init: static, or the build stops here.
    # A Mac has no python3 for certain; the rootfs's checks, which run in the
    # container, read it again (assert_rootfs_invariants).
    [ "$(uname -s)" = "Darwin" ] || assert_init_is_static "target/$RUST_TARGET/release/embra-init" "$RUST_TARGET"
    # The release stamp beside the binaries: /etc/embraos-release in the image
    # and GRUB's slot line come from it (scripts/lib/image-common.sh).
    write_release_file "$RUST_TARGET" "$STORAGE_ENGINE"
    # wardsondb is a workspace member (crates/wardsondb, vendored 2026-07-17)
    # and builds in Step 1 with the other binaries. The former Step 2
    # sibling-repo build/copy is gone; Buildroot's wardsondb.mk picks the
    # binary up from target/${RUST_TARGET}/release/ as before.
    # (Step numbering keeps the gap deliberately — Steps 3/3.5/4/5 are
    # referenced by name across the build guides.)

    echo "=== Step 3: Create initramfs ==="
    # create_initramfs.sh respects RUST_TARGET env var (aarch64-aware version).
    RUST_TARGET="$RUST_TARGET" ./scripts/create_initramfs.sh
fi

# Step 3.5: stage the in-OS Rust toolchain for embra-guardian-v1.
# Unconditional w.r.t. --buildroot-only (Buildroot's local-SITE rsync
# needs vendor/rust-toolchain present before Step 4). SKIPPED on macOS:
# this aarch64 flow runs Step 4 in a linux/arm64 Docker container, and
# macOS lacks sha256sum/xz/curl by default — the Docker pass below stages
# it, and vendor/rust-toolchain rides the -v "$PWD":/work bind mount.
if [ "$(uname)" = "Darwin" ]; then
    echo "=== Step 3.5: in-OS Rust toolchain — deferred to the Docker Buildroot pass (macOS) ==="
else
    echo "=== Step 3.5: Stage in-OS Rust toolchain (embra-guardian-v1) ==="
    RUST_STAGE="$PWD/vendor/rust-toolchain"
    if [ -x "$RUST_STAGE/bin/cargo" ] && \
       [ "$(cat "$RUST_STAGE/RUST_VERSION" 2>/dev/null || true)" = "$RUST_TOOLCHAIN_VERSION" ]; then
        echo "in-OS Rust toolchain already staged ($RUST_TOOLCHAIN_VERSION) — skipping"
    else
        for tool in xz sha256sum curl; do
            command -v "$tool" &>/dev/null || {
                echo "ERROR: $tool is required to stage the in-OS Rust toolchain" >&2
                echo "  (Linux: apt-get install -y xz-utils curl coreutils)" >&2
                exit 1
            }
        done
        RUST_DIST_BASE="${RUST_DIST_BASE:-https://static.rust-lang.org/dist}"
        RUST_HOST="rust-${RUST_TOOLCHAIN_VERSION}-aarch64-unknown-linux-musl"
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
fi

# Step 3.6: stage the embedding model (KG-02). Architecture-INDEPENDENT —
# identical bytes serve x86_64 and aarch64 — but staged here too because
# Buildroot's local-SITE rsync needs vendor/embedding-model present before
# Step 4. Skipped on macOS for the same reason as Step 3.5: the Docker
# Buildroot pass stages it, riding the -v "$PWD":/work bind mount.
if [ "$(uname)" = "Darwin" ]; then
    echo "=== Step 3.6: embedding model — deferred to the Docker Buildroot pass (macOS) ==="
else
    echo "=== Step 3.6: Stage the embedding model (KG-02) ==="
    EMBED_MODEL_NAME="${EMBED_MODEL_NAME:-bge-small-en-v1.5}"
    EMBED_MODEL_REPO="${EMBED_MODEL_REPO:-BAAI/bge-small-en-v1.5}"
    EMBED_STAGE="$PWD/vendor/embedding-model"
    # The pins EMBED_ONNX_SHA and EMBED_TOKENIZER_SHA come from
    # scripts/lib/image-common.sh.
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
        curl -fSL --retry 3 -o "$EMBED_TMP/config.json" "$EMBED_BASE/config.json" || true
        echo "$EMBED_ONNX_SHA  $EMBED_TMP/model.onnx" | sha256sum -c --status - \
            || { echo "ERROR: sha256 mismatch for model.onnx" >&2; rm -rf "$EMBED_TMP"; exit 1; }
        echo "$EMBED_TOKENIZER_SHA  $EMBED_TMP/tokenizer.json" | sha256sum -c --status - \
            || { echo "ERROR: sha256 mismatch for tokenizer.json" >&2; rm -rf "$EMBED_TMP"; exit 1; }
        rm -rf "$EMBED_STAGE"
        mkdir -p "$(dirname "$EMBED_STAGE")"
        mv "$EMBED_TMP" "$EMBED_STAGE"
        chmod -R a+rX "$EMBED_STAGE"
        echo "staged $EMBED_MODEL_NAME -> $EMBED_STAGE"
    fi
fi

echo "=== Step 4: Buildroot ==="
# Buildroot requires a Linux host (compiles Linux kernel, uses Linux-specific tools)
if [ "$(uname)" = "Darwin" ]; then
    echo "ERROR: Buildroot cannot build natively on macOS."
    echo ""
    echo "Steps 0.5-3 (frontend + Rust cross-compilation + initramfs) completed successfully."
    echo "Storage engine '${EMBRA_STORAGE_ENGINE:-<unset>}' was baked into the embrad binary."
    echo ""
    echo "The Buildroot tree is arch-parameterized (external.mk EMBRAOS_RUST_TARGET"
    echo "+ genimage.cfg.in) — no per-arch patching. Build the disk image in Docker"
    echo "(no engine flag needed inside):"
    echo ""
    echo "  docker run --rm -v \"\$PWD\":/work -v embraos-br-aarch64:/work/buildroot-src \\"
    echo "    -w /work ubuntu:24.04 bash -c \\"
    echo "    \"apt-get update && apt-get install -y build-essential gcc g++ \\"
    echo "     unzip bc cpio rsync wget curl xz-utils python3 file git dosfstools qemu-utils && \\"
    echo "     FORCE_UNSAFE_CONFIGURE=1 ./scripts/build-image-aarch64.sh --buildroot-only\""
    echo ""
    echo "(Docker defaults to linux/arm64 on Apple Silicon — no Rosetta overhead."
    echo " The named volume keeps the Buildroot tree on the Docker VM's filesystem:"
    echo " building it on the bind mount exhausts macOS file-provider fds — EMFILE.)"
    echo ""
    echo "Or run this script on an ARM64 Linux machine."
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
clean_output_of_another_libc "$BUILDROOT_DIR" "buildroot/configs/$BUILDROOT_DEFCONFIG"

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
# checks no hash for a custom kernel version (scripts/lib/image-common.sh). On
# a Mac this runs inside the Docker pass, where curl and sha256sum are, and
# the tarball lands in the named volume's dl/linux/.
echo "=== Step 4a: Stage the Linux kernel $LINUX_KERNEL_VERSION (pinned) ==="
stage_kernel_tarball "$BUILDROOT_DIR"

# Configure and build
(cd "$BUILDROOT_DIR" && \
    make BR2_EXTERNAL="$(pwd)/../buildroot" "$BUILDROOT_DEFCONFIG" && \
    make -j"$JOBS" BR2_JLEVEL="$JOBS")

# The post-Buildroot checks, shared with the x86_64 script
# (scripts/lib/image-common.sh): the embedding model, the in-OS toolchain at
# the pinned version and that version only, no SSH server, the slot's
# contents; then the partition layout of the image. A check that fails
# removes the image this build produced (reject_image).
assert_rootfs_invariants "$RUST_TARGET"
assert_image_layout "$BUILDROOT_DIR/output/images/embraos.img"

echo "=== Step 5: Copy outputs ==="
mkdir -p output/images
cp "$BUILDROOT_DIR/output/images/embraos.img" output/images/
# The kernel serves the direct-kernel path of run-qemu-aarch64.sh
# (EMBRA_BOOT=direct); the squashfs is the slot image an OS update ships.
cp "$BUILDROOT_DIR/output/images/${KERNEL_NAME}" output/images/
cp "$BUILDROOT_DIR/output/images/rootfs.squashfs" output/images/
# The same disk for the other hypervisors, a folder each under output/images:
# vmware/ (embraos.ova, embraos.vmdk), hyper-v/ (embraos.vhdx) and parallels/
# (embraos.vmx with its VMDK, under VMware's Arm guest type and not imported
# anywhere yet); the raw image and the installer medium stay beside them
# (write_vm_images, scripts/lib/image-common.sh).
IMAGE_ENGINE="${STORAGE_ENGINE:-$(sed -n 's/^ENGINE=//p' "target/${RUST_TARGET}/release/embraos-release")}"
write_vm_images output/images/embraos.img output/images aarch64 "$IMAGE_ENGINE"
# The installer medium of this architecture, embraos.iso beside the raw image:
# the way onto a hypervisor that takes no foreign disk (write_installer_iso,
# scripts/lib/image-common.sh).
write_installer_iso "$BUILDROOT_DIR" output/images aarch64 "$IMAGE_ENGINE"

echo ""
echo "Build complete! (aarch64)"
echo "Run: ./scripts/run-qemu-aarch64.sh"
