#!/usr/bin/env bash
# Native Linux EC2 hosts for builds, gates and benchmarks (ADR 0038): x86-64 by
# default, arm64 when INSTANCE_TYPE is a Graviton type.
#
#   scripts/perf-host.sh up LANE [INSTANCE_TYPE]   launch (default c7i.4xlarge)
#   scripts/perf-host.sh sync LANE                 rsync this checkout to ~/sail
#   scripts/perf-host.sh run LANE CMD...           run CMD in ~/sail
#   scripts/perf-host.sh ssh LANE [CMD...]         plain ssh
#   scripts/perf-host.sh extend LANE MINUTES       reset the self-termination watchdog
#   scripts/perf-host.sh allow [LANE]              allow SSH from this machine's current IP
#                                                  (every lane by default; after a network change)
#   scripts/perf-host.sh down LANE                 verify termination, then delete group/key/state
#   scripts/perf-host.sh list                      every running Project=sail instance in the
#                                                  default region and each recorded lane's region
#
# Every host terminates itself after SAIL_PERF_TTL_MIN minutes (default 480)
# unless extended, so a forgotten host cannot leak. Resources are tagged
# Project=sail and Lane=LANE. State lives in ~/.sail-perf/LANE.*
# (SAIL_PERF_STATE_DIR overrides that directory). Failed teardown retains it.
#
# SAIL_PERF_MARKET=spot makes `up` request a one-time spot instance (recorded
# as market=spot); a refused spot request is an ordinary failed `up`.
# SAIL_PERF_SSH_CONFIG names the ssh config file (ssh -F) for every ssh and
# rsync connection, for example /dev/null to ignore an unreadable config. `up`
# records it with the lane, so later subcommands use it without the variable;
# a set variable always takes precedence.
#
# `up` launches in AWS_REGION (default us-east-1) and records that region
# before it creates anything. Every other subcommand uses the lane's recorded
# region, whatever AWS_REGION says later. An `up` that fails before an instance
# exists deletes the key pair, security group and local files it created; if
# that cleanup fails, or the instance exists but never became ready, the state
# is retained for `down LANE`.
set -euo pipefail

default_region="${AWS_REGION:-us-east-1}"
region="$default_region"
state_dir="${SAIL_PERF_STATE_DIR:-${HOME}/.sail-perf}"
ttl="${SAIL_PERF_TTL_MIN:-480}"
market="${SAIL_PERF_MARKET:-on-demand}"
aws_ec2() { aws ec2 --region "$region" "$@"; }

usage() { sed -n '2,33p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }

require_lane() {
  [ -n "${1:-}" ] || usage
  case "$1" in *[!a-z0-9-]*) echo "lane must be [a-z0-9-]" >&2; exit 2 ;; esac
}

host_of() {
  local f="$state_dir/$1.env"
  [ -f "$f" ] || { echo "no host for lane $1 (run: $0 up $1)" >&2; exit 1; }
  # An interrupted `up` records only what it had created, so start from empty.
  id='' sg='' key='' addr='' ssh_config=''
  # shellcheck disable=SC1090
  . "$f"
}

# A lane whose `up` did not finish has state for `down` but nothing to reach.
reachable_host_of() {
  host_of "$1"
  [ -n "$addr" ] || { echo "lane $1 has no reachable host (run: $0 down $1)" >&2; exit 1; }
}

# Sets ssh_args to the options of every connection to LANE: the config file
# from SAIL_PERF_SSH_CONFIG, else the one the lane recorded, then its key and
# known-hosts file.
ssh_config=''
ssh_args=()
set_ssh_args() {
  local config="${SAIL_PERF_SSH_CONFIG:-$ssh_config}"
  ssh_args=()
  [ -z "$config" ] || ssh_args+=(-F "$config")
  ssh_args+=(-i "$state_dir/$1.pem" -o StrictHostKeyChecking=accept-new
    -o "UserKnownHostsFile=$state_dir/$1.known_hosts" -o ServerAliveInterval=30
    -o ConnectTimeout=10)
}

# The ssh command line for rsync's -e and the sync helper: each argument in
# single quotes, which both split on.
ssh_command() {
  local arg command=ssh
  set_ssh_args "$1"
  for arg in "${ssh_args[@]}"; do
    case "$arg" in *"'"*) echo "ssh option contains a single quote: $arg" >&2; exit 2 ;; esac
    command+=" '$arg'"
  done
  printf '%s\n' "$command"
}

# Runs when `up` exits. Nothing is deleted once an instance ID is recorded:
# that host may still be provisioning, and `down` verifies termination first.
up_exit() {
  local status=$? lane="$1"
  trap - EXIT
  [ "$status" -ne 0 ] || return 0
  host_of "$lane"
  if [ -n "$id" ]; then
    echo "up $lane failed; $id is recorded, run: $0 down $lane" >&2
  elif cmd_down "$lane" >/dev/null; then
    echo "up $lane failed before an instance existed; removed what it created" >&2
  else
    echo "up $lane failed and cleanup did not finish; run: $0 down $lane" >&2
  fi
  exit "$status"
}

cmd_up() {
  require_lane "${1:-}"
  local lane="$1" type="${2:-c7i.4xlarge}" name="sail-$1"
  case "$market" in on-demand | spot) ;; *) echo "SAIL_PERF_MARKET must be on-demand or spot" >&2; exit 2 ;; esac
  mkdir -p "$state_dir" && chmod 700 "$state_dir"
  if [ -f "$state_dir/$lane.env" ]; then echo "lane $lane already up" >&2; exit 1; fi

  local ami vpc ip sg id arch
  # The AMI follows the instance type's architecture (Graviton families such
  # as c7g, c8g, m7g and t4g report arm64). Anything else is refused, never
  # guessed.
  arch=$(aws_ec2 describe-instance-types --instance-types "$type" \
    --query 'InstanceTypes[0].ProcessorInfo.SupportedArchitectures' --output text)
  case " $(printf '%s' "$arch" | tr '\t\n' '  ') " in
    *" x86_64 "*) arch=amd64 ;;
    *" arm64 "*) arch=arm64 ;;
    *) echo "unsupported architecture for $type: $arch" >&2; exit 1 ;;
  esac
  ami=$(aws_ec2 describe-images --owners 099720109477 \
    --filters "Name=name,Values=ubuntu/images/hvm-ssd-gp3/ubuntu-noble-24.04-$arch-server-*" \
    --query 'sort_by(Images,&CreationDate)[-1].ImageId' --output text)
  case "$ami" in ami-*) ;; *) echo "no Ubuntu 24.04 $arch image in $region: $ami" >&2; exit 1 ;; esac
  vpc=$(aws_ec2 describe-vpcs --filters Name=isDefault,Values=true --query 'Vpcs[0].VpcId' --output text)
  ip=$(curl -fsS https://checkip.amazonaws.com)

  # The state file claims the lane and names the region before anything
  # exists there. Each resource is appended only once this run has created
  # it, so cleanup can never delete a key pair or group it does not own.
  local env="$state_dir/$lane.env"
  if ! (set -o noclobber; printf 'region=%s\ntype=%s\narch=%s\nmarket=%s\n' "$region" "$type" "$arch" "$market" >"$env") 2>/dev/null; then
    echo "lane $lane already up" >&2; exit 1
  fi
  # Later subcommands connect with the same ssh config as this one.
  [ -z "${SAIL_PERF_SSH_CONFIG:-}" ] || printf 'ssh_config=%q\n' "$SAIL_PERF_SSH_CONFIG" >>"$env"
  # The lane is expanded now: the function's locals are gone when the trap runs.
  # shellcheck disable=SC2064
  trap "up_exit $lane" EXIT

  aws_ec2 create-key-pair --key-name "$name" --key-type ed25519 \
    --tag-specifications "ResourceType=key-pair,Tags=[{Key=Project,Value=sail},{Key=Lane,Value=$lane}]" \
    --query KeyMaterial --output text >"$state_dir/$lane.pem"
  echo "key=$name" >>"$env"
  chmod 600 "$state_dir/$lane.pem"
  sg=$(aws_ec2 create-security-group --group-name "$name" --description "sail perf host $lane" \
    --vpc-id "$vpc" --tag-specifications "ResourceType=security-group,Tags=[{Key=Project,Value=sail},{Key=Lane,Value=$lane}]" \
    --query GroupId --output text)
  echo "sg=$sg" >>"$env"
  aws_ec2 authorize-security-group-ingress --group-id "$sg" --protocol tcp --port 22 --cidr "$ip/32" >/dev/null

  local user_data
  user_data=$(cat <<EOF
#!/bin/bash
shutdown -h +$ttl
export DEBIAN_FRONTEND=noninteractive
apt-get update -q
apt-get install -yq docker.io docker-buildx git rsync jq build-essential pkg-config libssl-dev python3 curl unzip time numactl
usermod -aG docker ubuntu
touch /var/lib/sail-perf-ready
EOF
)
  local market_opts=()
  [ "$market" = on-demand ] || market_opts=(--instance-market-options
    'MarketType=spot,SpotOptions={SpotInstanceType=one-time,InstanceInterruptionBehavior=terminate}')
  id=$(aws_ec2 run-instances --image-id "$ami" --instance-type "$type" --key-name "$name" \
    ${market_opts[@]+"${market_opts[@]}"} \
    --security-group-ids "$sg" --instance-initiated-shutdown-behavior terminate \
    --block-device-mappings 'DeviceName=/dev/sda1,Ebs={VolumeSize=200,VolumeType=gp3,Iops=6000,Throughput=500,DeleteOnTermination=true}' \
    --tag-specifications "ResourceType=instance,Tags=[{Key=Name,Value=$name},{Key=Project,Value=sail},{Key=Lane,Value=$lane}]" \
    --user-data "$user_data" --query 'Instances[0].InstanceId' --output text)
  echo "id=$id" >>"$env"
  aws_ec2 wait instance-running --instance-ids "$id"
  local addr
  addr=$(aws_ec2 describe-instances --instance-ids "$id" \
    --query 'Reservations[0].Instances[0].PublicIpAddress' --output text)
  echo "addr=$addr" >>"$env"
  echo "waiting for $lane ($id, $type, $addr) to finish provisioning..." >&2
  local last=''
  set_ssh_args "$lane"
  for _ in $(seq 1 90); do
    if last=$(ssh "${ssh_args[@]}" "ubuntu@$addr" test -f /var/lib/sail-perf-ready 2>&1 </dev/null); then
      trap - EXIT
      echo "$lane ready: $id $addr (self-terminates in ${ttl} min)"; return 0
    fi
    sleep 10
  done
  echo "$lane did not become ready; the last ssh check said: ${last:-nothing}" >&2
  [ -n "${SAIL_PERF_SSH_CONFIG:-}" ] \
    || echo "if ssh cannot read its config here, set SAIL_PERF_SSH_CONFIG=/dev/null" >&2
  exit 1
}

cmd_sync() {
  require_lane "${1:-}"; reachable_host_of "$1"
  # The helper freezes actual working bytes, preserves staged objects, and
  # builds standalone metadata instead of copying a linked .git pointer.
  python3 "$(dirname "${BASH_SOURCE[0]}")/sync-native-checkout.py" \
    --source "$PWD" --destination "ubuntu@$addr" \
    --ssh-command "$(ssh_command "$1")"
}

cmd_run() {
  require_lane "${1:-}"; local lane="$1"; shift; reachable_host_of "$lane"
  local remote
  remote="cd ~/sail && $(printf '%q ' "$@")"
  set_ssh_args "$lane"
  ssh "${ssh_args[@]}" "ubuntu@$addr" "bash -lc $(printf '%q' "$remote")" </dev/null
}

cmd_ssh() {
  require_lane "${1:-}"; local lane="$1"; shift; reachable_host_of "$lane"
  set_ssh_args "$lane"
  exec ssh "${ssh_args[@]}" "ubuntu@$addr" "$@"
}

cmd_extend() {
  require_lane "${1:-}"; reachable_host_of "$1"
  set_ssh_args "$1"
  ssh "${ssh_args[@]}" "ubuntu@$addr" "sudo shutdown -c; sudo shutdown -h +${2:?minutes}"
}

cmd_allow() {
  local ip lanes lane
  ip=$(curl -fsS https://checkip.amazonaws.com)
  if [ -n "${1:-}" ]; then require_lane "$1"; lanes=$1
  else lanes=$(cd "$state_dir" 2>/dev/null && ls -- *.env 2>/dev/null | sed 's/\.env$//'); fi
  for lane in $lanes; do
    ( host_of "$lane"
      [ -n "$sg" ] || { echo "$lane has no security group (run: $0 down $lane)" >&2; exit 0; }
      aws_ec2 authorize-security-group-ingress --group-id "$sg" --protocol tcp --port 22 \
        --cidr "$ip/32" >/dev/null 2>&1 || true
      echo "$lane allows $ip" )
  done
}

# Accept only the expected AWS operation/code, never arbitrary "not found" text.
# The CLI can put blank lines before its error message.
ec2_absent() {
  local message="$1" code="$2" operation="$3"
  while [ "${message#$'\n'}" != "$message" ]; do message="${message#$'\n'}"; done
  case "$message" in
    "An error occurred ($code) when calling the $operation operation: "*) return 0 ;;
    *) return 1 ;;
  esac
}

down_failed() {
  printf 'error[SAIL9001]: %s; retain lane state and retry down after fixing the error\n' "$1" >&2
  [ -z "${2:-}" ] || printf '%s\n' "$2" >&2
}

down_instance_state() {
  local result state
  if result=$(aws_ec2 describe-instances --instance-ids "$1" --output json 2>&1); then
    # The API can return success with an empty Reservations array for an old
    # terminated ID. A missing/malformed response or mismatched ID is ambiguous.
    if state=$(printf '%s\n' "$result" | python3 -c '
import json, sys
try:
    response = json.load(sys.stdin)
    reservations = response["Reservations"]
    if not isinstance(reservations, list):
        raise ValueError("Reservations is not an array")
    if not reservations:
        print("absent")
    else:
        if len(reservations) != 1:
            raise ValueError("ambiguous reservations")
        instances = reservations[0]["Instances"]
        if not isinstance(instances, list) or len(instances) != 1:
            raise ValueError("ambiguous instances")
        instance = instances[0]
        state = instance["State"]["Name"]
        if instance["InstanceId"] != sys.argv[1] or state not in (
            "pending", "running", "stopping", "stopped", "shutting-down", "terminated"
        ):
            raise ValueError("unknown identity or state")
        print(state)
except (KeyError, TypeError, ValueError) as error:
    print("invalid instance response: " + str(error), file=sys.stderr)
    sys.exit(1)
' "$1"); then
      printf '%s\n' "$state"
    else
      down_failed "AWS returned an unknown state for $1"; return 1
    fi
  elif ec2_absent "$result" InvalidInstanceID.NotFound DescribeInstances; then
    printf 'absent\n'
  else
    down_failed "cannot establish the state of $1" "$result"; return 1
  fi
}

cmd_down() {
  require_lane "${1:-}"; local lane="$1" state result
  if [ ! -f "$state_dir/$lane.env" ]; then
    echo "no recorded host for lane $lane"; return 0
  fi
  host_of "$lane"
  # A failed `up` records only what it created. With no instance ID there is
  # nothing to terminate; if an unrecorded instance does hold the group, its
  # deletion is refused below and the state is retained.
  if [ -n "$id" ]; then
    state=$(down_instance_state "$id") || return 1
    case "$state" in
      terminated | absent) ;;
      *)
        if ! result=$(aws_ec2 terminate-instances --instance-ids "$id" 2>&1); then
          down_failed "cannot terminate $lane ($id)" "$result"; return 1
        fi
        if ! result=$(aws_ec2 wait instance-terminated --instance-ids "$id" 2>&1); then
          down_failed "termination wait failed for $lane ($id)" "$result"; return 1
        fi
        state=$(down_instance_state "$id") || return 1
        case "$state" in
          terminated | absent) ;;
          *) down_failed "termination is unconfirmed for $lane ($id): $state"; return 1 ;;
        esac ;;
    esac
  fi
  if [ -z "$sg" ]; then :
  elif result=$(aws_ec2 delete-security-group --group-id "$sg" 2>&1); then :
  elif ! ec2_absent "$result" InvalidGroup.NotFound DeleteSecurityGroup; then
    down_failed "cannot delete security group $sg" "$result"; return 1
  fi
  if [ -z "$key" ]; then :
  elif result=$(aws_ec2 delete-key-pair --key-name "$key" 2>&1); then :
  elif ! ec2_absent "$result" InvalidKeyPair.NotFound DeleteKeyPair; then
    down_failed "cannot delete key pair $key" "$result"; return 1
  fi
  if ! rm -rf "${state_dir:?}/${lane:?}".{env,pem,known_hosts,bin}; then
    down_failed "resources are gone but local state cleanup failed for $lane"; return 1
  fi
  echo "$lane down (${id:-no instance})"
}

# The default region plus every region a recorded lane names, each once.
list_regions() {
  local f
  { printf '%s\n' "$default_region"
    for f in "$state_dir"/*.env; do
      [ -f "$f" ] || continue
      ( region=''
        # shellcheck disable=SC1090
        . "$f"
        [ -z "$region" ] || printf '%s\n' "$region" )
    done
  } | awk '!seen[$0]++'
}

cmd_list() {
  local regions
  regions=$(list_regions)
  for region in $regions; do
    aws_ec2 describe-instances \
      --filters Name=tag:Project,Values=sail Name=instance-state-name,Values=pending,running,stopping,stopped \
      --query 'Reservations[].Instances[].[Tags[?Key==`Lane`]|[0].Value,InstanceId,InstanceType,State.Name,PublicIpAddress,LaunchTime,Placement.AvailabilityZone]' \
      --output text
  done
}

sub="${1:-}"; shift || true
case "$sub" in
  up) cmd_up "$@" ;; sync) cmd_sync "$@" ;; run) cmd_run "$@" ;; ssh) cmd_ssh "$@" ;;
  extend) cmd_extend "$@" ;; allow) cmd_allow "$@" ;; down) cmd_down "$@" ;; list) cmd_list ;;
  *) usage ;;
esac
