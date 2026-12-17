// A10 / decision 8/9 (npm-primary-distribution v0.3 §5.1/§5.9): the npm
// Windows platform package ships EXACTLY ONE executable — bin/ocrx.exe, the
// Vulkan build — plus the bundled loader and its license directory. These
// tests pin the package contract without packing anything.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { FILE_SETS, assertFileSet, assertSingleExecutable } from './build-platform-packages.mjs';

function stageWith(binFiles, dirs = []) {
  const stage = path.join(os.tmpdir(), `ocrx-pack-test-${process.pid}-${Math.random().toString(36).slice(2)}`);
  mkdirSync(path.join(stage, 'bin'), { recursive: true });
  for (const name of binFiles) writeFileSync(path.join(stage, 'bin', name), 'placeholder');
  for (const dir of dirs) mkdirSync(path.join(stage, dir), { recursive: true });
  return stage;
}

test('the win32 package contract carries the loader and its license dir', () => {
  const spec = FILE_SETS['win32-x64'];
  assert.ok(spec.requiredFiles.includes('bin/ocrx.exe'));
  assert.ok(spec.requiredFiles.includes('bin/vulkan-1.dll'), 'bundled loader is required');
  assert.ok(spec.requiredDirs.includes('licenses/vulkan-loader'));
});

test('the darwin package contract stays loader-free', () => {
  const spec = FILE_SETS['darwin-arm64'];
  assert.ok(!spec.requiredFiles.includes('bin/vulkan-1.dll'));
  assert.ok(!spec.requiredDirs.includes('licenses/vulkan-loader'));
});

test('exactly the one canonical executable passes', () => {
  const stage = stageWith(['ocrx.exe', 'pdfium.dll']);
  assertSingleExecutable('win32-x64', stage);
  rmSync(stage, { recursive: true, force: true });
});

test('a second ocrx executable is a packaging bug', () => {
  // The pre-A10 layout packaged bin/ocrx-vulkan.exe next to the CPU binary;
  // the launcher would keep running the stale CPU file.
  const stage = stageWith(['ocrx.exe', 'ocrx-vulkan.exe']);
  assert.throws(() => assertSingleExecutable('win32-x64', stage), /exactly the one executable/);
  rmSync(stage, { recursive: true, force: true });
});

test('a missing canonical executable fails loudly', () => {
  const stage = stageWith(['ocrx-cuda.exe']);
  assert.throws(() => assertSingleExecutable('win32-x64', stage), /ocrx\.exe/);
  rmSync(stage, { recursive: true, force: true });
});

test('darwin expects bin/ocrx without an extension', () => {
  const stage = stageWith(['ocrx']);
  assertSingleExecutable('darwin-arm64', stage);
  rmSync(stage, { recursive: true, force: true });
});

test('assertFileSet accepts a complete vulkan-era win32 stage', () => {
  const spec = FILE_SETS['win32-x64'];
  const stage = stageWith(
    spec.requiredFiles.filter((f) => f.startsWith('bin/')).map((f) => f.slice(4)),
    spec.requiredDirs,
  );
  writeFileSync(path.join(stage, 'LICENSE'), 'x');
  writeFileSync(path.join(stage, 'THIRD_PARTY_NOTICES.md'), 'x');
  writeFileSync(path.join(stage, 'SHA256SUMS'), 'x');
  assertFileSet('win32-x64', stage);
  rmSync(stage, { recursive: true, force: true });
});

test('assertFileSet rejects a CPU-era stage (no loader)', () => {
  const stage = stageWith(['ocrx.exe', 'pdfium.dll', 'msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll'], [
    'licenses/pdfium',
    'licenses/llama.cpp',
    'licenses/ms-vc-runtime',
  ]);
  writeFileSync(path.join(stage, 'LICENSE'), 'x');
  writeFileSync(path.join(stage, 'THIRD_PARTY_NOTICES.md'), 'x');
  writeFileSync(path.join(stage, 'SHA256SUMS'), 'x');
  assert.throws(() => assertFileSet('win32-x64', stage), /vulkan-1\.dll/);
  rmSync(stage, { recursive: true, force: true });
});
