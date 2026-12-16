# Local workload identity for managed attempts

Use this opt-in CLI on the authority host to issue one short-lived RS256 JWT
to a running Fabric attempt. A trusted local consumer can redeem it once.
The daemon and runners have no automatic access to the issuer. No listener,
cloud login, worker delivery or external permission is configured.

## Trust boundary

Run Node.js 24 or later as the trusted operator on a private Unix host.
Keep the binary, CLI, daemon state, issuer directory and grant files outside
the workspace and inaccessible to workloads. A worker with the same OS
privileges can bypass this boundary. A process allowed to invoke the issuer
as its owner can authorize any grant. Never forward worker arguments, grant
files or paths to this CLI.

Choose a dedicated HTTPS origin you control and pin the local authority's
node ID from your trusted pairing record. Replace the example values.
The issuer directory must be new. The command checks the live owner before
creating the RSA key, audit key and SQLite journal.

```sh
umask 077
cli=scripts/fleet_identity.mjs
state="$HOME/.fabric-identity"
bin="$PWD/target/debug/fabric"
home="${FABRIC_HOME:-$HOME/.fabric}"
node "$cli" init "$state" https://issuer.example.org "$bin" "$home" "$AUTHORITY"
node "$cli" metadata "$state"
```

Only the two objects returned by `metadata` are public. The `discovery`
object describes `/.well-known/openid-configuration`. The `jwks` object
contains the public key for `/.well-known/jwks.json`. The CLI produces
documents locally. It implements the workload subset of
[OIDC discovery](https://openid.net/specs/openid-connect-discovery-1_0.html).
There is no user authorization endpoint, token exchange server, key rotation
or claim of full OpenID Provider conformance.

## Approve one concrete action

Read `fabric inspect "$JOB" --json` on the pinned authority. Review the
job, attempt, generation and runner in `inspection.attempts`. Write the
following seven fields to a private file with mode 0600. Substitute the
actual IDs and numeric generation. Choose one audience and one scope that
the consumer understands. Use public labels only. TTL is 1 to 300 seconds.

```json
{
  "job": "<job ULID>",
  "attempt": "<attempt ULID>",
  "generation": 1,
  "runner": "<runner node ID>",
  "aud": "artifact-store",
  "scope": "read:results",
  "ttl": 60
}
```

The owner supplies the approval to `issue`. The consumer independently pins
the expected grant from trusted configuration. Never derive it from the
presented token. For a local round trip the same trusted file can serve both
roles.

```sh
grant="$state/grant.json"
out="$state/one-use.jwt"
node "$cli" issue "$state" "$grant" "$out"
node "$cli" consume "$state" "$grant" < "$out"
node "$cli" audit "$state"
```

Use a fresh destination in a private directory. The CLI creates it exclusively
with mode 0600. Stdout carries a receipt, never the token. Issuance commits
before file delivery. A failed write can leave an issued record without a
delivered token. The file remains sensitive until expiry. A later issue
command creates a new token with a new `jti`.

The stable `job_sub` includes the authority and job. The signed `sub`
adds the attempt. A replacement must get a new approval. Both issue and
consume query the pinned daemon and require an active job, open task,
current generation, expected runner and a running attempt without an end
time. Neither command accepts an asserted status. Consume checks the
signature against the pinned key, exact issuer, audience, scope, subject,
times, grant and local issuance record. A single successful redemption
commits before the caller can act. Treat any failure as a denial.

## Revoke and inspect

Each command below is independent. Use the receipt's `jti` to invalidate one
token, or block both existing tokens and future issues for an attempt or job.

```sh
node "$cli" revoke "$state" jti "$JTI"
node "$cli" revoke "$state" attempt "$ATTEMPT"
node "$cli" revoke "$state" job "$JOB"
node "$cli" audit "$state"
```

The SQLite transaction serializes revocation and redemption. The journal
records decisions, denial codes, identifiers and token digests. HMAC chaining
and a sealed head detect edits and truncation. Every operation rechecks
the entire journal. This suits a small local pilot. A compromised owner or a
rollback of the complete database can defeat these checks. The journal
cannot record failures that prevent opening or committing it.

A signature-only verifier cannot observe local revocation, replay or job
retirement. Use `consume` for these guarantees. The token is a bearer
credential. A consumer still needs an authenticated delivery channel and
must enforce the scope. The live Fabric check is a point-in-time observation.
It cannot atomically fence an external effect or undo a prior redemption.
No provider trust policy has been tested.

## Offline tests

```sh
node --test scripts/fleet_identity.test.mjs
FABRIC_IDENTITY_BIN="$PWD/target/debug/fabric" node --test scripts/fleet_identity.test.mjs
```

The first command uses a scripted authority. The second adds a real local
daemon, a temporary Git repository and the scripted Codex harness from
`zero-fleet-smoke.py`. It needs loopback access. It checks a successful
redemption while the job runs and denial of an unused token after completion.
See also [Fabric inspection](observability.md#inspect),
[ID token validation](https://openid.net/specs/openid-connect-core-1_0.html#IDTokenValidation)
and [JWT best practices](https://www.rfc-editor.org/rfc/rfc8725.html).
