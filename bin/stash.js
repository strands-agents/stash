#!/usr/bin/env node
// Runs the stash binary from the platform package that npm installed for this
// machine. The platform packages are the optionalDependencies of this package,
// which scripts/generate-npm-packages.mjs writes at release.
'use strict';
const { spawnSync } = require('node:child_process');
const { name, optionalDependencies = {} } = require('../package.json');

// "@strands-agents/stash-linux-x64-gnu" → "linux-x64-gnu"
const SUPPORTED = Object.keys(optionalDependencies).map((dep) => dep.slice(name.length + 1));
const INSTALL = 'https://github.com/strands-agents/stash/releases';

function platformKey() {
  const key = `${process.platform}-${process.arch}`;
  if (process.platform !== 'linux') return key;
  const glibc = process.report?.getReport?.().header?.glibcVersionRuntime;
  return `${key}-${glibc ? 'gnu' : 'musl'}`;
}

function fail(message) {
  console.error(`stash: ${message}`);
  process.exit(1);
}

const key = platformKey();
if (!SUPPORTED.includes(key)) {
  fail(`no binary for ${key}. Supported: ${SUPPORTED.join(', ') || 'none'}. See ${INSTALL}`);
}

let binary;
try {
  binary = require.resolve(`${name}-${key}/bin/stash`);
} catch {
  fail(`${name}-${key} is not installed. Reinstall without --omit=optional or --no-optional.`);
}

const result = spawnSync(binary, process.argv.slice(2), { stdio: 'inherit' });
if (result.error) throw result.error;
if (result.signal) process.kill(process.pid, result.signal);
process.exit(result.status ?? 1);
