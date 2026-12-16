#!/usr/bin/env node
'use strict';

// ocrx launcher: the `bin` entry of the `@ocrx/ocrx` npm package.
//
// npm installs the real binary through an optional platform package
// (@ocrx/ocrx-<os>-<arch>). This file finds it, starts it with the caller's
// argv, and passes stdio and the exit code through untouched. The launcher
// writes to stderr only: stdout belongs to the binary (`--report json`).
//
// Uses only APIs that exist since Node 12 so the package needs no `engines`.

const { spawn } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');

// sysexits EX_CONFIG: the environment is not usable (unsupported platform or
// missing binary package). The real CLI never exits with this value.
const EXIT_CODE_UNAVAILABLE = 78;

// `${process.platform}-${process.arch}` -> the package that carries the binary.
const PLATFORM_PACKAGES = {
  'win32-x64': '@ocrx/ocrx-win32-x64',
  'darwin-arm64': '@ocrx/ocrx-darwin-arm64',
};

// Windows exit codes at or above this value are NTSTATUS failure codes: the
// process died before reaching main (for example 0xC0000135, DLL not found).
const NTSTATUS_FAILURE = 0xc0000000;

const ISSUES_URL = 'https://github.com/SpaceHuang/OCR-CLI/issues';

function unsupportedPlatformLines(key) {
  return [
    `ocrx: this platform is not supported yet / 暂不支持此平台: ${key}`,
    'Supported / 当前支持: Windows x64 (win32-x64), Apple silicon Mac (darwin-arm64).',
    `Status and requests / 进度与反馈: ${ISSUES_URL}`,
  ];
}

function missingPackageLines(name) {
  return [
    `ocrx: the binary package for this platform is not installed / 未找到本机二进制包: ${name}`,
    'It is an optional dependency of the @ocrx/ocrx package and was skipped or failed during install.',
    'Fix / 修复: npm install -g @ocrx/ocrx --include=optional',
    'If it keeps happening, check / 仍然失败请检查: npm config get omit  (it must not list "optional").',
  ];
}

function launchFailureLines(detail) {
  return [
    `ocrx: the binary could not start / 二进制未能启动: ${detail}`,
    'Likely an incomplete install. Reinstall / 可能是安装不完整，请重新安装: npm install -g @ocrx/ocrx',
  ];
}

function loaderFailureLines(code) {
  return [
    `ocrx: the binary exited before doing any work / 二进制未能启动 (exit code ${code}, 0x${code.toString(16).toUpperCase()}).`,
    'Likely a missing runtime library or an incomplete install. Reinstall / 可能缺运行库或安装不完整，请重新安装: npm install -g @ocrx/ocrx',
  ];
}

// Every `node_modules` directory Node would search, nearest first.
function nodeModulesDirs(fromDir) {
  const dirs = [];
  let dir = fromDir;
  for (;;) {
    dirs.push(path.join(dir, 'node_modules'));
    const parent = path.dirname(dir);
    if (parent === dir) return dirs;
    dir = parent;
  }
}

function readJson(file) {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8'));
  } catch (error) {
    return null;
  }
}

// Nearest installed copy of `name`, looked up from `fromDir`.
function findPlatformPackage(name, fromDir) {
  const modules = nodeModulesDirs(path.dirname(fromDir));
  for (let index = 0; index < modules.length; index += 1) {
    const manifest = path.join(modules[index], name, 'package.json');
    if (!fs.existsSync(manifest)) continue;
    const pkg = readJson(manifest);
    return { dir: path.dirname(manifest), version: pkg ? pkg.version : null };
  }
  return null;
}

// Decides what to run. Pure lookup: no process is started here.
function resolveLaunch(options) {
  const platform = options.platform || process.platform;
  const arch = options.arch || process.arch;
  const fromDir = options.fromDir || __dirname;
  const key = `${platform}-${arch}`;
  const name = PLATFORM_PACKAGES[key];
  if (!name) {
    return { ok: false, code: EXIT_CODE_UNAVAILABLE, lines: unsupportedPlatformLines(key) };
  }
  const found = findPlatformPackage(name, fromDir);
  const binaryName = platform === 'win32' ? 'ocrx.exe' : 'ocrx';
  if (!found) {
    return { ok: false, code: EXIT_CODE_UNAVAILABLE, lines: missingPackageLines(name) };
  }
  const binary = path.join(found.dir, 'bin', binaryName);
  if (!fs.existsSync(binary)) {
    return { ok: false, code: EXIT_CODE_UNAVAILABLE, lines: missingPackageLines(name) };
  }
  const lines = [];
  if (options.expectedVersion && found.version && found.version !== options.expectedVersion) {
    lines.push(`ocrx: warning: ${name} is ${found.version} but ocrx is ${options.expectedVersion}`);
  }
  return { ok: true, binary, lines };
}

function signalExitCode(signal) {
  const number = signal ? os.constants.signals[signal] : 0;
  return number ? 128 + number : 1;
}

// The process died inside the loader, before reaching main.
function isLoaderFailure(code) {
  return code !== null && code >= NTSTATUS_FAILURE;
}

// Starts the binary. Returns undefined once it is running (the exit code
// arrives later), or EXIT_CODE_UNAVAILABLE if it could not be started at all.
function run(binary, argv) {
  let child;
  try {
    child = spawn(binary, argv, { stdio: 'inherit' });
  } catch (error) {
    // Node throws from spawn() for some failures (on Windows: the file is not
    // a runnable image); the others arrive later as an 'error' event.
    emit(launchFailureLines(error.message));
    return EXIT_CODE_UNAVAILABLE;
  }

  // Stay alive until the child has exited, so its exit code is the one the
  // caller sees and a Ctrl-C still lets ocrx shut down gracefully.
  // - Ctrl-C and terminal hangup reach the child directly (the terminal
  //   signals every process in the group). ocrx treats a second interrupt as
  //   "force quit", so the launcher must never repeat those signals.
  // - SIGTERM from a supervisor reaches the launcher alone, so it is
  //   forwarded. On Windows Node can only terminate a child outright, which
  //   would skip the graceful path, so nothing is forwarded there. Windows
  //   needs no cleanup of its own: libuv puts a non-detached child in a job
  //   object that is killed when this process goes away, for any exit.
  // - Nothing can run after a forced kill. On Windows the job object still
  //   ends the child; on POSIX the child is left running.
  process.on('SIGINT', () => {});
  process.on('SIGHUP', () => {});
  process.on('SIGTERM', () => {
    if (process.platform !== 'win32' && child.exitCode === null && child.signalCode === null) {
      child.kill('SIGTERM');
    }
  });

  let reported = false;
  child.on('error', (error) => {
    reported = true;
    emit(launchFailureLines(error.message));
    process.exit(EXIT_CODE_UNAVAILABLE);
  });
  child.on('close', (code, signal) => {
    if (!reported && isLoaderFailure(code)) {
      emit(loaderFailureLines(code));
    }
    process.exit(code !== null ? code : signalExitCode(signal));
  });
}

function emit(lines) {
  for (let index = 0; index < lines.length; index += 1) {
    process.stderr.write(`${lines[index]}\n`);
  }
}

function main(argv) {
  const own = readJson(path.join(__dirname, '..', 'package.json'));
  const launch = resolveLaunch({ expectedVersion: own ? own.version : null });
  if (!launch.ok) {
    emit(launch.lines);
    return launch.code;
  }
  emit(launch.lines);
  return run(launch.binary, argv || process.argv.slice(2));
}

module.exports = { EXIT_CODE_UNAVAILABLE, PLATFORM_PACKAGES, isLoaderFailure, main, resolveLaunch };

if (require.main === module) {
  const code = main();
  if (code !== undefined) {
    process.exit(code);
  }
}
