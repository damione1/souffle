#!/usr/bin/env bash
# Stops unless the release of a tag is still a draft. A new build has a new
# signature, and installed copies rely on the files of a published release.
set -euo pipefail

export TAG="$1"
# Running the whole workflow again adds a draft next to the published release,
# and `gh release view` then answers with either one.
if ! drafts="$(gh api --paginate "repos/{owner}/{repo}/releases?per_page=100" \
  -q '.[] | select(.tag_name == env.TAG) | .draft')"; then
  echo "::error::The releases cannot be read" >&2
  exit 1
fi
case "$(sort -u <<< "$drafts")" in
  true) ;;
  "")
    echo "::error::Release $TAG does not exist" >&2
    exit 1
    ;;
  *)
    echo "::error::Release $TAG is already published. Its files must not change: cut a new version" >&2
    exit 1
    ;;
esac
