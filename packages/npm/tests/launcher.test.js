'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawn, spawnSync } = require('node:child_process');
const { test } = require('node:test');
const { extractBinary } = require('../lib/archive');
const { TARGETS, cacheDir, ensureBinary, expectedDigest, resolveTarget } = require('../lib/launcher');
const { version } = require('../package.json');
const { isolatedEnv, releaseFiles, serve, tarGz, zip } = require('./support');

const REPO = path.join(__dirname, '..', '..', '..');
const BINARY = Buffer.from('#!/bin/sh\necho fake codechisel\n');


test('maps every supported platform to the asset name the release workflow builds', () => {
  const workflow = fs.readFileSync(path.join(REPO, '.github', 'workflows', 'release.yml'), 'utf8');
  const released = [...workflow.matchAll(/^\s+asset: (\S+)$/gm)].map((m) => m[1]).sort();
  assert.deepEqual(Object.values(TARGETS).sort(), released);
  assert.deepEqual(resolveTarget('win32', 'x64'), { asset: 'codechisel-x86_64-windows.zip', binary: 'codechisel.exe' });
  assert.deepEqual(resolveTarget('darwin', 'arm64'), { asset: 'codechisel-aarch64-macos.tar.gz', binary: 'codechisel' });
  assert.throws(() => resolveTarget('linux', 'ia32'), /no prebuilt binary for linux-ia32/);
});

test('caches under the per-user cache directory keyed by package version', () => {
  assert.equal(cacheDir({ XDG_CACHE_HOME: '/c' }, 'linux'), path.join('/c', 'codechisel', version));
  assert.equal(cacheDir({ LOCALAPPDATA: 'L' }, 'win32'), path.join('L', 'codechisel', 'cache', version));
});

test('reads sha256sum text and binary mode lines', () => {
  const digest = 'A'.repeat(64);
  assert.equal(expectedDigest(`${digest} *x.zip\r\n`, 'x.zip'), 'a'.repeat(64));
  assert.throws(() => expectedDigest(`${digest}  y.zip\n`, 'x.zip'), /no entry for x\.zip/);
});

test('downloads, verifies, installs, and then reuses the cached tar.gz binary', async () => {
  const asset = TARGETS['linux-x64'];
  const server = await serve(releaseFiles(asset, tarGz([{ name: './', type: '5' }, { name: './codechisel', data: BINARY }])));
  try {
    const env = isolatedEnv({ CODECHISEL_DOWNLOAD_BASE_URL: `${server.base}/` });
    const binPath = await ensureBinary({ env, platform: 'linux', arch: 'x64' });
    assert.equal(binPath, path.join(cacheDir(env, 'linux'), 'codechisel'));
    assert.deepEqual(fs.readFileSync(binPath), BINARY);
    if (process.platform !== 'win32') {
      assert.equal(fs.statSync(binPath).mode & 0o111, 0o111);
    }
    assert.equal(await ensureBinary({ env, platform: 'linux', arch: 'x64' }), binPath);
    assert.equal(server.hits[`/${asset}`], 1);
  } finally {
    await server.close();
  }
});

test('extracts codechisel.exe from the Windows zip and follows redirects', async () => {
  const asset = TARGETS['win32-x64'];
  const routes = releaseFiles(asset, zip([{ name: 'codechisel.exe', data: BINARY }]));
  routes[`/v/${asset}`] = routes[`/${asset}`];
  routes[`/${asset}`] = { redirect: `/v/${asset}` };
  const server = await serve(routes);
  try {
    const env = isolatedEnv({ CODECHISEL_DOWNLOAD_BASE_URL: server.base });
    const binPath = await ensureBinary({ env, platform: 'win32', arch: 'x64' });
    assert.equal(path.basename(binPath), 'codechisel.exe');
    assert.deepEqual(fs.readFileSync(binPath), BINARY);
  } finally {
    await server.close();
  }
});

for (const [label, listing] of [
  ['a checksum mismatch', { digest: 'f'.repeat(64) }],
  ['a missing checksum entry', { listedAs: 'some-other-asset.tar.gz' }],
]) {
  test(`fails closed on ${label} without installing anything`, async () => {
    const asset = TARGETS['linux-x64'];
    const server = await serve(releaseFiles(asset, tarGz([{ name: 'codechisel', data: BINARY }]), listing));
    try {
      const env = isolatedEnv({ CODECHISEL_DOWNLOAD_BASE_URL: server.base });
      await assert.rejects(ensureBinary({ env, platform: 'linux', arch: 'x64' }), /refusing to install/);
      assert.equal(fs.existsSync(cacheDir(env, 'linux')), false);
    } finally {
      await server.close();
    }
  });
}

test('a failed or incomplete checksum list stops before the archive download starts', async () => {
  const asset = TARGETS['linux-x64'];
  const routes = releaseFiles(asset, tarGz([{ name: 'codechisel', data: BINARY }]), { listedAs: 'other.zip' });
  const server = await serve(routes);
  try {
    const env = isolatedEnv({ CODECHISEL_DOWNLOAD_BASE_URL: server.base });
    await assert.rejects(ensureBinary({ env, platform: 'linux', arch: 'x64' }), /no entry for/);
    delete routes['/SHA256SUMS.txt'];
    await assert.rejects(ensureBinary({ env, platform: 'linux', arch: 'x64' }), /SHA256SUMS\.txt failed with HTTP 404/);
    assert.equal(server.hits[`/${asset}`], undefined);
  } finally {
    await server.close();
  }
});

test('rejects archives with traversal paths, absolute paths, or links (Zip Slip)', () => {
  const evil = [
    ['tar traversal', 'x.tar.gz', tarGz([{ name: 'codechisel', data: BINARY }, { name: '../../evil', data: BINARY }])],
    ['tar absolute', 'x.tar.gz', tarGz([{ name: '/etc/evil', data: BINARY }])],
    ['tar symlink', 'x.tar.gz', tarGz([{ name: 'codechisel', type: '2' }])],
    ['zip traversal', 'x.zip', zip([{ name: '..\\..\\evil.exe', data: BINARY }])],
    ['zip drive path', 'x.zip', zip([{ name: 'C:/Windows/evil.exe', data: BINARY }])],
  ];
  for (const [label, asset, archive] of evil) {
    assert.throws(() => extractBinary(archive, asset, 'codechisel'), /refusing/, label);
  }
  assert.throws(
    () => extractBinary(tarGz([{ name: 'README.md', data: BINARY }]), 'x.tar.gz', 'codechisel'),
    /does not contain codechisel/,
  );
});

test('refuses plain http downloads from non-loopback hosts', async () => {
  const env = isolatedEnv({ CODECHISEL_DOWNLOAD_BASE_URL: 'http://example.com/releases' });
  await assert.rejects(ensureBinary({ env, platform: 'linux', arch: 'x64' }), /refusing to download over http:/);
});

test('forwards arguments, stdin, stdout, and the exit code to the binary', () => {
  const script = 'process.stdin.pipe(process.stdout); process.stdin.on("end", () => { console.log(JSON.stringify(process.argv.slice(1))); process.exitCode = 7; });';
  const result = spawnSync(process.execPath, [path.join(__dirname, '..', 'bin', 'codechisel.js'), '-e', script, '--', 'a b', '--format', 'json'], {
    env: { ...process.env, CODECHISEL_BIN: process.execPath },
    input: 'from stdin\n',
    encoding: 'utf8',
  });
  assert.equal(result.status, 7, result.stderr);
  assert.equal(result.stdout, `from stdin\n${JSON.stringify(['a b', '--format', 'json'])}\n`);
});

test('the launcher exits 1 and never runs a binary whose checksum fails', async () => {
  const { asset } = resolveTarget();
  const server = await serve(releaseFiles(asset, tarGz([{ name: 'codechisel', data: BINARY }]), { digest: 'e'.repeat(64) }));
  try {
    const env = { ...process.env, ...isolatedEnv({ CODECHISEL_DOWNLOAD_BASE_URL: server.base }) };
    delete env.CODECHISEL_BIN;
    const child = spawn(process.execPath, [path.join(__dirname, '..', 'bin', 'codechisel.js'), '--version'], { env });
    let stderr = '';
    child.stderr.on('data', (chunk) => {
      stderr += chunk;
    });
    const status = await new Promise((resolve) => child.on('close', resolve));
    assert.equal(status, 1);
    assert.match(stderr, /checksum mismatch/);
  } finally {
    await server.close();
  }
});
