import assert from 'node:assert/strict';
import { resolve } from 'node:path';

const legacy = process.argv[2] === '7.0.2';
const { API } = await import(legacy ? 'tsover/unstable/sync' : 'tsover/sync');
const api = new API();
try {
  const params = { openProjects: [resolve('tsconfig.json')] };
  const snapshot = legacy ? api.updateSnapshot(params) : api.createSnapshot(params);
  const diagnostics = snapshot.getProjects()[0].program.getSemanticDiagnostics();
  assert.deepEqual(
    diagnostics.map((d) => d.code),
    [],
  );
} finally {
  api.close();
}
