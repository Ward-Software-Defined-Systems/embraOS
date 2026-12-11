#!/bin/bash
# instances.sh: several VMs of one host, for the two launchers (run-qemu.sh,
# run-qemu-aarch64.sh). It is what a swarm of embraOS instances
# (embraOS-Epoch-Swarm, experimental) is tried on when one host is all there
# is. The launchers source it; run by itself it calls one function:
#
#   instances.sh <function> <arguments>
#
# EMBRA_INSTANCE=<0..9> makes a launch instance <n> of this host:
# - every port the launcher forwards moves up by 100 for each instance, and
#   the VNC display is :<n>, so ten VMs start beside each other;
# - the disk is the instance's own, embraos-instance-<n>.qcow2 beside the
#   image: an overlay of the built image, made when it is not there. Set,
#   even to 0, the VM never writes the built image. A disk named *.qcow2 is
#   the operator's own and is used as it is, and so is the installer's target.
# An overlay holds what its VM wrote and reads the rest from the image under
# it. Once that image was built again the two no longer fit, and the launch
# is refused with the command that removes the instance's disk: a file made
# beside the overlay and never written again (<disk>.made) tells an image
# that is newer than the overlay's making, whatever the VM wrote since.
#
# EMBRA_SWARM_NET=1|<group>:<port> gives the VM a second card on a segment
# every instance of this host shares: QEMU's multicast socket, bound to the
# host's loopback, so that nothing of the segment is on the host's own
# network. Without a model named the card is the machine's default, the same
# as the first: one driver probes both in the order of their slots, and the
# second card is the OS's second. No DHCP server is on the segment: the
# instances find each other and link over the cards' link-local addresses,
# and the launcher says the command that gives a card an IPv4 address as well.
#
# Written for bash 3.2 as well (macOS's /bin/bash runs the launchers): no
# associative array, no ${var,,}, no mapfile, and no `case` inside $(...).

# The group and port of EMBRA_SWARM_NET=1.
EMBRA_SWARM_NET_DEFAULT="230.0.33.46:13346"

# instance_check <value>: EMBRA_INSTANCE is one digit.
instance_check() {
    if ! [[ "$1" =~ ^[0-9]$ ]]; then
        echo "ERROR: EMBRA_INSTANCE must be one digit, 0 to 9, got '$1'" >&2
        return 2
    fi
    return 0
}

# instance_disk <n> <image>: the disk of instance <n>, printed. What it says
# besides goes to standard error: the caller takes its output for the path.
instance_disk() {
    local n="$1" image="$2" base disk
    case "$image" in
        *.qcow2)
            echo "$image"
            return 0
            ;;
    esac
    [ -f "$image" ] || { echo "ERROR: EMBRA_INSTANCE=$n: no image at $image" >&2; return 1; }
    command -v qemu-img >/dev/null 2>&1 \
        || { echo "ERROR: EMBRA_INSTANCE=$n needs qemu-img, which comes with QEMU, to make the instance's disk" >&2; return 1; }
    base="$(cd "$(dirname "$image")" && pwd)/$(basename "$image")"
    disk="$(dirname "$base")/embraos-instance-$n.qcow2"
    if [ ! -e "$disk" ]; then
        qemu-img create -q -f qcow2 -F raw -b "$base" "$disk" >&2 \
            || { echo "ERROR: EMBRA_INSTANCE=$n: qemu-img made no disk at $disk" >&2; return 1; }
        : > "$disk.made"
        echo "  Instance $n: its disk was made, $disk (an overlay of $base)" >&2
    elif [ ! -e "$disk.made" ] || [ "$base" -nt "$disk.made" ]; then
        echo "ERROR: the disk of instance $n is an overlay of an image that was built again since it was made:" >&2
        echo "         $disk" >&2
        echo "       What the instance wrote no longer fits the image under it. Remove the disk, and the" >&2
        echo "       instance starts anew, without its STATE and DATA:" >&2
        echo "         rm -f '$disk' '$disk.made'" >&2
        return 1
    fi
    echo "$disk"
}

# swarm_net_nic <n> <EMBRA_SWARM_NET>: the value of the second card's -nic.
swarm_net_nic() {
    local n="$1" net="$2"
    [ "$net" = 1 ] && net="$EMBRA_SWARM_NET_DEFAULT"
    if ! [[ "$net" =~ ^(22[4-9]|23[0-9])(\.[0-9]{1,3}){3}:[0-9]{1,5}$ ]]; then
        echo "ERROR: EMBRA_SWARM_NET must be 1 or <multicast group>:<port> (${EMBRA_SWARM_NET_DEFAULT} is what 1 means), got '$2'" >&2
        return 2
    fi
    echo "socket,mcast=$net,localaddr=127.0.0.1,mac=$(swarm_net_mac "$n")"
}

# swarm_net_mac <n>: the hardware address of instance <n>'s second card.
swarm_net_mac() {
    echo "52:54:00:53:57:0$1"
}

# swarm_net_address <n>: the address the launcher proposes for that card.
swarm_net_address() {
    echo "10.33.46.1$1/24"
}

# Run by itself: the function and its arguments.
if [ "${BASH_SOURCE[0]}" = "$0" ] && [ $# -ge 1 ]; then
    set -euo pipefail
    fn="$1"; shift
    case "$fn" in
        instance_check|instance_disk|swarm_net_nic|swarm_net_mac|swarm_net_address) "$fn" "$@" ;;
        *) echo "instances.sh: no function $fn" >&2; exit 2 ;;
    esac
fi
