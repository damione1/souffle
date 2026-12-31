#!/usr/bin/env python3
"""Write and check the files that tell an installed Soufflé what to install.

updates.json  Read by the versions after 0.24.0. It says which macOS the new
              version needs, and they keep theirs when this Mac is too old.
latest.json   Read by 0.14.0 to 0.24.0. They install what it names on any
              macOS, and the app is gone if it cannot open there. It must never
              name a version that needs more than macOS 13.

Usage:
  update_manifests.py write <path to .app> <archive.tar.gz> <notes file>
  update_manifests.py check <path to .app> <dir with both files>

`write` puts both files next to the archive and its .sig.
"""

import base64
import json
import plistlib
import sys
from datetime import datetime, timezone
from pathlib import Path

PLATFORM = "darwin-aarch64"
DOWNLOADS = "https://github.com/damione1/souffle/releases/download"
OLDEST_MACOS_OF_OLD_VERSIONS = "13.0"


def numbers(version: str) -> list[int]:
    parts = [int(part) for part in version.split(".")]
    return parts + [0] * (3 - len(parts))


def version_and_minimum(app: Path) -> tuple[str, str]:
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    return info["CFBundleShortVersionString"], info["LSMinimumSystemVersion"]


def write(app: Path, archive: Path, notes: Path) -> None:
    version, minimum = version_and_minimum(app)
    manifest = {
        "version": version,
        "notes": notes.read_text(),
        "pub_date": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": {
            PLATFORM: {
                "signature": base64.b64encode(Path(f"{archive}.sig").read_bytes()).decode(),
                "url": f"{DOWNLOADS}/v{version}/{archive.name}",
            }
        },
    }
    for name, content in {
        "latest.json": manifest,
        "updates.json": manifest | {"minimum_system_version": minimum},
    }.items():
        text = json.dumps(content, indent=2, ensure_ascii=False)
        (archive.parent / name).write_text(f"{text}\n")


def problems(app: Path, directory: Path) -> list[str]:
    version, minimum = version_and_minimum(app)
    found = []
    updates, latest = (
        json.loads((directory / name).read_text()) for name in ("updates.json", "latest.json")
    )
    for name, manifest in {"updates.json": updates, "latest.json": latest}.items():
        if manifest["version"] != version:
            found.append(f"{name} names {manifest['version']}, the app is {version}")
        url = manifest["platforms"][PLATFORM]["url"]
        folder, _, archive = url.rpartition("/")
        if folder != f"{DOWNLOADS}/v{version}" or not (directory / archive).is_file():
            found.append(f"{name} points at {url}, which this release does not publish")
    if updates["minimum_system_version"] != minimum:
        found.append(
            f"updates.json says macOS {updates['minimum_system_version']}, the app needs {minimum}"
        )
    if numbers(minimum) > numbers(OLDEST_MACOS_OF_OLD_VERSIONS):
        found.append(
            f"latest.json names {latest['version']}, which needs macOS {minimum}: Soufflé 0.14.0 to "
            f"0.24.0 would install it on macOS {OLDEST_MACOS_OF_OLD_VERSIONS} and could not open again"
        )
    return found


def main(arguments: list[str]) -> int:
    command, *paths = arguments or [""]
    if command == "write" and len(paths) == 3:
        write(*map(Path, paths))
        return 0
    if command == "check" and len(paths) == 2:
        found = problems(*map(Path, paths))
        for problem in found:
            print(f"::error::{problem}", file=sys.stderr)
        return 1 if found else 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
