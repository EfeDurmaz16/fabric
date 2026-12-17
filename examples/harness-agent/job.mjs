import { readFile, writeFile } from 'node:fs/promises';
import http from 'node:http';
import { join } from 'node:path';

// Regression fixtures adapted from EfeDurmaz16/capsule 3bc3ed3. The host
// validates bytes, never imports code supplied by an agent.
const azure = `function jobStatus(resource: AzureResource): JobRun["status"] {
  switch (resource.properties?.status ?? resource.properties?.runningStatus ?? resource.properties?.provisioningState) {
    case "Succeeded":
    case "Completed":
      return "succeeded";
    case "Failed":
      return "failed";
    case "Canceled":
    case "Stopped":
      return "cancelled";
    case "Pending":
      return "queued";
    case "Running":
    default:
      return "running";
  }
}
`;
const daytona = `function timeoutSeconds(timeoutMs?: number): number | undefined {
  return timeoutMs === undefined ? undefined : Math.floor(timeoutMs / 1000);
}
`;

export const tasks = [
  {
    file: 'azure.ts', input: azure,
    prompt: 'In azure.ts add exactly one case "Cancelled": immediately after case "Canceled": with the same indentation. Edit the file, preserve all other bytes. No tests. Reply OK.',
    expected: azure.replace('    case "Stopped":', '    case "Cancelled":\n    case "Stopped":'),
  },
  {
    file: 'daytona.ts', input: daytona,
    prompt: 'In daytona.ts replace Math.floor with Math.ceil so a partial second rounds up. Edit the file, preserve all other bytes. No tests. Reply OK.',
    expected: daytona.replace('Math.floor', 'Math.ceil'),
  },
];

function request(prompt, signal) {
  return new Promise((resolve, reject) => {
    const req = http.request({ socketPath: process.env.HARNESS_SOCKET, path: '/', method: 'POST', signal }, res => {
      let data = '';
      res.setEncoding('utf8');
      res.on('data', chunk => { data += chunk; });
      res.on('error', reject);
      res.on('end', () => res.statusCode === 200 ? resolve(data) : reject(new Error('Harness job rejected')));
    });
    req.on('error', reject);
    req.end(prompt);
  });
}

export async function runJob({ cwd, prompt, signal }, execute = request) {
  const task = tasks.find(t => t.prompt === prompt);
  if (!task || await readFile(join(cwd, task.file), 'utf8') !== task.input)
    throw new Error('Unexpected benchmark input');
  const output = await execute(prompt, signal);
  signal.throwIfAborted();
  if (output !== task.expected) throw new Error('Unexpected Codex patch for ' + task.file);
  await writeFile(join(cwd, task.file), output);
  return { text: 'Verified ' + task.file };
}

// Only the trusted parent owns the World and provider credentials. Accept
// exactly one request per fixed goal, never arbitrary paths or commands.
export function broker(execute, goals) {
  const pending = new Set(goals);
  return http.createServer(async (req, res) => {
    const abort = new AbortController();
    res.on('close', () => { if (!res.writableEnded) abort.abort(); });
    try {
      if (req.method !== 'POST' || req.url !== '/') throw new Error();
      let prompt = '';
      for await (const chunk of req) {
        prompt += chunk;
        if (prompt.length > 1024) throw new Error();
      }
      if (!pending.delete(prompt)) throw new Error();
      res.end(await execute(prompt, abort.signal));
    } catch {
      res.writeHead(400).end();
    }
  });
}
