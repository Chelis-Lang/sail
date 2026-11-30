#!/usr/bin/env bash
# Prints the CI scope for one run (ADR 0195):
#   full   a pull request that changes anything outside the documentation;
#   docs   a pull request that changes only docs/, book/ or top-level *.md;
#   cache  a push to main (dependency, toolchain or image inputs changed):
#          the cache-saving jobs refresh the rust-cache entries PRs restore.
# Any other event, or a diff that cannot be computed, fails, and with it
# `CI completion`.
set -euo pipefail
cd "$(dirname "$0")/.."
event="${1:-}"
case "$event" in
  push) echo cache; exit 0 ;;
  pull_request) ;;
  *) echo "change-scope: unsupported event '$event'" >&2; exit 2 ;;
esac
if [ "$#" -ne 3 ]; then
  echo 'usage: ci/change-scope.sh pull_request BASE HEAD' >&2
  exit 2
fi
paths="$(git diff --name-only --no-renames "$2...$3")"
if [ -z "$paths" ]; then
  echo full
  exit 0
fi
while IFS= read -r path; do
  case "$path" in
    docs/*|book/*) ;;
    */*) echo full; exit 0 ;;
    *.md) ;;
    *) echo full; exit 0 ;;
  esac
done <<< "$paths"
echo docs
