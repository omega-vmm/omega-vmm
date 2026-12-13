#!/bin/bash
# Tap interfaces for this user, joined by the bridge pcie-br, where the host
# is 10.0.0.1/24: pcie-tap0 and pcie-tap1, and the multi-queue pcie-mq0.
set -euo pipefail

user=$(id -un)
ip link show pcie-br &>/dev/null || sudo ip link add pcie-br type bridge forward_delay 0
sudo ip addr replace 10.0.0.1/24 dev pcie-br
sudo ip link set pcie-br up
add() {
    ip link show "$1" &>/dev/null || sudo ip tuntap add dev "$1" mode tap user "$user" "${@:2}"
    sudo ip link set "$1" master pcie-br up
}
add pcie-tap0
add pcie-tap1
add pcie-mq0 multi_queue
