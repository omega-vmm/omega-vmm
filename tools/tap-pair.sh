#!/bin/bash
# Two tap interfaces for this user, pcie-tap0 and pcie-tap1, joined by the
# bridge pcie-br, where the host is 10.0.0.1/24.
set -euo pipefail

user=$(id -un)
ip link show pcie-br &>/dev/null || sudo ip link add pcie-br type bridge forward_delay 0
sudo ip addr replace 10.0.0.1/24 dev pcie-br
sudo ip link set pcie-br up
for tap in pcie-tap0 pcie-tap1; do
    ip link show "$tap" &>/dev/null || sudo ip tuntap add dev "$tap" mode tap user "$user"
    sudo ip link set "$tap" master pcie-br up
done
