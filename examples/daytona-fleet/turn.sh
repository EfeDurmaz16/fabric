#!/bin/sh
# A deterministic stand-in for the Codex CLI, installed only for this test.
set -eu
if [ "$1" = --version ]; then echo 'codex-cli 0.155.1'; exit 0; fi
if [ "$1" = login ]; then exit 0; fi
[ "$1" = exec ]
[ "$(cat base.txt)" = daytona ]
job=$(basename "$(dirname "$(pwd -P)")")
dir="$HOME/.codex/sessions/2026/10/21"
mkdir -p "$dir"
file="$dir/rollout-2026-10-21T10-00-00-$job.jsonl"
printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s","cli_version":"0.155.1"}}\n' "$job" "$(pwd -P)" > "$file"
printf '{"type":"thread.started","thread_id":"%s"}\n' "$job"
echo '{"type":"turn.started"}'
if test -f "$HOME/primary"; then
  dd if=/dev/urandom of=protected.bin bs=65536 count=4 2>/dev/null
  pwd -P > "$HOME/work"
  if test -f "$HOME/probe-stale"; then
    mkfifo "$HOME/release"
    exec 3<>"$HOME/release"
    IFS= read -r go <&3
    test "$go" = release
    printf stale > result.bin
    echo '{"type":"turn.completed","usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}}'
    exit 0
  fi
  # No extra process in the task group when the checkpoint is taken.
  echo $$ > "$HOME/task-pid"
  exec sleep 300
fi
test -f protected.bin
test ! -e after-cut
test "$(wc -c < protected.bin)" -eq 262144
cp protected.bin result.bin
pwd -P > "$HOME/work"
sleep 2
echo '{"type":"turn.completed","usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}}'
