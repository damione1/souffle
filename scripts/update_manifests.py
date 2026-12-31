#!/usr/bin/env python3
"""Write and check the files that tell an installed Soufflé what to install.

updates.json  Read by the versions after 0.24.0. It says which macOS the new
              version needs, and they keep theirs when this Mac is too old.
latest.json   Read by 0.14.0 to 0.24.0. They install what it names on any
              macOS, and the app is gone if it cannot open there. So it stays
              on the last version for macOS 13, with no end date: someone who
              opens an old copy in a year gets that version first, and that
              version reads updates.json.

The last version for macOS 13 is the one named by last-for-macos-13.json, a copy
of the latest.json it was published with. Its release must stay on GitHub.

Usage:
  update_manifests.py write <path to .app> <archive.tar.gz> <notes file>
  update_manifests.py check <path to .app> <dir with both files>

`write` puts both files next to the archive and its .sig.
"""

import base64
import json
import os
import plistlib
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

PLATFORM = "darwin-aarch64"
OLDEST_MACOS_OF_OLD_VERSIONS = "13.0"
# The tests give their own.
DOWNLOADS = os.environ.get(
    "SOUFFLE_DOWNLOADS", "https://github.com/damione1/souffle/releases/download"
)
FROZEN = Path(
    os.environ.get("SOUFFLE_FROZEN_LATEST", Path(__file__).parent / "last-for-macos-13.json")
)


class Refusal(Exception):
    pass


def numbers(version: str) -> list[int]:
    parts = [int(part) for part in version.split(".")]
    return parts + [0] * (3 - len(parts))


def version_and_minimum(app: Path) -> tuple[str, str]:
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    return info["CFBundleShortVersionString"], info["LSMinimumSystemVersion"]


def frozen_latest() -> str:
    if not FROZEN.is_file():
        raise Refusal(
            f"{FROZEN.name} is missing. Publish a last version for macOS "
            f"{OLDEST_MACOS_OF_OLD_VERSIONS}, then commit its latest.json under that name"
        )
    return FROZEN.read_text()


def write(app: Path, archive: Path, notes: Path) -> None:
    version, minimum = version_and_minimum(app)
    updates = {
        "version": version,
        "notes": notes.read_text(),
        "pub_date": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "minimum_system_version": minimum,
        "platforms": {
            PLATFORM: {
                "signature": base64.b64encode(Path(f"{archive}.sig").read_bytes()).decode(),
                "url": f"{DOWNLOADS}/v{version}/{archive.name}",
            }
        },
    }
    text = json.dumps(updates, indent=2, ensure_ascii=False)
    (archive.parent / "updates.json").write_text(f"{text}\n")
    (archive.parent / "latest.json").write_text(frozen_latest())


def published(url: str, method: str = "GET") -> bytes:
    try:
        with urllib.request.urlopen(urllib.request.Request(url, method=method), timeout=60) as answer:
            return answer.read()
    except (urllib.error.URLError, TimeoutError) as error:
        raise Refusal(f"{url} cannot be read ({error}): is that release published?") from error


def check(app: Path, directory: Path) -> None:
    version, minimum = version_and_minimum(app)
    updates = json.loads((directory / "updates.json").read_text())
    if updates["version"] != version:
        raise Refusal(f"updates.json names {updates['version']}, the app is {version}")
    if updates["minimum_system_version"] != minimum:
        raise Refusal(
            f"updates.json says macOS {updates['minimum_system_version']}, the app needs {minimum}"
        )
    url = updates["platforms"][PLATFORM]["url"]
    folder, _, archive = url.rpartition("/")
    if folder != f"{DOWNLOADS}/v{version}" or not (directory / archive).is_file():
        raise Refusal(f"updates.json points at {url}, which this release does not publish")

    text = (directory / "latest.json").read_text()
    if text != frozen_latest():
        raise Refusal(
            f"latest.json is not {FROZEN.name}: Soufflé 0.14.0 to 0.24.0 would install "
            f"{json.loads(text)['version']} on any macOS, and this one needs {minimum}"
        )
    latest = json.loads(text)
    last = latest["version"]
    if numbers(last) >= numbers(version):
        raise Refusal(f"latest.json names {last}, which is not older than {version}")
    # That release says itself which macOS it needs, and must still be there.
    release = json.loads(published(f"{DOWNLOADS}/v{last}/updates.json"))
    if (release["version"], release["platforms"]) != (last, latest["platforms"]):
        raise Refusal(f"latest.json is not what release {last} was published with")
    if numbers(release["minimum_system_version"]) > numbers(OLDEST_MACOS_OF_OLD_VERSIONS):
        raise Refusal(
            f"latest.json names {last}, which needs macOS {release['minimum_system_version']}: "
            f"Soufflé 0.14.0 to 0.24.0 would install it on macOS {OLDEST_MACOS_OF_OLD_VERSIONS} "
            "and could not open again"
        )
    published(latest["platforms"][PLATFORM]["url"], "HEAD")


def main(arguments: list[str]) -> int:
    command, *paths = arguments or [""]
    try:
        if command == "write" and len(paths) == 3:
            write(*map(Path, paths))
            return 0
        if command == "check" and len(paths) == 2:
            check(*map(Path, paths))
            return 0
    except Refusal as refusal:
        print(f"::error::{refusal}", file=sys.stderr)
        return 1
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
