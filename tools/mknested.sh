#!/bin/bash
# What a guest needs to run a guest of its own, as an image to load after
# build/guest.cpio: KVM's modules, omega-vmm, and in /nested the kernel and
# build/guest.cpio itself. For arm64 also what
# e2e/guest/nested-suite needs.
set -euo pipefail

out=${1:?usage: $0 <out.cpio>}
top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/tools/common.sh"
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

# The programs of the workspace's unit tests, into directory $1, each named
# for its crate.
unit_tests() {
    local log line name exe
    log=$(CARGO_PROFILE_DEV_DEBUG=0 cargo test --workspace --no-run --target "$target" \
        --manifest-path "$top/Cargo.toml" 2>&1) || { echo "$log" >&2; return 1; }
    mkdir -p "$1"
    # "  Executable unittests src/lib.rs (target/.../deps/event-0123456789abcdef)"
    while read -r line; do
        exe=${line##*(}
        exe=${exe%)}
        [[ $exe == /* ]] || exe=$top/$exe
        name=$(basename "$exe")
        cp "$exe" "$1/${name%-*}$([[ $line != *main.rs* ]] || echo -bin)"
    done < <(grep Executable <<< "$log")
    [[ -n $(ls "$1") ]] || { echo "$0: cargo named no tests" >&2; return 1; }
}

mkdir -p "$root"/{bin,lib/modules,nested}
cp "$top/build/vmlinuz" "$top/build/guest.cpio" "$root/nested/"
if [[ $ARCH == x86_64 ]]; then
    bin=$(build_guest omega-vmm)
    # Numbered in load order, after the guest image's. The CPU refuses the
    # other vendor's.
    install_modules "$root/lib/modules" 90 kvm_amd kvm_intel
else
    # KVM is built into an arm64 kernel.
    bin=$(build_guest omega-vmm vmm-api e2e-runner)
    cp "$bin"/{omega-remote,e2e} "$top/e2e/guest/nested-suite" "$root/bin/"
    unit_tests "$root/nested/tests"
fi
cp "$bin/omega-vmm" "$root/bin/"
initramfs "$root" "$out"
