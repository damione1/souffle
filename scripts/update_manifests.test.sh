#!/usr/bin/env bash
# The files that installed copies read, and the checks that stop a release from
# offering an app that the oldest of them could not open.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT
out="$tmpdir/updater"
app="$tmpdir/Soufflé.app"
mkdir -p "$app/Contents/MacOS" "$out"
export SOUFFLE_DOWNLOADS="file://$tmpdir/download"
export SOUFFLE_FROZEN_LATEST="$tmpdir/last-for-macos-13.json"

app_needs() {
  cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleShortVersionString</key><string>${2:-0.26.0}</string>
<key>LSMinimumSystemVersion</key><string>$1</string>
</dict></plist>
PLIST
}

manifest() {
  python3 - "$@" <<'PY'
import json, sys
version, signature, downloads, minimum = sys.argv[1:]
manifest = {"version": version, "notes": "", "pub_date": "2027-01-01T00:00:00Z", "platforms": {
    "darwin-aarch64": {"signature": signature, "url": f"{downloads}/v{version}/Souffle.app.tar.gz"}}}
if minimum:
    manifest["minimum_system_version"] = minimum
print(json.dumps(manifest))
PY
}

# Release 0.25.0 is out, for the macOS given.
publish_last() {
  local release="$tmpdir/download/v0.25.0"
  rm -rf "$release"
  mkdir -p "$release"
  echo archive > "$release/Souffle.app.tar.gz"
  manifest 0.25.0 c2lnbmF0dXJl "$SOUFFLE_DOWNLOADS" "$1" > "$release/updates.json"
  manifest 0.25.0 c2lnbmF0dXJl "$SOUFFLE_DOWNLOADS" "" > "$SOUFFLE_FROZEN_LATEST"
}

written() {
  publish_last 13.0
  app_needs 15.0
  echo archive > "$out/Souffle.app.tar.gz"
  echo signature > "$out/Souffle.app.tar.gz.sig"
  printf 'Soufflé 0.26.0\n\n## "What" changes\n' > "$tmpdir/notes"
  ./scripts/update_manifests.py write "$app" "$out/Souffle.app.tar.gz" "$tmpdir/notes"
}

fail() { echo "fail: $1" >&2; exit 1; }

expect_refused() {
  local status=0
  "${@:2}" 2> "$tmpdir/refusal" > /dev/null || status=$?
  if [[ "$status" -ne 1 ]] || ! grep -qF -- "$1" "$tmpdir/refusal"; then
    cat "$tmpdir/refusal" >&2
    fail "expected a refusal with: $1"
  fi
}

check=(./scripts/update_manifests.py check "$app" "$out")

value() { python3 -c 'import json,sys; print(eval("m" + sys.argv[2], {"m": json.load(open(sys.argv[1]))}))' "$out/$1" "$2"; }

written
"${check[@]}" || fail "old copies go through 0.25.0, the others are told about 0.26.0"
[[ "$(value updates.json '["version"]')" == 0.26.0 ]]
[[ "$(value updates.json '["minimum_system_version"]')" == 15.0 ]]
[[ "$(value updates.json '["notes"]')" == *'## "What" changes'* ]]
[[ "$(value updates.json '["platforms"]["darwin-aarch64"]["signature"]' | base64 --decode)" == signature ]]
[[ "$(value updates.json '["platforms"]["darwin-aarch64"]["url"]')" == "$SOUFFLE_DOWNLOADS/v0.26.0/Souffle.app.tar.gz" ]]
cmp "$SOUFFLE_FROZEN_LATEST" "$out/latest.json"

written
cp "$out/updates.json" "$out/latest.json"
expect_refused 'would install 0.26.0 on any macOS, and this one needs 15.0' "${check[@]}"

written
rm "$SOUFFLE_FROZEN_LATEST"
expect_refused 'Publish a last version for macOS 13.0' "${check[@]}"
expect_refused 'Publish a last version for macOS 13.0' \
  ./scripts/update_manifests.py write "$app" "$out/Souffle.app.tar.gz" "$tmpdir/notes"

written
rm -r "$tmpdir/download/v0.25.0"
expect_refused 'is that release published?' "${check[@]}"

written
rm "$tmpdir/download/v0.25.0/Souffle.app.tar.gz"
expect_refused 'Souffle.app.tar.gz cannot be read' "${check[@]}"

written
publish_last 15.0
expect_refused 'latest.json names 0.25.0, which needs macOS 15.0: Soufflé 0.14.0 to 0.24.0' "${check[@]}"

written
sed -i.bak 's/c2ln/b3Ro/' "$tmpdir/download/v0.25.0/updates.json"
expect_refused 'not what release 0.25.0 was published with' "${check[@]}"

written
app_needs 15.0 0.25.0
sed -i.bak 's/0\.26\.0/0.25.0/' "$out/updates.json"
expect_refused 'names 0.25.0, which is not older than 0.25.0' "${check[@]}"

written
app_needs 14.0
expect_refused 'updates.json says macOS 15.0, the app needs 14.0' "${check[@]}"

written
rm "$out/Souffle.app.tar.gz"
expect_refused 'which this release does not publish' "${check[@]}"

# The header of a program that was built for a macOS version.
program() {
  python3 - "$@" <<'PY'
import struct, sys
path, major, minor = sys.argv[1], *map(int, sys.argv[2].split("."))
command = struct.pack("<IIIIII", 0x32, 24, 1, major << 16 | minor << 8, 0, 0)
open(path, "wb").write(struct.pack("<IIIIIIII", 0xFEEDFACF, 0, 0, 2, 1, len(command), 0, 0) + command)
PY
}

bundle=(./scripts/check_bundle_minimum.py "$app")
app_needs 15.0
expect_refused 'no program in' "${bundle[@]}"
program "$app/Contents/MacOS/souffle" 15.0
program "$app/Contents/MacOS/libonnxruntime.dylib" 14.0
"${bundle[@]}" > /dev/null || fail "every program opens on macOS 15"
app_needs 13.0
expect_refused 'libonnxruntime.dylib needs macOS 14.0.0, newer than 13.0' "${bundle[@]}"

minimum="$(sed -n 's/^MACOSX_DEPLOYMENT_TARGET = "\(.*\)"$/\1/p' .cargo/config.toml)"
grep -qF "Requires macOS ${minimum%.0} or newer" .github/workflows/release.yml ||
  fail "the release text does not say macOS ${minimum%.0}"

echo 'ok: old copies go through the last version for macOS 13, and programs open where the app says'
