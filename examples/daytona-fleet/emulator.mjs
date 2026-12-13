// A local control plane for the pinned Daytona client. No toolbox or command execution.
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:http';

const collection = '/api/sandbox';
const isText = value => typeof value === 'string' && value.trim().length > 0;
const isLabels = labels => labels && typeof labels === 'object' &&
  !Array.isArray(labels) && Object.values(labels).every(value => typeof value === 'string');

export async function startEmulator() {
  const records = new Map();
  const events = [];
  let sequence = 0;
  const server = createServer(async (request, response) => {
    const { method, headers } = request;
    const path = request.url.split('?')[0];
    const send = (status, body, record) => {
      const event = { method, path, status };
      if (record) Object.assign(event, { id: record.id, state: record.state, target: record.target });
      events.push(event);
      response.writeHead(status, { 'content-type': 'application/json' });
      response.end(JSON.stringify(body));
    };
    if (headers.host !== authority || headers.authorization !== 'Bearer local-emulator-key') {
      return send(401, { message: 'Invalid fixture credentials' });
    }
    try {
      const params = new URL(request.url, origin).searchParams;
      if (method === 'GET' && path === collection) {
        if ([...params.keys()].some(key => !['labels', 'limit', 'cursor'].includes(key))) {
          return send(400, { message: 'Unsupported filter' });
        }
        const labels = JSON.parse(params.get('labels') ?? '{}');
        const cursor = Number(params.get('cursor') ?? 0);
        const limit = Number(params.get('limit') ?? 100);
        if (!isLabels(labels) || !Number.isSafeInteger(cursor) || cursor < 0 ||
            !Number.isSafeInteger(limit) || limit < 1 || limit > 100) {
          return send(400, { message: 'Invalid list query' });
        }
        const matches = [...records.values()].filter(record =>
          Object.entries(labels).every(([key, value]) => record.labels[key] === value));
        const next = cursor + limit;
        return send(200, {
          items: matches.slice(cursor, next),
          nextCursor: next < matches.length ? String(next) : null,
        });
      }
      if (params.size) return send(400, { message: 'Unexpected query' });
      if (method === 'POST' && path === collection) {
        let body = '';
        request.setEncoding('utf8');
        for await (const chunk of request) {
          body += chunk;
          if (body.length > 65536) return send(413, { message: 'Request too large' });
        }
        const { name, snapshot, target, labels } = JSON.parse(body);
        if (![name, snapshot, target].every(isText) || !isLabels(labels)) {
          return send(400, { message: 'Expected a named snapshot, target and labels' });
        }
        if ([...records.values()].some(record => record.name === name)) {
          return send(409, { message: 'Sandbox name in use' });
        }
        const id = createHash('sha256').update(JSON.stringify([name, target, ++sequence])).digest('hex').slice(0, 32);
        const record = { id, name, snapshot, target, labels, state: 'started', toolboxProxyUrl: origin + '/toolbox' };
        records.set(id, record);
        return send(201, record, record);
      }
      const stoppedId = /^\/api\/sandbox\/([a-f0-9]{32})\/stop$/.exec(path)?.[1];
      if (method === 'POST' && stoppedId) {
        const record = records.get(stoppedId);
        if (!record) return send(404, { message: 'Sandbox not found' }, { id: stoppedId });
        record.state = 'stopped';
        return send(200, record, record);
      }
      const id = /^\/api\/sandbox\/([a-f0-9]{32})$/.exec(path)?.[1];
      if (id && (method === 'GET' || method === 'DELETE')) {
        const record = records.get(id);
        if (!record) return send(404, { message: 'Sandbox not found' }, { id });
        if (method === 'GET') return send(200, record, record);
        records.delete(id);
        return send(204, undefined, record);
      }
      // Unknown routes must never look like evidence of deletion.
      return send(405, { message: 'Unsupported fixture route' });
    } catch {
      return send(400, { message: 'Malformed request' });
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const authority = '127.0.0.1:' + server.address().port;
  const origin = 'http://' + authority;
  function inject(id, method) {
    const record = records.get(id);
    if (!record) throw new Error('Unknown fixture sandbox');
    if (method === 'STOP') record.state = 'stopped';
    else records.delete(id);
    events.push({ method, path: collection + '/' + id, status: 204, id,
      target: record.target, state: method === 'STOP' ? 'stopped' : 'deleted' });
  }
  return {
    origin, events, count: () => records.size,
    stop: id => inject(id, 'STOP'), remove: id => inject(id, 'REMOVE'),
    async close() {
      server.close();
      await once(server, 'close');
    },
  };
}
