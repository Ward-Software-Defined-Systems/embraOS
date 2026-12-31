#!/bin/bash
# gpu.sh: what the build does for the GPU drivers that are kernel modules, as
# functions. post_build.sh sources it and calls them on the target directory;
# image-common.sh sources it for the checks of the modules. Run by itself, it
# calls one function:
#
#   gpu.sh <function> <arguments>
#
# The image builds its GPU drivers into the kernel but these
# (crates/embra-boot/src/gpu.rs says why): Intel's xe, whose display exists
# only in a module build; VMware's vmwgfx, which takes the firmware's
# framebuffer away before it knows that it can drive the device (embrad
# loads it under VMware's own hypervisor alone); amdgpu on
# aarch64, whose firmware would fill the boot's archive; and NVIDIA's open
# kernel modules (package/embra-nvidia), which are not in the kernel's tree.
# embrad loads the one a display controller asks for, from a list of their
# device patterns that is written here, before the display console looks for
# a card; each module then asks for its firmware, which is on the root
# filesystem.
#
# Every function reads the tree it is given and prints to standard output;
# none of them depends on the build host's own modinfo or kmod.

# The directories of a module tree that hold the GPU modules embrad loads:
# xe's, amdgpu's and vmwgfx's in the kernel's tree, NVIDIA's where its recipe
# installs them. A tree lacks the directory of a driver its kernel builds in
# (amdgpu on x86_64) or its image does not carry.
EMBRAOS_GPU_ROOTS="kernel/drivers/gpu/drm/xe/ kernel/drivers/gpu/drm/amd/amdgpu/ kernel/drivers/gpu/drm/vmwgfx/ extra/nvidia/"

# The modules embrad starts from, one for each driver: xe, amdgpu, vmwgfx,
# and nvidia, whose nvidia-drm, nvidia-modeset and nvidia-uvm embrad reaches
# through it (embra_boot::gpu::loads). nvidia-drm declares the same PCI
# patterns as nvidia: on the list it would be loaded a second time, without
# the options embrad gives it, and the load that came first would decide
# them. Guard the_gpu_modules_are_modules_by_a_fragment_or_a_recipe
# (embra-boot) holds each name to the kernel option or the recipe that makes
# it a module.
EMBRAOS_GPU_ENTRIES="xe amdgpu vmwgfx nvidia"

# embraos_gpu_modules <module tree>: the GPU modules under those directories,
# by the names modules.alias gives them (underscores), one a line.
embraos_gpu_modules() {
    local moddir="${1%/}" root
    for root in $EMBRAOS_GPU_ROOTS; do
        (cd "$moddir" && find "$root" -name '*.ko' 2>/dev/null || true)
    done | sed -e 's|.*/||' -e 's|\.ko$||' -e 's|-|_|g' | LC_ALL=C sort -u
}

# embraos_drop_other_modules <module tree>: removes the modules that are no
# wireless driver, no GPU module and nothing one of those depends on, with
# the directories that leaves empty, and says how many they were. For the
# architecture whose base configuration makes modules of drivers and
# protocols nothing here uses: the kernel loads such a module itself for
# whoever opens a socket of its family, without a privilege. The caller runs
# depmod after it.
embraos_drop_other_modules() {
    local moddir="${1%/}" mod count=0
    while read -r mod; do
        [ -n "$mod" ] || continue
        rm -f "$moddir/$mod"
        count=$((count + 1))
    done < <(embraos_modules_outside "$moddir" "$EMBRAOS_WIRELESS_ROOTS $EMBRAOS_GPU_ROOTS")
    find "$moddir/kernel" -mindepth 1 -type d -empty -delete
    echo "$count"
}

# embraos_gpu_alias <module tree> <file>: the PCI lines of modules.alias
# whose module is one embrad starts from (EMBRAOS_GPU_ENTRIES) and is in the
# tree. embrad matches a display controller's modalias against these
# patterns and loads nothing that is not named here.
embraos_gpu_alias() {
    local moddir="${1%/}" out="$2" names="" m
    for m in $(embraos_gpu_modules "$moddir"); do
        case " $EMBRAOS_GPU_ENTRIES " in *" $m "*) names="$names $m" ;; esac
    done
    mkdir -p "$(dirname "$out")"
    if [ -z "${names// /}" ] || [ ! -f "$moddir/modules.alias" ]; then
        : > "$out"
        return 0
    fi
    awk -v names="$names" '
        BEGIN { n = split(names, list, " "); for (i = 1; i <= n; i++) want[list[i]] = 1 }
        $1 == "alias" && NF == 3 && $2 ~ /^pci:/ && ($3 in want)
    ' "$moddir/modules.alias" > "$out"
}

# embraos_gpu_firmware_table <lib/firmware> <module tree>: a line a GPU
# module that declares firmware, `<module> <served>/<declared>`, and at its
# end the modules none of whose names is served. Returns 1 when a module is
# on that last list: its GPU would be found, its module loaded, and nothing
# would come up. A name is served as wireless.sh serves one
# (embraos_firmware_name_present). NVIDIA's names are held whole by
# assert_gpu_modules: the recipe installs the files of its version.
embraos_gpu_firmware_table() {
    local fw="${1%/}" moddir="${2%/}" ko names name served declared none="" root
    while read -r ko; do
        names="$(embraos_module_firmware "$moddir/$ko")"
        [ -n "$names" ] || continue
        served=0; declared=0
        while read -r name; do
            declared=$((declared + 1))
            embraos_firmware_name_present "$fw" "$name" && served=$((served + 1))
        done <<< "$names"
        name="${ko##*/}"; name="${name%.ko}"
        echo "$name $served/$declared"
        [ "$served" -gt 0 ] || none="$none $name"
    done < <(for root in $EMBRAOS_GPU_ROOTS; do (cd "$moddir" && find "$root" -name '*.ko' 2>/dev/null); done | LC_ALL=C sort)
    if [ -n "$none" ]; then
        echo "no firmware for:$none"
        return 1
    fi
    return 0
}

# The firmware names and their test are wireless.sh's.
# shellcheck source=buildroot/board/embraos/wireless.sh
. "$(dirname "${BASH_SOURCE[0]}")/wireless.sh"

# Run by itself: one function and its arguments.
if [ "${BASH_SOURCE[0]}" = "$0" ] && [ $# -ge 1 ]; then
    set -euo pipefail
    fn="$1"; shift
    case "$fn" in
        embraos_gpu_modules|embraos_gpu_alias|embraos_gpu_firmware_table|embraos_drop_other_modules) "$fn" "$@" ;;
        *) echo "gpu.sh: no function $fn" >&2; exit 2 ;;
    esac
fi
