// Run with Node 22. The route and its outbox belong to the application owner.
import { constants, closeSync, existsSync, linkSync, mkdtempSync, openSync, readFileSync, readSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import { pathToFileURL } from "node:url";
import { checkRequest, executeStep } from "./run.mjs";

const fields = (value, keys) => value && typeof value === "object" &&
  Object.keys(value).sort().join(",") === keys;
const nodeId = /^fab1[a-z2-7]{51}[aq]$/;
const jobId = /^[0-7][0-9A-HJKMNP-TV-Z]{25}$/;
const destinationId = /^[a-z][a-z0-9-]{0,47}$/;

// Retried delivery must observe either no file or one complete receipt.
// A create-only link compares concurrent deliveries without replacing anything.
function storeReceipt(outbox, receipt) {
  if (!jobId.test(receipt.child)) throw new Error("Invalid result job identity");
  const file = join(outbox, receipt.child + ".json");
  const bytes = Buffer.from(JSON.stringify(receipt) + "\n");
  const scratch = mkdtempSync(join(outbox, ".receipt-"));
  try {
    const staged = join(scratch, "receipt");
    writeFileSync(staged, bytes, { mode: 0o600, flag: "wx" });
    try {
      linkSync(staged, file);
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
      const fd = openSync(file, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
      try {
        // Bound reads to the exact receipt length plus one differing byte.
        const existing = Buffer.alloc(bytes.length + 1);
        const n = readSync(fd, existing);
        if (!bytes.equals(existing.subarray(0, n))) {
          throw new Error("Destination contains a different receipt for this job");
        }
      } finally {
        closeSync(fd);
      }
    }
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
}

export async function deliverStep(jobs, authority, trustedRoute, request, options) {
  if (!fields(request, "capability,destination,input,output,parent")) throw new Error("Invalid routed request");
  const { destination, ...step } = request;
  checkRequest(step);
  if (!fields(trustedRoute, "authority,capability,destination,input,outbox,parent,worker") ||
      !nodeId.test(authority) || trustedRoute.authority !== authority ||
      typeof trustedRoute.worker !== "string" || !nodeId.test(trustedRoute.worker) ||
      typeof destination !== "string" || !destinationId.test(destination) ||
      trustedRoute.destination !== destination ||
      trustedRoute.parent !== step.parent || trustedRoute.capability !== step.capability ||
      trustedRoute.input !== step.input || typeof trustedRoute.outbox !== "string" ||
      !isAbsolute(trustedRoute.outbox)) {
    throw new Error("Capability route denied");
  }
  const { worker, outbox } = trustedRoute;
  const route = [authority, destination];
  const receipt = await executeStep(jobs, worker, step, { ...options, route });
  storeReceipt(outbox, { ...receipt, authority, destination });
  return { status: "delivered" };
}

if (process.argv[1] && existsSync(process.argv[1]) && import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href) {
  const [socketPath, authority, routePath, requestPath, ...extra] = process.argv.slice(2);
  if (!socketPath || !authority || !routePath || !requestPath || extra.length) {
    throw new Error("Usage: node deliver.mjs SOCKET AUTHORITY OWNER-ROUTE.json REQUEST.json < token");
  }
  const { FabricJobs, NodeId } = await import("@fabric-jobs/client");
  const jobs = new FabricJobs({ socketPath, authority: NodeId.parse(authority), token: readFileSync(0, "utf8").trim() });
  const route = JSON.parse(readFileSync(routePath, "utf8"));
  const request = JSON.parse(readFileSync(requestPath, "utf8"));
  console.log(JSON.stringify(await deliverStep(jobs, authority, route, request)));
}
