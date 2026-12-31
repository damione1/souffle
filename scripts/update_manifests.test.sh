#!/usr/bin/env bash
# The files that installed copies read, and the check that stops a release from
# offering an app that the oldest of them could not open.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT
out="$tmpdir/updater"
app="$tmpdir/Soufflé.app"
mkdir -p "$app/Contents" "$out"

app_needs() {
  cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleShortVersionString</key><string>0.25.0</string>
<key>LSMinimumSystemVersion</key><string>$1</string>
</dict></plist>
PLIST
}

written() {
  app_needs "$1"
  echo archive > "$out/Souffle.app.tar.gz"
  echo signature > "$out/Souffle.app.tar.gz.sig"
  printf 'Soufflé 0.25.0\n\n## "What" changes\n' > "$tmpdir/notes"
  ./scripts/update_manifests.py write "$app" "$out/Souffle.app.tar.gz" "$tmpdir/notes"
}

expect_ok() {
  ./scripts/update_manifests.py check "$app" "$out" || { echo "fail: $1" >&2; exit 1; }
}

expect_refused() {
  local status=0
  ./scripts/update_manifests.py check "$app" "$out" 2> "$tmpdir/refusal" || status=$?
  if [[ "$status" -ne 1 ]] || ! grep -qF -- "$1" "$tmpdir/refusal"; then
    cat "$tmpdir/refusal" >&2
    echo "fail: expected a refusal with: $1" >&2
    exit 1
  fi
}

value() { python3 -c 'import json,sys; print(eval("m" + sys.argv[2], {"m": json.load(open(sys.argv[1]))}))' "$out/$1" "$2"; }

written 13.0
expect_ok "a version for macOS 13 is offered to every installed copy"
[[ "$(value updates.json '["minimum_system_version"]')" == 13.0 ]]
[[ "$(value latest.json '["version"]')" == 0.25.0 ]]
[[ "$(value updates.json '["notes"]')" == *'## "What" changes'* ]]
[[ "$(value latest.json '["platforms"]["darwin-aarch64"]["signature"]' | base64 --decode)" == signature ]]
[[ "$(value latest.json '["platforms"]["darwin-aarch64"]["url"]')" == \
  https://github.com/damione1/souffle/releases/download/v0.25.0/Souffle.app.tar.gz ]]

for minimum in 13.1 14.0 15.0; do
  written "$minimum"
  expect_refused "which needs macOS $minimum: Soufflé 0.14.0 to 0.24.0"
done

written 13.0
app_needs 12.0
expect_refused 'updates.json says macOS 13.0, the app needs 12.0'

written 13.0
sed -i.bak 's/0\.25\.0/0.24.0/' "$out/latest.json"
expect_refused 'latest.json names 0.24.0, the app is 0.25.0'

written 13.0
rm "$out/Souffle.app.tar.gz"
expect_refused 'which this release does not publish'

echo 'ok: no release offers old versions of Soufflé an app they could not open'
