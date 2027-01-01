#!/bin/bash
# Pre-seed STATE and DATA partitions for testing.
# Copies existing Phase 0 data so the system boots directly to Operational mode
# instead of going through Learning Mode.
#
# Usage: ./scripts/seed-state.sh [<image>] [--image <path>] [--phase0-data <dir>]
#                                [--soul-hash <hash>] [--import-dir <dir>]
#                                [--seed-dir <dir>] [--ca-dir <dir>]
#                                [--update-key <pem>] [--wipe <targets>] [--yes]
#
# --import-dir copies *.graph.json intelligence files into STATE's
# imported-intelligence/ directory so Learning Mode offers them for import
# at first boot (they take precedence over the rootfs-baked examples on
# filename collisions).
#
# --seed-dir copies *.knowledge.json seed packs into STATE's
# seed-knowledge/ directory; the brain's boot reconcile loads them into the
# knowledge graph. Seed your own packs: a copy of a pack the OS ships is
# ignored at boot (the image's copy loads; the boot journal names the copy).
#
# --ca-dir copies *.pem / *.crt root CA certificates into STATE's
# ca-certificates/ directory (certificates alone: a private key among them
# is refused, scripts/lib/seed-inputs.sh); embrad merges them with the stock CA bundle
# at boot and exports GIT_SSL_CAINFO/SSL_CERT_FILE so the git tools trust
# self-hosted git servers (e.g. GitLab behind an mkcert CA). The brain's
# HTTP clients read the same directory themselves, at the first client a
# boot builds and again after /ca import and /ca remove: the GitLab tools,
# the Guardian transport with its WebSocket connections, the providers,
# directly or through an HTTPS provider gateway (/local-ai-gateway).
#
# Image resolution (same precedence as run-qemu.sh and embraos-backup.sh, so
# you always seed the image QEMU will actually boot):
#   explicit arg / --image  →  $EMBRAOS_IMAGE  →  buildroot-src/output/images/
#   →  output/images/
#
# Privileges: loop-mounting needs root. Run it plainly (sudo is invoked per
# command) or under sudo — both work.
#
# NOTE: This script requires Linux. On macOS use ./scripts/seed-state-mac.sh,
# which runs this same script inside a privileged Docker container.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
EMBRAOS_ROOT="${EMBRAOS_ROOT:-$(dirname "$SCRIPT_DIR")}"

# Partitions are found by their GPT names (buildroot/board/embraos/layout.sh;
# one template builds both arches): STATE is `state`, DATA is `data`. The
# numbers moved when the two OS slots arrived, the names did not, and a
# Phase 1 image carries the same two names.
# shellcheck source=lib/disk-layout.sh
source "$SCRIPT_DIR/lib/disk-layout.sh"
STATE_PART=state
DATA_PART=data
SECTOR_SIZE=512

die() { echo "ERROR: $*" >&2; exit 1; }

usage() {
    cat <<'EOF'
seed-state.sh — pre-seed STATE and DATA partitions of an embraOS disk image

Usage:
  ./scripts/seed-state.sh [<image>] [options]

Options:
  --image <path>          Disk image to seed (same as the positional argument)
  --wipe <targets>        Reformat before seeding: state | data | state,data | all
  --yes                   Skip the wipe confirmation (for non-interactive use)
  --phase0-data <dir>     Copy <dir>/wardsondb/ into DATA
  --soul-hash <hash>      Write <hash> to STATE/soul.sha256
  --import-dir <dir>      Copy *.graph.json into STATE/imported-intelligence/
  --seed-dir <dir>        Copy *.knowledge.json (your own packs) into STATE/seed-knowledge/;
                          a copy of a pack the OS ships is ignored at boot
  --ca-dir <dir>          Copy *.pem / *.crt into STATE/ca-certificates/ (certificates alone:
                          a file that holds a private key is refused; at most 1 MiB a
                          file, its name letters, digits, dots, dashes and underscores)
  --update-key <pem>      Copy an Ed25519 public key (SubjectPublicKeyInfo PEM) to STATE/update-signing.pub:
                          the operator's own release signing key, trusted beside the image's
  -h, --help              Show this help

--wipe reformats the named partitions (ext4, original labels) before any
seeding, so a clean first boot and a fresh seed are one command:

  ./scripts/seed-state.sh --wipe state,data                # back to Config Wizard
  ./scripts/seed-state.sh --wipe state,data --ca-dir <dir> # reset, then seed

Wiping STATE destroys the soul hash, PKI, API keys and tokens, the console
passphrase and the network's settings; wiping DATA destroys the configuration
with the keys and tokens stored in it, WardSONDB (all memory and sessions) and
the workspace, with the in-OS backups, the files of the native models
(experimental; a model is installed again), the epoch the machine is in and
the ledger's database (experimental). Both are irreversible.
Wiping DATA alone also removes STATE/soul.sha256: a sealed hash with no soul
document halts the next boot. A soul without its hash does as well: wiping
STATE alone on an image whose soul is sealed is refused unless --soul-hash
gives the hash again, and so it is where that cannot be seen: a STATE that
does not mount, or one whose VM was ended and not stopped. A STATE that holds
no filesystem shows nothing of a soul: it is wiped once you confirm it, with a
warning, since a soul on DATA would be without its hash.

Environment:
  EMBRAOS_IMAGE   Disk image path (overridden by the argument/--image)
  EMBRAOS_ROOT    Project root (default: parent of scripts/)

Image is searched in this order — matching run-qemu.sh, so you seed what boots:
  argument/--image, $EMBRAOS_IMAGE,
  buildroot-src/output/images/embraos.img, output/images/embraos.img

On macOS use ./scripts/seed-state-mac.sh (same options).
EOF
}

# --- Argument parsing ---------------------------------------------------
# The image is an optional positional accepted anywhere, or --image. Both the
# documented form (`seed-state.sh <image> --ca-dir <dir>`) and a bare
# `seed-state.sh --ca-dir <dir>` work; the old code treated $1 as the image
# unconditionally, so the latter died with "Unknown option: <dir>".

IMAGE_ARG=""
PHASE0_DATA=""
SOUL_HASH=""
IMPORT_DIR=""
SEED_DIR=""
CA_DIR=""
UPDATE_KEY=""
WIPE=""
ASSUME_YES=0

need() { [ "$1" -ge 2 ] || die "$2 requires a value"; }

while [ $# -gt 0 ]; do
    case "$1" in
        --image)       need $# --image;       IMAGE_ARG="$2";   shift 2 ;;
        --wipe)        need $# --wipe;        WIPE="$2";        shift 2 ;;
        --yes|-y)      ASSUME_YES=1; shift ;;
        --phase0-data) need $# --phase0-data; PHASE0_DATA="$2"; shift 2 ;;
        --soul-hash)   need $# --soul-hash;   SOUL_HASH="$2";   shift 2 ;;
        --import-dir)  need $# --import-dir;  IMPORT_DIR="$2";  shift 2 ;;
        --seed-dir)    need $# --seed-dir;    SEED_DIR="$2";    shift 2 ;;
        --ca-dir)      need $# --ca-dir;      CA_DIR="$2";      shift 2 ;;
        --update-key)  need $# --update-key;  UPDATE_KEY="$2";  shift 2 ;;
        -h|--help)     usage; exit 0 ;;
        -*)            echo "Unknown option: $1" >&2; echo >&2; usage >&2; exit 1 ;;
        *)             [ -z "$IMAGE_ARG" ] || die "unexpected extra argument: $1"
                       IMAGE_ARG="$1"; shift ;;
    esac
done

# --- Image resolution ---------------------------------------------------
# Same precedence as run-qemu.sh / run-qemu-aarch64.sh / embraos-backup.sh.
# An explicitly-passed relative path stays relative to the CWD; the defaults
# are anchored on EMBRAOS_ROOT so the script works from any directory.

if [ -n "$IMAGE_ARG" ]; then
    IMAGE="$IMAGE_ARG"; IMAGE_SOURCE="argument"
elif [ -n "${EMBRAOS_IMAGE:-}" ]; then
    IMAGE="$EMBRAOS_IMAGE"; IMAGE_SOURCE="\$EMBRAOS_IMAGE"
elif [ -f "${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img" ]; then
    IMAGE="${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img"; IMAGE_SOURCE="buildroot-src (freshest build)"
elif [ -f "${EMBRAOS_ROOT}/output/images/embraos.img" ]; then
    IMAGE="${EMBRAOS_ROOT}/output/images/embraos.img"; IMAGE_SOURCE="output/images"
else
    echo "ERROR: No disk image found." >&2
    echo "  Searched: ${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img" >&2
    echo "            ${EMBRAOS_ROOT}/output/images/embraos.img" >&2
    echo "  Pass one explicitly or set EMBRAOS_IMAGE. Build with ./scripts/build-image.sh --storage-engine <fjall|rocksdb>" >&2
    exit 1
fi

[ -f "$IMAGE" ] || die "Image not found: $IMAGE"

# embra-trustd holds the soul against these very letters, and halts.
if [ -n "$SOUL_HASH" ]; then
    SOUL_HASH=$(printf '%s' "$SOUL_HASH" | tr 'A-F' 'a-f')
    [[ "$SOUL_HASH" =~ ^[0-9a-f]{64}$ ]] || die "--soul-hash is the SHA-256 of the sealed soul, 64 hexadecimal digits; nothing was changed"
fi

echo "Seeding disk image: $IMAGE"
echo "  (resolved from: $IMAGE_SOURCE)"

# --- What is to be copied -------------------------------------------------
# Before anything is wiped or mounted (lib/seed-inputs.sh).
# shellcheck source=lib/seed-inputs.sh
source "$SCRIPT_DIR/lib/seed-inputs.sh"
seed_inputs_check "$PHASE0_DATA" "$IMPORT_DIR" "$SEED_DIR" "$CA_DIR" "$UPDATE_KEY" "$(command -v openssl || true)"

# --- Safety: refuse to seed an image a running VM has open ---------------
# Seeding an image QEMU has open corrupts it. Each running QEMU is asked for
# what it has open, so a VM running a DIFFERENT image does not block seeding
# this one — with multiple builds around, a coarse check blocks legitimate
# work. It stays fail-closed: an embraOS VM whose image cannot be determined
# refuses the seed (scripts/lib/vm-guard.sh).
#
# Inside the Docker wrapper this is a no-op (a container cannot see host
# processes) — seed-state-mac.sh runs the same check on the host.
source "$SCRIPT_DIR/lib/vm-guard.sh"

check_no_vm_using_image

# --- Privileges ---------------------------------------------------------
# Empty when already root (the Docker wrapper's container, or `sudo seed-state.sh`);
# ubuntu:24.04 ships no sudo binary at all.
if [ "$(id -u)" -eq 0 ]; then
    SUDO=""
elif command -v sudo >/dev/null 2>&1; then
    SUDO="sudo"
else
    die "not root and sudo not found (loop-mounting needs root)"
fi

# --- Partition geometry + mounting --------------------------------------
# Read the GPT directly (lib/disk-layout.sh, partx by partition name) and
# mount by byte offset rather than using `losetup --partscan` + ${LOOPDEV}pN:
# inside a container the /dev/loopNpM partition nodes depend on udev and are
# unreliable. partx lives in util-linux, Priority:required, so the Docker
# wrapper installs no packages at all.

get_partition_geometry() {   # get_partition_geometry <gpt name>
    local part_name=$1 line start_sector sectors

    # partx exits 0 with empty output for a missing partition — test the value.
    line=$(partition_by_name "$IMAGE" "$part_name")
    [ -n "$line" ] || die "no partition named '$part_name' in $IMAGE (not an embraOS image?)"

    read -r start_sector sectors <<< "$line" || true
    [ -n "$start_sector" ] && [ -n "$sectors" ] || die "malformed geometry for partition '$part_name': $line"

    PART_OFFSET=$((start_sector * SECTOR_SIZE))
    PART_SIZE=$((sectors * SECTOR_SIZE))
}

mount_partition() {   # mount_partition <gpt name> <mount point>
    local part_name=$1 mount_point=$2
    ! partition_is_luks "$IMAGE" "$part_name" \
        || die "partition '${part_name}' is encrypted (LUKS2): it is not mounted from the host; nothing was changed"
    get_partition_geometry "$part_name"
    # mount(8) allocates the loop device itself with autoclear, so umount detaches it.
    $SUDO mount -o "loop,offset=${PART_OFFSET},sizelimit=${PART_SIZE},${IMAGE_MOUNT_OPTIONS}" "$IMAGE" "$mount_point"
    echo "Mounted partition '${part_name}' → ${mount_point} (offset=${PART_OFFSET} size=${PART_SIZE})"
}

# --- Optional wipe ------------------------------------------------------
# Runs BEFORE anything is mounted — reformatting a mounted filesystem would
# corrupt it. Replaces the old hand-run QUICK-START recipe, which used
# `losetup --partscan` + `${LOOPDEV}p3` and so was impossible on macOS.

wipe_partition() {   # wipe_partition <gpt name> <label>
    local part_name=$1 label=$2
    ! partition_is_luks "$IMAGE" "$part_name" \
        || die "partition '${part_name}' is encrypted (LUKS2): it is not wiped from the host; nothing was changed"
    get_partition_geometry "$part_name"
    # `mke2fs -E offset=` writes ONLY within [offset, offset+size) — no loop
    # device at all, so this behaves identically on a Linux host and inside the
    # Docker wrapper, and cannot leak a loop device. e2fsprogs is Priority:
    # required, so the wrapper's container still installs nothing.
    $SUDO mkfs.ext4 -q -F -E offset="${PART_OFFSET}" -L "$label" \
        "$IMAGE" "$((PART_SIZE / 1024))k"
    echo "  wiped $label ('${part_name}', $((PART_SIZE / 1048576)) MiB)"
}

# sealed_on_state: what STATE says of a sealed soul, in one word on the
# output: `no`, `yes <the hash>`, `half` (the mark of a seal that a start of the
# machine finishes, crates/embra-boot/src/seal.rs), `unclean` where it shows
# none and its journal was not read, `blank` where no ext4 filesystem is, or
# `unread <why>` where the image is not read, or one does not mount, or its
# hash is none. It is looked at
# and not written: read-only, and without the journal of a VM that was ended
# and not stopped, which a read-only device does not replay.
sealed_on_state() {
    local parent point how said hash magic why=""
    get_partition_geometry "$STATE_PART"
    # ext4's two bytes, 0x38 into the superblock that begins at 1024. Two
    # that were not read are no empty partition.
    magic=$({ dd if="$IMAGE" bs=1 skip="$((PART_OFFSET + 1080))" count=2 2>/dev/null || true; } | od -An -tx1 | tr -d ' \n')
    case "$magic" in
        53ef) ;;
        ????) echo blank; return 0 ;;
        *) echo "unread its first blocks could not be read from the image"; return 0 ;;
    esac
    parent=$(mktemp -d)
    point=$(image_mount_point "$parent" look)
    said=""
    for how in ro ro,noload; do
        why=$($SUDO mount -o "loop,offset=${PART_OFFSET},sizelimit=${PART_SIZE},${IMAGE_MOUNT_OPTIONS},${how}" "$IMAGE" "$point" 2>&1) || continue
        said=no
        [ "$how" = ro ] || said=unclean
        if $SUDO test -e "$point/soul.sha256"; then
            hash=$($SUDO cat "$point/soul.sha256" 2>/dev/null | tr -d '[:space:]\0' || true)
            said="yes $hash"
            [[ "$hash" =~ ^[0-9a-f]{64}$ ]] || said="unread its soul.sha256 holds no hash"
        elif $SUDO test -e "$point/soul.sealing"; then
            said=half
        fi
        $SUDO umount "$point" 2>/dev/null || true
        break
    done
    rmdir "$point" "$parent" 2>/dev/null || true
    echo "${said:-unread $(echo "$why" | tr '\n' ' ' | cut -c1-200)}"
}

# --- The end of a run ------------------------------------------------------
# Whatever ends it, what is mounted is unmounted. A run that ends between its
# wipe and its last copy says so: a partition is empty then that the next boot
# would take for a new machine's, or, with a soul's hash still to be written,
# would halt at.
MOUNT_STATE=""
MOUNT_DATA=""
WIPING=""
WIPED=""
SEEDED=0

cleanup() {
    sync 2>/dev/null || true
    local mp
    for mp in "${MOUNT_STATE:-}" "${MOUNT_DATA:-}"; do
        if [ -n "$mp" ] && mountpoint -q "$mp" 2>/dev/null; then
            $SUDO umount "$mp" || true
        fi
    done
    rmdir "${MOUNT_STATE:-/nonexistent}" "${MOUNT_DATA:-/nonexistent}" "${MOUNT_ROOT:-/nonexistent}" 2>/dev/null || true
    local missing=""
    if [ -n "$SOUL_HASH" ]; then missing=", the soul's hash among it (the image halts at its next boot without it)"; fi
    if [ -n "$WIPED$WIPING" ] && [ "$SEEDED" -eq 0 ]; then
        echo "ERROR: this run did not finish.${WIPED:+ Wiped already: ${WIPED}.}${WIPING:+ The wipe of ${WIPING} ended in the error above.} Not everything it was to write is there${missing}. Run the same command again before the image is started." >&2
    fi
}
trap cleanup EXIT

# What can be known before anything is wiped is looked at here: both
# partitions are mounted below, whichever is wiped, and a database has to fit
# DATA, of which a fresh filesystem has nine tenths to give. What a DATA that
# is not wiped has left is seen once it is mounted.
for part in "$STATE_PART" "$DATA_PART"; do
    ! partition_is_luks "$IMAGE" "$part" \
        || die "partition '${part}' is encrypted (LUKS2): such an image is neither wiped nor seeded from the host; nothing was changed"
    get_partition_geometry "$part"
done
if [ -n "$PHASE0_DATA" ]; then
    out=$($SUDO du -sk "$PHASE0_DATA/wardsondb/.") || die "$PHASE0_DATA/wardsondb could not be read whole (the line above); nothing was changed"
    read -r need_kb _ <<< "$out"
    # PART_SIZE is DATA's, the last one looked at.
    room_kb=$((PART_SIZE / 1024 * 9 / 10))
    [ "$need_kb" -le "$room_kb" ] || die "Phase 0 WardSONDB data does not fit on DATA
  need $((need_kb / 1024)) MiB, and DATA has room for $((room_kb / 1024)) MiB; nothing was changed
  Grow DATA (EMBRAOS_DATA_SIZE in buildroot/board/embraos/layout.sh) and rebuild, or seed less data."
fi

if [ -n "$WIPE" ]; then
    unknown=$(echo "$WIPE" | tr ',' '\n' | grep -vxE 'state|data|all|' || true)
    [ -z "$unknown" ] || die "--wipe: unknown target(s): $(echo $unknown | tr '\n' ' ')
  valid targets: state, data, all (comma-separated)"

    wipe_state=0; wipe_data=0
    case ",$WIPE," in *,state,*|*,all,*) wipe_state=1 ;; esac
    case ",$WIPE," in *,data,*|*,all,*)  wipe_data=1 ;; esac
    [ "$wipe_state" -eq 1 ] || [ "$wipe_data" -eq 1 ] || die "--wipe: no targets given"

    # A soul on DATA whose hash went with STATE halts the next boot and every
    # one after it (embra-trustd), and nothing on the image brings the hash
    # back. So STATE alone is wiped where it is known that no soul is sealed,
    # or with the hash that is on it given back. One without a filesystem has
    # no hash to lose.
    sealed=no
    if [ "$wipe_state" -eq 1 ] && [ "$wipe_data" -eq 0 ]; then
        sealed=$(sealed_on_state)
        case "$sealed${SOUL_HASH:+ and a hash was given}" in
            "yes $SOUL_HASH and a hash was given") ;;
            "yes "*" and a hash was given") die "the hash given is not the one on STATE, ${sealed#yes }: the next boot would halt. Nothing was changed." ;;
            *" and a hash was given") ;;
            yes*) die "this image's soul is sealed. --wipe state alone would take its hash (STATE/soul.sha256) and leave the soul on DATA: the next boot halts, and every one after it. Nothing was changed.
  To reset STATE and keep the instance, have the hash written again in the same run:
    --wipe state --soul-hash ${sealed#yes }
  To start over, wipe both:
    --wipe state,data" ;;
            half) die "this image's soul is being sealed: its hash is on STATE alone (soul.sealing), and without it no boot takes the soul that is on DATA. Nothing was changed.
  Start the machine once, which finishes the seal where the soul is on DATA, or wipe both: --wipe state,data" ;;
            unclean) die "the machine of this image was ended and not stopped, and a seal it made last may stand in STATE's journal alone, which is not read here. Nothing was changed.
  Start the machine once and stop it (/reboot halt), or wipe both: --wipe state,data" ;;
            unread*) die "STATE could not be looked at, so it is not known whether this image's soul is sealed (${sealed#unread }). Nothing was changed.
  If that is this host's fault, mend it and run this again. Otherwise wipe both (--wipe state,data), or give the soul's hash (--soul-hash <hash>)" ;;
        esac
    fi

    echo ""
    echo "WIPE — reformats these partitions in $IMAGE:"
    [ "$wipe_state" -eq 1 ] && echo "  STATE ('$STATE_PART') — soul hash, PKI, API keys and tokens, the console passphrase, the network's settings"
    [ "$wipe_data" -eq 1 ]  && echo "  DATA  ('$DATA_PART') — the configuration with the keys and tokens stored in it, WardSONDB (all memory and sessions), the workspace, the in-OS backups, the native models' files, the epoch the machine is in, and the ledger's database"
    if [ "$wipe_data" -eq 1 ] && [ "$wipe_state" -eq 0 ]; then
        echo "  and STATE/soul.sha256 (a sealed hash with no soul document halts the boot)"
    fi
    if [ "$wipe_state" -eq 1 ] && [ "$wipe_data" -eq 0 ]; then
        echo "  DATA stays, and with it the configuration: the provider's key and every other key and token stored in it are still on the image"
    fi
    if [ "$sealed" = blank ] && [ -z "$SOUL_HASH" ]; then
        echo "  WARNING: STATE holds no filesystem, so nothing on it says whether this image's soul is sealed. If it is, every boot halts after this:"
        echo "           wipe DATA as well (--wipe state,data), or give the hash with --soul-hash"
    fi
    echo "Everything on the listed partition(s) is destroyed. This cannot be undone."

    if [ "$ASSUME_YES" -eq 0 ]; then
        [ -t 0 ] || die "--wipe needs confirmation but stdin is not a terminal — pass --yes"
        printf "Type 'wipe' to confirm: "
        read -r confirm || confirm=""
        [ "$confirm" = "wipe" ] || die "aborted — nothing was written"
    fi

    $SUDO true || die "no root rights: nothing was changed"
    if [ "$wipe_state" -eq 1 ]; then
        WIPING=STATE
        wipe_partition "$STATE_PART" STATE
        WIPING=""; WIPED=STATE
    fi
    if [ "$wipe_data" -eq 1 ]; then
        WIPING=DATA
        wipe_partition "$DATA_PART" DATA
        WIPING=""; WIPED="${WIPED:+$WIPED and }DATA"
    fi
    echo ""
fi

MOUNT_ROOT=$(mktemp -d)
MOUNT_STATE=$(image_mount_point "$MOUNT_ROOT" state)
MOUNT_DATA=$(image_mount_point "$MOUNT_ROOT" data)

mount_partition "$STATE_PART" "$MOUNT_STATE"
mount_partition "$DATA_PART" "$MOUNT_DATA"

echo "STATE mounted at $MOUNT_STATE"
echo "DATA mounted at $MOUNT_DATA"

# A DATA wipe without a STATE wipe would leave the seal's hash behind, and
# a stored hash with no soul document halts the next boot (embra-trustd).
# Any learned QNM checkpoints/replay ring from the wiped soul are cleared at
# the same time so the next Learning Mode seal begins cleanly.
if [ "${wipe_data:-0}" -eq 1 ] && [ "${wipe_state:-0}" -eq 0 ]; then
    if [ -f "$MOUNT_STATE/soul.sha256" ]; then
        $SUDO rm -f "$MOUNT_STATE/soul.sha256"
        echo "Removed STATE/soul.sha256 (DATA was wiped; the next boot enters Learning Mode)."
    fi
    if [ -d "$MOUNT_STATE/qnm" ]; then
        $SUDO rm -rf "$MOUNT_STATE/qnm"
        echo "Removed STATE/qnm (DATA was wiped; QNM state reset for Learning Mode)."
    fi
fi

# copy_into <directory of STATE> <file>…: each file into the directory, a
# pattern that matched nothing passed over. The first that cannot be copied
# ends the run: a list that says "Done" is a list that is there.
copy_into() {
    local dir="$1" f copied=0
    shift
    $SUDO mkdir -p "$MOUNT_STATE/$dir"
    for f in "$@"; do
        [ -f "$f" ] || continue
        $SUDO cp -- "$f" "$MOUNT_STATE/$dir/" || die "$f could not be copied into STATE's $dir/, which holds $copied of the files; run the command again"
        copied=$((copied + 1))
    done
    echo "Done: $copied file(s)."
}

# Seed WardSONDB data from Phase 0
if [ -n "$PHASE0_DATA" ]; then
    SRC_DB="$PHASE0_DATA/wardsondb"

    # Pre-flight the size. DATA has a fixed size in the image (EMBRAOS_DATA_SIZE
    # in buildroot/board/embraos/layout.sh) and a real
    # WardSONDB directory can exceed it — fail before writing anything rather
    # than leaving a half-copied database behind. Coarse by design: du/df
    # blocks, no filesystem-overhead margin; it catches the gross case.
    need_kb=""; free_kb=""
    if out=$($SUDO du -sk "$SRC_DB/." 2>/dev/null); then read -r need_kb _ <<< "$out"; fi
    # df -P guarantees one unwrapped line: Filesystem Blocks Used Avail Cap Mount
    if out=$($SUDO df -Pk "$MOUNT_DATA" 2>/dev/null | tail -1); then
        read -r _ _ _ free_kb _ <<< "$out"
    fi
    if [ -n "$need_kb" ] && [ -n "$free_kb" ] && [ "$need_kb" -gt "$free_kb" ]; then
        die "Phase 0 WardSONDB data does not fit on DATA
  need $((need_kb / 1024)) MiB, available $((free_kb / 1024)) MiB${WIPE:+; what --wipe names ($WIPE) is wiped already}
  Grow DATA (EMBRAOS_DATA_SIZE in buildroot/board/embraos/layout.sh) and rebuild, or seed less data."
    fi

    if [ -n "$need_kb" ]; then
        echo "Copying Phase 0 WardSONDB data ($((need_kb / 1024)) MiB)..."
    else
        echo "Copying Phase 0 WardSONDB data..."
    fi
    $SUDO mkdir -p "$MOUNT_DATA/wardsondb"

    # "$SRC_DB/." — NOT "$SRC_DB"/*. The glob silently skips dotfiles, and
    # WardSONDB's `.engine` marker is one, written at data_dir/.engine (embrad
    # passes --data-dir /embra/data/wardsondb, so it lands inside this very
    # directory). Losing it defeats the engine-mismatch guard: check_engine_marker
    # returns Ok when the marker is absent, so the image stamps its own engine
    # over data written by the other one instead of refusing to start.
    #
    # No `2>/dev/null || true` either — that swallowed ENOSPC and reported
    # success, leaving a truncated database that reads as a healthy seed.
    if ! $SUDO cp -r "$SRC_DB/." "$MOUNT_DATA/wardsondb/"; then
        die "copy failed — DATA now holds a PARTIAL WardSONDB directory.
  Do not boot this image. Wipe DATA (or rebuild) and re-seed."
    fi

    if [ -f "$MOUNT_DATA/wardsondb/.engine" ]; then
        echo "Done. Seeded data engine: $($SUDO cat "$MOUNT_DATA/wardsondb/.engine")"
        echo "  Must match the image's --storage-engine or WardSONDB refuses to start."
    else
        echo "Done."
        echo "WARNING: no .engine marker in the seeded data — the image will stamp its own"
        echo "  engine on first boot with no mismatch check. Confirm this data was written"
        echo "  by the same engine the image was built with."
    fi
else
    echo "No Phase 0 data specified (--phase0-data). Skipping WardSONDB seed."
    if [ -d "$MOUNT_DATA/wardsondb" ]; then
        echo "DATA keeps the database it has."
    elif [ -n "$SOUL_HASH" ] || $SUDO test -e "$MOUNT_STATE/soul.sha256"; then
        echo "WARNING: DATA has no database, and so no soul, and STATE has a soul's hash: the next boot halts." >&2
        echo "         Seed the database that holds the soul (--phase0-data), or begin anew: --wipe state,data" >&2
    else
        echo "DATA has no database: the first boot makes one and enters Learning Mode."
    fi
fi

# Seed soul hash
if [ -n "$SOUL_HASH" ]; then
    echo "Writing soul hash to STATE..."
    echo "$SOUL_HASH" | $SUDO tee "$MOUNT_STATE/soul.sha256" > /dev/null
    echo "Done."
elif $SUDO test -e "$MOUNT_STATE/soul.sha256"; then
    echo "No soul hash specified (--soul-hash). STATE's stays as it is."
else
    echo "No soul hash specified (--soul-hash), and STATE has none."
fi

# Seed importable intelligence graphs (kg-native-identity)
if [ -n "$IMPORT_DIR" ]; then
    echo "Copying intelligence graphs into STATE imported-intelligence/..."
    copy_into imported-intelligence "$IMPORT_DIR"/*.graph.json
fi

# Seed knowledge packs (knowledge.v1)
if [ -n "$SEED_DIR" ]; then
    echo "Copying seed knowledge packs into STATE seed-knowledge/..."
    copy_into seed-knowledge "$SEED_DIR"/*.knowledge.json
fi

# Seed the operator's release signing key (trusted beside the image's own)
if [ -n "$UPDATE_KEY" ]; then
    echo "Seeding the release signing key into STATE/update-signing.pub..."
    $SUDO cp -- "$UPDATE_KEY" "$MOUNT_STATE/update-signing.pub" || die "$UPDATE_KEY could not be copied; run the command again"
    echo "Done."
fi

if [ -n "$CA_DIR" ]; then
    echo "Copying operator CA certificates into STATE ca-certificates/..."
    copy_into ca-certificates "$CA_DIR"/*.pem "$CA_DIR"/*.crt
    # What an earlier run copied is still there, a key it took along among it.
    left="$($SUDO grep -rl 'PRIVATE KEY' "$MOUNT_STATE/ca-certificates" 2>/dev/null | sed 's|.*/||' | tr '\n' ' ' || true)"
    if [ -n "$left" ]; then
        echo "WARNING: STATE's ca-certificates/ holds a private key from an earlier seed: ${left% }" >&2
        echo "         No machine needs it. On the running machine /ca remove <file> takes it away; backups made since hold it as well." >&2
    fi
fi

# Create PKI directory (embra-trustd will generate CA on first run) and
# isolated 0700 QNM persistence directory (/embra/state/qnm/checkpoints).
$SUDO mkdir -p "$MOUNT_STATE/pki"
$SUDO mkdir -p "$MOUNT_STATE/qnm/checkpoints"
$SUDO chmod 0700 "$MOUNT_STATE/qnm" "$MOUNT_STATE/qnm/checkpoints"

sync
SEEDED=1

echo ""
echo "Seed complete. Partitions will be unmounted on exit."
