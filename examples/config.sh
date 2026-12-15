#!/bin/sh
# The VM in vm.json, the form `omega-remote info` prints a running VM in.
cd "$(dirname "$0")/.."
PATH=$PWD/target/release:$PATH
trap 'kill $(jobs -p) 2>/dev/null' EXIT

omega-accel0 --pcie-link unix:/tmp/omega-accel0.sock 2>build/accel0.log &
omega-vmm --config examples/vm.json
