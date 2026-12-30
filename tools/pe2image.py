#!/usr/bin/env python3
"""The compressed Image of an arm64 kernel that Ubuntu ships as an EFI program,
on standard output: its section .linux is one that decompresses itself, as
Linux's drivers/firmware/efi/libstub/zboot-header.S lays it out."""

import struct
import sys

data = open(sys.argv[1], "rb").read()
(pe,) = struct.unpack_from("<I", data, 0x3C)
(sections,) = struct.unpack_from("<H", data, pe + 6)
(optional,) = struct.unpack_from("<H", data, pe + 20)
for i in range(sections):
    at = pe + 24 + optional + 40 * i
    name, size, _, _, offset = struct.unpack_from("<8s4I", data, at)
    if name.rstrip(b"\0") == b".linux":
        linux = data[offset : offset + size]
        magic, start, length = struct.unpack_from("<4x4s2I", linux)
        if magic != b"zimg" or linux[24:28] != b"zstd":
            sys.exit(f"{sys.argv[1]}: not compressed with zstd")
        sys.stdout.buffer.write(linux[start : start + length])
        break
else:
    sys.exit(f"{sys.argv[1]}: no section .linux")
