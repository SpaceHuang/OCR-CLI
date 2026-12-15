'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const { spawnSync } = require('child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const LAUNCHER = path.join(__dirname, '..', 'bin', 'ocrx.js');
const { EXIT_CODE_UNAVAILABLE, main, resolveLaunch } = require(LAUNCHER);

// Runs the launcher in a child process on a fake platform, by preloading a
// module that overrides process.platform / process.arch.
function runOnPlatform(platform, arch, args, cwd) {
  const preload = path.join(cwd, 'fake-platform.js');
  fs.writeFileSync(
    preload,
    `Object.defineProperty(process, 'platform', { value: ${JSON.stringify(platform)} });\n` +
      `Object.defineProperty(process, 'arch', { value: ${JSON.stringify(arch)} });\n`,
  );
  return spawnSync(process.execPath, ['--require', preload, LAUNCHER, ...args], { encoding: 'utf8' });
}

function makeTempDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ocrx-launcher-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function makeTree(dir, version) {
  // <dir>/launcher/bin            -> where the launcher would live
  // <dir>/launcher/node_modules/@ocrx/ocrx-win32-x64 -> nested platform package
  const bin = path.join(dir, 'launcher', 'bin');
  fs.mkdirSync(bin, { recursive: true });
  const pkg = path.join(dir, 'launcher', 'node_modules', '@ocrx', 'ocrx-win32-x64');
  fs.mkdirSync(path.join(pkg, 'bin'), { recursive: true });
  fs.writeFileSync(path.join(pkg, 'package.json'), JSON.stringify({ name: '@ocrx/ocrx-win32-x64', version }));
  fs.writeFileSync(path.join(pkg, 'bin', 'ocrx.exe'), '');
  return bin;
}

test('unsupported platform exits 78 and names the platform and the supported ones', () => {
  const result = resolveLaunch({ platform: 'linux', arch: 'x64', fromDir: __dirname });
  assert.equal(result.ok, false);
  assert.equal(result.code, EXIT_CODE_UNAVAILABLE);
  assert.match(result.lines.join('\n'), /linux-x64/);
  assert.match(result.lines.join('\n'), /win32-x64/);
  assert.match(result.lines.join('\n'), /darwin-arm64/);
});

test('missing platform package exits 78 and tells how to reinstall', () => {
  const result = resolveLaunch({ platform: 'win32', arch: 'x64', fromDir: __dirname });
  assert.equal(result.ok, false);
  assert.equal(result.code, EXIT_CODE_UNAVAILABLE);
  const text = result.lines.join('\n');
  assert.match(text, /@ocrx\/ocrx-win32-x64/);
  assert.match(text, /--include=optional/);
});

test('finds the binary in the nearest platform package', (t) => {
  const dir = makeTempDir(t);
  const bin = makeTree(dir, '0.2.0');
  const result = resolveLaunch({ platform: 'win32', arch: 'x64', fromDir: bin, expectedVersion: '0.2.0' });
  assert.equal(result.ok, true);
  assert.equal(result.binary, path.join(dir, 'launcher', 'node_modules', '@ocrx', 'ocrx-win32-x64', 'bin', 'ocrx.exe'));
  assert.deepEqual(result.lines, []);
});

test('warns on stderr when the platform package version differs', (t) => {
  const dir = makeTempDir(t);
  const bin = makeTree(dir, '0.1.0');
  const result = resolveLaunch({ platform: 'win32', arch: 'x64', fromDir: bin, expectedVersion: '0.2.0' });
  assert.equal(result.ok, true);
  assert.equal(result.lines.length, 1);
  assert.match(result.lines[0], /0\.1\.0/);
});

// Copies the launcher into an empty tree so nothing installed above the
// repository can satisfy the platform-package lookup.
function copyLauncherTo(dir) {
  const root = path.join(dir, 'ocrx');
  fs.mkdirSync(path.join(root, 'bin'), { recursive: true });
  fs.copyFileSync(LAUNCHER, path.join(root, 'bin', 'ocrx.js'));
  const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'package.json'), 'utf8'));
  delete pkg.optionalDependencies;
  fs.writeFileSync(path.join(root, 'package.json'), JSON.stringify(pkg));
  return path.join(root, 'bin', 'ocrx.js');
}

test('end to end: missing package writes to stderr only and exits 78', (t) => {
  const dir = makeTempDir(t);
  const launcher = copyLauncherTo(dir);
  const result = spawnSync(process.execPath, [launcher, 'version'], { encoding: 'utf8' });
  // This test tree has no platform package installed.
  assert.equal(result.status, EXIT_CODE_UNAVAILABLE);
  assert.equal(result.stdout, '');
  assert.match(result.stderr, /npm install -g @ocrx\/ocrx --include=optional/);
});

test('end to end: unsupported platform writes to stderr only and exits 78', (t) => {
  const dir = makeTempDir(t);
  const result = runOnPlatform('linux', 'x64', ['version'], dir);
  assert.equal(result.status, EXIT_CODE_UNAVAILABLE);
  assert.equal(result.stdout, '');
  assert.match(result.stderr, /linux-x64/);
});

test('main() returns 78 without starting anything on an unsupported platform', (t) => {
  const dir = makeTempDir(t);
  const script = path.join(dir, 'call-main.js');
  // Plain concatenation: a template literal would eat the backslashes in the
  // JSON-stringified path.
  fs.writeFileSync(
    script,
    "Object.defineProperty(process, 'platform', { value: 'linux' });\n" +
      "Object.defineProperty(process, 'arch', { value: 'x64' });\n" +
      "process.exitCode = require(" +
      JSON.stringify(LAUNCHER) +
      ").main(['version']);\n",
  );
  const result = spawnSync(process.execPath, [script], { encoding: 'utf8' });
  assert.equal(result.status, EXIT_CODE_UNAVAILABLE);
  assert.equal(result.stdout, '');
});
