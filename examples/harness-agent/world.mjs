import { randomBytes } from 'node:crypto';
import { createWorld } from '@workflow/world-local';

// This disposable comparison never resumes across host restarts. The local
// World does not read WORKFLOW_ENCRYPTION_SECRET like InMemoryWorld does.
export function benchmarkWorld(dataDir) {
  const world = createWorld({ dataDir, recoverActiveRuns: false });
  const key = randomBytes(32);
  world.getEncryptionKeyForRun = async () => key;
  return world;
}
