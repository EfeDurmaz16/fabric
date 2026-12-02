# Restore a Fabric checkpoint on a fresh Modal VM

Start a small Git workspace in Modal Sandbox A, stop it, then verify the
workspace in Sandbox B. Fabric captures and restores the checkpoint on your
local machine. The example uses the Modal SDK to create the VMs and copy the
fixture. No Codex login or private repository is needed.

## Run the workspace example

From a Fabric source checkout, use Git, Cargo with the repository toolchain,
Node.js 22 or newer, npm and tar. You also need local Modal credentials and a
Modal environment that can run VM Sandboxes. The script creates two short lived
CPU Sandboxes in that environment, which may incur Modal charges. It uses the
`fabric-checkpoint-demo` Modal app, creating it if needed. Each Sandbox has a
two minute maximum lifetime, with blocked network access and no attached
volumes or credentials.

```sh
cargo build --locked --target-dir target -p fabric-store --example modal_checkpoint
demo_dir="$(mktemp -d)"
cp examples/modal-checkpoint/demo.mjs "$demo_dir/"
npm --prefix "$demo_dir" install --no-save --package-lock=false modal@0.11.0
node "$demo_dir/demo.mjs" YOUR_MODAL_ENV "$PWD/target/debug/examples/modal_checkpoint"
```

Use your [Modal environment name](https://modal.com/docs/guide/environments)
in place of `YOUR_MODAL_ENV`. Configure credentials on the machine running the
script using the [Modal JavaScript SDK setup](https://modal.com/docs/sdk/js/latest/intro).
The script terminates both Sandboxes and removes temporary workspace data.
You can remove the temporary package directory at `$demo_dir` after the run.

The output reports both Sandbox IDs and the Fabric checkpoint ID. Sandbox A
must stop before B starts. Sandbox B must have a different ID and lack a marker
written to A outside the workspace. The script fails if Git HEAD, index
entries, dirty paths or the contents of the staged, unstaged and untracked
files differ. Success ends with
`Verified HEAD, index, dirty paths and file bytes on VM B.`

## What the earlier Codex experiment verified

In a separate live experiment, two turns in the same Codex conversation ran
shell commands on two different Modal VMs. After the first VM stopped, the
next turn found a file from the previous turn and recalled a value from the
conversation that was absent from the workspace. The Mac kept the Codex
session, ChatGPT sign in and model requests. The VMs ran the shell commands.
The experiment moved between turns.

That experiment used unpublished Fabric and Capsule branches. The public sample
above reproduces the workspace checkpoint portion with a Git fixture. The
public [`fabric codex-handoff` command](headless.md#continue-a-codex-thread-on-a-vercel-executor)
offers a Codex continuation path on Vercel.
