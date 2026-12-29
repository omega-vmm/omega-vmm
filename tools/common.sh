# What the scripts share, to source after setting top, the checkout. They
# run on Linux, and on macOS as it comes, with zstd from Homebrew: bash 3.2,
# and BSD's ar, cpio and tar.

# The guest's architecture is the host's, for which it runs. To look into
# the other's images, not to boot them, a Mac may say GUEST_ARCH=x86_64.
ARCH=${GUEST_ARCH:-$(uname -m)}
[[ $ARCH != arm64 ]] || ARCH=aarch64
case $ARCH in
    x86_64|aarch64) ;;
    *) echo "$0: no guest for $ARCH (x86_64, aarch64)" >&2; exit 1 ;;
esac
source "$top/versions.env"
# Where tools/fetch.sh unpacks the guest's kernel and its modules.
kroot=$top/build/kernel/$KVER/root

require_x86_64() {
    [[ $ARCH == x86_64 ]] || { echo "$0: $1 is for x86-64 guests only, not $ARCH" >&2; exit 1; }
}

sha256() {
    sha256sum "$1" | cut -d' ' -f1
}

# The files of a .deb as a tar, on standard output. dpkg-deb does this, but
# not on macOS.
deb_tar() {
    local data
    data=$(ar t "$1" | grep '^data\.tar')
    case $data in
        data.tar) ar p "$1" "$data" ;;
        data.tar.zst) ar p "$1" "$data" | zstd -dc ;;
        *) echo "$0: $1: cannot unpack $data" >&2; return 1 ;;
    esac
}

# What cargo builds for the guest is static.
target=$ARCH-unknown-linux-musl
if [[ $(uname) == Darwin ]]; then
    # Its cc links no ELF; the toolchain's own linker does.
    export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
fi

# Builds the programs of the packages named for the guest, and prints their
# directory.
build_guest() {
    local p packages=()
    for p; do packages+=(-p "$p"); done
    cargo build --release --quiet "${packages[@]}" --target "$target" \
        --manifest-path "$top/Cargo.toml" >&2
    echo "$top/target/$target/release"
}

# The values of field $2 in the .modinfo of module file $1, a line each.
modinfo_field() {
    zstd -qdc "$1" | LC_ALL=C tr '\0' '\n' | LC_ALL=C sed -n "s/^$2=//p"
}

# Prints the files of the modules named, and of what they depend on, in load
# order, as modprobe --show-depends does from what depmod finds, which macOS
# has neither of. Nothing is printed for a module built into the kernel; one
# that is not there is an error, but for one named by a soft dependency.
modules() {
    local dir=$kroot/lib/modules/$KVER m
    module_seen=' '
    module_files=$(cd "$dir" && find kernel -name '*.ko.zst')
    for m; do
        module "$dir" "$m" || { echo "$0: no module $m" >&2; return 1; }
    done
}

module() {
    local dir=$1 name=${2//-/_} file soft dep rest
    [[ $module_seen != *" $name "* ]] || return 0
    # A module's name has _ where its file's may have -.
    file=$(grep -E "/${name//_/[-_]}\.ko\.zst\$" <<< "$module_files") || {
        grep -qE "/${name//_/[-_]}\.ko\$" "$dir/modules.builtin"
        return
    }
    module_seen+="$name "
    for dep in $(modinfo_field "$dir/$file" depends | tr ',' ' '); do
        module "$dir" "$dep" || return 1
    done
    # pre: A B post: C D, either part optional.
    soft=$(modinfo_field "$dir/$file" softdep | tr '\n' ' ')
    rest=
    for dep in $soft; do
        case $dep in
            pre:|post:) rest=$dep ;;
            *) [[ $rest != pre: ]] || module "$dir" "$dep" || true ;;
        esac
    done
    echo "$dir/$file"
    for dep in $soft; do
        case $dep in
            pre:|post:) rest=$dep ;;
            *) [[ $rest != post: ]] || module "$dir" "$dep" || true ;;
        esac
    done
}

# Unpacks modules, and what they depend on, into directory $1, numbered from
# $2 in load order, but for those it has.
install_modules() {
    local dir=$1 n=$2 files ko name
    shift 2
    files=$(modules "$@")
    for ko in $files; do
        name=$(basename "$ko" .ko.zst)
        compgen -G "$dir/*-$name.ko" >/dev/null && continue
        zstd -qdc "$ko" > "$dir/$(printf %02d "$n")-$name.ko"
        n=$((n + 1))
    done
}

# Directory $1 as an initramfs, $2.
initramfs() {
    mkdir -p "$(dirname "$2")"
    if [[ $(uname) == Darwin ]]; then
        # The guest's busybox does not run here.
        (cd "$1" && find . | cpio -o -H newc -R 0:0 --quiet) > "$2"
    else
        (cd "$1" && find . | "$top/build/bin/busybox" cpio -o -H newc 2>/dev/null) > "$2"
    fi
}
