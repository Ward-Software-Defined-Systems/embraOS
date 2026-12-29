#!/bin/bash
# Prepare the update artifacts of a release: the slot image, its signed
# manifest, and the upload lines.
#
#   ./scripts/release-update.sh --tag v0.24.0-phase2 --arch x86_64 --engine fjall --key ~/keys/update-signing.key
#   ./scripts/release-update.sh --self-test
#
# Writes into output/update/ (or --out):
#   embraos-<tag>-<arch>-<engine>.rootfs.squashfs   the slot image the build produced
#   embraos-<arch>-<engine>.manifest.json            update.v1: version, tag, build id, arch,
#                                                     engine, schema, kernel, the rootfs's size and
#                                                     sha256, when it was built, the notes URL
#   embraos-<arch>-<engine>.manifest.json.sig        a raw Ed25519 signature over the manifest
#                                                     bytes, base64, made with the operator's key
#   embraos-<tag>-<arch>-<engine>.iso                 the installer medium of the same build
#                                                     (a release asset on both architectures:
#                                                     William, 2026-11-08 for x86_64 and
#                                                     2026-11-11 for aarch64), with
#   embraos-<tag>-<arch>-<engine>.iso.sha256           its sha256sum line and
#   embraos-<tag>-<arch>-<engine>.iso.sha256.sig       the same Ed25519 signature over that line:
#                                                     `sha256sum -c` the first, verify the second
#                                                     against scripts/update-signing.pub; the OS
#                                                     never downloads the ISO (it is for a fresh
#                                                     install), so it carries no manifest
#
# The manifest's name carries no version: the OS fetches
# <source>/embraos-<arch>-<engine>.manifest.json from the release marked
# latest, verifies the signature against scripts/update-signing.pub (baked into
# the rootfs), and only then downloads the squashfs the manifest names. Every
# release uploads all four manifests (two architectures, two engines), or an
# instance of the missing pair sees "no manifest at this source"; the four
# installer media go up beside them.
#
# Uploading is the operator's step; the private key never enters the
# repository or CI. The tag must be the one the tree is at, the version the
# one CITATION.cff records, and the tree clean.
# The slot image and the installer medium must be the build of that commit:
# the build id in the image's release stamp and in the ISO's manifest is the
# tagged commit's, with no -dirty behind it.
#
# A release trusts no certificate authority of the builder's own. An image
# built with files in Imported_CAs/ carries them under
# /usr/share/embra/ca-certificates, and every machine that installs or updates
# from it would trust them. Nothing is signed when the slot image carries any
# (read with unsquashfs when one is at hand) or when the tree's Imported_CAs/
# holds certificate files, which are not in git and so survive the checkout
# of a tag. With an xorriso at hand the ISO must be the medium of the same
# root filesystem, so the check of the slot image covers it.
# --allow-imported-cas signs all the same, for a release meant for machines
# of one's own.
#
# A release carries the intelligence graphs and the seed knowledge packs of
# its commit and no other. A build bakes every *.graph.json of
# Imported_Intelligence/ and every *.knowledge.json of Seed_Knowledge/ that
# lies in its working tree, in git or not, and the release stamp says nothing
# of a file git does not track: an image built beside a graph of the builder's
# own carries it under the commit's build id. Nothing is signed when the slot
# image's two directories are not the tagged commit's files, name for name and
# byte for byte (read with unsquashfs).

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TAG=""; ARCH=""; ENGINE=""; KEY=""; ROOTFS=""; ISO=""; OUT="$ROOT/output/update"; SELF_TEST=0; ALLOW_IMPORTED_CAS=0
while [ $# -gt 0 ]; do
    case "$1" in
        --tag) TAG="${2:-}"; shift 2 ;;
        --arch) ARCH="${2:-}"; shift 2 ;;
        --engine) ENGINE="${2:-}"; shift 2 ;;
        --key) KEY="${2:-}"; shift 2 ;;
        --rootfs) ROOTFS="${2:-}"; shift 2 ;;
        --iso) ISO="${2:-}"; shift 2 ;;
        --out) OUT="${2:-}"; shift 2 ;;
        --allow-imported-cas) ALLOW_IMPORTED_CAS=1; shift ;;
        --self-test) SELF_TEST=1; shift ;;
        *) echo "ERROR: unknown argument: $1" >&2; exit 2 ;;
    esac
done

# openssl with Ed25519 raw signing (-rawin): OpenSSL 1.1.1 or later; macOS's
# LibreSSL openssl has none, Homebrew's openssl@3 does.
OPENSSL="${OPENSSL:-openssl}"
if ! grep -q '^OpenSSL [13]\.' <<< "$("$OPENSSL" version 2>/dev/null || true)"; then
    echo "ERROR: $OPENSSL is not OpenSSL 1.1.1+ (Ed25519 with -rawin is needed)." >&2
    echo "  macOS: brew install openssl@3 && OPENSSL=\$(brew --prefix openssl@3)/bin/openssl $0 ..." >&2
    exit 1
fi

sign() {   # sign <key.pem> <file> → base64 signature on stdout
    "$OPENSSL" pkeyutl -sign -rawin -inkey "$1" -in "$2" | base64 | tr -d '\n'
}
sha256_line() {   # sha256_line <file in the current directory> → the sha256sum line (GNU or BSD host)
    sha256sum "$1" 2>/dev/null || shasum -a 256 "$1"
}
sha256_check() {   # sha256_check <sums file in the current directory>; 0 when every line checks
    sha256sum -c --quiet "$1" >/dev/null 2>&1 || shasum -a 256 -c --quiet "$1" >/dev/null 2>&1
}
sha256_stdin() {   # the sha256 of standard input, the digits alone (GNU or BSD host)
    (sha256sum 2>/dev/null || shasum -a 256) | cut -d' ' -f1
}
verify() {   # verify <pub.pem> <file> <sig.b64>; 0 when one key verifies
    local pubs tmpsig rc=1
    tmpsig="$(mktemp)"
    base64 -d < "$3" > "$tmpsig"
    # Each PUBLIC KEY block of the file is tried.
    pubs="$(mktemp -d)"
    awk -v d="$pubs" '/BEGIN PUBLIC KEY/{n++; f=d"/"n".pem"} f{print > f} /END PUBLIC KEY/{f=""}' "$1"
    for k in "$pubs"/*.pem; do
        [ -f "$k" ] || continue
        if "$OPENSSL" pkeyutl -verify -rawin -pubin -inkey "$k" -in "$2" -sigfile "$tmpsig" >/dev/null 2>&1; then rc=0; break; fi
    done
    rm -rf "$tmpsig" "$pubs"
    return $rc
}

if [ "$SELF_TEST" -eq 1 ]; then
    T="$(mktemp -d)"
    "$OPENSSL" genpkey -algorithm ed25519 -out "$T/key.pem" 2>/dev/null
    "$OPENSSL" pkey -in "$T/key.pem" -pubout -out "$T/pub.pem" 2>/dev/null
    printf '{"format":"update.v1","version":"0.0.0-test"}' > "$T/manifest.json"
    sign "$T/key.pem" "$T/manifest.json" > "$T/manifest.json.sig"
    verify "$T/pub.pem" "$T/manifest.json" "$T/manifest.json.sig" || { echo "self-test: the signature did not verify" >&2; exit 1; }
    printf '{"format":"update.v1","version":"0.0.0-tampered"}' > "$T/manifest.json"
    if verify "$T/pub.pem" "$T/manifest.json" "$T/manifest.json.sig"; then echo "self-test: a tampered manifest verified" >&2; exit 1; fi
    # The ISO's checksum line and its signature, the way an operator checks them.
    head -c 65536 /dev/urandom > "$T/embraos-v0.0.0-test-x86_64-fjall.iso"
    (cd "$T" && sha256_line embraos-v0.0.0-test-x86_64-fjall.iso > embraos-v0.0.0-test-x86_64-fjall.iso.sha256)
    sign "$T/key.pem" "$T/embraos-v0.0.0-test-x86_64-fjall.iso.sha256" > "$T/embraos-v0.0.0-test-x86_64-fjall.iso.sha256.sig"
    (cd "$T" && sha256_check embraos-v0.0.0-test-x86_64-fjall.iso.sha256) || { echo "self-test: the ISO's checksum line did not check" >&2; exit 1; }
    verify "$T/pub.pem" "$T/embraos-v0.0.0-test-x86_64-fjall.iso.sha256" "$T/embraos-v0.0.0-test-x86_64-fjall.iso.sha256.sig" || { echo "self-test: the ISO's checksum signature did not verify" >&2; exit 1; }
    printf 'x' >> "$T/embraos-v0.0.0-test-x86_64-fjall.iso"
    if (cd "$T" && sha256_check embraos-v0.0.0-test-x86_64-fjall.iso.sha256) 2>/dev/null; then echo "self-test: a changed ISO passed its checksum" >&2; exit 1; fi
    rm -rf "$T"
    echo "self-test: a throwaway key signs, verifies, and refuses a tampered manifest; an ISO's checksum line signs, checks, and refuses a changed ISO"
    exit 0
fi

[ -n "$TAG" ] && [ -n "$ARCH" ] && [ -n "$ENGINE" ] && [ -n "$KEY" ] || {
    echo "Usage: $0 --tag <vX.Y.Z-phaseN> --arch <x86_64|aarch64> --engine <fjall|rocksdb> --key <private.pem> [--rootfs <squashfs>] [--iso <embraos.iso>] [--out <dir>] [--allow-imported-cas]" >&2
    exit 2
}
case "$ARCH" in x86_64|aarch64) ;; *) echo "ERROR: --arch must be x86_64 or aarch64" >&2; exit 2 ;; esac
case "$ENGINE" in fjall|rocksdb) ;; *) echo "ERROR: --engine must be fjall or rocksdb" >&2; exit 2 ;; esac
[ -f "$KEY" ] || { echo "ERROR: no key at $KEY" >&2; exit 2; }

cd "$ROOT"
# The release metadata, the tag and the tree agree, or nothing is signed.
VERSION="$(sed -n 's/^version: "\(.*\)"/\1/p' CITATION.cff | head -n1)"
[ "$TAG" = "v$VERSION" ] || { echo "ERROR: --tag $TAG is not v$VERSION (CITATION.cff)" >&2; exit 1; }
AT_TAG="$(git describe --tags --exact-match 2>/dev/null || true)"
[ "$AT_TAG" = "$TAG" ] || { echo "ERROR: the tree is at '${AT_TAG:-no tag}', not $TAG" >&2; exit 1; }
# The index is refreshed before it is asked (write_release_file in
# scripts/lib/image-common.sh says why): the plain test goes by cached stat
# data, and after a Docker pass on a Mac it calls every tracked file changed.
git update-index -q --refresh >/dev/null 2>&1 || true
git diff-index --quiet HEAD -- || { echo "ERROR: the tree has uncommitted changes" >&2; exit 1; }
SCHEMA="$(grep -oE 'CURRENT_SCHEMA_VERSION: u32 = [0-9]+' crates/embra-brain/src/migrations/mod.rs | grep -oE '[0-9]+$')"
[ -n "$SCHEMA" ] || { echo "ERROR: CURRENT_SCHEMA_VERSION not found" >&2; exit 1; }
KERNEL="$(sed -n 's/^LINUX_KERNEL_VERSION="\${LINUX_KERNEL_VERSION:-\(.*\)}"/\1/p' scripts/lib/image-common.sh | head -n1)"
BUILD_ID="$(git rev-parse --short=10 HEAD)"

if [ -z "$ROOTFS" ]; then
    for c in output/images/rootfs.squashfs buildroot-src/output/images/rootfs.squashfs; do
        [ -f "$c" ] && { ROOTFS="$c"; break; }
    done
fi
[ -n "$ROOTFS" ] && [ -f "$ROOTFS" ] || { echo "ERROR: no rootfs.squashfs (build the image, or --rootfs <path>)" >&2; exit 1; }

# The slot image names its own arch and engine; with unsquashfs present they
# are checked against the flags, and the slot's /boot is checked whole: the
# five files GRUB reads from a slot (boot_slot and the slot's version line,
# buildroot/board/embraos/grub.cfg.in), the kernel under the name of the
# architecture. A slot that lacks one does not boot, and the machine that
# took the update falls back after its trial.
if command -v unsquashfs >/dev/null 2>&1; then
    REL="$(unsquashfs -cat "$ROOTFS" etc/embraos-release 2>/dev/null || true)"
    [ -n "$REL" ] || { echo "ERROR: $ROOTFS carries no /etc/embraos-release" >&2; exit 1; }
    for pair in "ARCH=$ARCH" "ENGINE=$ENGINE" "VERSION=$VERSION"; do
        grep -qx "$pair" <<< "$REL" || { echo "ERROR: $ROOTFS says $(echo "$REL" | grep "^${pair%%=*}=" ), not $pair" >&2; exit 1; }
    done
    # The build of the tagged commit and no other. The stamp's BUILD_ID is the
    # commit the image was built from, with -dirty behind it when that tree had
    # changes (write_release_file, scripts/lib/image-common.sh), and the
    # manifest signed below names HEAD's. An image of the same version from
    # another commit would go out under this commit's id, and a machine
    # installed from it would read the release as another build of its own
    # version: until 2026-11-13 nothing here compared the two.
    IMAGE_BUILD_ID="$(echo "$REL" | sed -n 's/^BUILD_ID=//p' | head -n1)"
    [ "$IMAGE_BUILD_ID" = "$BUILD_ID" ] || {
        echo "ERROR: $ROOTFS is build '${IMAGE_BUILD_ID:-unnamed}' and $TAG is build $BUILD_ID: a release's slot image is built from the tagged commit, in a tree without uncommitted changes (-dirty names one that had some)" >&2
        exit 1
    }
    # And with the Buildroot this tree is pinned to (scripts/lib/buildroot-tree.sh):
    # its recipes and hashes made everything in the image but our own programs.
    # shellcheck source=scripts/lib/buildroot-tree.sh
    source "$ROOT/scripts/lib/buildroot-tree.sh"
    IMAGE_BUILDROOT="$(echo "$REL" | sed -n 's/^BUILDROOT=//p' | head -n1)"
    [ "$IMAGE_BUILDROOT" = "$BUILDROOT_PINNED_COMMIT" ] || {
        echo "ERROR: $ROOTFS was built with Buildroot '${IMAGE_BUILDROOT:-unnamed}', and $TAG is pinned to $BUILDROOT_PINNED_COMMIT ($BUILDROOT_PINNED_VERSION)" >&2
        exit 1
    }
    case "$ARCH" in x86_64) KERNEL_IMAGE="bzImage" ;; aarch64) KERNEL_IMAGE="Image" ;; esac
    # A file is there when the listing has its own line. unsquashfs lists the
    # parents of a path the image lacks and exits 0, so its exit status says
    # nothing: this loop read it until 2026-11-11 and could not fail.
    BOOT_LISTING="$(unsquashfs -ls "$ROOTFS" boot 2>/dev/null || true)"
    for f in "boot/$KERNEL_IMAGE" boot/initramfs.cpio.gz boot/firmware.cpio.gz boot/ucode.cpio boot/embraos-slot.cfg; do
        printf '%s\n' "$BOOT_LISTING" | grep -Fx "squashfs-root/$f" >/dev/null || { echo "ERROR: $ROOTFS lacks /$f" >&2; exit 1; }
    done
else
    echo "WARNING: unsquashfs is not installed; the slot image is not inspected" >&2
fi

# No certificate authority of the builder's own in a release (the header says
# why). The slot image's own listing decides, and the tree's folder is asked
# as well, since the next build of this tree bakes what it holds. An image
# that cannot be read is not signed either: without an unsquashfs nothing
# here could tell, and a guard that passes what it cannot see is none.
# shellcheck source=scripts/lib/imported-cas.sh
source "$ROOT/scripts/lib/imported-cas.sh"
IMAGE_CAS=""; IMAGE_UNREAD=0
if command -v unsquashfs >/dev/null 2>&1; then
    # A listing of a path the image lacks is its parents and exit 0, so the
    # files are the lines under the directory, and no line is no file.
    IMAGE_CAS="$( (unsquashfs -ls "$ROOTFS" "$IMPORTED_CAS_ROOTFS_DIR" 2>/dev/null || true) \
        | sed -n "s|^squashfs-root/$IMPORTED_CAS_ROOTFS_DIR/||p" | tr '\n' ' ')"
else
    IMAGE_UNREAD=1
fi
TREE_CAS="$(imported_cas_list "$ROOT" | tr '\n' ' ')"
if [ -n "$IMAGE_CAS" ] || [ -n "$TREE_CAS" ] || [ "$IMAGE_UNREAD" -eq 1 ]; then
    if [ -n "$IMAGE_CAS" ]; then
        echo "$ROOTFS carries imported certificate authorities under /$IMPORTED_CAS_ROOTFS_DIR: ${IMAGE_CAS% }" >&2
    fi
    if [ -n "$TREE_CAS" ]; then
        echo "$IMPORTED_CAS_FOLDER/ of this tree holds certificate files: ${TREE_CAS% }" >&2
    fi
    if [ "$IMAGE_UNREAD" -eq 1 ]; then
        echo "$ROOTFS cannot be read for imported certificate authorities: no unsquashfs (Ubuntu: apt-get install squashfs-tools; macOS: brew install squashfs)" >&2
    fi
    if [ "$ALLOW_IMPORTED_CAS" -eq 1 ]; then
        echo "NOTE: --allow-imported-cas: signing all the same. Every machine that installs or updates from this release trusts whatever authorities the image carries." >&2
    else
        echo "ERROR: nothing is signed. A release trusts no certificate authority of the builder's own: every machine that installs or updates from it would trust them." >&2
        if [ -n "$IMAGE_CAS" ] || [ -n "$TREE_CAS" ]; then
            echo "       Move the files out of $IMPORTED_CAS_FOLDER/ and rebuild." >&2
        fi
        if [ "$IMAGE_UNREAD" -eq 1 ]; then
            echo "       Install unsquashfs, so that the slot image can be read." >&2
        fi
        echo "       --allow-imported-cas signs all the same, for a release meant for machines of your own." >&2
        exit 1
    fi
fi

# The intelligence graphs and the seed knowledge packs of the tagged commit
# and no other (the header says why). A directory of the slot image is read as
# its /boot is, a file being there when the listing has its line, and it is
# compared with the commit's folder, never with the tree's: the image may come
# from another host's tree.
# in_lines <line> <lines>: 0 when one of the lines is that line. Matched in the
# shell: a grep -q at the end of a pipe leaves early, and under pipefail the
# writer's SIGPIPE would read as no match.
in_lines() {
    case "
$2
" in *"
$1
"*) return 0 ;; esac
    return 1
}
# committed_files <folder of the repository> <suffix>: the names of the tagged
# commit's files of that suffix in the folder, one a line, sorted. A function
# of its own: bash 3.2, which macOS runs this script with, parses no case
# inside a command substitution.
committed_files() {
    local name
    git -c core.quotePath=false ls-tree --name-only HEAD "$1/" | while IFS= read -r name; do
        case "$name" in
            "$1"/*."$2") printf '%s\n' "${name##*/}" ;;
        esac
    done | LC_ALL=C sort
}
# baked_is_the_commits <directory in the image> <folder of the repository>
# <suffix> <what a file of it is>: 0 when the directory holds the folder's
# files of that suffix as the tagged commit has them and nothing else; a line
# on stderr for each file that is not so.
baked_is_the_commits() {
    local dir="$1" folder="$2" suffix="$3" what="$4" image commit name want have faults=0
    image="$( (unsquashfs -ls "$ROOTFS" "$dir" 2>/dev/null || true) | sed -n "s|^squashfs-root/$dir/||p" | LC_ALL=C sort)"
    commit="$(committed_files "$folder" "$suffix")"
    while IFS= read -r name; do
        [ -n "$name" ] || continue
        if ! in_lines "$name" "$commit"; then
            echo "$ROOTFS carries the $what $name, which $TAG does not hold in $folder/" >&2
            faults=$((faults + 1))
        fi
    done <<< "$image"
    while IFS= read -r name; do
        [ -n "$name" ] || continue
        if ! in_lines "$name" "$image"; then
            echo "$ROOTFS lacks the $what $name of $TAG" >&2
            faults=$((faults + 1))
            continue
        fi
        want="$(git cat-file blob "HEAD:$folder/$name" 2>/dev/null | sha256_stdin || true)"
        have="$( (unsquashfs -cat "$ROOTFS" "$dir/$name" 2>/dev/null || true) | sha256_stdin || true)"
        if [ "${#want}" -ne 64 ] || [ "$have" != "$want" ]; then
            echo "$ROOTFS carries another $name than $TAG holds in $folder/ (sha256 ${have:-unread}; the commit's is ${want:-unread})" >&2
            faults=$((faults + 1))
        fi
    done <<< "$commit"
    [ "$faults" -eq 0 ]
}
if [ "$IMAGE_UNREAD" -eq 1 ]; then
    # Reached under --allow-imported-cas alone: the slot image was not read.
    echo "NOTE: the slot image's intelligence graphs and seed knowledge packs are not compared with $TAG: no unsquashfs." >&2
else
    BAKED_OK=1
    baked_is_the_commits usr/share/embra/imported-intelligence Imported_Intelligence graph.json "intelligence graph" || BAKED_OK=0
    baked_is_the_commits usr/share/embra/seed-knowledge Seed_Knowledge knowledge.json "seed knowledge pack" || BAKED_OK=0
    if [ "$BAKED_OK" -eq 0 ]; then
        echo "ERROR: nothing is signed. A release carries the intelligence graphs and the seed knowledge packs of its commit and no other: every machine installed or updated from it would offer the one for import and load the other into its knowledge graph." >&2
        echo "       Move the files that are not the commit's out of Imported_Intelligence/ and Seed_Knowledge/, build again at $TAG and sign that build." >&2
        exit 1
    fi
fi

# From here on nothing is written until every check has passed: the slot
# image's hash, the installer medium of the same build, and the key. A run
# that is refused leaves nothing in $OUT. Until 2026-11-11 the manifest was
# written and signed before the ISO was looked at, so a run refused at the
# ISO left a signed pair that read as ready to upload.
FILE="embraos-${TAG}-${ARCH}-${ENGINE}.rootfs.squashfs"
MANIFEST_NAME="embraos-${ARCH}-${ENGINE}.manifest.json"
ISO_FILE="embraos-${TAG}-${ARCH}-${ENGINE}.iso"
SIZE="$(stat -c %s "$ROOTFS" 2>/dev/null || stat -f %z "$ROOTFS")"
SHA="$( (sha256sum "$ROOTFS" 2>/dev/null || shasum -a 256 "$ROOTFS") | cut -d' ' -f1)"
[ -n "$SIZE" ] && [ "${#SHA}" -eq 64 ] || { echo "ERROR: $ROOTFS could not be measured (size '$SIZE', sha256 '$SHA')" >&2; exit 1; }

# The installer ISO of the same build, on either architecture: copied under
# the release's name, its sha256sum line signed with the same key. Its
# embedded manifest is checked against the flags when an xorriso is at hand:
# the host's, or Buildroot's under buildroot-src/output/host/bin (on a Mac
# the Buildroot tree is inside the Docker volume, so there it is Homebrew's
# xorriso or the warning below).
if [ -z "$ISO" ]; then
    for c in output/images/embraos.iso; do
        [ -f "$c" ] && { ISO="$c"; break; }
    done
fi
[ -n "$ISO" ] && [ -f "$ISO" ] || { echo "ERROR: no embraos.iso (build the image, or --iso <path>): the installer medium is a release asset" >&2; exit 1; }
XORRISO="$(command -v xorriso || ls buildroot-src/output/host/bin/xorriso 2>/dev/null | head -n1 || true)"
if [ -n "$XORRISO" ]; then
    ISO_TMP="$(mktemp -d)"
    "$XORRISO" -osirrox on -indev "$ISO" -extract /embraos/install.manifest "$ISO_TMP/manifest" >/dev/null 2>&1 || true
    ISO_MANIFEST="$(cat "$ISO_TMP/manifest" 2>/dev/null || true)"
    rm -rf "$ISO_TMP"
    [ -n "$ISO_MANIFEST" ] || { echo "ERROR: $ISO carries no /embraos/install.manifest" >&2; exit 1; }
    for pair in "ARCH=$ARCH" "ENGINE=$ENGINE" "VERSION=$VERSION"; do
        grep -qx "$pair" <<< "$ISO_MANIFEST" || { echo "ERROR: $ISO says $(echo "$ISO_MANIFEST" | grep "^${pair%%=*}="), not $pair" >&2; exit 1; }
    done
    # The medium of the tagged commit's build, as the slot image is: the ISO's
    # manifest takes its BUILD_ID from the same release stamp.
    ISO_BUILD_ID="$(echo "$ISO_MANIFEST" | sed -n 's/^BUILD_ID=//p' | head -n1)"
    [ "$ISO_BUILD_ID" = "$BUILD_ID" ] || {
        echo "ERROR: $ISO is build '${ISO_BUILD_ID:-unnamed}' and $TAG is build $BUILD_ID: a release's installer medium is built from the tagged commit, in a tree without uncommitted changes (-dirty names one that had some)" >&2
        exit 1
    }
    # The medium of the same build: its root filesystem is the slot image
    # this run signs, so what was checked of that image holds for the ISO
    # too (the imported certificate authorities among it).
    grep -qx "ROOTFS_SHA256=$SHA" <<< "$ISO_MANIFEST" || {
        echo "ERROR: $ISO was built around another root filesystem ($(echo "$ISO_MANIFEST" | grep '^ROOTFS_SHA256=')) than $ROOTFS (sha256 $SHA): a release's installer medium is the one of the same build" >&2
        exit 1
    }
else
    echo "WARNING: no xorriso; the ISO's embedded manifest is not inspected" >&2
fi

# The key: its public half is in scripts/update-signing.pub, or the OS
# verifies nothing this run would sign. A probe is signed and checked before
# the release's own files are made.
PROBE="$(mktemp -d)"
printf 'embraOS release key probe\n' > "$PROBE/probe"
if ! sign "$KEY" "$PROBE/probe" > "$PROBE/probe.sig" 2>/dev/null || ! verify scripts/update-signing.pub "$PROBE/probe" "$PROBE/probe.sig"; then
    rm -rf "$PROBE"
    echo "ERROR: $KEY does not sign what scripts/update-signing.pub verifies — is the key's public half in it? Nothing is written." >&2
    exit 1
fi
rm -rf "$PROBE"

# The six files are made in a staging directory inside $OUT and moved out of
# it together once each is made and verified, so a run that fails here (a
# full disk, a source that changed under the copy) leaves none of them.
mkdir -p "$OUT"
STAGE="$(mktemp -d "$OUT/.release-stage.XXXXXX")"
trap 'if [ -n "${STAGE:-}" ] && [ -d "$STAGE" ]; then rm -rf "$STAGE"; fi' EXIT
MANIFEST="$STAGE/$MANIFEST_NAME"
cp "$ROOTFS" "$STAGE/$FILE"
COPY_SHA="$( (sha256sum "$STAGE/$FILE" 2>/dev/null || shasum -a 256 "$STAGE/$FILE") | cut -d' ' -f1)"
[ "$COPY_SHA" = "$SHA" ] || { echo "ERROR: the copy of $ROOTFS is not the image that was checked (sha256 $COPY_SHA, checked $SHA): it changed during the run" >&2; exit 1; }
BUILT="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
REPO_URL="https://github.com/Ward-Software-Defined-Systems/embraOS"
printf '{"format":"update.v1","version":"%s","tag":"%s","build_id":"%s","arch":"%s","engine":"%s","schema_version":%s,"kernel":"%s","rootfs":{"file":"%s","url":"%s/releases/download/%s/%s","size":%s,"sha256":"%s"},"built":"%s","notes_url":"%s/releases/tag/%s"}\n' \
    "$VERSION" "$TAG" "$BUILD_ID" "$ARCH" "$ENGINE" "$SCHEMA" "$KERNEL" "$FILE" "$REPO_URL" "$TAG" "$FILE" "$SIZE" "$SHA" "$BUILT" "$REPO_URL" "$TAG" > "$MANIFEST"
sign "$KEY" "$MANIFEST" > "$MANIFEST.sig"
verify scripts/update-signing.pub "$MANIFEST" "$MANIFEST.sig" || {
    echo "ERROR: the signature does not verify against scripts/update-signing.pub — is the key's public half in it?" >&2
    exit 1
}
cp "$ISO" "$STAGE/$ISO_FILE"
(cd "$STAGE" && sha256_line "$ISO_FILE" > "$ISO_FILE.sha256")
sign "$KEY" "$STAGE/$ISO_FILE.sha256" > "$STAGE/$ISO_FILE.sha256.sig"
verify scripts/update-signing.pub "$STAGE/$ISO_FILE.sha256" "$STAGE/$ISO_FILE.sha256.sig" || {
    echo "ERROR: the ISO's checksum signature does not verify against scripts/update-signing.pub" >&2
    exit 1
}
ISO_SIZE="$(stat -c %s "$STAGE/$ISO_FILE" 2>/dev/null || stat -f %z "$STAGE/$ISO_FILE")"
for f in "$FILE" "$MANIFEST_NAME" "$MANIFEST_NAME.sig" "$ISO_FILE" "$ISO_FILE.sha256" "$ISO_FILE.sha256.sig"; do
    mv -f "$STAGE/$f" "$OUT/$f"
done
rmdir "$STAGE"
STAGE=""
MANIFEST="$OUT/$MANIFEST_NAME"
ISO_UPLOADS=" \"$OUT/$ISO_FILE\" \"$OUT/$ISO_FILE.sha256\" \"$OUT/$ISO_FILE.sha256.sig\""

echo "written to $OUT:"
echo "  $FILE  ($SIZE bytes, sha256 $SHA)"
echo "  $(basename "$MANIFEST")  (schema $SCHEMA, kernel $KERNEL, build $BUILD_ID)"
echo "  $(basename "$MANIFEST").sig"
echo "  $ISO_FILE  ($ISO_SIZE bytes; the installer medium)"
echo "  $ISO_FILE.sha256  and  $ISO_FILE.sha256.sig  (the checksum line and its signature)"
echo ""
echo "Upload to the release (the operator's step):"
echo "  gh release upload $TAG \"$OUT/$FILE\" \"$MANIFEST\" \"$MANIFEST.sig\"$ISO_UPLOADS --clobber"
