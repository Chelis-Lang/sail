#!/usr/bin/env bash
# The required aggregate succeeds only after all complete phases have run,
# or, for a documentation-only pull request (ADR 0195), after every phase was
# skipped.
set -euo pipefail
if [ "$#" -ne 10 ]; then
  echo 'e2e: expected the change scope, then legacy, managed, managed-copies, managed-native, scripts, repair, output, flags and loader phase results' >&2
  exit 1
fi
scope="$1"
shift
case "$scope" in
  full) want=success ;;
  docs) want=skipped ;;
  *) echo "e2e: unexpected change scope '$scope'" >&2; exit 1 ;;
esac
for result in "$@"; do
  if [ "$result" != "$want" ]; then
    echo "e2e: required phase result was '$result' for scope '$scope'" >&2
    exit 1
  fi
done
