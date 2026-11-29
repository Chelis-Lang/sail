#!/usr/bin/env bash
# A required job must have run successfully, not merely been skipped. The one
# exception is a documentation-only pull request (ADR 0195): its solver and
# conformance jobs must then have been skipped, and every other gate,
# including the End to end aggregate, must still have succeeded.
set -euo pipefail
if [ "$#" -ne 8 ]; then
  echo 'completion: expected the change scope, then authorship, image, gate, solver, e2e, conformance, and book results' >&2
  exit 1
fi
scope="$1"
case "$scope" in
  full) code=success ;;
  docs) code=skipped ;;
  *) echo "completion: unexpected change scope '$scope'" >&2; exit 1 ;;
esac
check() {
  if [ "$2" != "$3" ]; then
    echo "completion: required job $1 result was '$2' for scope '$scope'" >&2
    exit 1
  fi
}
check authorship "$2" success
check image "$3" success
check gate "$4" success
check solver "$5" "$code"
check e2e "$6" success
check conformance "$7" "$code"
check book "$8" success
