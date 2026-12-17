#!/usr/bin/env python3
"""Build disposable GPT disks for the v12 kernel admission regression.

Only p2 contains a filesystem. Deliberately omit p3: a recognized v12 root
must still be reserved even without a models partition. The EFI boot disk
is supplied separately by the QEMU harness.
"""
import argparse
import pathlib
import struct
import uuid
import zlib

SECTOR = 512
ENTRY_SIZE = 128
NUM_ENTRIES = 128
TABLE_SECTORS = NUM_ENTRIES * ENTRY_SIZE // SECTOR
ROOT_START = 2048
LINUX = uuid.UUID("0fc63daf-8483-4772-8e79-3d69d8477de4").bytes_le
DISK_GUID = uuid.UUID("e092c001-0037-4400-8071-101000000001").bytes_le


def entry(table, index, first, last, guid, name):
    offset = index * ENTRY_SIZE
    struct.pack_into("<16s16sQQQ", table, offset, LINUX, guid.bytes_le,
                     first, last, 0)
    encoded = name.encode("utf-16le")
    table[offset + 56:offset + 56 + len(encoded)] = encoded


def header(table, current, alternate, entries_lba, first_usable, last_usable):
    sec = bytearray(SECTOR)
    struct.pack_into("<8sIIIIQQQQ16sQIII", sec, 0, b"EFI PART", 0x10000,
                     92, 0, 0, current, alternate, first_usable, last_usable,
                     DISK_GUID, entries_lba, NUM_ENTRIES, ENTRY_SIZE,
                     zlib.crc32(table))
    struct.pack_into("<I", sec, 16, zlib.crc32(sec[:92]))
    return sec


def make(root, output, variant):
    if not root.is_file() or output.exists():
        raise ValueError("use an existing regular root image and a new output file")
    size = root.stat().st_size
    if size < 8192 or size % 4096:
        raise ValueError("v12 root must contain whole 4 KiB blocks")
    first = ROOT_START
    last = first + size // SECTOR - 1
    total = last + 1 + 2048
    backup_lba = total - 1
    backup_entries = backup_lba - TABLE_SECTORS
    table = bytearray(NUM_ENTRIES * ENTRY_SIZE)
    entry(table, 1, first, last,
          uuid.UUID("e092c001-0037-4400-8071-101000000002"), "sosofs")
    if variant == "overlap":
        # The old live discovery reads only the first four sectors; this
        # malicious late entry is beyond that window, with both CRCs valid.
        entry(table, 40, first + 8, first + 15,
              uuid.UUID("e092c001-0037-4400-8071-101000000040"), "overlap")
    primary = header(table, 1, backup_lba, 2, 2 + TABLE_SECTORS, backup_entries - 1)
    backup = header(table, backup_lba, 1, backup_entries,
                    2 + TABLE_SECTORS, backup_entries - 1)
    if variant == "bad-backup":
        backup[16] ^= 1
    mbr = bytearray(SECTOR)
    mbr[446 + 4] = 0xee
    struct.pack_into("<II", mbr, 446 + 8, 1, min(total - 1, 0xffffffff))
    mbr[510:512] = b"\x55\xaa"
    with output.open("xb") as disk:
        disk.truncate(total * SECTOR)
        disk.seek(0)
        disk.write(mbr)
        disk.write(primary)
        disk.write(table)
        disk.seek(first * SECTOR)
        with root.open("rb") as source:
            while chunk := source.read(1024 * 1024):
                disk.write(chunk)
        disk.seek(backup_entries * SECTOR)
        disk.write(table)
        disk.write(backup)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=pathlib.Path)
    parser.add_argument("output", type=pathlib.Path)
    parser.add_argument("variant", choices=("valid", "bad-backup", "overlap"))
    args = parser.parse_args()
    make(args.root, args.output, args.variant)


if __name__ == "__main__":
    main()
