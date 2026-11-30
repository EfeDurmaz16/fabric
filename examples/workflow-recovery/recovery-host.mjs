import { getWorkflowRef } from "@workflow/vitest";
import { createWorld } from "@workflow/world-local";
import { getHookByToken, getRun, resumeHook, start } from "workflow/api";
import { setWorld } from "workflow/runtime";

if (!process.send || !process.env.WORKFLOW_LOCAL_DATA_DIR) {
  throw new Error("Start this fixture with IPC and a private WORKFLOW_LOCAL_DATA_DIR");
}

const bundle = new URL("./.workflow-vitest/combined.mjs", import.meta.url);
const { POST } = await import(bundle.href);
const world = createWorld({ dataDir: process.env.WORKFLOW_LOCAL_DATA_DIR });
world.registerHandler("__wkf_workflow_", POST);
setWorld(world);
await world.start();

async function call(request) {
  switch (request.method) {
    case "start": {
      const run = await start(getWorkflowRef("recoveryCoordinator"), request.args);
      return run.runId;
    }
    case "status":
      return getRun(request.runId).status;
    case "hook": {
      const hook = await getHookByToken(request.token);
      return hook.runId;
    }
    case "send": {
      const hook = await resumeHook(request.token, request.command);
      return hook.runId;
    }
    case "observe": {
      const reader = getRun(request.runId).getReadable({ startIndex: request.index }).getReader();
      try {
        const next = await reader.read();
        if (next.done) throw new Error("Workflow ended without the expected observation");
        return next.value;
      } finally {
        await reader.cancel();
      }
    }
    case "result":
      return getRun(request.runId).returnValue;
    default:
      throw new Error("Unknown Workflow test command");
  }
}

process.on("message", async (request) => {
  try {
    process.send({ id: request.id, value: await call(request) });
  } catch (error) {
    process.send({ id: request.id, error: error instanceof Error ? error.message : String(error) });
  }
});
process.on("disconnect", async () => {
  await world.close();
});
process.send({ ready: true });
