import { createModelGateIpc } from "./model-gate-ipc.mjs";
import { registeredModelGate } from "./model-gate-registry.mjs";
import { createModelGateway } from "./model-gateway.mjs";
import { modelGatewayHttp } from "./loopback-adapter.mjs";

const publicHost = process.env.FABRIC_MODEL_GATE_PUBLIC_HOST;
const port = Number(process.env.FABRIC_MODEL_GATE_PORT ?? "8080");
const upstreamToken = process.env.VERCEL_OIDC_TOKEN;
if (!Number.isInteger(port) || port < 1024 || port > 65535
  || !upstreamToken || !/^[A-Za-z0-9._~+/=-]{1,16384}$/.test(upstreamToken)) {
  throw new Error("model gateway listener or trusted upstream credential is unavailable");
}
const ipc = createModelGateIpc();
const directory = process.env.FABRIC_MODEL_GATE_REGISTRY;
const gate = directory ? registeredModelGate(ipc, { directory }) : ipc;
const handle = createModelGateway({ gate, upstreamAuthorization: () => upstreamToken });
modelGatewayHttp(handle, { publicHost }).listen(port);
