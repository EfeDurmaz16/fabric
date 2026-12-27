#!/bin/bash
# Drives fleet.mjs the way Amp's provider would (ORB_ID / ORB_OPERATION / ORB_TOKEN),
# with a stub Orb image instead of Amp's. Hosts A, B and C share one Docker daemon
# but have their own local state dirs and containers; a temp dir stands in for the
# off-host storage. No Amp account is used. It is not two machines.
#
# Needs Docker, Node, Git and the release checkpoint helper:
#   cargo build --locked --release -p fabric-store --example workflow_checkpoint
#   examples/workflow-recovery/providers/amp/fleet-local.sh
set -uo pipefail
repo=$(cd "$(dirname "$0")/../../../.." && pwd)
export FABRIC_CHECKPOINT_BIN=${FABRIC_CHECKPOINT_BIN:-$repo/target/release/examples/workflow_checkpoint}
export FABRIC_AMP_IMAGE=fabric-amp-stub:local
adapter=$repo/examples/workflow-recovery/providers/amp/fleet.mjs
fp=$repo/examples/workflow-recovery/workspace-fingerprint.mjs
run=$(mktemp -d)
docker build -q -t fabric-amp-stub:local "$repo/examples/workflow-recovery/providers/amp/stub" >/dev/null
export FABRIC_AMP_OFFHOST=$run/offhost
ms() { date +%s%3N; }
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass+1)); else echo "FAIL $1"; fail=$((fail+1)); fi; }
d() { # host op orb
  FABRIC_AMP_HOST=$1 FABRIC_AMP_LOCAL=$run/host-$1 ORB_ID=$3 ORB_OPERATION=$2 ORB_TOKEN=stub-token node "$adapter" dispatch; }
ck() { FABRIC_AMP_HOST=$1 FABRIC_AMP_LOCAL=$run/host-$1 node "$adapter" checkpoint "$2"; }
st() { node "$adapter" status "$1"; }
inorb() { docker exec "fabric-amp-$1-$2" sh -c "cd /fabric-workspace/repo && $3"; }
gens() { ls "$FABRIC_AMP_OFFHOST/orbs/$1/generations" | wc -l; }
headsnap() { node -e 'console.log(require(process.argv[1]).snapshot)' "$FABRIC_AMP_OFFHOST/orbs/$1/head.json"; }
headfield() { node -e 'console.log(require(process.argv[1])[process.argv[2]])' "$FABRIC_AMP_OFFHOST/orbs/$1/head.json" "$2"; }
docker ps -aq --filter label=org.fabric.amp.fleet | xargs -r docker rm -f >/dev/null

# Seed: a fixture with staged, unstaged and untracked changes, checkpointed on the "source" machine.
fx=$run/fixture; git init -q "$fx/repo"
printf 'baseline\n' > "$fx/repo/tracked.txt"; git -C "$fx/repo" add tracked.txt
git -C "$fx/repo" -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm baseline
printf 'staged\n' > "$fx/repo/tracked.txt"; git -C "$fx/repo" add tracked.txt
printf 'unstaged\n' > "$fx/repo/tracked.txt"; printf 'external-checkpoint-marker\n' > "$fx/repo/untracked.txt"
job=01ARZ3NDEKTSV4RRFFQ69G5FAV
snap=$("$FABRIC_CHECKPOINT_BIN" capture "$fx/store" $job "$fx/repo")
seedfp=$(node "$fp" "$fx/repo")
tar -czf "$fx/seed.tgz" -C "$fx" store
node "$adapter" seed $job "$snap" "$fx/seed.tgz" "$(sha256sum "$fx/seed.tgz" | cut -d' ' -f1)" "$seedfp"
check "seed written off-host" '[ -f $FABRIC_AMP_OFFHOST/seed.json ]'

echo "== 1. hard loss of host A, same ORB_ID respawned on host B"
orb=amp-test-hardloss
d A spawn $orb; check "A spawn from seed" '[ "$(gens $orb)" = 1 ]'
check "A bootstrapped" 'docker exec fabric-amp-A-$orb grep -q token=set /fabric-workspace/bootstrap.log'
inorb A $orb 'echo "turn 1 on A" > amp-result.txt && git add amp-result.txt && echo note > turn1-untracked.txt'
t=$(ms); ck A $orb >/dev/null; t_ck=$(( $(ms)-t ))
check "A checkpoint is head at generation 1" '[ "$(headfield $orb generation)" = 1 ]'
want_fp=$(headfield $orb fingerprint)
inorb A $orb 'echo "work after the checkpoint" > after-checkpoint.txt'
t_kill=$(ms)
docker kill -s KILL fabric-amp-A-$orb >/dev/null; docker rm fabric-amp-A-$orb >/dev/null; rm -rf "$run/host-A"
t=$(ms); d B spawn $orb; t_b=$(( $(ms)-t ))
check "B claimed generation 2" '[ "$(gens $orb)" = 2 ]'
check "B restored A's head (fingerprint, verified before bootstrap)" '[ "$(node -e "console.log(require(process.argv[1]).workspaceFingerprint)" $run/host-B/$orb/receipt.json)" = "$want_fp" ]'
check "B bootstrapped" 'docker exec fabric-amp-B-$orb grep -q token=set /fabric-workspace/bootstrap.log'
check "turn-1 untracked file survived" '[ "$(inorb B $orb "cat turn1-untracked.txt")" = note ]'
check "seed untracked marker survived" '[ "$(inorb B $orb "cat untracked.txt")" = external-checkpoint-marker ]'
check "staged change survived" 'inorb B $orb "git diff --cached --name-only" | grep -qx amp-result.txt'
check "post-checkpoint work is gone" '! inorb B $orb "test -e after-checkpoint.txt"'
echo "timing: A checkpoint ${t_ck} ms; B spawn to bootstrap ${t_b} ms; kill to bootstrap $(( $(ms)-t_kill )) ms"

echo "== 2. pause and resume on the same host reuse the container"
inorb B $orb 'echo "turn 2 on B" >> amp-result.txt'
d B pause $orb
check "pause shipped a checkpoint (head at generation 2)" '[ "$(headfield $orb generation)" = 2 ]'
check "pause stopped the container" '[ "$(docker inspect -f {{.State.Running}} fabric-amp-B-$orb)" = false ]'
d B spawn $orb
check "resume reused the container, no new generation" '[ "$(gens $orb)" = 2 ] && [ "$(inorb B $orb "tail -1 amp-result.txt")" = "turn 2 on B" ]'

echo "== 3. frozen host A wakes after B took over: A is fenced"
orb=amp-test-fence
d A spawn $orb
inorb A $orb 'echo "turn 1 on A" > amp-result.txt'; ck A $orb >/dev/null
docker pause fabric-amp-A-$orb >/dev/null
d B spawn $orb
check "B took generation 2 while A was frozen" '[ "$(gens $orb)" = 2 ]'
inorb B $orb 'echo "turn 2 on B" >> amp-result.txt'; ck B $orb >/dev/null
b_head=$(headsnap $orb)
docker unpause fabric-amp-A-$orb >/dev/null
inorb A $orb 'echo "stale write on A" >> amp-result.txt'
out=$(ck A $orb 2>&1); rc=$?
check "A's checkpoint refused as superseded" '[ $rc -ne 0 ] && echo "$out" | grep -q Superseded'
check "head still B's checkpoint" '[ "$(headsnap $orb)" = "$b_head" ]'
check "A's container stopped by the fence" '[ "$(docker inspect -f {{.State.Running}} fabric-amp-A-$orb)" = false ]'
d A spawn $orb   # Amp sends the next spawn to A: A drops its stale container and restores B's head
check "A respawn restored B's head as generation 3" '[ "$(gens $orb)" = 3 ] && [ "$(inorb A $orb "tail -1 amp-result.txt")" = "turn 2 on B" ]'
out=$(ck B $orb 2>&1); rc=$?
check "B now fenced in turn" '[ $rc -ne 0 ] && echo "$out" | grep -q Superseded'

echo "== 4. a corrupted off-host head is refused before anyone is fenced"
orb=amp-test-hardloss
h=$FABRIC_AMP_OFFHOST/orbs/$orb/$(headfield $orb archive)
printf 'X' | dd of="$h" bs=1 seek=2000 conv=notrunc 2>/dev/null
before=$(gens $orb)
out=$(d C spawn $orb 2>&1); rc=$?
check "C spawn refused on checksum" '[ $rc -ne 0 ] && echo "$out" | grep -q "checksum mismatch"'
check "no generation claimed, B still holds the Orb" '[ "$(gens $orb)" = "$before" ]'
check "no container started on C" '! docker ps -aq --filter name=fabric-amp-C-$orb | grep -q .'

echo; echo "passed $pass, failed $fail"
docker ps -aq --filter label=org.fabric.amp.fleet | xargs -r docker rm -f >/dev/null
rm -rf "$run"
[ "$fail" -eq 0 ]
