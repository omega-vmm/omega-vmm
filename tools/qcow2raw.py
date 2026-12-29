#!/usr/bin/env python3
"""qcow2raw.py IN.qcow2 OUT.raw: `qemu-img convert -O raw`, where there is
no qemu-img. For images as Ubuntu publishes them: no backing file, no
encryption, clusters plain or compressed by zlib. Holes stay holes."""

import struct
import sys
import zlib

COMPRESSED = 1 << 62
OFFSET = (1 << 56) - (1 << 9)
ALL_ZERO = 1
# The incompatible feature that says only that refcounts may be stale.
DIRTY = 1


def convert(image, raw):
    header = image.read(104)
    (magic, version, backing, _, cluster_bits, size, crypt, l1_size, l1_at) = struct.unpack_from(
        ">4sIQIIQIIQ", header
    )
    if magic != b"QFI\xfb" or version not in (2, 3):
        sys.exit("not a qcow2 image")
    features = struct.unpack_from(">Q", header, 72)[0] if version == 3 else 0
    if backing or crypt or features & ~DIRTY:
        sys.exit("a qcow2 image with a backing file, encryption or features not known here")

    cluster = 1 << cluster_bits
    entries = cluster // 8

    def table(at, n):
        image.seek(at)
        return struct.unpack(f">{n}Q", image.read(8 * n))

    raw.truncate(size)
    for i, l1 in enumerate(table(l1_at, l1_size)):
        if not l1 & OFFSET:
            continue
        for j, entry in enumerate(table(l1 & OFFSET, entries)):
            at = (i * entries + j) * cluster
            if entry & COMPRESSED:
                # The offset, then how many further 512-byte sectors.
                bits = 62 - (cluster_bits - 8)
                start = entry & ((1 << bits) - 1)
                sectors = ((entry & (COMPRESSED - 1)) >> bits) + 1
                image.seek(start)
                data = image.read(sectors * 512 - start % 512)
                data = zlib.decompressobj(-15).decompress(data, cluster)
            elif entry & OFFSET and not (version == 3 and entry & ALL_ZERO):
                image.seek(entry & OFFSET)
                data = image.read(cluster)
            else:
                continue
            want = min(cluster, size - at)
            # The file may end within its last cluster.
            data = data[:want].ljust(want, b"\0")
            if data.count(0) != want:
                raw.seek(at)
                raw.write(data)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(f"usage: {sys.argv[0]} IN.qcow2 OUT.raw")
    with open(sys.argv[1], "rb") as image, open(sys.argv[2], "wb") as raw:
        convert(image, raw)
