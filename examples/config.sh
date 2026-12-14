#!/bin/sh
# The VM in vm.json, the form `omega-remote info` prints a running VM in.
cd "$(dirname "$0")/.."
PATH=$PWD/target/release:$PATH
trap 'kill $(jobs -p) 2>/dev/null' EXIT

vfio-user-accel0 --socket /tmp/omega-accel0.sock 2>build/accel0.log &
omega-vmm --config examples/vm.json
