#!/usr/bin/env bash
# Check the linked native backend and the external Dive shipped by ci/Dockerfile.
set -euo pipefail
sail=$(realpath "${1:?expected a built sail executable}")
worker=$(realpath "${2:?expected a built sail-runtime-worker executable}")
dive=$(command -v dive)
version=$("$dive" --version | awk '{ print $2 }')
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
mkdir bin
install -m 0755 "$sail" bin/sail
python3 "$root/scripts/stage-temporal-worker.py" "$worker" bin

cat > Switch.tla <<'TLA'
---- MODULE Switch ----
VARIABLE flag
Init == flag = FALSE
Flip == flag' = ~flag
Next == Flip \/ UNCHANGED flag
Fair == Init /\ [][Next]_flag /\ WF_flag(Flip)
Unfair == Init /\ [][Next]_flag
Live == []<>(~flag)
====
TLA
printf '%s\n' 'SPECIFICATION Fair' 'PROPERTY Live' > Fair.cfg
jq -n --rawfile module Switch.tla --rawfile config Fair.cfg '
  {version:1, input:{kind:"temporal", job:{obligation_id:"image/temporal",
    requirement_ids:[], wall_time_ms:10000, request:{version:1,
      model:{root:"Switch.tla", config:"Fair.cfg",
             files:{"Switch.tla":$module, "Fair.cfg":$config}},
      operation:{kind:"check", max_states:16, max_depth:16}}}}}' > temporal.json
bin/sail runtime execute --file temporal.json --cache "$work/cache" > temporal-result.json
jq -e --arg revision "$version" '.output.result |
  .outcome == "completed" and .backend_revision == $revision and
  .cache_hit == false and .response.outcome == "holds" and
  .response.completion == "temporal" and .response.requested_checks.properties == ["Live"]
' temporal-result.json > /dev/null

printf '%s\n' 'SPECIFICATION Unfair' 'PROPERTY Live' > Unfair.cfg
status=0
"$dive" check Switch.tla --config Unfair.cfg --compat=dive --seed 0 --fp 0 --workers 1 \
  --output json > refuted.json || status=$?
test "$status" = 13
jq -e '.counterexample.trace | select(.properties == ["Live"])' refuted.json > witness.json
status=0
bin/sail runtime witness-recheck --dive "$dive" --module Switch.tla --config Unfair.cfg \
  --trace witness.json --time-limit 10 > witness-result.json || status=$?
test "$status" = 13
jq -e '.route == "validated-witness" and .validation.result == "valid" and
  .validation.repair.status == "unchanged" and .validation.repair.trace.properties == ["Live"]
' witness-result.json > /dev/null
printf 'image smoke passed with dive %s\n' "$version"
