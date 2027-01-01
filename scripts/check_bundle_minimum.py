#!/usr/bin/env python3
"""Fail when a program of an app bundle needs a newer macOS than the app says.

macOS opens the app on the version its Info.plist names, and a library built for
a newer one can then be refused. Usage: check_bundle_minimum.py <path to .app>
"""

import plistlib
import struct
import sys
from pathlib import Path
from typing import Optional

MACH_O_64 = 0xFEEDFACF
LC_VERSION_MIN_MACOSX = 0x24
LC_BUILD_VERSION = 0x32
HEADER_SIZE = 32


def numbers(version: str) -> tuple[int, ...]:
    parts = tuple(int(part) for part in version.split("."))
    return parts + (0,) * (3 - len(parts))


def minimum_of(program: Path) -> Optional[tuple[int, ...]]:
    """None when the file is not a program."""
    data = program.read_bytes()
    if len(data) < HEADER_SIZE or struct.unpack_from("<I", data)[0] != MACH_O_64:
        return None
    offset = HEADER_SIZE
    for _ in range(struct.unpack_from("<I", data, 16)[0]):
        command, size = struct.unpack_from("<II", data, offset)
        if command in (LC_BUILD_VERSION, LC_VERSION_MIN_MACOSX):
            version = struct.unpack_from("<I", data, offset + (12 if command == LC_BUILD_VERSION else 8))[0]
            return version >> 16, version >> 8 & 0xFF, version & 0xFF
        offset += size
    raise ValueError(f"{program} does not say which macOS it needs")


def main() -> int:
    app = Path(sys.argv[1])
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    claimed = info["LSMinimumSystemVersion"]
    programs = failures = 0
    for path in sorted(p for p in app.rglob("*") if p.is_file() and not p.is_symlink()):
        minimum = minimum_of(path)
        if minimum is None:
            continue
        programs += 1
        needs = ".".join(map(str, minimum))
        print(f"{path.relative_to(app)} needs macOS {needs}, the app says {claimed}")
        if minimum > numbers(claimed):
            print(f"::error::{path.name} needs macOS {needs}, newer than {claimed}", file=sys.stderr)
            failures += 1
    if not programs:
        print(f"::error::no program in {app}", file=sys.stderr)
        return 1
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
