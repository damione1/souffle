#!/usr/bin/env bash
# Prints app=true when something outside site/ differs between two commits,
# app=false otherwise. A missing or unknown base counts as a change, so doubt
# never skips a check.
set -euo pipefail

base="${1:-}"
head="${2:-HEAD}"

if [[ -z "$base" ]] || ! git rev-parse --quiet --verify "$base^{commit}" >/dev/null; then
  echo "app=true"
elif git diff --quiet "$base" "$head" -- . ':(exclude,top)site'; then
  echo "app=false"
else
  echo "app=true"
fi
