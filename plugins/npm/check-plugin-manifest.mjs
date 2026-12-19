#!/usr/bin/env node
// Manifest checker for @ocrx/dsh (invoked by scripts/test-release-scripts.sh).
// Keeps the frozen manifest contract in one executable place: engines window,
// nested dsh.bundle shape (stage-0 spike finding), platforms, exact
// optionalDependencies pins (D-3), public publishConfig, and the no-build-
// scripts policy (requirement §5.3.2 / pnpm allowBuilds).
//
// Usage:
//   node check-plugin-manifest.mjs <manifest.json> [expected-version]
// With `expected-version` (release BLOCK-1 gate): the plugin's own version
// AND every platform pin must equal it exactly — a plugin at 0.2.1 still
// depending on 0.2.0 platform packages would otherwise only fail at the
// tag's publish preflight (after the GitHub Release already exists).
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';

const manifest = JSON.parse(readFileSync(process.argv[2] ?? '', 'utf8'));
const expectedVersion = process.argv[3];
assert.equal(manifest.name, '@ocrx/dsh');
assert.equal(manifest.main, 'lib/index.js');
assert.equal(manifest.exports['.'].default, './lib/index.js');
// Decision 3 (npm-primary-distribution v0.3 §8): the engines window widened
// to the whole 0.2/0.3 line after the DSH 0.3.0-rc.2 load-smoke precondition.
assert.equal(manifest.engines.dsh, '>=0.2.2-rc.5 <0.4.0-0');
assert.equal(manifest.dsh.bundle.patch, './cordis.patch.yml');
assert.deepEqual(manifest.dsh.bundle.platforms, ['win32', 'darwin']);
assert.equal(manifest.publishConfig.access, 'public');
assert.equal(manifest.peerDependencies['@deepseek-ai/dsh'], '*');
if (expectedVersion) {
  assert.equal(
    manifest.version,
    expectedVersion,
    `plugin version must equal the release version ${expectedVersion}`,
  );
}
for (const [name, pin] of Object.entries(manifest.optionalDependencies)) {
  assert.match(pin, /^[0-9]+\.[0-9]+\.[0-9]+$/, `optionalDependencies pins must be exact, got ${pin}`);
  if (expectedVersion) {
    assert.equal(
      pin,
      expectedVersion,
      `${name} must pin the release version ${expectedVersion} (found ${pin})`,
    );
  }
}
const scripts = Object.keys(manifest.scripts ?? {});
for (const banned of ['preinstall', 'install', 'postinstall', 'prepack', 'prepare']) {
  assert.ok(!scripts.includes(banned), `no ${banned} script allowed`);
}
assert.ok((manifest.files ?? []).includes('cordis.patch.yml'), 'cordis.patch.yml must ship');
console.log(`manifest ok: ${manifest.name} ${manifest.version}`);
