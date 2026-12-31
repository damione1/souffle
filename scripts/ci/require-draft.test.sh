#!/usr/bin/env bash
set -euo pipefail

# Runs the steps of release.yml that touch the release, with a fake gh.

cd "$(dirname "${BASH_SOURCE[0]}")/../.."

fail() {
  echo "fail: $*" >&2
  exit 1
}

tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT
mkdir "$tmpdir/bin"
cat > "$tmpdir/bin/gh" <<'SH'
#!/usr/bin/env bash
echo "$1 $2" >> "$GH_LOG"
if [[ "$1" == api ]]; then
  [[ "$RELEASES" != unreadable ]] || exit 1
  jq -r "${!#}" <<< "$RELEASES"
fi
SH
chmod +x "$tmpdir/bin/gh"
export GH_LOG="$tmpdir/gh.log" GITHUB_REF_NAME=v9.9.9

desktop="$(sed -n '/^  desktop:/,$p' .github/workflows/release.yml)"

# The script of a step, as GitHub hands it to bash.
script_of() {
  awk -v name="      - name: $1" '
    $0 == name { found = 1; next }
    found && /^      (- |#)/ { exit }
    found && /^        run: [^|]/ { sub(/^        run: /, ""); print; exit }
    found && inside { print substr($0, 11) }
    found && /^        run: \|/ { inside = 1 }
  ' <<< "$desktop"
}

run_step() {
  : > "$GH_LOG"
  script_of "$1" > "$tmpdir/step.sh"
  [[ -s "$tmpdir/step.sh" ]] || fail "release.yml has no step \"$1\""
  RELEASES="$2" PATH="$tmpdir/bin:$PATH" bash -e "$tmpdir/step.sh" > /dev/null 2>&1
}

guard="Stop unless the release is still a draft"
upload="Upload release assets"

older='{"tag_name":"v9.9.8","draft":false}'
draft='{"tag_name":"v9.9.9","draft":true}'
published='{"tag_name":"v9.9.9","draft":false}'

for step in "$guard" "$upload"; do
  for releases in "[$draft,$older]" "[$draft,$draft,$older]"; do
    run_step "$step" "$releases" || fail "\"$step\" refuses a draft: $releases"
  done
  for releases in "[$published,$older]" "[$draft,$published]" "[$published,$draft]" "[$older]" unreadable; do
    ! run_step "$step" "$releases" || fail "\"$step\" goes on with $releases"
    ! grep -q "release upload" "$GH_LOG" || fail "files uploaded with $releases"
  done
done

run_step "$upload" "[$draft]"
[[ "$(paste -sd, - < "$GH_LOG")" == "api --paginate,release upload" ]] ||
  fail "the draft is not checked right before the upload"

first="$(grep -nE '^      - name:' <<< "$desktop" | head -1)"
[[ "$first" == *"$guard" ]] || fail "\"$guard\" is not the first named step: $first"
[[ "$(grep -c 'gh release upload' .github/workflows/release.yml)" == 1 ]] ||
  fail "release.yml uploads files from another place"

echo "ok"
