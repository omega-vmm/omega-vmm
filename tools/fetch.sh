#!/bin/bash
set -euo pipefail

top=$(cd "$(dirname "$0")/.." && pwd)
source "$top/tools/common.sh"
cache=${XDG_CACHE_HOME:-$HOME/.cache}/omega-vmm
bin=$top/build/bin
kernel=$top/build/kernel/$KVER
mkdir -p "$cache" "$bin"

fetch() {
    local url=$1 sha=$2 name=${3:-$(basename "$1")}
    local out=$cache/$name
    if ! [[ -f $out && $(sha256 "$out") == "$sha" ]]; then
        echo "fetch $name" >&2
        curl -fsSL -o "$out.tmp" "$url"
        if [[ $(sha256 "$out.tmp") != "$sha" ]]; then
            echo "checksum mismatch for $name (got $(sha256 "$out.tmp"))" >&2
            rm -f "$out.tmp"
            exit 1
        fi
        mv "$out.tmp" "$out"
    fi
    echo "$out"
}

# Unless dir holds stamp's unpacking, the checksums of what it is unpacked
# from, empties it and runs the rest, a command that unpacks what into it.
unpack() {
    local what=$1 dir=$2 stamp=$3
    shift 3
    [[ $(cat "$dir/.unpacked" 2>/dev/null) != "$stamp" ]] || return 0
    echo "unpack $what" >&2
    rm -rf "$dir"
    mkdir -p "$dir"
    "$@"
    echo "$stamp" > "$dir/.unpacked"
}

fetch_vm() {
    local busybox kimage kmodules kheaders kheaders_common
    busybox=$(fetch "$BUSYBOX_URL" "$BUSYBOX_SHA256")
    if [[ $(cat "$bin/.busybox" 2>/dev/null) != "$BUSYBOX_SHA256" ]]; then
        deb_tar "$busybox" | tar -xOf - ./usr/bin/busybox > "$bin/busybox"
        chmod +x "$bin/busybox"
        echo "$BUSYBOX_SHA256" > "$bin/.busybox"
    fi

    # Plain assignments, so a failed fetch stops the script under set -e.
    kimage=$(fetch "$KIMAGE_URL" "$KIMAGE_SHA256")
    kmodules=$(fetch "$KMODULES_URL" "$KMODULES_SHA256")
    # What nvidia is built with. On macOS, whose file names ignore case, some
    # would be lost.
    if [[ $ARCH == x86_64 ]]; then
        kheaders=$(fetch "$KHEADERS_URL" "$KHEADERS_SHA256")
        kheaders_common=$(fetch "$KHEADERS_COMMON_URL" "$KHEADERS_COMMON_SHA256")
        unpack "kernel $KVER" "$kernel" \
            "$KIMAGE_SHA256 $KMODULES_SHA256 $KHEADERS_SHA256 $KHEADERS_COMMON_SHA256" \
            unpack_kernel "$kimage" "$kmodules" "$kheaders" "$kheaders_common"
        ln -sfn "root/usr/src/linux-headers-$KVER" "$kernel/build"
    else
        unpack "kernel $KVER" "$kernel" "$KIMAGE_SHA256 $KMODULES_SHA256" \
            unpack_kernel "$kimage" "$kmodules"
    fi
    ln -sfn "kernel/$KVER/vmlinuz" "$top/build/vmlinuz"
}

unpack_kernel() {
    local deb
    mkdir "$kernel/root"
    for deb; do
        deb_tar "$deb" | tar -xf - -C "$kernel/root"
    done
    cp "$kernel/root/boot/vmlinuz-$KVER" "$kernel/vmlinuz"
    chmod 644 "$kernel/vmlinuz"
}

# NVIDIA's driver, unpacked without running its installer, and glibc for
# nvidia-smi.
fetch_nvidia() {
    require_x86_64 "NVIDIA's driver"
    local run libc6 dir=$top/build/nvidia/dist
    run=$(fetch "$NVIDIA_URL" "$NVIDIA_SHA256")
    libc6=$(fetch "$LIBC6_URL" "$LIBC6_SHA256")
    unpack "NVIDIA $NVIDIA_VERSION" "$dir" "$NVIDIA_SHA256 $LIBC6_SHA256" \
        unpack_nvidia "$run" "$libc6" "$dir"
}

unpack_nvidia() {
    local run=$1 libc6=$2 dir=$3 skip
    skip=$(sed -n 's/^skip=\([0-9]*\)$/\1/p;4q' "$run")
    tail -n +"$skip" "$run" | zstd -dc | tar -xf - -C "$dir"
    mkdir "$dir/libc6"
    deb_tar "$libc6" | tar -xf - -C "$dir/libc6"
}

# Ubuntu's cloud image as a raw disk, which --disk takes, and the kernel
# and initrd it was built with.
fetch_ubuntu() {
    local image kernel initrd dir=$top/build/cloudimg
    image=$(fetch "$CLOUDIMG_URL" "$CLOUDIMG_SHA256")
    kernel=$(fetch "$CLOUDIMG_KERNEL_URL" "$CLOUDIMG_KERNEL_SHA256")
    initrd=$(fetch "$CLOUDIMG_INITRD_URL" "$CLOUDIMG_INITRD_SHA256")
    unpack "$(basename "$image")" "$dir" "$CLOUDIMG_SHA256" to_raw "$image" "$dir/disk.raw"
    ln -sfn "$kernel" "$dir/vmlinuz"
    ln -sfn "$initrd" "$dir/initrd"
}

# macOS has no qemu-img, but the Python of the command line tools, which
# cargo needs too.
to_raw() {
    if command -v qemu-img >/dev/null; then
        qemu-img convert -O raw "$1" "$2"
    else
        python3 "$top/tools/qcow2raw.py" "$1" "$2"
    fi
}

for group in "${@:-vm}"; do
    case $group in
        vm|nvidia|ubuntu) "fetch_$group" ;;
        *) echo "fetch: unknown group $group (vm, nvidia, ubuntu)" >&2; exit 1 ;;
    esac
done
