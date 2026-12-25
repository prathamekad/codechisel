'use strict';

const zlib = require('node:zlib');

const BLOCK = 512;
const ZIP_EOCD = 0x06054b50;
const ZIP_CENTRAL = 0x02014b50;
const ZIP_LOCAL = 0x04034b50;
const ZIP64_SENTINEL = 0xffffffff;

/**
 * Returns the bytes of `binary` from a release archive. Every entry is checked, not just
 * the one we extract, so a tampered archive with traversal paths or links is rejected.
 */
function extractBinary(archive, asset, binary) {
  const entries = asset.endsWith('.zip') ? zipEntries(archive) : tarEntries(zlib.gunzipSync(archive));
  let found = null;
  for (const entry of entries) {
    const name = safeEntryName(entry.name);
    if (entry.kind === 'file' && name === binary) {
      found = entry.read();
    }
  }
  if (!found) {
    throw new Error(`${asset} does not contain ${binary}`);
  }
  return found;
}

function safeEntryName(raw) {
  const name = raw.replace(/\\/g, '/');
  const parts = name.split('/');
  if (name.startsWith('/') || /^[A-Za-z]:/.test(name) || parts.includes('..')) {
    throw new Error(`refusing archive with unsafe entry path ${JSON.stringify(raw)}`);
  }
  return parts.filter((part) => part !== '' && part !== '.').join('/');
}

function* tarEntries(tar) {
  let offset = 0;
  let pendingName = null;
  while (offset + BLOCK <= tar.length) {
    const header = tar.subarray(offset, offset + BLOCK);
    if (header.every((byte) => byte === 0)) {
      return;
    }
    const size = parseOctal(header.subarray(124, 136));
    const type = header[156] === 0 ? '0' : String.fromCharCode(header[156]);
    const dataStart = offset + BLOCK;
    const data = tar.subarray(dataStart, dataStart + size);
    if (data.length !== size) {
      throw new Error('truncated tar archive');
    }
    offset = dataStart + Math.ceil(size / BLOCK) * BLOCK;

    if (type === 'L') {
      pendingName = cString(data);
      continue;
    }
    if (type === 'x') {
      pendingName = paxPath(data) ?? pendingName;
      continue;
    }
    if (type === 'g') {
      continue;
    }
    const name = pendingName ?? ustarName(header);
    pendingName = null;
    if (type !== '0' && type !== '5') {
      throw new Error(`refusing tar entry ${JSON.stringify(name)} of type ${JSON.stringify(type)}`);
    }
    yield { name, kind: type === '0' ? 'file' : 'directory', read: () => Buffer.from(data) };
  }
}

function ustarName(header) {
  const name = cString(header.subarray(0, 100));
  const isUstar = header.toString('latin1', 257, 262) === 'ustar';
  const prefix = isUstar ? cString(header.subarray(345, 500)) : '';
  return prefix ? `${prefix}/${name}` : name;
}

function paxPath(data) {
  const text = data.toString('utf8');
  let cursor = 0;
  while (cursor < text.length) {
    const space = text.indexOf(' ', cursor);
    const length = Number.parseInt(text.slice(cursor, space), 10);
    if (space < 0 || !Number.isInteger(length) || length <= 0) {
      throw new Error('malformed pax header');
    }
    const record = text.slice(space + 1, cursor + length - 1);
    if (record.startsWith('path=')) {
      return record.slice('path='.length);
    }
    cursor += length;
  }
  return null;
}

function parseOctal(field) {
  if (field[0] & 0x80) {
    throw new Error('tar entries over 8 GiB are not supported');
  }
  const text = cString(field).trim();
  return text === '' ? 0 : Number.parseInt(text, 8);
}

function cString(bytes) {
  const end = bytes.indexOf(0);
  return bytes.toString('utf8', 0, end < 0 ? bytes.length : end);
}

function* zipEntries(zip) {
  const eocd = zip.lastIndexOf(Buffer.from([0x50, 0x4b, 0x05, 0x06]));
  if (eocd < 0 || eocd + 22 > zip.length || zip.readUInt32LE(eocd) !== ZIP_EOCD) {
    throw new Error('corrupt zip archive: missing end of central directory');
  }
  const count = zip.readUInt16LE(eocd + 10);
  let cursor = zip.readUInt32LE(eocd + 16);
  for (let index = 0; index < count; index += 1) {
    if (cursor + 46 > zip.length || zip.readUInt32LE(cursor) !== ZIP_CENTRAL) {
      throw new Error('corrupt zip archive: bad central directory entry');
    }
    const flags = zip.readUInt16LE(cursor + 8);
    const method = zip.readUInt16LE(cursor + 10);
    const compressedSize = zip.readUInt32LE(cursor + 20);
    const size = zip.readUInt32LE(cursor + 24);
    const nameLength = zip.readUInt16LE(cursor + 28);
    const extraLength = zip.readUInt16LE(cursor + 30);
    const commentLength = zip.readUInt16LE(cursor + 32);
    const externalAttributes = zip.readUInt32LE(cursor + 38);
    const localOffset = zip.readUInt32LE(cursor + 42);
    const name = zip.toString('utf8', cursor + 46, cursor + 46 + nameLength);
    cursor += 46 + nameLength + extraLength + commentLength;

    if (flags & 0x1) {
      throw new Error(`refusing encrypted zip entry ${JSON.stringify(name)}`);
    }
    if ([compressedSize, size, localOffset].includes(ZIP64_SENTINEL)) {
      throw new Error('zip64 archives are not supported');
    }
    // Unix mode bits live in the high 16 bits; 0o120000 marks a symlink.
    if (((externalAttributes >>> 16) & 0o170000) === 0o120000) {
      throw new Error(`refusing zip symlink entry ${JSON.stringify(name)}`);
    }
    const directory = name.endsWith('/') || name.endsWith('\\');
    yield {
      name,
      kind: directory ? 'directory' : 'file',
      read: () => readZipEntry(zip, { name, method, compressedSize, size, localOffset }),
    };
  }
}

function readZipEntry(zip, { name, method, compressedSize, size, localOffset }) {
  if (localOffset + 30 > zip.length || zip.readUInt32LE(localOffset) !== ZIP_LOCAL) {
    throw new Error(`corrupt zip archive: bad local header for ${JSON.stringify(name)}`);
  }
  const start = localOffset + 30 + zip.readUInt16LE(localOffset + 26) + zip.readUInt16LE(localOffset + 28);
  const raw = zip.subarray(start, start + compressedSize);
  if (raw.length !== compressedSize) {
    throw new Error(`truncated zip entry ${JSON.stringify(name)}`);
  }
  let data;
  if (method === 0) {
    data = Buffer.from(raw);
  } else if (method === 8) {
    data = zlib.inflateRawSync(raw);
  } else {
    throw new Error(`unsupported zip compression method ${method} for ${JSON.stringify(name)}`);
  }
  if (data.length !== size) {
    throw new Error(`zip entry ${JSON.stringify(name)} has the wrong size`);
  }
  return data;
}

module.exports = { extractBinary, safeEntryName };
