# Route tools and carry a native build output between Hands

Run the same WebAssembly module before and after packaging. The first call stays in the host and needs no worker. A native Node process builds a Brotli artifact in a temporary directory. Fabric releases that directory before an isolated Linux container starts, restores the artifact and checks the result.

The example uses the [Fabric resolver](../../sdk/typescript/src/harness.ts) and [Capsule Hand leases](https://github.com/EfeDurmaz16/capsule/tree/6a779d5bef048654715522adf7a7fe519a8b6f2a/examples/nanocode-hands). Capsule separately exercises the pinned Rust Nanocode HandProvider. This example calls its TypeScript adapter directly. It does not register a Nanocode HandHost, run a model or move a conversation.

For a real Nanocode runtime and an optional E2B to Daytona handoff, see the [two process session example](session/). It supports scripted responses and optional model inference.

## Run from the Fabric root

Use Node 22 or newer, Bun, pnpm 10.32.1 and Docker with Linux containers. Both providers are local. There are no cloud calls. Use a separate Capsule checkout.

```sh
(cd sdk/typescript && bun install --frozen-lockfile && bun run build)
git clone https://github.com/EfeDurmaz16/capsule.git ../capsule-hands
git -C ../capsule-hands checkout 6a779d5bef048654715522adf7a7fe519a8b6f2a
(cd ../capsule-hands && pnpm install --frozen-lockfile && pnpm --filter '@capsule-sdk/ai...' run build)
docker pull node:22-alpine
CAPSULE_PROVIDERS="$PWD/../capsule-hands/packages/ai/dist/fleet.js" node examples/nanocode-hands/demo.mjs
```

Run the independent tests with a C compiler and the built Fabric SDK.

```sh
node --test examples/nanocode-hands/*.test.mjs
```

## Trust and recovery

- The host registers known operations. A workspace implementation takes precedence. Native operations require explicit capability tags. The resolver selects eligible capacity within its configured budget. A timeout or ambiguous command failure never causes a rerun.
- The host authorizes before placement, before native execution and before each restore write. Reserve each pool for one trusted namespace. Await all active calls before closing. Use a fresh target and discard it on error.
- Keep the digest from capture on a trusted channel. Restore verifies the session, source epoch, exact path list, archive digest and every SHA-256 before writing. No snapshot contains a VM, process, credential store or model state.
- Only transfer known public outputs. The path filter is not a content scanner. Limit inputs before parsing. Source reads must be quiescent and bounded. Both file callbacks must prevent symlink traversal. The demo uses one fixed filename in private directories. The manifest supports 32 files and 4 MiB of raw bytes in memory.
- The compiler test moves a native object between directories on the same ABI. The end-to-end example moves a portable asset to Docker. Neither establishes cross-cloud recovery or deployment readiness.
