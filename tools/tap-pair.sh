#!/bin/bash
# Tap interfaces for this user, joined by the bridge omega-br, where the host
# is 198.18.0.1/24 (as crates/e2e-protocol says why): omega-tap0 and omega-tap1, and the multi-queue omega-mq0.
set -euo pipefail

user=$(id -un)
ip link show omega-br &>/dev/null || sudo ip link add omega-br type bridge forward_delay 0
sudo ip addr replace 198.18.0.1/24 dev omega-br
sudo ip link set omega-br up
add() {
    ip link show "$1" &>/dev/null || sudo ip tuntap add dev "$1" mode tap user "$user" "${@:2}"
    sudo ip link set "$1" master omega-br up
}
add omega-tap0
add omega-tap1
add omega-mq0 multi_queue
