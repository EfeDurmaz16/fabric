# Optional Daytona overflow for Rex

This experimental profile reserves **one local slot per batch**. One goal
runs locally. Two goals use a separate one-slot Mac authority. When Fabric
forecasts one queued job, the supervisor requests one private Linux sandbox
from Capsule. Both workers are ready before dispatch. Fabric ranks eligible
runners and assigns both goals without pins. The ordinary two-slot node
and other batches are outside this capacity budget. This does not detect
system-wide CPU pressure or migrate an already running attempt.

## Run

Use your own tasks, or [recreate the four-file example](#live-check).

Only use a trusted, shareable, clean checkout. Review every file in the
snapshot. Both workers get the snapshot and the guest can use the model
relay for the lifetime of the batch. This spends Daytona credits and uses
the Mac's Codex subscription. Local-only plans need no cloud configuration.

```sh
fabric-rex open
fabric-rex plan --daytona \
  --goal "Edit only route.py. Fix available(workers) to return names of healthy workers with free > 0 in input order. When mcp__fabric_edits is present call tools.mcp__fabric_edits__read_text({file:'route.py'}) and tools.mcp__fabric_edits__replace_once({file:'route.py',old:...,new:...}) directly from functions.exec. Verify returned file. No shell on that worker. Otherwise use apply_patch and run python3 -B -m unittest test_route. Leave the edit in place without committing." \
  --goal "Edit only retry.py. Fix retry_delay(attempt, cap) to use exponential backoff starting at one, capped at cap. When mcp__fabric_edits is present call tools.mcp__fabric_edits__read_text({file:'retry.py'}) and tools.mcp__fabric_edits__replace_once({file:'retry.py',old:...,new:...}) directly from functions.exec. Verify returned file. No shell on that worker. Otherwise use apply_patch and run python3 -B -m unittest test_retry. Leave the edit in place without committing."
# Review the plan and set B to its full batch ID.
fabric-rex start "$B" --allow-daytona
fabric-rex jobs "$B"
```

Start returns immediately. Repeat jobs until cloud.phase is finished or
failed. Repeating start on a submitted ID returns its status. A failure
needs inspection, never blind resubmission. The private run directory
guards against duplicate allocation even after an ambiguous start.

* Check cloud.deleted, the two outcomes and the changed file counts.
  Active time is Fabric attempt time. The interval between parallel and
  last_parallel covers samples with both attempts running.
* Use `fabric-rex diff "$B"` and `fabric-rex preview "$B"`. Replay the
  patch in a clean copy and test there. Only apply the reviewed digest
  once approved, with `fabric-rex accept "$B" --digest "$DIGEST"`.
* An exit code alone cannot confirm an edit. A missing edit prevents
  combined acceptance. Closing Rex does not stop the supervisor.
* If the worker disconnects, the supervisor requests cancellation for
  unfinished jobs. Check `cloud.cancel_unconfirmed` and
  `cloud.submission_unknown` before trying again. If deletion is unconfirmed,
  look up `cloud.sandbox` in Daytona. A timed out create can appear after
  the supervisor stops checking. It never retries the create itself.

## Trust boundary

The host owns the provider key and ChatGPT session. A separate PTY carries
each of the Fabric TCP/TLS and model connections. There is no public
listener. A local Unix socket exposes a streaming Sol relay to the single
guest, with a fixed upstream, at most eight requests and an eight minute
window. Any process inside the trusted sandbox can use this capability.
The guest receives no model token. This uses internal Hermes login helpers
and a subscription endpoint that can change. It is not a supported OAuth
integration for a hosted service.

The guest runs as lab with external network access disabled. Both attempts
use workspace-write. Some Linux environments cannot start nested shell
sandboxes. The guest Codex also has explicit access to read_text and
replace_once via a private stdio MCP server. It accepts existing root text
files up to 32 KB, no dotfiles, symlinks, hardlinks or subdirectories. It
does not run commands. Always verify tests on the Mac before accepting.
Retries on loss are disabled. The supervisor unpairs the worker, deletes
the sandbox and requires an exact-ID 404. A killed supervisor or provider
outage may still require manual cleanup.

## Configure once

Follow [local setup](README.md) first. From this directory install the
optional helpers with a trusted copy of the same revision.

```sh
umask 077
h="$HOME/.local/share/fabric-rex"
mkdir -p "$h/transport"
cp ../herdr/daytona/image.cjs ../herdr/daytona/tunnel.py "$h/transport/"
cp burst.py sol.py guest.py edits.py daytona.cjs "$h/"
```

Prepare Linux x86_64 Fabric from the same commit, plus Codex CLI 0.172.0,
codex-code-mode-host and bwrap from the matching Linux distribution.
Use a trusted [Capsule checkout](https://github.com/EfeDurmaz16/capsule/tree/8e823ef0c0563224eb2f03cc8b373582d8e3971f)
with pnpm dependencies and built core and daytona packages. Use the Python
environment of [Hermes](https://github.com/NousResearch/hermes-agent/tree/db230aed6d41b1bd3e48133980a7b491474c0bee)
with its dependencies installed. Keep all binaries and credentials outside
the project. Use a private file containing a DAYTONA_API_KEY assignment.
Create `$h/daytona.json` with absolute local paths. No secret values in JSON.

```json
{
  "python": "/path/to/hermes/.venv/bin/python",
  "hermes": "/path/to/hermes",
  "capsule": "/path/to/capsule",
  "node": "/opt/homebrew/bin/node",
  "credentials": "/path/to/private/provider.env",
  "fabric": "/path/to/linux/fabric",
  "codex": "/path/to/linux/codex",
  "host": "/path/to/linux/codex-code-mode-host",
  "bwrap": "/path/to/linux/bwrap"
}
```

## Offline regression test

With L pointing to the Linux binaries above, exercise the real Linux
Codex client against scripted Responses events in a fresh container.
The server requests a literal replacement and checks the file. No model
or Daytona account is required. The container has no external network.

```sh
docker run --rm --platform linux/amd64 --network none -u 1000:1000 \
  --tmpfs /home/lab:uid=1000,gid=1000,mode=0700 -w /tmp \
  -v "$L/codex:/tmp/codex:ro" -v "$L/bwrap:/tmp/bwrap:ro" \
  -v "$L/codex-code-mode-host:/tmp/codex-code-mode-host:ro" \
  -v "$PWD/guest.py:/tmp/guest.py:ro" -v "$PWD/edits.py:/tmp/edits.py:ro" \
  -v "$PWD/offline_guest.py:/tmp/offline_guest.py:ro" \
  python@sha256:bbd44eaa651f18cc0807e7bc5f758bbfc87470bf3e27dd6e471022a9b325dd9d \
  python3 /tmp/offline_guest.py
```

## Live check

One Mac, one private Daytona sandbox, two Codex CLI 0.172.0 processes
using gpt-6.2-sol. Fabric assigned route.py to the Mac (13.210 s active)
and retry.py to Daytona (8.890 s active). The first and last observations
with both attempts running were 8.392 s apart. Supervisor startup through
confirmed cleanup took 33.578 s. Review and acceptance followed cleanup.

Both tests failed at the start. Each job changed one implementation file.
There were no overlapping edits. Both tests passed on a clean replay and
again after applying the preview digest via Rex. The two accepted files
matched the replay byte for byte. Tests for the combined output ran on
the Mac. The Linux goal used file tools and did not need shell access.

Two earlier runs reported successful attempts with no Daytona edit.
Neither patch was accepted. The offline regression reproduced the missing
tool approval. The last run used explicit file tool permissions and more
specific tool instructions. This is one successful end-to-end check,
not a performance comparison or an estimate of reliability.

Start with an empty directory outside any existing repository.

```sh
git init -q
cat > route.py <<'PY'
def available(workers):
    """Return the names of healthy workers with free slots in input order."""
    return [w['name'] for w in workers]
PY
cat > retry.py <<'PY'
def retry_delay(attempt, cap):
    """Wait 1, 2, 4... seconds, capped, starting at attempt 0."""
    return attempt
PY
cat > test_route.py <<'PY'
import unittest
from route import available

class RouteTest(unittest.TestCase):
    def test_healthy(self):
        workers = [dict(name=n, healthy=h, free=f) for n,h,f in [
            ('a', True, 2), ('busy', True, 0), ('down', False, 1), ('b', True, 1)]]
        self.assertEqual(available(workers), ['a', 'b'])
PY
cat > test_retry.py <<'PY'
import unittest
from retry import retry_delay

class RetryTest(unittest.TestCase):
    def test_cap(self):
        self.assertEqual([retry_delay(i, 5) for i in range(5)], [1,2,4,5,5])
PY
git add route.py retry.py test_route.py test_retry.py
git -c user.name=Demo -c user.email=demo@example.invalid commit -qm init
python3 -B -m unittest
```

Follow the run instructions above. For an independent replay, save the
preview outside the project and inspect it before executing any code.

```sh
check=$(mktemp -d)
fabric-rex diff "$B"
fabric-rex preview "$B" > "$check/preview.json"
git clone -q --no-local . "$check/replay"
jq -rj .patch "$check/preview.json" > "$check/proposed.patch"
git -C "$check/replay" apply --check -p2 "$check/proposed.patch"
git -C "$check/replay" apply -p2 "$check/proposed.patch"
git -C "$check/replay" diff
(cd "$check/replay" && python3 -B -m unittest)
```

Only after approval of that preview, apply and compare the files.

```sh
fabric-rex accept "$B" --digest "$(jq -er .digest "$check/preview.json")"
cmp route.py "$check/replay/route.py"
cmp retry.py "$check/replay/retry.py"
python3 -B -m unittest
```
