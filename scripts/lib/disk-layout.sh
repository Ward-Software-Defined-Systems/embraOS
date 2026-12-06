# shellcheck shell=bash
# Partition lookup by GPT name, shared by seed-state.sh, embraos-backup.sh and
# the image script. The names come from buildroot/board/embraos/layout.sh
# (esp, rootfs_a, rootfs_b, state, data); a Phase 1 image carries `state`
# and `data` under the same names, so both layouts work. The numbers moved
# when the two OS slots arrived, the names did not.
#
# partx reads the table from an image file, prints bare numbers with no
# device column (immune to spaces in the image path), and lives in
# util-linux, Priority:required, so the Docker wrappers install nothing.

# partition_by_name <image> <gpt name> → "START SECTORS" (512-byte sectors),
# nothing when the image has no partition of that name.
partition_by_name() {
    partx -g -o START,SECTORS,NAME -- "$1" 2>/dev/null \
        | awk -v n="$2" '$3 == n { print $1, $2; exit }'
}

# partition_is_luks <image> <gpt name>: success when the partition begins
# with the LUKS magic ("LUKS" 0xba 0xbe): an encrypted STATE or DATA, which
# a host script neither mounts (it holds no ext4 that a loop mount could
# read) nor wipes (a wipe would lose it for good). The first sector is read
# whole by dd and od into a variable, so no reader stops early under
# pipefail; nothing is written.
partition_is_luks() {
    local geometry start head
    geometry=$(partition_by_name "$1" "$2")
    [ -n "$geometry" ] || return 1
    start=${geometry%% *}
    head=$(dd if="$1" bs=512 skip="$start" count=1 2>/dev/null | od -A n -t x1 -v | tr -d ' \n')
    [ "${head:0:12}" = "4c554b53babe" ]
}
