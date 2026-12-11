# Fabric attempt model gateway experiment

This private Node 24 staging module routes exactly the Codex model catalog and
Responses API. It is a diagnostic component for a Fabric recovery experiment.

```
Codex SDK
  -> Exact authority Sandbox HTTPS hostname
  -> Node HTTP ingress with an attempt bearer
  -> Local Fabric daemon admission on a private Unix socket
  -> Vercel AI Gateway with an authority credential
```

Run `node gateway-entry.mjs` in the authority with an existing Fabric model
gate enabled. The launcher reads `FABRIC_CAPSULE_MODEL_GATE_SOCKET`,
`FABRIC_MODEL_GATE_REGISTRY`, `VERCEL_OIDC_TOKEN`, and optionally
`FABRIC_MODEL_GATE_PUBLIC_HOST` with `FABRIC_MODEL_GATE_PORT` (default 8080).
Without a public host it binds to loopback. With a public host it expects the
trusted provider TLS front door for that exact `sb-*.vercel.run` hostname.
The upstream origin and paths are fixed and outbound redirects are rejected.

Each attempt has a fresh 32 byte random base64url bearer. The authority
stores only its SHA-256 digest in the model gate registry. An optional
launcher registry is a same-EUID mode 0700 directory containing mode 0600
regular files named by the lowercase digest. Write each record atomically
before model traffic, with `{job,node,attempt,operation}` taken from the
trusted driver. The daemon may resolve null attempt and operation to the
current Codex grant for that job and node. Registration after a negative
admission waits up to one second and the resumed request must still pass
atomic admission. The public handler accepts no registration or fencing
request and never takes job or worker identity from the client.

The daemon is the sole durable authority. It records each admitted upstream
send before Node starts it and refuses stale admissions. IPC uses one bounded
JSON line per connection on a private same-EUID Unix socket. Only the authority
holds the upstream credential. The fenced guest needs a deny-by-default egress
policy where the sole inference route is this authority, with the Fabric
transport allowed independently. A replacement receives a different scoped
bearer. The driver owns verification of the guest network policy and publishes
the exact ownership marker only after that verification.

GET catalog requests allow the pinned Codex client version query and ETag
validation. They complete on clean EOF or explicit bodyless 304. POST requests
complete only after the bounded SSE parser observes a matching terminal
Responses event and then a clean body EOF. An aborted stream, truncated
terminal frame, gateway failure, or ambiguous acknowledgement leaves the
durable request unsettled. The existing verified provider stop path remains
the fallback for ambiguous recovery. The handler streams without recording
payloads, headers or credentials and applies downstream backpressure.

`node --test *.test.mjs` uses mock upstream responses and local socket
fixtures. It tests the wire contract and rejection paths separately from
the real Fabric daemon and Vercel ingress, which belong to the controlled
integration fixture.

- [Vercel Codex gateway guide](https://vercel.com/academy/ai-gateway/codex-with-gateway)
- [Pinned Codex catalog request](https://github.com/openai/codex/blob/rust-v0.172.0/codex-rs/codex-api/src/endpoint/models.rs)
- [OpenAI Responses streaming events](https://developers.openai.com/api/reference/resources/responses/streaming-events)
