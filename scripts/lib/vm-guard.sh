# shellcheck shell=bash
# Whether a QEMU of this host runs a disk image, for the two seed scripts:
# seed-state.sh, and seed-state-mac.sh on the Mac's own side (a container
# sees no process of the host, so the check inside it finds none). Sourced;
# it defines functions and runs nothing. The script that sources it defines
# `die` (its message, exit 1) and sets IMAGE and EMBRAOS_ROOT.
#
# A QEMU runs the image when any drive of its command line is the image, or
# an overlay with the image under it. The first drive is often another file:
# run-qemu.sh's UEFI path, the default, names the firmware's two flash files
# before the disk, and an instance of scripts/lib/instances.sh
# (EMBRA_INSTANCE) runs an overlay of the built image. A QEMU whose drives
# cannot be told (no file= on its command line, an overlay whose chain
# qemu-img cannot read) refuses the seed as well: fail-closed.

# embraos_resolve_path <path>: the path with its links resolved.
embraos_resolve_path() {
    readlink -f "$1" 2>/dev/null || echo "$(cd "$(dirname "$1")" 2>/dev/null && pwd -P)/$(basename "$1")"
}

# embraos_backing_chain <qcow2 file>: every file under it, one a line, as
# qemu-img resolves them (-U: the running QEMU holds the file's lock).
# Fails when qemu-img is not there or cannot read the file.
embraos_backing_chain() {
    local out
    out=$(qemu-img info -U --backing-chain --output=json "$1" 2>/dev/null) || return 1
    printf '%s\n' "$out" | sed -n 's/^ *"full-backing-filename": "\(.*\)",*$/\1/p'
}

# check_no_vm_using_image: dies while a QEMU of this host runs $IMAGE, itself
# or under an overlay, and while one runs whose drives cannot be told.
check_no_vm_using_image() {
    local target pid cmd tok path under base drives unknown=0
    # The pattern matches ANY command line that holds both words, a shell
    # that runs a script mentioning them included. A test of this check that names
    # both words goes into a file, not onto a command line.
    pgrep -f "qemu.*embraos" >/dev/null 2>&1 || return 0
    target=$(embraos_resolve_path "$IMAGE")

    for pid in $(pgrep -f "qemu.*embraos" 2>/dev/null); do
        cmd=$(ps -o args= -p "$pid" 2>/dev/null || true)
        drives=0
        for tok in $(printf '%s\n' "$cmd" | tr ' ,' '\n\n' | grep '^file=' || true); do
            drives=1
            path="${tok#file=}"
            # run-qemu.sh passes a repo-relative path; anchor it the same way.
            case "$path" in /*) ;; *) path="${EMBRAOS_ROOT}/${path}" ;; esac
            path=$(embraos_resolve_path "$path")
            if [ "$path" = "$target" ]; then
                die "QEMU (pid $pid) is running with this image
  $target
  Stop the VM before seeding to avoid corrupting it
  Run: Ctrl-A X in the QEMU console, or kill the QEMU process"
            fi
            # A qcow2 file (its first bytes are QFI\xfb): an overlay, whose
            # chain may hold the image. The NULs of another file's first
            # bytes are dropped, which bash warns of in a substitution.
            [ "$(head -c 3 "$path" 2>/dev/null | tr -d '\000')" = "QFI" ] || continue
            if ! under=$(embraos_backing_chain "$path"); then
                unknown=1
                continue
            fi
            for base in $under; do
                if [ "$(embraos_resolve_path "$base")" = "$target" ]; then
                    die "QEMU (pid $pid) is running with this image under an overlay
  $path over $target
  Stop the VM before seeding to avoid corrupting it
  Run: Ctrl-A X in the QEMU console, or kill the QEMU process"
                fi
            done
        done
        [ "$drives" -eq 1 ] || unknown=1
    done

    [ "$unknown" -eq 0 ] || die "a QEMU process is running but its disk image could not be determined
  Refusing to seed rather than risk corrupting a live image"
}
