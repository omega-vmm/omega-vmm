#!/bin/bash
# What a guest needs to run a guest of its own, as an image to load after
# build/guest.cpio: KVM's modules, omega-vmm, and in /nested the kernel and
# build/guest.cpio itself. For arm64 also what
# crates/e2e-guest/nested-suite needs.
set -euo pipefail

out=${1:?usage: $0 <out.cpio>}
top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/tools/common.sh"
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

# The programs of the tests that cargo's further arguments choose, into
# directory $1, each named for its crate, or its file in tests/.
tests() {
    local dir=$1 log line name exe
    shift
    log=$(CARGO_PROFILE_DEV_DEBUG=0 cargo test "$@" --no-run --target "$target" \
        --manifest-path "$top/Cargo.toml" 2>&1) || { echo "$log" >&2; return 1; }
    mkdir -p "$dir"
    # "  Executable unittests src/lib.rs (target/.../deps/event-0123456789abcdef)"
    while read -r line; do
        exe=${line##*(}
        exe=${exe%)}
        [[ $exe == /* ]] || exe=$top/$exe
        name=$(basename "$exe")
        cp "$exe" "$dir/${name%-*}$([[ $line != *main.rs* ]] || echo -bin)"
    done < <(grep Executable <<< "$log")
    [[ -n $(ls "$dir") ]] || { echo "$0: cargo named no tests" >&2; return 1; }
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
    bin=$(build_guest omega-vmm omega-remote)
    cp "$bin/omega-remote" "$top/crates/e2e-guest/nested-suite" "$root/bin/"
    tests "$root/nested/tests" --workspace
    tests "$root/nested/vm" -p e2e-harness --test vm
fi
cp "$bin/omega-vmm" "$root/bin/"
initramfs "$root" "$out"
