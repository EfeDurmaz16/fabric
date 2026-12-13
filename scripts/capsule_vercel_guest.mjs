import net from 'node:net';
import readline from 'node:readline';
import { once } from 'node:events';

const port = Number(process.argv[2]);
if (!Number.isInteger(port) || port < 1024 || port > 65535) process.exit(2);

const socket = net.createConnection({ host: '127.0.0.1', port, allowHalfOpen: true });
socket.setNoDelay(true);
const input = readline.createInterface({ input: process.stdin, terminal: false, crlfDelay: Infinity });
const failure = () => {
  process.exitCode = 1;
  input.close();
  process.stdin.destroy();
  socket.destroy();
};
socket.on('error', failure);
process.stdout.on('error', failure);
socket.on('end', () => process.stdout.write('E\n'));
socket.on('close', () => {
  input.close();
  process.stdin.destroy();
});

try {
  await once(socket, 'connect');
  process.stdout.write('R\n');
  socket.on('data', chunk => {
    for (let offset = 0; offset < chunk.length; offset += 8192) {
      const data = chunk.subarray(offset, offset + 8192).toString('base64');
      if (!process.stdout.write('D' + data + '\n')) {
        socket.pause();
        process.stdout.once('drain', () => socket.resume());
      }
    }
  });
  for await (const line of input) {
    if (!/^D[A-Za-z0-9+/]+={0,2}$/.test(line) || line.length > 10925) throw new Error();
    const bytes = Buffer.from(line.slice(1), 'base64');
    if (!socket.write(bytes)) await once(socket, 'drain');
  }
  socket.end();
} catch {
  failure();
}
