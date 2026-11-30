#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
fails() {
  if bash "$@" 2>/dev/null; then
    echo "incorrectly accepted: $*" >&2
    exit 1
  fi
}

# Full scope: every gate must have run and succeeded.
bash ci/check-completion.sh full success success success success success success success
for result in failure cancelled skipped '' pending Success; do
  for index in 0 1 2 3 4 5 6; do
    results=(success success success success success success success)
    results[$index]="$result"
    fails ci/check-completion.sh full "${results[@]}"
  done
done

# Documentation-only scope: solver and conformance exactly skipped, the rest
# (including the End to end aggregate) successful.
bash ci/check-completion.sh docs success success success skipped success skipped success
for index in 0 1 2 4 6; do
  for result in failure cancelled skipped '' pending; do
    results=(success success success skipped success skipped success)
    results[$index]="$result"
    fails ci/check-completion.sh docs "${results[@]}"
  done
done
for index in 3 5; do
  for result in success failure cancelled '' pending; do
    results=(success success success skipped success skipped success)
    results[$index]="$result"
    fails ci/check-completion.sh docs "${results[@]}"
  done
done
for scope in '' cache Full partial; do
  fails ci/check-completion.sh "$scope" success success success success success success success
done
fails ci/check-completion.sh full success
fails ci/check-completion.sh full success success success success success success
fails ci/check-completion.sh success success success success success success success

# Keep the End to end aggregate fail-closed independently of CI completion.
bash ci/check-e2e.sh full success success success success success success success success success
bash ci/check-e2e.sh docs skipped skipped skipped skipped skipped skipped skipped skipped skipped
for scope in full docs; do
  base=success
  [ "$scope" = docs ] && base=skipped
  for result in failure cancelled skipped success '' pending Success; do
    [ "$result" = "$base" ] && continue
    for index in 0 1 2 3 4 5 6 7 8; do
      phases=("$base" "$base" "$base" "$base" "$base" "$base" "$base" "$base" "$base")
      phases[$index]="$result"
      fails ci/check-e2e.sh "$scope" "${phases[@]}"
    done
  done
done
for scope in '' cache Full; do
  fails ci/check-e2e.sh "$scope" success success success success success success success success success
done
for count in 0 1 7 8 10; do
  phases=()
  for ((index=0; index<count; index++)); do phases+=(success); done
  # Portable to macOS Bash 3.2, where an empty array is unset under nounset.
  fails ci/check-e2e.sh full ${phases[@]+"${phases[@]}"}
done

# Change scope: only docs/, book/ and top-level Markdown are documentation.
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
git -C "$work" init -q
git -C "$work" -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m base
git -C "$work" branch -q -f base
mkdir -p "$work/ci"
cp ci/change-scope.sh "$work/ci/change-scope.sh"
expect() {
  local want="$1"; shift
  local got
  got="$(cd "$work" && git checkout -q base && git checkout -q -B change \
    && for path in "$@"; do mkdir -p "$(dirname "$path")"; echo change >> "$path"; done \
    && git add -A && git -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m change \
    && bash ci/change-scope.sh pull_request base change)"
  if [ "$got" != "$want" ]; then
    echo "change-scope: $* gave '$got', expected '$want'" >&2
    exit 1
  fi
}
git -C "$work" add -A
git -C "$work" -c user.name=t -c user.email=t@example.invalid commit -q -m scope-script
git -C "$work" branch -q -f base
expect docs docs/testing.md
expect docs book/src/SUMMARY.md README.md CHANGELOG.md
expect docs docs/decisions/0001-x.md docs/benchmarks.md
expect full crates/sail-cli/src/main.rs
expect full docs/testing.md crates/sail-cli/README.md
expect full skills/sail-verification/SKILL.md
expect full Cargo.toml
expect full .github/workflows/ci.yml docs/testing.md
expect full
[ "$(bash ci/change-scope.sh push)" = cache ]
fails ci/change-scope.sh workflow_dispatch
fails ci/change-scope.sh schedule
fails ci/change-scope.sh pull_request base
fails ci/change-scope.sh pull_request no-such-base HEAD
echo 'completion, e2e aggregate and change scope checks passed'
