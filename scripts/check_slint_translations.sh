#!/usr/bin/env bash
# Check the Slint catalogues: all of them, or only the languages given as
# arguments, for example `check_slint_translations.sh de pt-BR`.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root/app/souffle-slint"

languages=("$@")
if [ "$#" -eq 0 ]; then
    languages=(en fr de es it pt-BR nl pl uk ru)
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

find ui -name '*.slint' -print0 | xargs -0 slint-tr-extractor --no-default-translation-context -o "$tmp/messages.pot"

failed=()
for lang in "${languages[@]}"; do
    po="lang/$lang/LC_MESSAGES/souffle-slint.po"
    if [ ! -f "$po" ]; then
        echo "$lang: no catalogue at app/souffle-slint/$po" >&2
        failed+=("$lang")
        continue
    fi
    if ! msgfmt --check-format -o /dev/null "$po"; then
        failed+=("$lang")
    fi
done

if [ "${#failed[@]}" -gt 0 ]; then
    echo "Translations check failed: ${failed[*]}" >&2
    exit 1
fi
python3 "$root/scripts/check_slint_translations.py" "$tmp/messages.pot" "${languages[@]}"
echo 'Translations check passed.'
