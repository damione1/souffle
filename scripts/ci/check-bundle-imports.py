#!/usr/bin/env python3
"""Find every import of an app bundle on the macOS that runs this script.

A program can start and still miss a function: some are only looked up when
they are called. Usage: check-bundle-imports.py <path to .app>
"""

import ctypes
import re
import subprocess
import sys
from pathlib import Path

IMPORT = re.compile(r"\(undefined[^)]*\) (?P<weak>weak )?external (?P<name>\S+)")
LIBRARY = re.compile(r"^\t(?P<path>.+) \(compatibility version [^)]*?(?P<weak>, weak)?\)$")
# The linker's own helper: dyld binds it, no library exports it.
NOT_EXPORTED = {"dyld_stub_binder"}


def output(*command: str) -> str:
    return subprocess.run(command, check=True, capture_output=True, text=True).stdout


def mach_o_files(app: Path) -> list[Path]:
    files = sorted(p for p in app.rglob("*") if p.is_file() and not p.is_symlink())
    return [p for p in files if "Mach-O" in output("/usr/bin/file", "-b", str(p))]


def missing_imports(binary: Path) -> tuple[int, list[str], list[str]]:
    for line in output("/usr/bin/otool", "-L", str(binary)).splitlines():
        library = LIBRARY.match(line)
        if not library or library["path"].startswith("@"):
            continue
        try:
            ctypes.CDLL(library["path"], mode=ctypes.RTLD_GLOBAL)
        except OSError:
            if not library["weak"]:
                raise
    process = ctypes.CDLL(None)
    count, required, optional = 0, [], []
    for line in output("/usr/bin/nm", "-m", "-u", str(binary)).splitlines():
        symbol = IMPORT.search(line)
        if not symbol or symbol["name"] in NOT_EXPORTED:
            continue
        count += 1
        try:
            process[symbol["name"].removeprefix("_")]
        except AttributeError:
            (optional if symbol["weak"] else required).append(symbol["name"])
    return count, required, optional


def main() -> int:
    app = Path(sys.argv[1])
    binaries = mach_o_files(app)
    if not binaries:
        print(f"error: no program in {app}", file=sys.stderr)
        return 1
    failed = False
    for binary in binaries:
        name = binary.relative_to(app)
        if binary.suffix == ".dylib":
            ctypes.CDLL(str(binary))
        count, required, optional = missing_imports(binary)
        print(f"{name}: {count} imports, {len(required)} missing, {len(optional)} optional and absent")
        for symbol in optional:
            print(f"  optional: {symbol}")
        for symbol in required:
            print(f"  MISSING: {symbol}")
        failed = failed or not count or bool(required)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
