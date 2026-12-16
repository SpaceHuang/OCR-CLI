'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');

const LAUNCHER = path.join(__dirname, '..', 'bin', 'ocrx.js');
const { EXIT_CODE_UNAVAILABLE, PLATFORM_PACKAGES, isLoaderFailure, main, resolveLaunch } = require(LAUNCHER);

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

test('loader failure is an NTSTATUS exit code: at or above 0xC0000000, nothing else', () => {
  assert.equal(isLoaderFailure(0xc0000135), true); // DLL not found
  assert.equal(isLoaderFailure(0xc0000000), true);
  assert.equal(isLoaderFailure(0xbfffffff), false);
  assert.equal(isLoaderFailure(130), false);
  assert.equal(isLoaderFailure(78), false);
  assert.equal(isLoaderFailure(0), false);
  assert.equal(isLoaderFailure(null), false);
});

function waitFor(predicate, timeoutMs) {
  const limit = Date.now() + (timeoutMs || 15000);
  return new Promise((resolve, reject) => {
    const poll = () => {
      if (predicate()) return resolve();
      if (Date.now() > limit) return reject(new Error('timed out waiting'));
      setTimeout(poll, 100);
    };
    poll();
  });
}

function isRunning(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code !== 'ESRCH';
  }
}

// Makes `file` a runnable copy of the Node running the tests, so a test can
// script whatever the real binary would do. A hard link when possible: the
// Node image is tens of megabytes.
function linkNode(file) {
  try {
    fs.linkSync(process.execPath, file);
  } catch (error) {
    fs.copyFileSync(process.execPath, file);
  }
}

// A launcher tree for the real platform: the launcher plus a platform package
// whose binary is `binary` (not created; the test decides what it is).
function makeLauncherTree(t) {
  const dir = makeTempDir(t);
  const name = PLATFORM_PACKAGES[`${process.platform}-${process.arch}`];
  const binDir = path.join(dir, 'launcher', 'bin');
  fs.mkdirSync(binDir, { recursive: true });
  fs.copyFileSync(LAUNCHER, path.join(binDir, 'ocrx.js'));
  const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, '..', 'package.json'), 'utf8'));
  delete pkg.optionalDependencies;
  fs.writeFileSync(path.join(dir, 'launcher', 'package.json'), JSON.stringify(pkg));
  const packageDir = path.join(dir, 'launcher', 'node_modules', name);
  fs.mkdirSync(path.join(packageDir, 'bin'), { recursive: true });
  fs.writeFileSync(path.join(packageDir, 'package.json'), JSON.stringify({ name, version: pkg.version }));
  return { dir, launcher: path.join(binDir, 'ocrx.js'), binary: path.join(packageDir, 'bin', process.platform === 'win32' ? 'ocrx.exe' : 'ocrx') };
}

// Starts the fake binary, which records its PID and then idles. `onSignal` is
// JS the binary runs when it receives SIGTERM; null leaves the signal at its
// default, so the binary dies from it.
function startIdlingBinary(t, launcher, binary, pidFile, onSignal) {
  linkNode(binary);
  const script =
    'require(\'fs\').writeFileSync(' + JSON.stringify(pidFile) + ', String(process.pid));' +
    (onSignal ? 'process.on(\'SIGTERM\', function () { ' + onSignal + ' });' : '') +
    'setInterval(function () {}, 1000);';
  const child = spawn(process.execPath, [launcher, '-e', script], { stdio: 'ignore' });
  t.after(() => child.kill('SIGKILL'));
  return waitFor(() => fs.existsSync(pidFile)).then(() => ({ child, pid: Number(fs.readFileSync(pidFile, 'utf8')) }));
}

test('argv, stdio and the exit code pass through untouched', (t) => {
  const { launcher, binary } = makeLauncherTree(t);
  linkNode(binary);
  const result = spawnSync(
    process.execPath,
    [launcher, '-e', "process.stdout.write('out'); process.stderr.write('err'); process.exit(130)"],
    { encoding: 'utf8' },
  );
  assert.equal(result.status, 130);
  assert.equal(result.stdout, 'out');
  assert.equal(result.stderr, 'err');
});

test('a binary that cannot be started exits 78 with a reinstall hint', (t) => {
  const { launcher, binary } = makeLauncherTree(t);
  fs.writeFileSync(binary, 'this file is not an executable\n');
  const result = spawnSync(process.execPath, [launcher, 'version'], { encoding: 'utf8' });
  assert.equal(result.status, EXIT_CODE_UNAVAILABLE);
  assert.equal(result.stdout, '');
  assert.match(result.stderr, /npm install -g @ocrx\/ocrx/);
});

test('Windows: the launcher dying for any reason ends the binary too', { skip: process.platform !== 'win32' }, async (t) => {
  const { dir, launcher, binary } = makeLauncherTree(t);
  const pidFile = path.join(dir, 'binary.pid');
  const { child, pid } = await startIdlingBinary(t, launcher, binary, pidFile, '');
  assert.equal(isRunning(pid), true);
  // The hardest kill there is: no signal handler in the launcher can run.
  child.kill('SIGKILL');
  await waitFor(() => !isRunning(pid));
});

// These two cover the launcher's forwarding only. The real ocrx is covered
// by the macOS scan test in the requirement, not by this fake.
test('POSIX: SIGTERM sent to the launcher alone reaches the binary, whose exit code is passed through', { skip: process.platform === 'win32' }, async (t) => {
  const { dir, launcher, binary } = makeLauncherTree(t);
  const pidFile = path.join(dir, 'binary.pid');
  // What ocrx does once SIGTERM takes its cancel path: exit 130.
  const { child } = await startIdlingBinary(t, launcher, binary, pidFile, 'process.exit(130);');
  const closed = new Promise((resolve) => child.on('close', (code) => resolve(code)));
  child.kill('SIGTERM');
  assert.equal(await closed, 130);
});

test('POSIX: a binary that dies from the forwarded SIGTERM makes the launcher exit 143', { skip: process.platform === 'win32' }, async (t) => {
  const { dir, launcher, binary } = makeLauncherTree(t);
  const pidFile = path.join(dir, 'binary.pid');
  const { child } = await startIdlingBinary(t, launcher, binary, pidFile, null);
  const closed = new Promise((resolve) => child.on('close', (code) => resolve(code)));
  child.kill('SIGTERM');
  assert.equal(await closed, 143);
});
