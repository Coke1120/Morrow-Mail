'use strict';

const { spawnSync } = require('node:child_process');
const path = require('node:path');

const checks = [
  ['check-release-preflight.js'],
  ['check-release-publication.js'],
  ['check-update-publisher.js'],
  ['check-changelog.js'],
  ['check-boot-path.js', '--shard', 'boot'],
];

for (const [script, ...args] of checks) {
  const started = Date.now();
  const result = spawnSync(process.execPath, [path.join(__dirname, script), ...args], {
    stdio: 'inherit',
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    console.error(`[release-gate] ${script} failed (${result.signal || result.status})`);
    process.exit(result.status || 1);
  }
  console.log(`[release-gate] ${script} (${Date.now() - started} ms)`);
}
