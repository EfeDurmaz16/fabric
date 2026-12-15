import { constants } from 'node:fs';
import { open } from 'node:fs/promises';
import { isAbsolute } from 'node:path';

export async function privateFile(filename, maxSize, modeMask = 0o022) {
  if (typeof filename !== 'string' || !isAbsolute(filename)) throw new Error('An absolute operator file path is required');
  const handle = await open(filename, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const stat = await handle.stat();
    if (!stat.isFile() || stat.uid !== process.getuid() || (stat.mode & modeMask)
      || (modeMask === 0o077 && stat.nlink !== 1)
      || stat.size <= 0 || stat.size > maxSize) throw new Error('Invalid owned operator file or permissions');
    const buffer = Buffer.alloc(stat.size + 1);
    const { bytesRead } = await handle.read(buffer);
    if (bytesRead !== stat.size) throw new Error('Operator file changed during read');
    return buffer.subarray(0, stat.size);
  } finally {
    await handle.close();
  }
}

// Local checks can reject a bad configuration. Only Vercel can authorize the request.
function claimsOf(jwt, deadline) {
  try {
    if (typeof jwt !== 'string' || !/^[\w-]+\.[\w-]+\.[\w-]+$/.test(jwt)) throw new Error();
    const claims = JSON.parse(Buffer.from(jwt.split('.')[1], 'base64url'));
    if (!Number.isSafeInteger(claims.exp) || claims.exp * 1000 <= deadline
      || (claims.nbf !== undefined && (!Number.isSafeInteger(claims.nbf) || claims.nbf * 1000 > Date.now()))
      || typeof claims.aud !== 'string' || !claims.aud.trim()) throw new Error();
    return claims;
  } catch {
    throw new Error('Check OIDC format, audience and validity period');
  }
}

export async function checkWorkerCredentials({ config, expiresAtMs, env = process.env, privateGateway = false, drain = false }) {
  const { VERCEL_OIDC_TOKEN: token, CAPSULE_VERCEL_OIDC_TOKEN_FILE: file,
    CAPSULE_VERCEL_OIDC_POLICY_ID: policyId, CAPSULE_VERCEL_OIDC_AUDIENCE: audience } = env;
  const federated = file !== undefined;
  if (federated === (token !== undefined) || (!federated && policyId !== undefined)
    || (policyId !== undefined && !/^[\w-]+$/.test(policyId))) {
    throw new Error('Select exactly one Vercel compute credential and use a policy ID only with a CI token file');
  }
  let modelToken;
  if (!drain && config.codex && !privateGateway) {
    const key = env.AI_GATEWAY_API_KEY;
    if ((federated || key !== undefined) && (typeof key !== 'string' || !/^[\w-]{16,512}$/.test(key)
      || key === env.VERCEL_TOKEN)) throw new Error('A separate AI Gateway API key is required');
    // Compatibility for existing project-token routes only. Never use an exchanged bearer here.
    modelToken = key ?? token;
  }
  if (!federated) {
    const claims = claimsOf(token, Math.max(Date.now(), expiresAtMs) + 60_000);
    if (claims.owner_id !== config.account || claims.project_id !== config.project
      || claims.environment !== (config.environment ?? 'development')
      || (audience === undefined && (typeof claims.owner !== 'string' || !claims.owner))
      || claims.aud !== (audience ?? 'https://vercel.com/' + claims.owner)) {
      throw new Error('Vercel project scope or audience does not match');
    }
    return { federated, token, modelToken };
  }

  // A workload assertion covers just the exchange. Pin the issuer and audience
  // across rotations. The provider policy must also constrain the workload and project.
  let issuer;
  let expected = audience;
  const subjectToken = async () => {
    let jwt;
    try { jwt = (await privateFile(file, 64 * 1024, 0o077)).toString('utf8').trim(); }
    catch { throw new Error('An owner-only CI token file is required'); }
    const claims = claimsOf(jwt, Date.now());
    issuer ??= claims.iss;
    expected ??= claims.aud;
    if (typeof issuer !== 'string' || !issuer.trim() || claims.iss !== issuer || claims.aud !== expected) {
      throw new Error('CI token issuer or audience does not match');
    }
    return jwt;
  };
  await subjectToken();
  return { federated, subjectToken, policyId, modelToken };
}

export function workerConnections(bridge, config, auth, modelToken = auth.modelToken) {
  const binding = { account: config.account, project: config.project };
  if (auth.federated && (typeof bridge.createVercelOidcProvider !== 'function'
    || typeof bridge.vercelConnector !== 'function')) {
    throw new Error('Capsule bridge lacks renewable Vercel credentials');
  }
  let options;
  if (auth.federated) {
    const provider = bridge.createVercelOidcProvider({
      teamId: config.account, subjectToken: auth.subjectToken, policyId: auth.policyId,
    });
    const credentialProvider = {
      invalidate(rejectedToken) {
        provider.invalidate?.(rejectedToken);
      },
      async get(minValidityMs) {
        const value = await provider.get(minValidityMs);
        if (value === modelToken) throw new Error('Model and compute credentials must be distinct');
        return value;
      },
    };
    options = { binding, credentialProvider };
  } else {
    options = { binding, token: auth.token };
  }
  // Older static-only bridges predate the connector export.
  const connect = bridge.vercelConnector ? bridge.vercelConnector(options)
    : async () => ({ teamId: config.account, projectId: config.project, token: auth.token });
  return { options, connect };
}
