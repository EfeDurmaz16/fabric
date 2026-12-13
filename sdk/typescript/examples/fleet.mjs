// Each invocation performs exactly one step. Read the returned plan or patch before approving.
import { fleet } from "@fabric-jobs/client/fleet";

const owner = fleet({ cwd: process.cwd(), binary: process.env.FABRIC_BIN || "fabric" });
const [step, id, ...args] = process.argv.slice(2);

async function main() {
  switch (step) {
    case "plan":
      return owner.plan(id, { agents: 2, model: process.env.FABRIC_MODEL });
    case "run":
      return owner.run({ approve: id });
    case "inspect":
      return owner.inspect(id);
    case "preview":
      return owner.preview({ batch: id, jobs: args });
    case "verify":
    case "apply": {
      const [approve, ...jobs] = args;
      return owner[step]({ batch: id, jobs }, { approve });
    }
    default:
      throw new Error("Choose plan, run, inspect, preview, verify or apply");
  }
}

console.log(JSON.stringify(await main(), null, 2));
