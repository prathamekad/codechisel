'use strict';

const crypto = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const https = require('node:https');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { extractBinary } = require('./archive');
const { version } = require('../package.json');

const RELEASES = 'https://github.com/prathamekad/codechisel/releases/download';
const CHECKSUMS = 'SHA256SUMS.txt';
const MAX_REDIRECTS = 5;
const MAX_DOWNLOAD_BYTES = 100 * 1024 * 1024;
const TIMEOUT_MS = 60_000;
const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]']);

/** `${process.platform}-${process.arch}` -> GitHub Release asset name. */
const TARGETS = {
  'linux-x64': 'codechisel-x86_64-linux.tar.gz',
  'linux-arm64': 'codechisel-aarch64-linux.tar.gz',
  'darwin-arm64': 'codechisel-aarch64-macos.tar.gz',
  'darwin-x64': 'codechisel-x86_64-macos.tar.gz',
  'win32-x64': 'codechisel-x86_64-windows.zip',
};

function resolveTarget(platform = process.platform, arch = process.arch) {
  const asset = TARGETS[`${platform}-${arch}`];
  if (!asset) {
    throw new Error(
      `no prebuilt binary for ${platform}-${arch}; build from source: https://github.com/prathamekad/codechisel#install--build`,
    );
  }
  return { asset, binary: platform === 'win32' ? 'codechisel.exe' : 'codechisel' };
}

function cacheDir(env = process.env, platform = process.platform) {
  if (platform === 'win32') {
    const localAppData = env.LOCALAPPDATA || path.join(os.homedir(), 'AppData', 'Local');
    return path.join(localAppData, 'codechisel', 'cache', version);
  }
  return path.join(env.XDG_CACHE_HOME || path.join(os.homedir(), '.cache'), 'codechisel', version);
}

function assertAllowedUrl(url) {
  if (url.protocol === 'https:' || (url.protocol === 'http:' && LOOPBACK_HOSTS.has(url.hostname))) {
    return;
  }
  throw new Error(`refusing to download over ${url.protocol} from ${url.host}; use https`);
}

function download(href, redirectsLeft = MAX_REDIRECTS) {
  const url = new URL(href);
  assertAllowedUrl(url);
  const client = url.protocol === 'https:' ? https : http;
  return new Promise((resolve, reject) => {
    const request = client.get(url, { headers: { 'user-agent': `codechisel-npm/${version}` } }, (response) => {
      const status = response.statusCode ?? 0;
      if (status >= 300 && status < 400 && response.headers.location) {
        response.resume();
        if (redirectsLeft === 0) {
          reject(new Error(`too many redirects fetching ${url.href}`));
          return;
        }
        resolve(download(new URL(response.headers.location, url).href, redirectsLeft - 1));
        return;
      }
      if (status !== 200) {
        response.resume();
        reject(new Error(`GET ${url.href} failed with HTTP ${status}`));
        return;
      }
      const chunks = [];
      let received = 0;
      response.on('data', (chunk) => {
        received += chunk.length;
        if (received > MAX_DOWNLOAD_BYTES) {
          request.destroy(new Error(`${url.href} is larger than ${MAX_DOWNLOAD_BYTES} bytes`));
          return;
        }
        chunks.push(chunk);
      });
      response.on('end', () => resolve(Buffer.concat(chunks)));
      response.on('error', reject);
    });
    request.on('error', reject);
    request.setTimeout(TIMEOUT_MS, () => request.destroy(new Error(`timed out fetching ${url.href}`)));
  });
}

/** Reads `sha256sum` output (`<hex>  <name>` or `<hex> *<name>`). */
function expectedDigest(sums, asset) {
  for (const line of sums.split(/\r?\n/)) {
    const match = /^([0-9a-fA-F]{64}) [ *](.+)$/.exec(line.trimEnd());
    if (match && match[2] === asset) {
      return match[1].toLowerCase();
    }
  }
  throw new Error(`${CHECKSUMS} has no entry for ${asset}; refusing to install it`);
}

function verifyChecksum(archive, sums, asset) {
  const expected = expectedDigest(sums, asset);
  const actual = crypto.createHash('sha256').update(archive).digest('hex');
  if (actual !== expected) {
    throw new Error(`checksum mismatch for ${asset} (expected ${expected}, got ${actual}); refusing to install it`);
  }
}

/** Writes to a temp file and renames it so a crash never leaves a partial binary. */
function installBinary(contents, binPath) {
  fs.mkdirSync(path.dirname(binPath), { recursive: true });
  const temp = `${binPath}.${process.pid}-${crypto.randomBytes(4).toString('hex')}.tmp`;
  try {
    fs.writeFileSync(temp, contents, { mode: 0o755 });
    fs.renameSync(temp, binPath);
  } catch (err) {
    fs.rmSync(temp, { force: true });
    // A concurrent launcher may have installed (and be running) the same binary.
    if (!fs.existsSync(binPath)) {
      throw err;
    }
  }
}

async function ensureBinary({ env = process.env, platform = process.platform, arch = process.arch } = {}) {
  if (env.CODECHISEL_BIN) {
    return env.CODECHISEL_BIN;
  }
  const { asset, binary } = resolveTarget(platform, arch);
  const binPath = path.join(cacheDir(env, platform), binary);
  if (fs.existsSync(binPath)) {
    return binPath;
  }
  const base = (env.CODECHISEL_DOWNLOAD_BASE_URL || `${RELEASES}/v${version}`).replace(/\/+$/, '');
  process.stderr.write(`codechisel: downloading v${version} (${asset})\n`);
  // Sequential, so a failed checksum fetch never leaves the archive download running
  // until it finishes or times out, and a release without this asset fails before it.
  const sums = (await download(`${base}/${CHECKSUMS}`)).toString('utf8');
  expectedDigest(sums, asset);
  const archive = await download(`${base}/${asset}`);
  verifyChecksum(archive, sums, asset);
  installBinary(extractBinary(archive, asset, binary), binPath);
  return binPath;
}

function run(binPath, args) {
  const result = spawnSync(binPath, args, { stdio: 'inherit' });
  if (result.error) {
    throw result.error;
  }
  if (result.signal) {
    process.kill(process.pid, result.signal);
  }
  return result.status ?? 1;
}

async function main(args = process.argv.slice(2)) {
  try {
    process.exitCode = run(await ensureBinary(), args);
  } catch (err) {
    process.stderr.write(`codechisel: ${err.message}\n`);
    process.exitCode = 1;
  }
}

module.exports = {
  CHECKSUMS,
  TARGETS,
  cacheDir,
  download,
  ensureBinary,
  expectedDigest,
  main,
  resolveTarget,
  run,
  verifyChecksum,
};
