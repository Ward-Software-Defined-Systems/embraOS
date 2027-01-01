# shellcheck shell=bash
# Whether a QEMU of this host runs a disk image, for the scripts that touch
# one: seed-state.sh and embraos-backup.sh, and their -mac.sh wrappers on the
# Mac's own side (a container sees no process of the host, so the check inside
# it finds none). Sourced; it defines functions and runs nothing. The script
# that sources it defines `die` (its message, exit 1) and sets IMAGE. macOS
# runs it under its own bash 3.2, with the BSD tools.
#
# A QEMU runs the image when it has the file open: the drive of any syntax,
# one that was attached while it ran, the image under an overlay. What a
# process has open can be read by its own user and by root. Of another user's
# QEMU (libvirt runs its machines as one of its own) the command line is what
# there is: any drive on it that is the image, or an overlay with the image
# under it. The first drive is often another file: run-qemu.sh's UEFI path,
# the default, names the firmware's two flash files before the disk, and an
# instance of scripts/lib/instances.sh (EMBRA_INSTANCE) runs an overlay of the
# built image. A drive's file is read as QEMU was given it: the path may hold
# a blank, a comma in it is written twice, and a relative one is of the
# directory that QEMU was started in, which need not be this checkout.
#
# Every QEMU is looked at, whatever its command line says of embraOS: the
# image may have any name. One of which neither can be told (its open files
# are not to be read, and its line has no drive, a file that is not there, or
# an overlay whose chain qemu-img cannot read) refuses when the line names
# embraos: fail-closed. A VM of something else that cannot be told does not.

# embraos_resolve_path <path>: the path with its links resolved.
embraos_resolve_path() {
    readlink -f "$1" 2>/dev/null || echo "$(cd "$(dirname "$1")" 2>/dev/null && pwd -P)/$(basename "$1")"
}

# embraos_is_file <path> <target>: whether both are one file, by its path or
# by any other name of it.
embraos_is_file() {
    [ "$(embraos_resolve_path "$1")" = "$2" ] || [ "$1" -ef "$2" ]
}

# embraos_backing_chain <qcow2 file>: every file under it, one a line, as
# qemu-img resolves them (-U: the running QEMU holds the file's lock).
# Fails when qemu-img is not there or cannot read the file, and on a name
# it wrote with escapes of its own (a letter outside ASCII).
embraos_backing_chain() {
    local out
    out=$(qemu-img info -U --backing-chain --output=json "$1" 2>/dev/null) || return 1
    out=$(printf '%s\n' "$out" | sed -n 's/^ *"full-backing-filename": "\(.*\)",*$/\1/p')
    if [[ "$out" == *\\* ]]; then return 1; fi
    printf '%s\n' "$out"
}

# embraos_arguments <pid>: a process's arguments, one a line. macOS has no
# /proc: its ps gives all of them on one line, with a blank between.
embraos_arguments() {
    if [ -r "/proc/$1/cmdline" ]; then
        tr '\0' '\n' < "/proc/$1/cmdline" 2>/dev/null
    else
        ps -ww -o args= -p "$1" 2>/dev/null
    fi
}

# embraos_started_in <pid>: the directory a process was started in, or
# nothing when that cannot be told.
embraos_started_in() {
    readlink "/proc/$1/cwd" 2>/dev/null || lsof -n -P -a -p "$1" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p'
}

# embraos_has_open <pid> <file>: whether a process has a file open, by
# whatever name it was opened. 0 it has, 1 it has not, 2 what it has open
# cannot be read. Linux has a link for each open file, which leads to the file
# itself; macOS has lsof.
embraos_has_open() {
    local entry told=2
    if [ -d "/proc/$1" ]; then
        for entry in "/proc/$1/fd"/*; do
            if [ ! -L "$entry" ]; then continue; fi
            told=1
            if [ "$entry" -ef "$2" ]; then return 0; fi
        done
        return "$told"
    fi
    while IFS= read -r entry; do
        if [ -z "$entry" ]; then continue; fi
        told=1
        if [ "$entry" -ef "$2" ]; then return 0; fi
    done < <(lsof -n -P -a -p "$1" -Fn 2>/dev/null | sed -n 's/^n//p')
    return "$told"
}

# embraos_drive_files <exact: 1 or 0>: the files the arguments on the input
# name, one a line, each behind a word that says how sure that is. `drive:`
# is what a file= or a filename= names (-drive, -blockdev, its JSON form too).
# `word:` is an argument that names no key: a drive of the short options (-hda,
# -cdrom and their like) or of none, and many a thing that is no file at all.
# In ps's one line, a value that ended its argument has the next arguments
# behind it, and only what follows a short option is a word.
embraos_drive_files() {
    awk -v exact="$1" '{
        rest = $0
        while (match(rest, /"filename"[ \t]*:[ \t]*"/)) {
            rest = substr(rest, RSTART + RLENGTH)
            end = index(rest, "\"")
            if (end == 0) break
            print "drive:" substr(rest, 1, end - 1)
            rest = substr(rest, end + 1)
        }
        rest = $0
        if (exact == 1) {
            if (rest !~ /^-/) print "word:" rest
        } else {
            while (match(rest, /(^|[ \t])--?(hd[a-d]|cdrom|fd[ab]|sd|mtdblock|pflash)[ \t]+/)) {
                rest = substr(rest, RSTART + RLENGTH)
                print "word:" rest
            }
        }
        gsub(/,,/, "\001")
        n = split($0, part, ",")
        for (i = 1; i <= n; i++) {
            rest = part[i]
            while (match(rest, /(^|[ \t.])file(name)?=/)) {
                rest = substr(rest, RSTART + RLENGTH)
                value = rest
                gsub(/\001/, ",", value)
                print "drive:" value
            }
        }
    }'
}

# embraos_file_named <value> <directory> <exact: 1 or 0>: the file a value of
# embraos_drive_files names. One that is not exact is cut at its blanks from
# the end until a file has the name. Fails when none has.
embraos_file_named() {
    local value="$1" path
    while [ -n "$value" ]; do
        path="$value"
        if [[ "$value" != /* ]]; then path="${2:+$2/$value}"; fi
        if [ -f "$path" ] || [ -b "$path" ]; then
            printf '%s\n' "$path"
            return 0
        fi
        if [ "$3" -eq 1 ] || [[ "$value" != *' '* ]]; then return 1; fi
        value="${value% *}"
    done
    return 1
}

# embraos_refuse_running_vm <its message>: the one refusal of an image that a
# VM has open, for the scripts that write into it and those that read it.
embraos_refuse_running_vm() {
    die "$1
  Stop the VM first: a write into an image it has open damages the image, and a read gets half of what the VM writes
  Run: /reboot halt in a session, which stops it in order; Ctrl-A X in the QEMU console and the end of the process are a power cut"
}

# check_no_vm_using_image: dies while a QEMU of this host runs $IMAGE, itself
# or under an overlay, or a program of QEMU's serves it, and while an embraOS
# VM runs whose drives cannot be told.
check_no_vm_using_image() {
    local target pid arguments program started exact held kind value path under base told drives unknown=0
    target=$(embraos_resolve_path "$IMAGE")

    for pid in $(pgrep -f 'qemu|kvm' 2>/dev/null || true); do
        arguments=$(embraos_arguments "$pid" || true)
        # What stands before the first option is the program, and the image
        # where it is given without one: the pattern matches any command line
        # that holds the word, a shell that runs a launcher and the seed
        # script on an image in a directory called qemu among them. Proxmox
        # calls its QEMU kvm, and two more programs of QEMU's serve an image
        # to others.
        program="${arguments%%[[:space:]]-*}"
        case "$program" in
            *qemu-system*|*qemu-kvm*|*qemu-nbd*|*qemu-storage-daemon*|kvm|kvm[[:space:]]*|*/kvm|*/kvm[[:space:]]*) ;;
            *) continue ;;
        esac
        held=0
        embraos_has_open "$pid" "$target" || held=$?
        if [ "$held" -eq 0 ]; then
            embraos_refuse_running_vm "QEMU (pid $pid) is running with this image
  $target"
        fi
        started=$(embraos_started_in "$pid" || true)
        exact=0
        if [ -r "/proc/$pid/cmdline" ]; then exact=1; fi
        drives=0
        told=1
        while IFS= read -r value; do
            kind="${value%%:*}"
            value="${value#*:}"
            # A word that names no file is no drive, and one that does need
            # not be one: it says what it is by being the image.
            if [ "$kind" = drive ]; then drives=1; fi
            if ! path=$(embraos_file_named "$value" "$started" "$exact"); then
                if [ "$kind" = drive ]; then told=0; fi
                continue
            fi
            if embraos_is_file "$path" "$target"; then
                embraos_refuse_running_vm "QEMU (pid $pid) is running with this image
  $target"
            fi
            # A qcow2 file (its first bytes are QFI\xfb): an overlay, whose
            # chain may hold the image. The NULs of another file's first
            # bytes are dropped, which bash warns of in a substitution.
            [ "$(head -c 3 "$path" 2>/dev/null | tr -d '\000')" = "QFI" ] || continue
            if ! under=$(embraos_backing_chain "$path"); then
                told=0
                continue
            fi
            while IFS= read -r base; do
                if [ -n "$base" ] && embraos_is_file "$base" "$target"; then
                    embraos_refuse_running_vm "QEMU (pid $pid) is running with this image under an overlay
  $path over $target"
                fi
            done < <(printf '%s\n' "$under")
        done < <(printf '%s\n' "$arguments" | embraos_drive_files "$exact")
        # What it has open was read, and the image is not there.
        if [ "$held" -eq 1 ]; then continue; fi
        if [ "$drives" -eq 0 ] || [ "$told" -eq 0 ]; then
            if [[ "$arguments" == *embraos* ]]; then unknown=1; fi
        fi
    done

    [ "$unknown" -eq 0 ] || die "a QEMU process is running but its disk image could not be determined
  Nothing is done to an image that a VM may have open. Stop that VM, or run this as the user it belongs to"
}
