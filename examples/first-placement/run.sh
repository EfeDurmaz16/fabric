#!/usr/bin/env bash
# Start two isolated Fabric workers and let Fabric place two local fixture jobs.
set -euo pipefail
umask 077

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
for program in cargo jq; do
  command -v "$program" >/dev/null || { echo "Install $program first." >&2; exit 1; }
done

target_dir=${CARGO_TARGET_DIR:-"$root/target"}
case "$target_dir" in /*) ;; *) target_dir="$root/$target_dir" ;; esac
CARGO_TARGET_DIR="$target_dir" cargo build --locked -p fabric --features fixtures \
  --bin fabric --bin fabric-fake-agent
bin="$target_dir/debug"

work=$(mktemp -d /tmp/fabric-place.XXXXXX)
worker_pids=()
cleanup() {
  local code=$?
  if [[ -n "${worker_pids[*]-}" ]]; then
    kill "${worker_pids[@]}" 2>/dev/null || :
    wait "${worker_pids[@]}" 2>/dev/null || :
  fi
  if ((code != 0)); then
    for log in "$work"/*/node.log; do
      if [[ -f "$log" ]]; then tail -n 12 "$log" >&2; fi
    done
  fi
  rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

start_worker() {
  local worker=$1 requirement=$2 dir="$work/$1"
  mkdir -p "$dir/home" "$dir/state"
  printf '[acp.fabric-fake-agent]\nstate_dir = ".fake-agent"\n' > "$dir/state/harness.toml"
  env -i HOME="$dir/home" PATH="$bin:/usr/bin:/bin" FABRIC_HOME="$dir/state" \
    FAKE_STATE_DIR="$dir/home/.fake-agent" "FABRIC_SECRET_$requirement=fixture" \
    "$bin/fabric" --json serve --listen 127.0.0.1:0 --wire tcp-tls \
    > "$dir/node.json" 2> "$dir/node.log" &
  worker_pids+=("$!")
}

worker_cli() {
  local dir="$work/$1"
  shift
  env -i HOME="$dir/home" PATH="$bin:/usr/bin:/bin" FABRIC_HOME="$dir/state" \
    "$bin/fabric" "$@"
}

worker_info() {
  local worker=$1 field=$2 i
  for ((i=0; i<150; i++)); do
    if jq -er ".node.$field" "$work/$worker/node.json" 2>/dev/null; then return; fi
    sleep 0.1
  done
  echo "Timed out starting $worker." >&2
  return 1
}

start_worker tests TEST_SERVICE
start_worker build BUILD_CACHE
tests_id=$(worker_info tests node)
build_id=$(worker_info build node)
worker_cli tests node add "$build_id" "$(worker_info build listen)" >/dev/null 2>&1
worker_cli build node add "$tests_id" >/dev/null 2>&1
echo 'Two workers are ready. Submitting two jobs without pinning either to a machine.'

submit() {
  worker_cli tests --json managed create --empty --goal "$1" --harness acp:fabric-fake-agent \
    --secret "$2" --operation-key "$3" | jq -er '.operation.job.job'
}

test_job=$(submit 'Run the tests' TEST_SERVICE tests)
build_job=$(submit 'Build the project' BUILD_CACHE build)

report() {
  local job=$1 goal=$2 selected=$3 chosen=$4 excluded=$5 requirement=$6 inspection status i
  for ((i=0; i<150; i++)); do
    inspection=$(worker_cli tests --json managed inspect "$job")
    status=$(jq -r '.job.job.attempts[-1].status // "pending"' <<< "$inspection")
    case "$status" in
      succeeded) break ;;
      failed|cancelled) echo "$goal ended with status $status." >&2; return 1 ;;
    esac
    sleep 0.1
  done
  if [[ "$status" != succeeded ]]; then echo "$goal did not finish (status: $status)." >&2; return 1; fi
  jq -e --arg chosen "$chosen" --arg excluded "$excluded" --arg need "$requirement" '
    .job.placements[-1] as $placement |
    $placement.chosen == $chosen and any($placement.candidates[];
      .node == $excluded and any(.verdict.excluded.reasons[]?;
        .secret.name? == $need))
  ' <<< "$inspection" >/dev/null
  printf '%s: %s\n  Worker: %s\n  Reason: the other worker cannot resolve %s.\n' \
    "$goal" "$status" "$selected" "$requirement"
}

report "$test_job" 'Run the tests' tests "$tests_id" "$build_id" TEST_SERVICE
report "$build_job" 'Build the project' build "$build_id" "$tests_id" BUILD_CACHE
