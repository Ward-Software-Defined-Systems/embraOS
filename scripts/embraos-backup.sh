#!/bin/bash
# embraos-backup.sh — Backup and restore STATE and DATA partitions across image rebuilds
#
# Usage:
#   ./embraos-backup.sh backup                    # Backup from current disk image
#   ./embraos-backup.sh backup --label "pre-rebuild"  # Backup with a label
#   ./embraos-backup.sh restore                   # Restore the most recent complete backup into disk image
#   ./embraos-backup.sh restore 2026-03-29_143000 # Restore a specific backup (a name from list)
#   ./embraos-backup.sh list                      # List available backups
#   ./embraos-backup.sh verify                    # Verify current disk image has valid data
#   ./embraos-backup.sh --image /path/embraos.img verify   # Target a specific image
#   ./embraos-backup.sh self-test                 # Check the STATE and DATA rules below on scratch directories (no root, no image)
#
# A label becomes part of the backup's directory: letters, digits, blanks, `_`, `.` and `-`.
#
# Image resolution: --image <path> → $EMBRAOS_IMAGE → <root>/buildroot-src/output/images/
# embraos.img → <root>/output/images/embraos.img (same precedence as run-qemu.sh and
# seed-state.sh). The flag exists beside the variable because the documented
# invocation is `sudo ./scripts/embraos-backup.sh …` and sudo's default env_reset
# DROPS a variable set before it: `EMBRAOS_IMAGE=… sudo …` silently backs up the
# default image. Either pass --image, or put the variable after sudo:
# `sudo EMBRAOS_IMAGE=… ./scripts/embraos-backup.sh …`.
#
# Prerequisites:
#   - Must run as root (or with sudo) for loop mount
#   - VM must be STOPPED (partitions can't be mounted while QEMU has the image open)
#   - mount, rsync, partx (util-linux), sha256sum
#
# What gets backed up:
#   STATE partition (GPT name `state`, /embra/state in the OS):
#     - soul.sha256 (soul hash)
#     - pki/ (Root CA, service certs)
#     - halt_reason (if present)
#     - everything else on it but what belongs to the machine and to no
#       backup: the web console's access token (web-console/) and the saved
#       clock (last-known-time). A restore leaves the image's own where they
#       are (STATE_MACHINE_OWN below).
#
#   DATA partition (GPT name `data`, /embra/data in the OS):
#     - wardsondb/ (all collections: soul, identity, memory, sessions, config, tools, etc.)
#       The storage engine's own directory, copied whole; its `.engine` marker
#       names the engine (fjall: one directory per collection under partitions/;
#       rocksdb: the column families inside one directory of .sst files)
#     - workspace/, and everything else on it but six directories at DATA's
#       root: backups/ (the OS's own snapshots, each a copy of STATE and DATA
#       already), models/ (the files of the native models, experimental:
#       gigabytes each and installed again when wanted),
#       native-model-cache/ (what the model server's GPU drivers compiled
#       for this machine's GPU), swarm/ (the charter and the logs of the
#       epoch this machine is in: embraOS-Epoch-Swarm, experimental),
#       ledger/ (the epochs' ledgers as this machine's ledger database
#       holds them) and qnm/ (what the QNM service learned on this machine:
#       embraOS-QNM, experimental). A
#       restore leaves the image's own of each where they are
#       (DATA_MACHINE_OWN below). A directory of one of those names inside
#       the workspace is copied like any other.
#
# Ordering: WardSONDB does NOT need to be running. This is a file-level backup.
# The engine picks up the data directory on next start. The files are crash-consistent
# as long as the VM was shut down cleanly (embrad sends SIGTERM → WardSONDB flushes).

set -euo pipefail
# A backup holds the soul hash, the CA key and the database: every file and
# directory this script creates is readable by its owner alone.
umask 077

# --- Configuration ---
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
EMBRAOS_ROOT="${EMBRAOS_ROOT:-$(dirname "$SCRIPT_DIR")}"

# --- Global option: --image <path> (also --image=<path>) -----------------
# Extracted from anywhere in the argument list; everything else reaches the
# subcommand untouched. A flag survives sudo's env_reset, which is why it
# exists beside EMBRAOS_IMAGE (see the header).
IMAGE_ARG=""
ARGS=()
while [ $# -gt 0 ]; do
    case "$1" in
        --image)
            if [ $# -lt 2 ]; then echo "--image requires a value" >&2; exit 1; fi
            IMAGE_ARG="$2"; shift 2 ;;
        --image=*)
            IMAGE_ARG="${1#--image=}"; shift ;;
        *)
            ARGS+=("$1"); shift ;;
    esac
done
set -- ${ARGS[@]+"${ARGS[@]}"}

# --- Image resolution ---------------------------------------------------
# Same precedence as run-qemu.sh / seed-state.sh: --image → $EMBRAOS_IMAGE →
# buildroot output (always freshest) → output/images. The defaults are
# anchored on EMBRAOS_ROOT so the script works from any directory.
if [ -n "$IMAGE_ARG" ]; then
    IMAGE="$IMAGE_ARG"; IMAGE_SOURCE="--image"
elif [ -n "${EMBRAOS_IMAGE:-}" ]; then
    IMAGE="$EMBRAOS_IMAGE"; IMAGE_SOURCE="\$EMBRAOS_IMAGE"
elif [ -f "${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img" ]; then
    IMAGE="${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img"; IMAGE_SOURCE="buildroot-src (freshest build)"
elif [ -f "${EMBRAOS_ROOT}/output/images/embraos.img" ]; then
    IMAGE="${EMBRAOS_ROOT}/output/images/embraos.img"; IMAGE_SOURCE="output/images"
else
    IMAGE=""; IMAGE_SOURCE=""  # Will be caught by check_image()
fi
# Resolve the real user's home even under sudo (sudo sets HOME to /root)
REAL_HOME="${HOME}"
if [ -n "${SUDO_USER:-}" ]; then
    REAL_HOME=$(getent passwd "$SUDO_USER" | cut -d: -f6)
fi
BACKUP_DIR="${EMBRAOS_BACKUP_DIR:-${REAL_HOME}/embraOS_BACKUPS}"
mkdir -p "$BACKUP_DIR"
# Ensure the backup dir is owned by the real user, not root
if [ -n "${SUDO_USER:-}" ]; then
    chown "${SUDO_USER}:" "$BACKUP_DIR"
fi

# Partitions are found by their GPT names (buildroot/board/embraos/layout.sh;
# one template builds both arches): STATE is `state`, DATA is `data`. The
# numbers moved when the two OS slots arrived, the names did not, and a
# Phase 1 image carries the same two names.
# shellcheck source=lib/disk-layout.sh
source "$SCRIPT_DIR/lib/disk-layout.sh"
STATE_PART=state
DATA_PART=data
SECTOR_SIZE=512
# Whether a VM of this host has the image open (check_no_vm_using_image).
# shellcheck source=lib/vm-guard.sh
source "$SCRIPT_DIR/lib/vm-guard.sh"

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

# --- Helper Functions ---

log_info()  { echo -e "${GREEN}[INFO]${NC}  $*"; }
log_warn()  { echo -e "${YELLOW}[WARN]${NC}  $*"; }
log_error() { echo -e "${RED}[ERROR]${NC} $*"; }
die()       { log_error "$*"; exit 1; }

# --- WardSONDB by engine ----------------------------------------------------
# The database directory carries a `.engine` marker naming the engine that
# wrote it (WardSONDB writes it at its first start and refuses another engine
# after). fjall keeps one directory per collection under partitions/, named
# `<collection>#docs`, so the collections can be counted and the key ones
# checked by name. RocksDB keeps its column families inside one directory of
# .sst, MANIFEST and OPTIONS files, so from the shell the engine and the
# segment count are all there is to report. A directory without the marker
# predates it and is described by its layout alone.
wardsondb_engine() {   # <wardsondb dir> → fjall | rocksdb | <other text> | ""
    local marker="$1/.engine"
    if [ -f "$marker" ]; then tr -d '[:space:]' < "$marker"; fi
}

# fjall_collection_count <wardsondb dir> → the number of `<collection>#docs`
# partitions, 0 without a partitions/ directory
fjall_collection_count() {
    find "$1/partitions" -maxdepth 1 -type d -name "*#docs" 2>/dev/null | wc -l | tr -d ' '
}

# rocksdb_sst_count <wardsondb dir> → the number of SST files at the top level
rocksdb_sst_count() {
    find "$1" -maxdepth 1 -type f -name "*.sst" 2>/dev/null | wc -l | tr -d ' '
}

# report_wardsondb <wardsondb dir>: one log line describing the database by
# its engine, a warning when the marker and the layout disagree. Used after a
# backup (on the copy) and by verify (on the mounted partition).
report_wardsondb() {
    local dir="$1" engine
    engine=$(wardsondb_engine "$dir")
    case "$engine" in
        fjall)
            if [ -d "$dir/partitions" ]; then
                log_info "WardSONDB: fjall, $(fjall_collection_count "$dir") collection partitions"
            else
                log_warn "WardSONDB: the .engine marker says fjall, but there is no partitions/ directory"
            fi ;;
        rocksdb)
            if [ -f "$dir/CURRENT" ]; then
                log_info "WardSONDB: rocksdb, $(rocksdb_sst_count "$dir") SST files (the collections are column families inside the one directory)"
            else
                log_warn "WardSONDB: the .engine marker says rocksdb, but there is no CURRENT file"
            fi ;;
        "")
            if [ -d "$dir/partitions" ]; then
                log_info "WardSONDB: no .engine marker (a DATA from before the marker), fjall by its layout, $(fjall_collection_count "$dir") collection partitions"
            else
                log_warn "WardSONDB: no .engine marker and no partitions/ directory; the directory was copied as it is"
            fi ;;
        *)
            log_warn "WardSONDB: unknown engine '${engine}' in .engine; the directory was copied as it is" ;;
    esac
}
log_step()  { echo -e "${CYAN}[STEP]${NC}  $*"; }

# --- What belongs to the machine and to no backup -------------------------
# The web console's access token (web-console/) and the saved clock
# (last-known-time). The OS's own snapshot leaves both out and its restore
# keeps the ones in place (STATE_EXCLUDED and STATE_KEPT_BY_RESTORE in
# crates/embra-update/src/paths.rs), so that no restored backup brings back
# a token that was replaced with /web-token rotate. This script does the
# same: a backup carries neither, and a restore leaves the image's own where
# they are. A backup made before this rule carries both; neither is copied
# back. `self-test` runs the three steps on scratch directories.
STATE_MACHINE_OWN=(web-console last-known-time)

# The job a session scheduled for the next boot, a restore of one of the OS's
# own snapshots above all (crates/embra-boot/src/next_boot.rs, MARKER_NAME).
# It was given to the machine as it stood: no backup carries it, as none of
# the OS's own does, and a restore neither brings one back nor leaves the
# image's, which the first boot would run over what was just restored.
STATE_NEXT_BOOT=next-boot

# rsync's exclusions for those names, at STATE's root and nowhere deeper.
state_excludes() {
    local name
    for name in "${STATE_MACHINE_OWN[@]}" "$STATE_NEXT_BOOT"; do printf -- '--exclude=/%s\n' "$name"; done
}

# What is copied, out of an image and into one: files, directories and links.
# What lies on DATA was written by the machine, the workspace by its
# intelligence. A device file and a set-uid bit are nothing there (a machine
# mounts both partitions without either), and in a backup they would be real
# on this host. A pipe or a socket holds nothing to keep.
AS_FILES=(-a --no-devices --no-specials --chmod=ug-s)

# <mounted STATE> <a backup's state directory> [rsync option]
copy_state_out() {
    local excludes; mapfile -t excludes < <(state_excludes)
    rsync "${AS_FILES[@]}" ${3:+"$3"} "${excludes[@]}" "$1/" "$2/"
}

# <mounted STATE>: everything on it goes but what is the machine's own, a job
# for the next boot with it. Fails where something stays: what is copied then
# would stand among another instance's files.
clear_state() {
    local name keep=()
    for name in "${STATE_MACHINE_OWN[@]}"; do keep+=( ! -name "$name" ); done
    find "$1" -mindepth 1 -maxdepth 1 "${keep[@]}" -exec rm -rf -- {} +
}

# Whose a restored file is: root's, as every file of the two is on a machine
# but the swarm service's, which no backup holds. A backup belongs to who made
# it, so that its files can be looked at, and their ids are not the machine's.
# rsync hands a file over as root alone; without root (self-test) it is the
# caller's.
RESTORED_TO=()
if [ "$(id -u)" -eq 0 ]; then RESTORED_TO=(--chown=0:0); fi

# <a backup's state directory> <mounted STATE> [rsync option]
copy_state_in() {
    local excludes; mapfile -t excludes < <(state_excludes)
    rsync "${AS_FILES[@]}" "${RESTORED_TO[@]}" ${3:+"$3"} "${excludes[@]}" "$1/" "$2/"
}

# --- What of DATA belongs to the machine and to no backup -----------------
# backups/ holds the snapshots the OS takes itself (embra-update): each is a
# copy of STATE and DATA already. models/ holds the files of the native
# models (experimental): each is the catalogue's bytes, gigabytes of them,
# and is installed again when wanted. native-model-cache/ holds what the
# model server's GPU drivers compiled for this machine's GPU (Mesa's
# shaders, the kernels NVIDIA's driver compiles), each driver keying it on
# the GPU and its own build (crates/embra-boot/src/native_model.rs,
# SHADER_CACHE_DIR). swarm/ holds the charter and every member's log of the
# epoch this machine is in (embraOS-Epoch-Swarm, experimental;
# crates/embra-boot/src/swarm.rs, DATA_DIR): a member writes its own log
# once, each entry after the one before, and a log brought back from a
# backup would have it write a second entry where the others hold a first.
# The machines it was paired with are on STATE and travel with a backup; an
# epoch is formed again. ledger/ holds the epochs' ledgers as this machine's
# ledger database keeps them (crates/embra-boot/src/swarm.rs,
# LEDGER_DATA_DIR): each change is one of a stream this database numbers
# and signs, and a stream brought back from a backup would number a second
# change where the other members hold a first. qnm/ holds what the QNM
# service learned on this machine under its soul (embraOS-QNM, experimental;
# crates/embra-boot/src/qnm.rs, STORE_DIR): its files are the service's own
# user's, a restore writes as root, and the service learns again from what
# the machine and the conversation tell it. The operator's switches for it
# are on STATE and travel with a backup. The OS's own snapshot holds
# none of the six and
# its restore leaves them where they are (it names the two directories of
# DATA it archives and replaces: crates/embra-update/src/snapshot.rs). This
# script does the same: a backup carries none of them, and a restore leaves
# the image's own of each in place, so a restore from the host does not take
# the machine's snapshots with it. All six are names at DATA's root: a
# directory of one of those names inside the workspace is the operator's and
# is copied. (Until this rule the snapshots were left out by a pattern that
# matched the name at any depth, so a workspace directory called backups was
# in no backup, and a restore removed the snapshots on the image.) A backup
# made before the rule for models/ carries the models its image had, and one
# made before the rule for native-model-cache/ the shaders its image had
# compiled; neither is copied back. `self-test` runs the three steps on
# scratch directories.
DATA_MACHINE_OWN=(backups models native-model-cache swarm ledger qnm)

# rsync's exclusions for those names, at DATA's root and nowhere deeper.
data_excludes() {
    local name
    for name in "${DATA_MACHINE_OWN[@]}"; do printf -- '--exclude=/%s\n' "$name"; done
}

# <mounted DATA> <a backup's data directory> [rsync option]
copy_data_out() {
    local excludes; mapfile -t excludes < <(data_excludes)
    rsync "${AS_FILES[@]}" ${3:+"$3"} "${excludes[@]}" "$1/" "$2/"
}

# <mounted DATA>: everything on it goes but what is the machine's own.
clear_data() {
    local name keep=()
    for name in "${DATA_MACHINE_OWN[@]}"; do keep+=( ! -name "$name" ); done
    find "$1" -mindepth 1 -maxdepth 1 "${keep[@]}" -exec rm -rf -- {} +
}

# <a backup's data directory> <mounted DATA> [rsync option]
copy_data_in() {
    local excludes; mapfile -t excludes < <(data_excludes)
    rsync "${AS_FILES[@]}" "${RESTORED_TO[@]}" ${3:+"$3"} "${excludes[@]}" "$1/" "$2/"
}

check_root() {
    if [ "$(id -u)" -ne 0 ]; then
        log_error "This script must be run as root (need loop mount access)"
        echo "  Usage: sudo $0 $*"
        exit 1
    fi
}

check_image() {
    if [ -z "$IMAGE" ] || [ ! -f "$IMAGE" ]; then
        log_error "Disk image not found"
        if [ -n "$IMAGE" ]; then
            echo "  Given via ${IMAGE_SOURCE}: $IMAGE"
        else
            echo "  Searched: ${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img"
            echo "            ${EMBRAOS_ROOT}/output/images/embraos.img"
        fi
        echo "  Point at one with:  sudo $0 --image /path/to/embraos.img <command>"
        echo "  or:                 sudo EMBRAOS_IMAGE=/path/to/embraos.img $0 <command>"
        echo "  (the variable must come AFTER sudo — sudo's env_reset drops one set before it)"
        exit 1
    fi
    log_info "Using image: $IMAGE  (from ${IMAGE_SOURCE})"
}

# --- Whether a backup fits -----------------------------------------------
# A restore empties both partitions before it copies: one that does not fit
# would leave an image with part of an instance.

# <directory> <name>...: how many KiB its files take, without the entries of
# those names at its root. The larger of what they hold and what they take
# here: this host's filesystem may compress them, and DATA does not.
kib_without() {
    local dir="$1" name most=0 kib part how; shift
    for how in -sk "-sk --apparent-size"; do
        # shellcheck disable=SC2086
        kib=$(du $how -- "$dir" | cut -f1)
        for name in "$@"; do
            if [ -e "$dir/$name" ]; then
                # shellcheck disable=SC2086
                part=$(du $how -- "$dir/$name" | cut -f1)
                kib=$((kib - part))
            fi
        done
        if [ "$kib" -gt "$most" ]; then most=$kib; fi
    done
    echo "$most"
}

# <mounted partition> <name>...: how many KiB it has for a restore, which
# removes everything on it but the entries of those names. The whole of the
# filesystem: what ext4 keeps for root is root's to write here.
kib_after_clearing() {
    local mounted="$1" name blocks kept=0 part; shift
    # -P: one line that is not wrapped: filesystem, blocks, used, available.
    read -r _ blocks _ <<< "$(df -Pk -- "$mounted" | tail -1)"
    for name in "$@"; do
        if [ -e "$mounted/$name" ]; then
            part=$(du -sk -- "$mounted/$name" | cut -f1)
            kept=$((kept + part))
        fi
    done
    echo $((blocks - kept))
}

# <directory> <name>...: how many files and directories it has, without the
# entries of those names at its root.
entries_without() {
    local dir="$1" name count part; shift
    count=$(find "$dir" | wc -l)
    for name in "$@"; do
        if [ -e "$dir/$name" ]; then
            part=$(find "$dir/$name" | wc -l)
            count=$((count - part))
        fi
    done
    echo "$count"
}

# <mounted partition> <name>...: how many it has places for, in the same way.
places_after_clearing() {
    local mounted="$1" places name part; shift
    read -r _ places _ <<< "$(df -Pi -- "$mounted" | tail -1)"
    # ext4 keeps its first few for itself.
    places=$((places - 16))
    for name in "$@"; do
        if [ -e "$mounted/$name" ]; then
            part=$(find "$mounted/$name" | wc -l)
            places=$((places - part))
        fi
    done
    echo "$places"
}

# <STATE or DATA> <a backup's directory of it> <mounted partition> <name>...:
# refuses a backup that is larger than what the partition has for it, in
# bytes or in files.
refuse_what_does_not_fit() {
    local label="$1" from="$2" mounted="$3" need room; shift 3
    if [ ! -d "$from" ]; then return 0; fi
    need=$(kib_without "$from" "$@")
    room=$(kib_after_clearing "$mounted" "$@")
    if [ "$need" -gt "$room" ]; then
        die "The backup's ${label} does not fit: it takes $(((need + 1023) / 1024)) MiB, and the image's ${label} has $((room / 1024)) MiB for it (its size is set in buildroot/board/embraos/layout.sh). Nothing was changed."
    fi
    need=$(entries_without "$from" "$@")
    room=$(places_after_clearing "$mounted" "$@")
    if [ "$need" -gt "$room" ]; then
        die "The backup's ${label} does not fit: it has $need files and directories, and the image's ${label} has places for $room (a larger partition has more; its size is set in buildroot/board/embraos/layout.sh). Nothing was changed."
    fi
}

# Read the GPT partition table (lib/disk-layout.sh, partx by partition name)
# for the byte offset and size of a partition, and mount directly with
# -o loop,offset=X,sizelimit=Y: no `losetup --partscan`, whose /dev/loopNpM
# nodes depend on udev and are unreliable inside a container.
#
# Usage: get_partition_geometry <gpt name>
# Sets: PART_OFFSET (bytes), PART_SIZE (bytes)
get_partition_geometry() {
    local part_name=$1 line start_sector sectors

    line=$(partition_by_name "$IMAGE" "$part_name")
    if [ -z "$line" ]; then
        log_error "No partition named '$part_name' in the disk image (not an embraOS image?)"
        partx -g -o NR,START,SECTORS,NAME -- "$IMAGE" 2>/dev/null || true
        exit 1
    fi

    read -r start_sector sectors <<< "$line" || true
    if [ -z "$start_sector" ] || [ -z "$sectors" ]; then
        log_error "Malformed geometry for partition '$part_name': $line"
        exit 1
    fi

    PART_OFFSET=$((start_sector * SECTOR_SIZE))
    PART_SIZE=$((sectors * SECTOR_SIZE))

    log_info "Partition '$part_name': offset=${PART_OFFSET} (sector ${start_sector}), size=${PART_SIZE} (${sectors} sectors)"
}

# Mount a partition from the disk image using calculated offset.
# Usage: mount_partition <gpt name> <mount_point> [look]
#
# With `look` the partition is read and the image is not written: read-only,
# the loop device too. A filesystem whose VM was ended and not stopped has
# its last writes in the journal, and a mount replays them, which a read-only
# device does not allow: it is mounted without its journal then, and what the
# journal alone holds is not seen.
mount_partition() {
    local part_name=$1
    local mount_point=$2
    local how="${3:-}"

    if partition_is_luks "$IMAGE" "$part_name"; then
        log_error "partition '${part_name}' is encrypted (LUKS2): it is not mounted from the host, and its backup is the in-OS one (the boot menu's Back up STATE and DATA); nothing was changed"
        exit 1
    fi

    get_partition_geometry "$part_name"

    local options="loop,offset=${PART_OFFSET},sizelimit=${PART_SIZE},${IMAGE_MOUNT_OPTIONS}"
    if [ "$how" != look ]; then
        mount -o "$options" "$IMAGE" "$mount_point"
    elif ! mount -o "${options},ro" "$IMAGE" "$mount_point" 2>/dev/null; then
        mount -o "${options},ro,noload" "$IMAGE" "$mount_point"
        log_warn "Partition '${part_name}' was not unmounted (its VM was ended, not stopped): what its journal alone holds is not shown here. The next start writes it out."
    fi
    log_info "Mounted partition '${part_name}'${how:+, read-only} → ${mount_point}"
}

# Two directories to mount STATE and DATA on, MOUNT_STATE and MOUNT_DATA, in
# one that root alone can enter.
make_mount_points() {
    MOUNT_ROOT=$(mktemp -d /tmp/embra-mounts.XXXXXX)
    MOUNT_STATE=$(image_mount_point "$MOUNT_ROOT" state)
    MOUNT_DATA=$(image_mount_point "$MOUNT_ROOT" data)
}

# Each of the two is tried, and a failure is the function's.
cleanup_mounts() {
    local mount_point stays=0
    for mount_point in "${MOUNT_STATE:-}" "${MOUNT_DATA:-}"; do
        if [ -n "$mount_point" ] && mountpoint -q "$mount_point" 2>/dev/null; then
            if ! umount "$mount_point"; then
                log_error "$mount_point could not be unmounted: it is still mounted"
                stays=1
                continue
            fi
            log_info "Unmounted $mount_point"
        fi
    done
    return "$stays"
}

RESTORING=""

# Under `set -e` a command that fails ends this as well: what the operator has
# to know stands first, and nothing behind it may fail.
cleanup() {
    if [ -n "$RESTORING" ]; then log_error "$RESTORE_CUT"; fi
    cleanup_mounts || true
    # Remove temp mount points
    rmdir "${MOUNT_STATE:-/nonexistent}" 2>/dev/null || true
    rmdir "${MOUNT_DATA:-/nonexistent}" 2>/dev/null || true
    rmdir "${MOUNT_ROOT:-/nonexistent}" 2>/dev/null || true
}

trap cleanup EXIT

# --- Backup ---

# <mounted STATE>: a machine whose restore did not finish is no machine to back up. STATE and DATA are partly replaced, and the
# one whole copy is the OS's own backup on DATA, which a backup of this script leaves out.
refuse_unfinished_restore() {
    local marker="$1/$STATE_NEXT_BOOT" text
    if [ ! -e "$marker" ]; then return 0; fi
    # One that cannot be read may be of such a restore. The boot halts at it.
    if ! text=$(tr -d '\0' < "$marker" | iconv -f UTF-8 -t UTF-8 2>/dev/null); then
        log_error "The marker of the next boot on STATE ($STATE_NEXT_BOOT) cannot be read, so it is not known whether a restore was under way. Start the image once: that boot halts at it and says what is to be done. Nothing was backed up."
        exit 1
    fi
    if grep -qx 'begun=1' <<< "$text"; then
        log_error "A restore did not finish in this image: STATE and DATA are partly replaced. Start it once; that boot runs the restore again. Nothing was backed up."
        exit 1
    fi
}

# A backup is complete once it holds backup.json, the last file a backup
# writes. A directory without it is what a backup that did not finish left
# behind, and no restore takes it.
backup_is_complete() {
    [ -f "$1/backup.json" ]
}

# The name of the newest complete backup under <dir>; fails when none is.
newest_complete_backup() {
    local dir newest=""
    for dir in "$1"/2*; do
        if [ -d "$dir" ] && backup_is_complete "$dir"; then
            newest="$dir"
        fi
    done
    [ -n "$newest" ] && basename "$newest"
}

# <text>: as the inside of a JSON string.
json_text() {
    printf '%s' "$1" | LC_ALL=C tr -d '\000-\037' | sed 's/[\\"]/\\&/g'
}

# <label>: a label is part of a directory's name and of the backup's record.
# With a slash in it the backup would stand in a directory of another one,
# where no restore finds it.
label_is_a_name() {
    local LC_ALL=C
    [[ "$1" =~ ^[A-Za-z0-9\ _.-]*$ ]]
}

do_backup() {
    local label="${1:-}"
    label_is_a_name "$label" || die "A label is letters, digits, blanks, '_', '.' and '-': '${label}' is not one. Nothing was backed up."
    local timestamp=$(date +%Y-%m-%d_%H%M%S)
    local backup_name="${timestamp}"
    if [ -n "$label" ]; then
        backup_name="${timestamp}_${label}"
    fi
    local backup_path="${BACKUP_DIR}/${backup_name}"

    check_root
    check_image
    check_no_vm_using_image

    log_step "Creating backup: ${backup_name}"

    # Mount partitions first: one that is refused (an encrypted one) or
    # does not mount leaves no directory of a backup behind.
    make_mount_points

    mount_partition "$STATE_PART" "$MOUNT_STATE"
    mount_partition "$DATA_PART" "$MOUNT_DATA"
    refuse_unfinished_restore "$MOUNT_STATE"

    mkdir -p "${backup_path}/state"
    mkdir -p "${backup_path}/data"

    # --- Backup STATE ---
    log_step "Backing up STATE partition..."
    copy_state_out "$MOUNT_STATE" "${backup_path}/state" --info=progress2
    log_info "Left out, the machine's own: ${STATE_MACHINE_OWN[*]}"
    if [ -e "$MOUNT_STATE/$STATE_NEXT_BOOT" ]; then
        log_info "Left out as well: the job this machine has for its next boot"
    fi

    local state_files=$(find "${backup_path}/state" -type f | wc -l)
    local state_size=$(du -sh "${backup_path}/state" | cut -f1)
    log_info "STATE: ${state_files} files, ${state_size}"

    # Check for soul hash
    if [ -f "${backup_path}/state/soul.sha256" ]; then
        local soul_hash=$(cat "${backup_path}/state/soul.sha256")
        log_info "Soul hash: ${soul_hash:0:16}..."
    else
        log_warn "No soul hash found (first-run state or missing)"
    fi

    # Check for PKI
    if [ -d "${backup_path}/state/pki" ]; then
        local pki_files=$(find "${backup_path}/state/pki" -type f | wc -l)
        log_info "PKI: ${pki_files} files"
    fi

    # --- Backup DATA (includes workspace/ — /embra/workspace is a bind
    # mount of /embra/data/workspace, so data/ is the one canonical copy).
    # The OS's own snapshots, the native models and what the model server
    # compiled for the GPU stay out (copy_data_out).
    log_step "Backing up DATA partition..."
    copy_data_out "$MOUNT_DATA" "${backup_path}/data" --info=progress2
    log_info "Left out, the machine's own at DATA's root: ${DATA_MACHINE_OWN[*]}"

    local data_files=$(find "${backup_path}/data" -type f | wc -l)
    local data_size=$(du -sh "${backup_path}/data" | cut -f1)
    log_info "DATA: ${data_files} files, ${data_size}"

    # Describe the database by its engine (the copy is complete either way)
    local data_engine=""
    if [ -d "${backup_path}/data/wardsondb" ]; then
        report_wardsondb "${backup_path}/data/wardsondb"
        data_engine=$(wardsondb_engine "${backup_path}/data/wardsondb")
    else
        log_warn "No WardSONDB data directory found"
    fi

    # Unmount
    cleanup_mounts

    # --- Metadata ---
    # The record says that the backup is whole, so it comes last: behind the
    # image's sum, which takes its time, and behind the files, which are on
    # the disk before it has its name.
    log_step "Reading the image's SHA-256..."
    local image_sha256; image_sha256=$(sha256sum -- "$IMAGE" | cut -d' ' -f1)
    cat > "${backup_path}/backup.json.part" << EOF
{
    "timestamp": "${timestamp}",
    "label": "$(json_text "$label")",
    "image": "$(json_text "$(basename "$IMAGE")")",
    "image_path": "$(json_text "$IMAGE")",
    "image_sha256": "${image_sha256}",
    "state_files": ${state_files},
    "state_size": "${state_size}",
    "data_files": ${data_files},
    "data_size": "${data_size}",
    "data_engine": "$(json_text "$data_engine")",
    "hostname": "$(json_text "$(hostname)")",
    "created_by": "embraos-backup.sh"
}
EOF
    sync
    mv -- "${backup_path}/backup.json.part" "${backup_path}/backup.json"
    sync

    # Fix ownership so the real user can access backups without sudo
    if [ -n "${SUDO_USER:-}" ]; then
        chown -R "${SUDO_USER}:" "${backup_path}"
    fi

    log_info ""
    log_info "═══════════════════════════════════════════════════"
    log_info " Backup complete: ${backup_name}"
    log_info " Location: ${backup_path}"
    log_info " STATE: ${state_size} (${state_files} files)"
    log_info " DATA:  ${data_size} (${data_files} files)"
    log_info "═══════════════════════════════════════════════════"
}

# --- Restore ---

# A restore that ends between the first file it removes and the last it
# copies, by an error or by the operator: the end of the script says it
# (RESTORING).
RESTORE_CUT="The restore did not finish: the image's STATE and DATA hold part of the backup, and no machine starts from them as it was. Run the restore again; the backup itself is as it was."
restore_was_cut() {
    exit 1
}

do_restore() {
    local target="${1:-}"

    check_root
    check_image
    check_no_vm_using_image

    # Find backup to restore
    if [ -z "$target" ]; then
        # The most recent backup that finished
        target=$(newest_complete_backup "$BACKUP_DIR") || {
            log_error "No complete backup found in ${BACKUP_DIR}"
            exit 1
        }
        # A newer directory that was passed over is said: the operator
        # may have meant the backup that did not finish.
        local dir passed=""
        for dir in "$BACKUP_DIR"/2*; do
            if [ -d "$dir" ] && ! backup_is_complete "$dir" && [[ "$(basename "$dir")" > "$target" ]]; then
                passed="${passed:+$passed, }$(basename "$dir")"
            fi
        done
        if [ -n "$passed" ]; then
            log_warn "Passed over, not complete (no backup.json): ${passed}"
        fi
    fi

    local backup_path="${BACKUP_DIR}/${target}"
    if [ ! -d "$backup_path" ]; then
        log_error "Backup not found: ${backup_path}"
        echo "  Available backups:"
        do_list
        exit 1
    fi
    # A restore clears STATE and DATA before it copies: from a backup that
    # did not finish it would leave an image with part of an instance, or
    # with none of it.
    if ! backup_is_complete "$backup_path"; then
        log_error "Backup '${target}' is not complete: it has no backup.json, which a backup writes last (its backup was refused or did not finish). Nothing was changed."
        exit 1
    fi

    log_step "Restoring from: ${target}"

    if [ -f "${backup_path}/backup.json" ]; then
        log_info "Backup metadata:"
        cat "${backup_path}/backup.json" | python3 -m json.tool 2>/dev/null || cat "${backup_path}/backup.json"
        echo ""
    fi

    # Confirm
    echo -e "${YELLOW}This will OVERWRITE the STATE and DATA partitions in:${NC}"
    echo "  ${IMAGE}"
    echo ""
    read -p "Continue? [y/N] " confirm
    if [ "${confirm,,}" != "y" ]; then
        log_info "Restore cancelled"
        exit 0
    fi

    # Mount partitions
    make_mount_points

    mount_partition "$STATE_PART" "$MOUNT_STATE"
    mount_partition "$DATA_PART" "$MOUNT_DATA"

    # Both are held against their partition before either is touched.
    refuse_what_does_not_fit STATE "${backup_path}/state" "$MOUNT_STATE" "${STATE_MACHINE_OWN[@]}"
    refuse_what_does_not_fit DATA "${backup_path}/data" "$MOUNT_DATA" "${DATA_MACHINE_OWN[@]}"

    RESTORING=1

    # --- Restore STATE ---
    if [ -d "${backup_path}/state" ]; then
        log_step "Restoring STATE partition..."

        # Clear existing state, but what is the machine's own: that stays
        # as the image has it, and none of it is copied from the backup.
        clear_state "$MOUNT_STATE" || restore_was_cut

        copy_state_in "${backup_path}/state" "$MOUNT_STATE" --info=progress2 || restore_was_cut
        log_info "Kept as the image has them: ${STATE_MACHINE_OWN[*]}"

        local state_files=$(find "$MOUNT_STATE" -type f | wc -l)
        log_info "STATE restored: ${state_files} files"

        if [ -f "${MOUNT_STATE}/soul.sha256" ]; then
            log_info "Soul hash present: $(cat "${MOUNT_STATE}/soul.sha256" | head -c 16)..."
        fi
    else
        log_warn "No STATE data in backup — skipping"
    fi

    # --- Restore DATA ---
    if [ -d "${backup_path}/data" ]; then
        log_step "Restoring DATA partition..."

        # Clear existing data
        # IMPORTANT: This removes any seed data from a fresh image build.
        # The OS's own snapshots, the native models and what the model
        # server compiled for the GPU stay: they are the machine's, and no
        # backup's.
        clear_data "$MOUNT_DATA" || restore_was_cut

        copy_data_in "${backup_path}/data" "$MOUNT_DATA" --info=progress2 || restore_was_cut
        log_info "Kept as the image has them: ${DATA_MACHINE_OWN[*]}"

        local data_files=$(find "$MOUNT_DATA" -type f | wc -l)
        log_info "DATA restored: ${data_files} files"
    else
        log_warn "No DATA in backup — skipping"
    fi

    # Sync to disk: with that the restore is whole, whatever becomes of the mounts
    sync
    RESTORING=""

    # Unmount
    cleanup_mounts

    log_info ""
    log_info "═══════════════════════════════════════════════════"
    log_info " Restore complete from: ${target}"
    log_info ""
    log_info " Next steps:"
    log_info "   1. Boot the VM:  ./scripts/run-qemu.sh"
    log_info "   2. Verify data:  Embra should show reconnection briefing"
    log_info "   3. Run checks:   /status, /sessions, then ask Embra"
    log_info "      to run memory_scan and session_list"
    log_info "═══════════════════════════════════════════════════"
}

# --- List ---

do_list() {
    if [ ! -d "$BACKUP_DIR" ] || [ -z "$(ls -A "$BACKUP_DIR" 2>/dev/null)" ]; then
        log_info "No backups found in ${BACKUP_DIR}"
        return
    fi

    echo ""
    echo -e "${CYAN}Available backups:${NC}"
    echo "─────────────────────────────────────────────────────────"
    printf "%-28s  %-10s  %-10s  %s\n" "NAME" "STATE" "DATA" "LABEL"
    echo "─────────────────────────────────────────────────────────"

    # The newest first, by the glob and not by words: a label may hold a space.
    local dirs=("${BACKUP_DIR}"/2*) i dir
    for ((i = ${#dirs[@]} - 1; i >= 0; i--)); do
        dir="${dirs[i]}"
        [ -d "$dir" ] || continue
        local name=$(basename "$dir")
        local state_size="—"
        local data_size="—"
        local label=""

        if [ -d "${dir}/state" ]; then
            state_size=$(du -sh "${dir}/state" 2>/dev/null | cut -f1)
        fi
        if [ -d "${dir}/data" ]; then
            data_size=$(du -sh "${dir}/data" 2>/dev/null | cut -f1)
        fi
        if [ -f "${dir}/backup.json" ]; then
            label=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1])).get("label", ""))' "${dir}/backup.json" 2>/dev/null || echo "")
        else
            label="(not complete: no restore takes it)"
        fi

        printf "%-28s  %-10s  %-10s  %s\n" "$name" "$state_size" "$data_size" "$label"
    done
    echo ""
}

# --- Verify ---

do_verify() {
    check_root
    check_image
    check_no_vm_using_image

    log_step "Verifying disk image: $(basename "$IMAGE")"

    make_mount_points

    mount_partition "$STATE_PART" "$MOUNT_STATE" look
    mount_partition "$DATA_PART" "$MOUNT_DATA" look

    local all_ok=true

    echo ""
    echo -e "${CYAN}STATE partition:${NC}"

    # Soul hash
    if [ -f "${MOUNT_STATE}/soul.sha256" ]; then
        local hash=$(cat "${MOUNT_STATE}/soul.sha256")
        echo -e "  Soul hash:    ${GREEN}present${NC} (${hash:0:16}...)"
    else
        echo -e "  Soul hash:    ${YELLOW}missing${NC} (first-run or unseeded)"
    fi

    # PKI
    if [ -d "${MOUNT_STATE}/pki" ]; then
        local ca_cert="${MOUNT_STATE}/pki/ca.crt"
        if [ -f "$ca_cert" ]; then
            echo -e "  Root CA:      ${GREEN}present${NC}"
        else
            echo -e "  Root CA:      ${YELLOW}missing${NC}"
        fi
        local pki_count=$(find "${MOUNT_STATE}/pki" -type f | wc -l)
        echo -e "  PKI files:    ${pki_count}"
    else
        echo -e "  PKI:          ${YELLOW}not initialized${NC}"
    fi

    echo ""
    echo -e "${CYAN}DATA partition:${NC}"

    # WardSONDB
    if [ -d "${MOUNT_DATA}/wardsondb" ]; then
        local db_size=$(du -sh "${MOUNT_DATA}/wardsondb" | cut -f1)
        local db_files=$(find "${MOUNT_DATA}/wardsondb" -type f | wc -l)
        echo -e "  WardSONDB:    ${GREEN}present${NC} (${db_size}, ${db_files} files)"
        report_wardsondb "${MOUNT_DATA}/wardsondb"

        # The key collections, by name: a fjall layout only (RocksDB's column
        # families are not listable from the shell)
        local pdir="${MOUNT_DATA}/wardsondb/partitions"
        if [ -d "$pdir" ]; then
            local has_soul=$(find "$pdir" -maxdepth 1 -type d -name "soul.invariant#docs" 2>/dev/null | head -1)
            local has_sessions=$(find "$pdir" -maxdepth 1 -type d -name "sessions.*#docs" 2>/dev/null | head -1)
            local has_memory=$(find "$pdir" -maxdepth 1 -type d -name "memory.*#docs" 2>/dev/null | head -1)
            local has_config=$(find "$pdir" -maxdepth 1 -type d -name "config.*#docs" 2>/dev/null | head -1)

            [ -n "$has_soul" ]     && echo -e "    soul.invariant:  ${GREEN}✓${NC}" || echo -e "    soul.invariant:  ${YELLOW}✗${NC}"
            [ -n "$has_config" ]   && echo -e "    config.system:   ${GREEN}✓${NC}" || echo -e "    config.system:   ${YELLOW}✗${NC}"
            [ -n "$has_memory" ]   && echo -e "    memory.*:        ${GREEN}✓${NC}" || echo -e "    memory.*:        ${YELLOW}✗${NC}"
            [ -n "$has_sessions" ] && echo -e "    sessions.*:      ${GREEN}✓${NC}" || echo -e "    sessions.*:      ${YELLOW}✗${NC}"
        fi
    else
        echo -e "  WardSONDB:    ${RED}missing${NC}"
        all_ok=false
    fi

    # Workspace
    if [ -d "${MOUNT_DATA}/workspace" ]; then
        local ws_size=$(du -sh "${MOUNT_DATA}/workspace" | cut -f1)
        echo -e "  Workspace:    ${GREEN}present${NC} (${ws_size})"
    else
        echo -e "  Workspace:    ${YELLOW}empty${NC}"
    fi

    # Unmount
    cleanup_mounts

    echo ""
    if $all_ok; then
        log_info "Verification passed — image appears to have valid data"
    else
        log_warn "Verification found issues — see above"
    fi
}

# --- Self-test ---
# The STATE rule and the DATA rule on scratch directories: what a backup
# leaves out, what a restore removes, keeps and copies. No root, no image,
# no mount.
do_self_test() {
    local t fails=0
    t=$(mktemp -d /tmp/embra-backup-selftest.XXXXXX)
    check() {   # <what> <command...>
        local what="$1"; shift
        if "$@"; then echo "  ok    $what"; else echo "  FAIL  $what"; fails=$((fails + 1)); fi
    }
    absent() { [ ! -e "$1" ] && [ ! -L "$1" ]; }
    holds() { [ "$(cat "$1" 2>/dev/null)" = "$2" ]; }

    # A machine's STATE, as an OS that has booted leaves it.
    mkdir -p "$t/state/pki/web-console" "$t/state/web-console" "$t/state/network" "$t/backup/state"
    echo hash > "$t/state/soul.sha256"; echo cert > "$t/state/pki/ca.crt"; echo why > "$t/state/halt_reason"
    echo settings > "$t/state/network/settings"; echo deeper > "$t/state/pki/web-console/kept"
    echo token-of-the-backup > "$t/state/web-console/token"; echo 100 > "$t/state/last-known-time"
    echo restore > "$t/state/$STATE_NEXT_BOOT"; echo theirs > "$t/state/network/$STATE_NEXT_BOOT"
    mkfifo "$t/state/pipe"
    copy_state_out "$t/state" "$t/backup/state"
    check "a backup holds the soul's hash, the CA, the halt reason and the network's settings" \
        test -f "$t/backup/state/soul.sha256" -a -f "$t/backup/state/pki/ca.crt" -a -f "$t/backup/state/halt_reason" -a -f "$t/backup/state/network/settings"
    check "a backup does not hold the web console's access token" absent "$t/backup/state/web-console"
    check "a backup does not hold the saved clock" absent "$t/backup/state/last-known-time"
    check "a backup does not hold a job for the next boot" absent "$t/backup/state/$STATE_NEXT_BOOT"
    check "a name of that kind deeper in STATE is no exclusion" holds "$t/backup/state/pki/web-console/kept" deeper
    check "nor is a next-boot deeper in STATE" holds "$t/backup/state/network/$STATE_NEXT_BOOT" theirs
    check "a backup holds no pipe of STATE" absent "$t/backup/state/pipe"

    # A backup of before the rule, which carries both, onto another image.
    mkdir -p "$t/old/state/web-console" "$t/image/web-console" "$t/image/stale/dir"
    cp -a "$t/backup/state/." "$t/old/state/"
    echo token-of-the-backup > "$t/old/state/web-console/token"; echo 100 > "$t/old/state/last-known-time"
    echo token-of-the-image > "$t/image/web-console/token"; echo 200 > "$t/image/last-known-time"
    echo restore-of-the-backup > "$t/old/state/$STATE_NEXT_BOOT"; echo restore-of-the-image > "$t/image/$STATE_NEXT_BOOT"
    echo gone > "$t/image/stale/dir/file"; echo gone > "$t/image/.hidden"; echo other-hash > "$t/image/soul.sha256"
    clear_state "$t/image"
    check "a restore removes what the image held" absent "$t/image/stale"
    check "a restore removes a hidden file as well" absent "$t/image/.hidden"
    copy_state_in "$t/old/state" "$t/image"
    check "a restore brings the backup's STATE" holds "$t/image/soul.sha256" hash
    check "a restore keeps the image's own access token" holds "$t/image/web-console/token" token-of-the-image
    check "a restore keeps the image's own saved clock" holds "$t/image/last-known-time" 200
    check "a restore leaves no job for the next boot, the image's or the backup's" absent "$t/image/$STATE_NEXT_BOOT"

    # An image that has neither (a new one): a backup's are still not copied.
    mkdir -p "$t/new"
    clear_state "$t/new"; copy_state_in "$t/old/state" "$t/new"
    check "a restore onto a new image copies no token from an older backup" absent "$t/new/web-console"
    check "a restore onto a new image copies no saved clock from an older backup" absent "$t/new/last-known-time"
    check "a restore onto a new image brings the rest" test -f "$t/new/pki/ca.crt" -a -f "$t/new/network/settings"

    # A machine's DATA: the database, the workspace, the OS's own snapshots,
    # a native model, what the model server compiled for the GPU, the epoch
    # the machine is in, its ledger database and what the QNM service learned.
    mkdir -p "$t/data/qnm/0a1b/checkpoints" "$t/data/workspace/project/qnm"
    echo learned > "$t/data/qnm/0a1b/checkpoints/active.cbor"; echo paper > "$t/data/workspace/project/qnm/notes"
    mkdir -p "$t/data/swarm/1f2e" "$t/data/workspace/project/swarm"
    echo charter > "$t/data/swarm/1f2e/charter"; echo plan > "$t/data/workspace/project/swarm/notes"
    mkdir -p "$t/data/ledger/journal" "$t/data/workspace/project/ledger"
    echo changes > "$t/data/ledger/journal/0"; echo sums > "$t/data/workspace/project/ledger/book"
    mkdir -p "$t/data/wardsondb" "$t/data/workspace/project/models" "$t/data/workspace/project/backups" "$t/data/workspace/project/native-model-cache" "$t/data/workspace/notes-on" "$t/data/backups/2026-01-01_manual" "$t/data/models/qwen3.8-27b" "$t/data/native-model-cache/mesa" "$t/backup/data"
    echo segment > "$t/data/wardsondb/seg"; echo notes > "$t/data/workspace/notes"; echo mine > "$t/data/workspace/project/models/file"
    echo theirs > "$t/data/workspace/project/backups/dump.sql"; echo list > "$t/data/workspace/notes-on/backups"
    echo snapshot > "$t/data/backups/2026-01-01_manual/backup.tar.gz"; echo weights > "$t/data/models/qwen3.8-27b/model.gguf"
    echo compiled > "$t/data/native-model-cache/mesa/index"; echo ours > "$t/data/workspace/project/native-model-cache/file"
    echo program > "$t/data/workspace/project/tool"; chmod 6755 "$t/data/workspace/project/tool"; mkfifo "$t/data/workspace/project/pipe"
    copy_data_out "$t/data" "$t/backup/data"
    check "a backup holds a workspace's program without its set-uid bits" test "$(stat -c %a "$t/backup/data/workspace/project/tool")" = 755
    check "a backup holds no pipe of a workspace" absent "$t/backup/data/workspace/project/pipe"
    check "a backup holds the database and the workspace" test -f "$t/backup/data/wardsondb/seg" -a -f "$t/backup/data/workspace/notes"
    check "a backup holds no native model" absent "$t/backup/data/models"
    check "a backup holds nothing the model server compiled for the GPU" absent "$t/backup/data/native-model-cache"
    check "a backup does not hold the OS's own snapshots" absent "$t/backup/data/backups"
    check "a directory called models inside the workspace is no exclusion" holds "$t/backup/data/workspace/project/models/file" mine
    check "a directory called backups inside the workspace is no exclusion" holds "$t/backup/data/workspace/project/backups/dump.sql" theirs
    check "a file called backups inside the workspace is no exclusion" holds "$t/backup/data/workspace/notes-on/backups" list
    check "a directory called native-model-cache inside the workspace is no exclusion" holds "$t/backup/data/workspace/project/native-model-cache/file" ours
    check "a backup holds nothing of the epoch the machine is in" absent "$t/backup/data/swarm"
    check "a directory called swarm inside the workspace is no exclusion" holds "$t/backup/data/workspace/project/swarm/notes" plan
    check "a backup holds nothing of the machine's ledger database" absent "$t/backup/data/ledger"
    check "a directory called ledger inside the workspace is no exclusion" holds "$t/backup/data/workspace/project/ledger/book" sums
    check "a backup holds nothing of what the QNM service learned" absent "$t/backup/data/qnm"
    check "a directory called qnm inside the workspace is no exclusion" holds "$t/backup/data/workspace/project/qnm/notes" paper

    # A backup of before the rule, which carries a model, and one made by
    # hand that carries a snapshot, onto an image with a model and snapshots
    # of its own.
    mkdir -p "$t/olddata/models/qwen4-35b-a3b" "$t/olddata/backups/2025-12-31_other" "$t/olddata/native-model-cache/cuda" "$t/imgdata/models/qwen3.8-27b" "$t/imgdata/backups/2026-02-02_manual" "$t/imgdata/native-model-cache/mesa" "$t/imgdata/wardsondb" "$t/imgdata/stale/dir"
    cp -a "$t/backup/data/." "$t/olddata/"
    echo weights-of-the-backup > "$t/olddata/models/qwen4-35b-a3b/model.gguf"
    echo snapshot-of-the-backup > "$t/olddata/backups/2025-12-31_other/backup.tar.gz"
    echo weights-of-the-image > "$t/imgdata/models/qwen3.8-27b/model.gguf"
    echo compiled-in-the-backup > "$t/olddata/native-model-cache/cuda/kernel"; echo compiled-here > "$t/imgdata/native-model-cache/mesa/index"
    echo snapshot-of-the-image > "$t/imgdata/backups/2026-02-02_manual/backup.tar.gz"
    echo seed > "$t/imgdata/wardsondb/seed"; echo gone > "$t/imgdata/stale/dir/file"; echo gone > "$t/imgdata/.hidden"
    mkdir -p "$t/olddata/swarm/0a0b" "$t/imgdata/swarm/1f2e"
    echo charter-of-the-backup > "$t/olddata/swarm/0a0b/charter"; echo charter-of-the-image > "$t/imgdata/swarm/1f2e/charter"
    mkdir -p "$t/olddata/ledger/journal" "$t/imgdata/ledger/journal"
    echo changes-of-the-backup > "$t/olddata/ledger/journal/old"; echo changes-of-the-image > "$t/imgdata/ledger/journal/0"
    mkdir -p "$t/olddata/qnm/0c0d/checkpoints" "$t/imgdata/qnm/0a1b/checkpoints"
    echo learned-in-the-backup > "$t/olddata/qnm/0c0d/checkpoints/active.cbor"; echo learned-here > "$t/imgdata/qnm/0a1b/checkpoints/active.cbor"
    chmod 4755 "$t/olddata/workspace/project/tool"; mkfifo "$t/olddata/workspace/project/pipe"
    clear_data "$t/imgdata"
    check "a restore removes the image's database" absent "$t/imgdata/wardsondb"
    check "a restore removes whatever else DATA held, hidden files too" test ! -e "$t/imgdata/stale" -a ! -e "$t/imgdata/.hidden"
    copy_data_in "$t/olddata" "$t/imgdata"
    check "a restore brings the backup's database and workspace" test -f "$t/imgdata/wardsondb/seg" -a -f "$t/imgdata/workspace/notes" -a ! -e "$t/imgdata/wardsondb/seed"
    check "a restore copies neither a set-uid bit nor a pipe from an older backup" test "$(stat -c %a "$t/imgdata/workspace/project/tool")" = 755 -a ! -e "$t/imgdata/workspace/project/pipe"
    check "a restore keeps the image's own native model" holds "$t/imgdata/models/qwen3.8-27b/model.gguf" weights-of-the-image
    check "a restore copies no native model from an older backup" absent "$t/imgdata/models/qwen4-35b-a3b"
    check "a restore keeps what the image's model server compiled" holds "$t/imgdata/native-model-cache/mesa/index" compiled-here
    check "a restore copies nothing compiled from an older backup" absent "$t/imgdata/native-model-cache/cuda"
    check "a restore keeps the snapshots the OS took on the image" holds "$t/imgdata/backups/2026-02-02_manual/backup.tar.gz" snapshot-of-the-image
    check "a restore copies no snapshot from a backup that carries one" absent "$t/imgdata/backups/2025-12-31_other"
    check "a restore brings a workspace directory called backups" holds "$t/imgdata/workspace/project/backups/dump.sql" theirs
    check "a restore keeps the epoch the image's machine is in" holds "$t/imgdata/swarm/1f2e/charter" charter-of-the-image
    check "a restore copies no epoch from a backup that carries one" absent "$t/imgdata/swarm/0a0b"
    check "a restore keeps the image's machine's ledger database" holds "$t/imgdata/ledger/journal/0" changes-of-the-image
    check "a restore copies no ledger from a backup that carries one" absent "$t/imgdata/ledger/journal/old"
    check "a restore keeps what the image's QNM service learned" holds "$t/imgdata/qnm/0a1b/checkpoints/active.cbor" learned-here
    check "a restore copies nothing the QNM service learned from a backup that carries it" absent "$t/imgdata/qnm/0c0d"

    # An image without a model: a backup's is still not copied.
    mkdir -p "$t/newdata"
    clear_data "$t/newdata"; copy_data_in "$t/olddata" "$t/newdata"
    check "a restore onto a new image copies no native model from an older backup" absent "$t/newdata/models"
    check "a restore onto a new image copies no snapshot either" absent "$t/newdata/backups"
    check "a restore onto a new image copies nothing compiled either" absent "$t/newdata/native-model-cache"
    check "a restore onto a new image copies no epoch either" absent "$t/newdata/swarm"
    check "a restore onto a new image copies no ledger either" absent "$t/newdata/ledger"
    check "a restore onto a new image copies nothing the QNM service learned either" absent "$t/newdata/qnm"
    check "a restore onto a new image brings the rest of DATA" test -f "$t/newdata/wardsondb/seg" -a -f "$t/newdata/workspace/project/models/file"

    # A backup that finished holds backup.json; a restore takes no other.
    not() { ! "$@"; }
    mkdir -p "$t/backups/2026-01-01_000000/state" "$t/backups/2026-01-02_000000/state" "$t/none/2026-01-03_000000/state"
    echo '{}' > "$t/backups/2026-01-01_000000/backup.json"
    check "a backup that holds its backup.json is complete" backup_is_complete "$t/backups/2026-01-01_000000"
    check "a directory that a backup which did not finish left is not" not backup_is_complete "$t/backups/2026-01-02_000000"
    check "a restore without a name takes the newest complete backup" test "$(newest_complete_backup "$t/backups")" = 2026-01-01_000000
    check "where none is complete none is taken" not newest_complete_backup "$t/none"

    rm -rf "$t"
    if [ "$fails" -eq 0 ]; then
        echo "self-test: PASS"
    else
        echo "self-test: FAIL ($fails)"; exit 1
    fi
}

# --- Main ---

COMMAND="${1:-help}"
shift || true

case "$COMMAND" in
    backup)
        LABEL=""
        while [ $# -gt 0 ]; do
            case "$1" in
                --label) [ $# -ge 2 ] || die "--label requires a value"; LABEL="$2"; shift 2 ;;
                *) LABEL="$1"; shift ;;
            esac
        done
        do_backup "$LABEL"
        ;;
    restore)
        do_restore "${1:-}"
        ;;
    list)
        do_list
        ;;
    verify)
        do_verify
        ;;
    self-test)
        do_self_test
        ;;
    help|--help|-h)
        echo "embraos-backup.sh — Backup and restore embraOS STATE and DATA partitions"
        echo ""
        echo "Usage:"
        echo "  sudo $0 [--image PATH] backup [--label NAME]     Backup STATE + DATA from disk image (NAME: letters, digits, blanks, _ . -)"
        echo "  sudo $0 [--image PATH] restore [BACKUP_NAME]     Restore into disk image (the latest complete backup if no name)"
        echo "  sudo $0 list                                     List available backups"
        echo "  sudo $0 [--image PATH] verify                    Check disk image has valid data"
        echo "  $0 self-test                                     Check what a backup leaves out of STATE and DATA and a restore keeps (no root, no image)"
        echo ""
        echo "Options:"
        echo "  --image PATH        Disk image to operate on (default: buildroot-src/output/images/ then output/images/)"
        echo ""
        echo "Environment:"
        echo "  EMBRAOS_IMAGE       Same as --image. NOTE: put it AFTER sudo — sudo's env_reset drops a"
        echo "                      variable set before it: sudo EMBRAOS_IMAGE=/path/embraos.img $0 verify"
        echo "  EMBRAOS_BACKUP_DIR  Backup storage directory (default: ~/embraOS_BACKUPS)"
        echo "  EMBRAOS_ROOT        Project root (default: parent of scripts/)"
        echo ""
        echo "Workflow:"
        echo "  1. Stop the VM"
        echo "  2. sudo $0 backup --label pre-rebuild"
        echo "  3. Rebuild the image (./scripts/build-image.sh --storage-engine <the engine it had>)"
        echo "  4. sudo $0 restore"
        echo "  5. Start the VM (./scripts/run-qemu.sh)"
        echo "  6. Verify: /status, /sessions, memory_scan"
        echo ""
        echo "The VM must be stopped before backup, restore or verify. verify reads the image and writes nothing to it."
        echo "WardSONDB does not need to be running — this is a file-level operation."
        ;;
    *)
        log_error "Unknown command: $COMMAND"
        echo "  Run '$0 help' for usage"
        exit 1
        ;;
esac
