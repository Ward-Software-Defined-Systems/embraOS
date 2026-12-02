#!/bin/bash
# vfio.sh: the PCI devices of this host that run-qemu.sh hands to the VM
# through VFIO (EMBRA_PCI_HOST): a GPU and its sound function, to run the OS
# on the GPU in a VM. run-qemu.sh sources it; run by itself it calls the one
# function:
#
#   vfio.sh vfio_qemu_args <sys> <dev> <memory MiB> <locked-memory limit KiB|unlimited> <address>[,<address>...]
#
# The host's side is root's and nothing here does it. Each step it needs is
# checked, and the first one missing stops the launcher with the commands
# that make it:
# - the address is a PCI device of this host, in an IOMMU group (the IOMMU
#   is on: intel_iommu=on, or AMD's by default);
# - the device, and every other device of its group but a PCIe bridge
#   (pcieport), is bound to vfio-pci: a group is handed over whole;
# - /dev/vfio/<group> is readable and writable by this user;
# - this user may lock the VM's memory, which VFIO pins whole (ulimit -l).
# What it prints, an argument a line: a PCIe root port a slot of the host,
# the slot's functions on it at their own numbers, function 0 with
# multifunction=on when the slot hands over more than one.
#
# Written for bash 3.2 as well (macOS's /bin/bash runs run-qemu.sh): no
# associative array, no ${var,,}, no mapfile.

# vfio_say <line>...: the lines on standard error. It never fails, so a
# caller under `set -e` says every line before its own `return 1`.
vfio_say() {
    local line
    for line in "$@"; do echo "$line" >&2; done
    return 0
}

# vfio_driver <sys> <address>: the driver a device is bound to, or nothing.
vfio_driver() {
    local link
    link="$(readlink "$1/bus/pci/devices/$2/driver" 2>/dev/null || true)"
    [ -n "$link" ] && basename "$link"
    return 0
}

vfio_qemu_args() {
    local sys="${1%/}" dev="${2%/}" mem_mib="$3" locked="$4" list="$5"
    local addr full group member driver members slots slot fn n i who pairs
    who="$(id -un)"
    [ -n "$list" ] || { vfio_say "ERROR: EMBRA_PCI_HOST names no device"; return 1; }
    # The devices, by their full address, and the host's slots they are in.
    pairs=""
    slots=""
    for addr in $(echo "$list" | tr ',' ' '); do
        case "$addr" in
            [0-9a-fA-F][0-9a-fA-F]:[0-9a-fA-F][0-9a-fA-F].[0-7]) full="0000:$addr" ;;
            [0-9a-fA-F][0-9a-fA-F][0-9a-fA-F][0-9a-fA-F]:[0-9a-fA-F][0-9a-fA-F]:[0-9a-fA-F][0-9a-fA-F].[0-7]) full="$addr" ;;
            *) vfio_say "ERROR: EMBRA_PCI_HOST takes PCI addresses as lspci -D shows them (0000:08:00.0, or 08:00.0), a comma between two; got '$addr'"; return 1 ;;
        esac
        full="$(echo "$full" | tr 'A-F' 'a-f')"
        [ -d "$sys/bus/pci/devices/$full" ] || { vfio_say "ERROR: no PCI device $full on this host (lspci -D lists them)"; return 1; }
        group="$(readlink "$sys/bus/pci/devices/$full/iommu_group" 2>/dev/null || true)"
        [ -n "$group" ] || {
            vfio_say "ERROR: $full is in no IOMMU group: the IOMMU is off on this host." \
                "       Intel: add intel_iommu=on iommu=pt to the host kernel's line; AMD: check that the firmware has the IOMMU (AMD-Vi) on." \
                "       Then reboot the host."
            return 1
        }
        group="$(basename "$group")"
        # Every device of the group but a bridge is bound to vfio-pci.
        members=""
        for member in "$sys/kernel/iommu_groups/$group/devices/"*; do
            [ -e "$member" ] || continue
            member="$(basename "$member")"
            driver="$(vfio_driver "$sys" "$member")"
            case "$driver" in
                vfio-pci|pcieport) ;;
                *) members="$members $member" ;;
            esac
        done
        if [ -n "$members" ]; then
            vfio_say "ERROR: IOMMU group $group (of $full) is handed over whole, and these of its devices are not bound to vfio-pci:$members" \
                "       As root, with nothing of this host using them (stop what does first, as a model server on the GPU):" \
                "         sudo modprobe vfio-pci"
            for member in $members; do
                driver="$(vfio_driver "$sys" "$member")"
                echo "         echo vfio-pci | sudo tee /sys/bus/pci/devices/$member/driver_override" >&2
                [ -z "$driver" ] || echo "         echo $member | sudo tee /sys/bus/pci/devices/$member/driver/unbind    # from $driver" >&2
                echo "         echo $member | sudo tee /sys/bus/pci/drivers_probe" >&2
            done
            echo "       And back afterwards: echo | sudo tee each driver_override, then each address to drivers_probe again." >&2
            return 1
        fi
        if ! [ -r "$dev/vfio/$group" ] || ! [ -w "$dev/vfio/$group" ]; then
            vfio_say "ERROR: $dev/vfio/$group, the VFIO node of IOMMU group $group, is not readable and writable for $who." \
                "       A udev rule hands it to this user, now and at each binding:" \
                "         echo 'SUBSYSTEM==\"vfio\", KERNEL==\"$group\", OWNER=\"$who\"' | sudo tee /etc/udev/rules.d/70-embraos-vfio.rules" \
                "         sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=vfio"
            return 1
        fi
        pairs="$pairs $full"
        slot="${full%.*}"
        case " $slots " in *" $slot "*) ;; *) slots="$slots $slot" ;; esac
    done
    # VFIO pins the VM's memory whole.
    if [ "$locked" != "unlimited" ] && { ! [ "$locked" -eq "$locked" ] 2>/dev/null || [ "$locked" -lt $((mem_mib * 1024)) ]; }; then
        vfio_say "ERROR: $who may lock ${locked} KiB of memory, and the VM's ${mem_mib} MiB are pinned whole by VFIO (ulimit -l)." \
            "       As root, for this user's next login:" \
            "         printf '%s\\n' '$who soft memlock unlimited' '$who hard memlock unlimited' | sudo tee /etc/security/limits.d/70-embraos-vfio.conf" \
            "       Or for this shell alone: sudo prlimit --memlock=unlimited --pid \$\$"
        return 1
    fi
    # A root port a slot; the slot's functions on it at their own numbers.
    i=0
    for slot in $slots; do
        i=$((i + 1))
        echo "-device"
        echo "pcie-root-port,id=embra-pci$i,chassis=$i,slot=$i"
        n=0
        for full in $pairs; do
            [ "${full%.*}" = "$slot" ] && n=$((n + 1))
        done
        for full in $pairs; do
            [ "${full%.*}" = "$slot" ] || continue
            fn="${full##*.}"
            echo "-device"
            if [ "$fn" = 0 ] && [ "$n" -gt 1 ]; then
                echo "vfio-pci,host=$full,bus=embra-pci$i,addr=00.$fn,multifunction=on"
            else
                echo "vfio-pci,host=$full,bus=embra-pci$i,addr=00.$fn"
            fi
        done
    done
    return 0
}

# Run by itself: the function and its arguments.
if [ "${BASH_SOURCE[0]}" = "$0" ] && [ $# -ge 1 ]; then
    set -euo pipefail
    fn="$1"; shift
    case "$fn" in
        vfio_qemu_args) "$fn" "$@" ;;
        *) echo "vfio.sh: no function $fn" >&2; exit 2 ;;
    esac
fi
