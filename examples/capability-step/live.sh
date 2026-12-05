#!/usr/bin/env bash
# A disposable local authority and worker. No provider account or model key.
set -euo pipefail
umask 077

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
bin=$(cd -- "${1:-"$root/target/debug"}" && pwd)
test -x "$bin/fabric"
test -x "$bin/fabric-fake-agent"
test -f "$root/sdk/typescript/dist/index.js"
work=$(mktemp -d /tmp/fabric-routed.XXXXXX)
pids=()
cleanup() {
  for pid in "${pids[@]}"; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  rm -rf -- "$work"
}
trap cleanup EXIT

for node in authority worker; do
  mkdir -p "$work/$node/state" "$work/$node/harness"
  printf '[acp.fabric-fake-agent]\nstate_dir = ".fake-agent"\n' > "$work/$node/state/harness.toml"
  env -i HOME="$work/$node/harness" FABRIC_HOME="$work/$node/state" FAKE_STATE_DIR="$work/$node/harness/.fake-agent" \
    PATH="$bin:/usr/bin:/bin" "$bin/fabric" --json serve --listen 127.0.0.1:0 --wire tcp-tls \
    > "$work/$node/identity.json" 2> "$work/$node/daemon.log" &
  pids+=("$!")
  for ((i=0; i<100; i++)); do
    jq -e '.node.node' "$work/$node/identity.json" >/dev/null 2>&1 && break
    sleep .1
  done
  jq -e '.node.node' "$work/$node/identity.json" >/dev/null || {
    cat "$work/$node/daemon.log" >&2
    exit 1
  }
done

cli() {
  local node=$1
  shift
  env HOME="$work/$node/harness" FABRIC_HOME="$work/$node/state" "$bin/fabric" "$@"
}

authority=$(jq -r .node.node "$work/authority/identity.json")
worker=$(jq -r .node.node "$work/worker/identity.json")
cli authority node add "$worker" "$(jq -r .node.listen "$work/worker/identity.json")" >/dev/null
cli worker node add "$authority" >/dev/null
marker="private-capability-fixture-280f63"
parent=$(cli authority --json managed create --empty --goal "$marker" \
  --harness acp:fabric-fake-agent --pin "$authority" --operation-key local-parent | jq -er .operation.job.job)
cli authority --json facade mint --actor local-capability-test --node "$authority" --node "$worker" \
  --allow inspect,submit --ttl-ms 120000 | jq -er .token.bearer > "$work/bearer"

mkdir -p "$work/node_modules/@fabric-jobs" "$work/receipts"
ln -s "$root/sdk/typescript" "$work/node_modules/@fabric-jobs/client"
cp "$root/examples/capability-step/"{run,deliver}.mjs "$work"
jq -n --arg authority "$authority" --arg worker "$worker" --arg parent "$parent" \
  --arg outbox "$work/receipts" \
  '{$authority,$worker,$parent,$outbox,capability:"fixture-echo",input:"blue jay",destination:"team-receipts"}' > "$work/route.json"
jq '. | {parent,capability,input,destination,output:"status-only"}' "$work/route.json" > "$work/request.json"

invoke() {
  node "$work/deliver.mjs" "$work/authority/state/fabric.sock" "$authority" "$work/route.json" "$1" < "$work/bearer"
}

jq '.destination = "wrong-recipient"' "$work/request.json" > "$work/denied.json"
if invoke "$work/denied.json" > "$work/denied-stdout" 2> "$work/denied-stderr"; then
  echo "Unauthorized destination accepted" >&2
  exit 1
fi
jq --arg marker "$marker" '.input = $marker' "$work/request.json" > "$work/denied.json"
if invoke "$work/denied.json" > "$work/denied-stdout" 2> "$work/denied-stderr"; then
  echo "Non-fixture input accepted" >&2
  exit 1
fi
test -z "$(ls -A "$work/receipts")"
cli authority --json managed ls | jq -e --arg parent "$parent" '.jobs | map(.job) == [$parent]' >/dev/null

invoke "$work/request.json" > "$work/first.json"
invoke "$work/request.json" > "$work/second.json"
cmp "$work/first.json" "$work/second.json"
jq -e '. == {status:"delivered"}' "$work/first.json" >/dev/null
set -- "$work/receipts/"*.json
test "$#" -eq 1
jq -e --arg parent "$parent" --arg worker "$worker" \
  '.parent == $parent and .worker == $worker and .destination == "team-receipts" and
   .inputDigest == "c2c6df0f7581cddba9501e9fafafa6cb02c54e1e2e20c3b6a47137177121dcc8" and
   .status == "succeeded" and (.runningObservationSeq | test("^[1-9][0-9]*$"))' "$1" >/dev/null
child=$(jq -er .child "$1")
cli authority --json managed ls | jq -e --arg parent "$parent" --arg child "$child" \
  '.jobs | map(.job) | sort == ([$parent, $child] | sort)' >/dev/null
while IFS= read -r -d '' file; do
  if grep -aFq -- "$marker" "$file"; then
    echo "Private marker crossed the capability boundary" >&2
    exit 1
  elif test "$?" -gt 1; then
    echo "Could not verify the private marker boundary" >&2
    exit 1
  fi
done < <(find "$work/worker" "$work/receipts" -type f -print0)
echo "Paired worker ran one fixture step and replay released one input-bound receipt."
