# Try placement on one laptop

Run `fabric demo` with the [source build](../../docs/start/install.md#build).
It starts two local workers and checks the actual placement of one job.
The agent is a built-in ACP stand-in. The v0.4.0 binaries predate this command.

## Run two jobs from source

From the root of a Fabric checkout on macOS or Linux, run:

```sh
bash examples/first-placement/run.sh
```

Install Git, Bash, `jq`, and Rust through [rustup](https://rustup.rs/) first. The checkout pins the Rust version. The first build downloads and compiles dependencies. After that, the demo takes a few seconds.

Fabric starts two local workers on loopback and submits two jobs with separate requirements. The tests worker has a dummy `TEST_SERVICE` secret, and the build worker has a dummy `BUILD_CACHE` secret. The job specs name requirements and leave the worker unpinned. The output shows the selected worker, the reason the other worker was ruled out, and the outcome of each job.

```text
Two workers are ready. Submitting two jobs without pinning either to a machine.
Run the tests: succeeded
  Worker: tests
  Reason: the other worker cannot resolve TEST_SERVICE.
Build the project: succeeded
  Worker: build
  Reason: the other worker cannot resolve BUILD_CACHE.
```

The node, placement decision, and job journal are real. A local ACP fixture stands in for the model. No cloud account or model login is required. The script uses fresh state and stops both nodes on exit.

To run a real turn locally, follow [Two jobs with Codex](../../README.md#try-two-jobs-with-codex). To set up your own workers, see the [managed jobs guide](../../docs/guides/managed-jobs.md#run-on-a-paired-runner-and-disconnect) and [placement rules](../../docs/adr/0026-resource-placement.md).
