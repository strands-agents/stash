#!/usr/bin/env node
// Builds the npm packages of a release, as napi-rs does for strands-agents/shell:
//
// - writes npm/<platform>/ for each entry of TARGETS: a package.json with the
//   os/cpu/libc that npm matches the machine against, bin/stash, LICENSE,
//   NOTICE, and the THIRD_PARTY_LICENSES of the archive;
// - stamps <version> into the root package.json, and sets its
//   optionalDependencies to the platform packages at exactly that version.
//
// Usage: node scripts/generate-npm-packages.mjs <version> <artifacts-dir>
//
// <artifacts-dir> holds, for each target, the release archive
// stash-<target>.tar.gz (as release.yml builds it) or a bare stash-<target>
// binary. A target without one fails the script, so a release can never
// publish a main package that lists a platform package it did not build.
//
// The script edits the root package.json in place. After a local run,
// `git checkout package.json` restores it.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// npm platform suffix → Rust target that release.yml builds, and npm's selectors.
const TARGETS = {
  'linux-x64-gnu': { target: 'x86_64-unknown-linux-gnu', os: 'linux', cpu: 'x64', libc: 'glibc', label: 'Linux x64 (glibc)' },
  'linux-arm64-gnu': { target: 'aarch64-unknown-linux-gnu', os: 'linux', cpu: 'arm64', libc: 'glibc', label: 'Linux arm64 (glibc)' },
  'darwin-arm64': { target: 'aarch64-apple-darwin', os: 'darwin', cpu: 'arm64', label: 'macOS arm64 (Apple silicon)' },
};

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const NPM_DIR = path.join(ROOT, 'npm');

function fail(message) {
  console.error(`generate-npm-packages: ${message}`);
  process.exit(1);
}

const args = process.argv.slice(2);
if (args.length !== 2) fail('usage: node scripts/generate-npm-packages.mjs <version> <artifacts-dir>');
const [version, artifactsArg] = args;
if (!/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(version)) fail(`not a version: ${version}`);
const artifactsDir = path.resolve(artifactsArg);

const rootPath = path.join(ROOT, 'package.json');
const root = JSON.parse(fs.readFileSync(rootPath, 'utf8'));
// npm adds LICENSE and README.md to a package by itself, but not NOTICE.
const LEGAL_FILES = ['LICENSE', 'NOTICE'];

// Returns the stash binary for `target`, and the third-party licenses of an
// archive, extracted into `tmp`; a bare binary has no licenses file. Returns
// undefined when there is neither.
function findBinary(target, tmp) {
  const archive = path.join(artifactsDir, `stash-${target}.tar.gz`);
  if (fs.existsSync(archive)) {
    // release.yml archives these files under stash-<target>/.
    execFileSync('tar', ['-xzf', archive, '-C', tmp, `stash-${target}/stash`, `stash-${target}/THIRD_PARTY_LICENSES`]);
    const dir = path.join(tmp, `stash-${target}`);
    return { binary: path.join(dir, 'stash'), licenses: path.join(dir, 'THIRD_PARTY_LICENSES') };
  }
  const bare = path.join(artifactsDir, `stash-${target}`);
  if (fs.existsSync(bare) && fs.statSync(bare).isFile()) return { binary: bare };
  return undefined;
}

fs.rmSync(NPM_DIR, { recursive: true, force: true });
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'stash-npm-'));
const optionalDependencies = {};
try {
  for (const [suffix, t] of Object.entries(TARGETS)) {
    const name = `${root.name}-${suffix}`;
    optionalDependencies[name] = version;

    const found = findBinary(t.target, tmp);
    if (!found) fail(`no stash-${t.target}.tar.gz or stash-${t.target} in ${artifactsDir}`);
    const { binary, licenses } = found;

    const dir = path.join(NPM_DIR, suffix);
    fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
    fs.copyFileSync(binary, path.join(dir, 'bin', 'stash'));
    fs.chmodSync(path.join(dir, 'bin', 'stash'), 0o755);
    for (const file of LEGAL_FILES) fs.copyFileSync(path.join(ROOT, file), path.join(dir, file));
    if (licenses) fs.copyFileSync(licenses, path.join(dir, 'THIRD_PARTY_LICENSES'));

    const pkg = {
      name,
      version,
      description: `The stash binary for ${t.label}. Install ${root.name} instead.`,
      license: root.license,
      repository: { ...root.repository, directory: `npm/${suffix}` },
      homepage: root.homepage,
      bugs: root.bugs,
      publishConfig: root.publishConfig,
      os: [t.os],
      cpu: [t.cpu],
      ...(t.libc && { libc: [t.libc] }),
      files: ['bin/stash', ...LEGAL_FILES, ...(licenses ? ['THIRD_PARTY_LICENSES'] : [])],
      preferUnplugged: true,
    };
    fs.writeFileSync(path.join(dir, 'package.json'), `${JSON.stringify(pkg, null, 2)}\n`);
    console.log(`wrote npm/${suffix} (${name}@${version})`);
  }
} finally {
  fs.rmSync(tmp, { recursive: true, force: true });
}

root.version = version;
root.optionalDependencies = optionalDependencies;
fs.writeFileSync(rootPath, `${JSON.stringify(root, null, 2)}\n`);
console.log(`stamped ${root.name}@${version} with ${Object.keys(optionalDependencies).length} optionalDependencies`);
