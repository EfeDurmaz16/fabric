#!/bin/sh
# A deterministic managed turn. Installed only inside disposable runners.
set -eu
if [ "$1" = --version ]; then
    echo 'codex-cli 0.155.1'
    exit 0
fi
if [ "$1" = login ]; then exit 0; fi
[ "$1" = exec ]
while [ "$1" != -- ]; do shift; done
goal=$2
job=$(basename "$(dirname "$(pwd -P)")")
dir="$HOME/.codex/sessions/2026/10/21"
mkdir -p "$dir"
printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s","cli_version":"0.155.1"}}\n' \
    "$job" "$(pwd -P)" >"$dir/rollout-2026-10-21T10-00-00-$job.jsonl"
printf '{"type":"thread.started","thread_id":"%s"}\n' "$job"
printf '%s:%s:%s:%s\n' "$(cat input.txt)" "$goal" "$job" "$(hostname)" | sha256sum >result.txt
sleep 0.3
echo '{"type":"turn.started"}'
echo '{"type":"turn.completed","usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}}'
