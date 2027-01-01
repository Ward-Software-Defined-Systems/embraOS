#!/bin/bash
# seed-state-mac.sh — macOS wrapper for seed-state.sh
#
# Runs the Linux seeding script inside a privileged Docker container with loop
# device access for mounting disk image partitions. macOS has neither losetup
# nor ext4, so this is the only way to seed an image from the Mac.
#
# Same interface as seed-state.sh — host paths given to the image and to
# --phase0-data / --import-dir / --seed-dir / --ca-dir / --update-key are
# translated to container paths automatically (bind-mounted read-only if
# they live outside the project root).
#
# Usage:
#   ./scripts/seed-state-mac.sh --ca-dir /path/to/dir-with-rootCA.pem
#   ./scripts/seed-state-mac.sh output/images/embraos.img --seed-dir ~/my-packs
#   ./scripts/seed-state-mac.sh --dry-run --ca-dir ~/certs      # print, run nothing
#
# Requires: Docker (OrbStack or Docker Desktop). No apt packages are installed
# in the container — partition geometry comes from partx and mounting from
# mount(8), both in the ubuntu:24.04 base image — so this also runs offline.
#
# Environment:
#   EMBRAOS_IMAGE   Disk image path (overridden by the argument/--image)
#
# NOTE: written for macOS's bash 3.2 — no associative arrays, no ${var,,},
# no mapfile. Keep it that way.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd -P)"
EMBRAOS_ROOT="$(dirname "$SCRIPT_DIR")"
DOCKER_IMAGE="ubuntu:24.04"

RED='\033[0;31m'
NC='\033[0m'

die() { echo -e "${RED}[ERROR]${NC} $*" >&2; exit 1; }

usage() {
    cat <<'EOF'
seed-state-mac.sh — macOS wrapper for seed-state.sh

Runs the Linux seeding script inside a privileged Docker container with loop
device access. Same options as seed-state.sh; host paths are translated to
container paths automatically.

Usage:
  ./scripts/seed-state-mac.sh [<image>] [options]

Options:
  --image <path>          Disk image to seed (same as the positional argument)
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
  --wipe <targets>        Reformat before seeding: state | data | state,data | all
  --yes                   Skip the wipe confirmation (for non-interactive use)
  --dry-run               Print the docker command and exit (no Docker needed)
  -h, --help              Show this help

--wipe gives a clean first boot without leaving macOS:

  ./scripts/seed-state-mac.sh --wipe state,data                # back to Config Wizard
  ./scripts/seed-state-mac.sh --wipe state,data --ca-dir <dir> # reset, then seed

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
does not mount, or one whose VM was ended and not stopped.

Environment:
  EMBRAOS_IMAGE   Disk image path (overridden by the argument/--image)

The VM must be stopped before seeding.
Docker (OrbStack or Docker Desktop) must be running.
EOF
}

# --- Argument parsing (same grammar as seed-state.sh, plus --dry-run) ----

IMAGE_ARG=""
PHASE0_DATA=""
SOUL_HASH=""
IMPORT_DIR=""
SEED_DIR=""
CA_DIR=""
UPDATE_KEY=""
DRY_RUN=0
WIPE=""
ASSUME_YES=0

need() { [ "$1" -ge 2 ] || die "$2 requires a value"; }

while [ $# -gt 0 ]; do
    case "$1" in
        --image)       need $# --image;       IMAGE_ARG="$2";   shift 2 ;;
        --phase0-data) need $# --phase0-data; PHASE0_DATA="$2"; shift 2 ;;
        --soul-hash)   need $# --soul-hash;   SOUL_HASH="$2";   shift 2 ;;
        --import-dir)  need $# --import-dir;  IMPORT_DIR="$2";  shift 2 ;;
        --seed-dir)    need $# --seed-dir;    SEED_DIR="$2";    shift 2 ;;
        --ca-dir)      need $# --ca-dir;      CA_DIR="$2";      shift 2 ;;
        --update-key)  need $# --update-key;  UPDATE_KEY="$2";  shift 2 ;;
        --wipe)        need $# --wipe;        WIPE="$2";        shift 2 ;;
        --yes|-y)      ASSUME_YES=1; shift ;;
        --dry-run)     DRY_RUN=1; shift ;;
        -h|--help)     usage; exit 0 ;;
        -*)            echo "Unknown option: $1" >&2; echo >&2; usage >&2; exit 1 ;;
        *)             [ -z "$IMAGE_ARG" ] || die "unexpected extra argument: $1"
                       IMAGE_ARG="$1"; shift ;;
    esac
done

# --- Image resolution (host side) ---------------------------------------
# Kept in sync by hand with seed-state.sh, run-qemu.sh, run-qemu-aarch64.sh and
# embraos-backup.sh, which all carry a copy of this precedence.
# EMBRAOS_IMAGE is consumed here and never forwarded with -e: a macOS host path
# is meaningless inside the container.
if [ -n "$IMAGE_ARG" ]; then
    IMAGE="$IMAGE_ARG"
elif [ -n "${EMBRAOS_IMAGE:-}" ]; then
    IMAGE="$EMBRAOS_IMAGE"
elif [ -f "${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img" ]; then
    IMAGE="${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img"
elif [ -f "${EMBRAOS_ROOT}/output/images/embraos.img" ]; then
    IMAGE="${EMBRAOS_ROOT}/output/images/embraos.img"
else
    die "No disk image found.
  Searched: ${EMBRAOS_ROOT}/buildroot-src/output/images/embraos.img
            ${EMBRAOS_ROOT}/output/images/embraos.img
  Pass one explicitly or set EMBRAOS_IMAGE. Build with ./scripts/build-image.sh [--arch aarch64] --storage-engine <fjall|rocksdb>"
fi

# --- Inner-script compatibility -----------------------------------------
# The container executes /work/scripts/seed-state.sh out of the bind-mounted
# repo, so this wrapper and the script it drives can drift apart — only one of
# the two copied to a host, a different branch checked out, an older clone. A
# pre-rewrite seed-state.sh consumes "--image" as the image path and then dies
# with "Unknown option: /work/..."; it would also mount via losetup --partscan,
# which does not work inside a container. Fail with a message that says so.
INNER_SCRIPT="${EMBRAOS_ROOT}/scripts/seed-state.sh"
[ -f "$INNER_SCRIPT" ] || die "not found: $INNER_SCRIPT"
if [ -n "$WIPE" ] && ! grep -q -- '--wipe)' "$INNER_SCRIPT" 2>/dev/null; then
    die "scripts/seed-state.sh on this host has no --wipe support.
  Copy the current scripts/seed-state.sh to this host and retry —
  both files must come from the same revision."
fi
if [ -n "$UPDATE_KEY" ] && ! grep -q -- '--update-key)' "$INNER_SCRIPT" 2>/dev/null; then
    die "scripts/seed-state.sh on this host has no --update-key support.
  Copy the current scripts/seed-state.sh to this host and retry —
  both files must come from the same revision."
fi
if ! grep -q -- '--image)' "$INNER_SCRIPT" 2>/dev/null ||
   ! grep -q 'lib/disk-layout.sh' "$INNER_SCRIPT" 2>/dev/null; then
    die "scripts/seed-state.sh on this host predates the container-safe rewrite.
  It does not understand --image (you would see 'Unknown option: /work/...')
  and mounts via losetup --partscan, which does not work inside a container.
  Copy the current scripts/seed-state.sh to this host and retry —
  both files must come from the same revision."
fi

abspath_dir()  { (cd "$1" && pwd -P); }
abspath_file() { echo "$(cd "$(dirname "$1")" && pwd -P)/$(basename "$1")"; }

# --- Host-side VM guard -------------------------------------------------
# seed-state.sh's own check (scripts/lib/vm-guard.sh), run here as well: a
# container cannot see host processes, so the in-script check is a no-op on
# this path. A VM running a different image does not block this seed; an
# embraOS VM whose image can't be determined does.
source "$SCRIPT_DIR/lib/vm-guard.sh"

check_no_vm_using_image

# --- Path translation ---------------------------------------------------

# Prefix test written as a case so a sibling directory (/repo-backup vs /repo)
# takes the bind-mount branch instead of being mangled into /work/-backup.
under_root() {
    case "$1" in
        "$EMBRAOS_ROOT"|"$EMBRAOS_ROOT"/*) return 0 ;;
        *) return 1 ;;
    esac
}

# docker -v is colon-delimited and has no escape for a colon in a host path.
no_colon() {
    case "$1" in
        *:*) die "path contains ':', which docker -v cannot express: $1" ;;
    esac
}

no_colon "$EMBRAOS_ROOT"

DOCKER_ARGS=(run --rm --privileged)
# -t 1 as well as -t 0: docker -t on a non-terminal stdout mangles output for
# pipes and CI. Written as a full `if` rather than `[ -t 0 ] && DOCKER_ARGS+=(-it)`
# for clarity — a trailing `&&` list leaks its non-zero status when it is the
# last statement in a script or function, which is easy to reintroduce by
# accident during an edit. (Mid-script it is harmless: set -e exempts every
# command of an AND-OR list except the final one.)
if [ -t 0 ] && [ -t 1 ]; then
    DOCKER_ARGS+=(-it)
fi
DOCKER_ARGS+=(-v "${EMBRAOS_ROOT}:/work" -w /work)
DOCKER_ARGS+=(-e EMBRAOS_ROOT=/work -e DEBIAN_FRONTEND=noninteractive)

SEED_ARGS=()
MAP=""

# Fixed container mount points chosen by flag, not by basename: two flags
# pointing at different directories that share a basename would otherwise
# collide on one container path.
add_dir() {   # add_dir <flag> <hostpath> <mountname>
    local flag="$1" hp="$2" name="$3" abs rel cpath note
    [ -n "$hp" ] || return 0
    [ -d "$hp" ] || die "$flag: not a directory: $hp"
    abs=$(abspath_dir "$hp")
    no_colon "$abs"
    note=""
    if under_root "$abs"; then
        rel="${abs#"$EMBRAOS_ROOT"}"      # inner quotes are required — without
        rel="${rel#/}"                    # them the pattern is glob-expanded
        if [ -n "$rel" ]; then cpath="/work/$rel"; else cpath="/work"; fi
    else
        cpath="/mnt/$name"
        DOCKER_ARGS+=(-v "${abs}:${cpath}:ro")
        note="   (read-only bind mount)"
    fi
    SEED_ARGS+=("$flag" "$cpath")
    MAP="${MAP}
  ${flag}
      ${abs}
   →  ${cpath}${note}"
}

# One file, read-only: the path inside the repository when it lives there,
# else the file itself bound at a fixed container path.
add_file() {   # add_file <flag> <hostpath> <mountname>
    local flag="$1" hp="$2" name="$3" abs cpath note
    [ -n "$hp" ] || return 0
    [ -f "$hp" ] || die "$flag: not a file: $hp"
    abs=$(abspath_file "$hp")
    no_colon "$abs"
    note=""
    if under_root "$abs"; then
        cpath="/work/${abs#"$EMBRAOS_ROOT"/}"
    else
        cpath="/mnt/$name"
        DOCKER_ARGS+=(-v "${abs}:${cpath}:ro")
        note="   (read-only bind mount)"
    fi
    SEED_ARGS+=("$flag" "$cpath")
    MAP="${MAP}
  ${flag}
      ${abs}
   →  ${cpath}${note}"
}

# Image: read-write, the file alone: the container is privileged, and an image
# is often kept in a home directory.
IMG_ABS=$(abspath_file "$IMAGE")
no_colon "$IMG_ABS"
[ -f "$IMG_ABS" ] || die "image not found: $IMG_ABS"
if under_root "$IMG_ABS"; then
    IMG_CPATH="/work/${IMG_ABS#"$EMBRAOS_ROOT"/}"
    IMG_NOTE=""
else
    IMG_CPATH="/mnt/image/$(basename "$IMG_ABS")"
    DOCKER_ARGS+=(-v "$IMG_ABS:$IMG_CPATH")
    IMG_NOTE="   (bind mount, read-write)"
fi
SEED_ARGS+=(--image "$IMG_CPATH")
MAP="  --image
      ${IMG_ABS}
   →  ${IMG_CPATH}${IMG_NOTE}"

# What is to be copied is looked at here as the inner script looks at it
# (lib/seed-inputs.sh), so a wrong file is named by its host path and no
# container starts for it.
# shellcheck source=lib/seed-inputs.sh
source "$SCRIPT_DIR/lib/seed-inputs.sh"
seed_inputs_check "$PHASE0_DATA" "$IMPORT_DIR" "$SEED_DIR" "$CA_DIR" "$UPDATE_KEY" "$(command -v openssl || true)"

add_dir --phase0-data "$PHASE0_DATA" phase0
add_dir --import-dir  "$IMPORT_DIR"  import
add_dir --seed-dir    "$SEED_DIR"    seed
add_dir --ca-dir      "$CA_DIR"      ca
add_file --update-key "$UPDATE_KEY" update-key.pem

# A literal, not a path — no translation.
if [ -n "$SOUL_HASH" ]; then
    SEED_ARGS+=(--soul-hash "$SOUL_HASH")
fi

# Literals too — the wipe targets are names, not paths.
if [ -n "$WIPE" ]; then
    SEED_ARGS+=(--wipe "$WIPE")
    # The confirmation prompt needs a TTY inside the container; without one the
    # inner script refuses and asks for --yes. Say so here rather than after a
    # container spin-up.
    if [ "$DRY_RUN" -eq 0 ] && [ "$ASSUME_YES" -eq 0 ] && { [ ! -t 0 ] || [ ! -t 1 ]; }; then
        die "--wipe needs a terminal for its confirmation prompt (docker -t is only
  attached when stdin and stdout are both TTYs). Re-run interactively, or pass --yes."
    fi
fi
if [ "$ASSUME_YES" -eq 1 ]; then
    SEED_ARGS+=(--yes)
fi

# Printed before running because Docker Desktop's file-sharing allowlist fails
# SILENTLY: a bind mount of a path outside /Users, /Volumes, /private or /tmp
# yields an empty directory in the container, and the operator then sees
# "--ca-dir '/mnt/ca' has no *.pem or *.crt files" — a message that blames the
# certificates. (OrbStack has no allowlist.)
echo "Path mapping (host → container):"
echo "$MAP"
echo ""

# The self-heal never fires against ubuntu:24.04 — partx is in util-linux,
# which is Priority:required. It is here so a slimmer base image still works.
INNER='set -e
command -v partx >/dev/null 2>&1 || { apt-get update -qq && apt-get install -y -qq util-linux; }
exec /work/scripts/seed-state.sh "$@"'

if [ "$DRY_RUN" -eq 1 ]; then
    echo "Dry run — would execute:"
    printf 'docker'
    printf ' %q' "${DOCKER_ARGS[@]}" "$DOCKER_IMAGE" bash -c "$INNER" -- "${SEED_ARGS[@]}"
    printf '\n'
    exit 0
fi

command -v docker >/dev/null 2>&1 || die "Docker not found. Install OrbStack or Docker Desktop."
docker info >/dev/null 2>&1 || die "Docker is not running. Start OrbStack or Docker Desktop."

# `bash -c "$INNER" -- "$@"` sets $0 to "--" and $1 to the first real argument,
# preserving argv exactly — paths with spaces survive.
docker "${DOCKER_ARGS[@]}" "$DOCKER_IMAGE" bash -c "$INNER" -- "${SEED_ARGS[@]}"
