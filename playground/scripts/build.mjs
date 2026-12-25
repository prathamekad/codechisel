// Assembles the static site in playground/dist/: src/ files, the wasm-bindgen bundle from
// pkg/ (see build-wasm.mjs), and a service worker that precaches all of it.
//
//   node scripts/build.mjs [--require-wasm] [--out <dir>]
import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const playground = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const WASM_FILES = ['codechisel_wasm.js', 'codechisel_wasm_bg.wasm'];

export function buildPlayground({ outDir = path.join(playground, 'dist'), requireWasm = false } = {}) {
  const srcDir = path.join(playground, 'src');
  const pkgDir = path.join(playground, 'pkg');
  const hasWasm = WASM_FILES.every((file) => existsSync(path.join(pkgDir, file)));
  if (requireWasm && !hasWasm) {
    throw new Error('playground/pkg is missing; run `node scripts/build-wasm.mjs` first');
  }

  rmSync(outDir, { recursive: true, force: true });
  mkdirSync(path.join(outDir, 'pkg'), { recursive: true });
  const assets = readdirSync(srcDir).filter((file) => file !== 'sw.js');
  for (const file of assets) {
    copyFileSync(path.join(srcDir, file), path.join(outDir, file));
  }
  if (hasWasm) {
    for (const file of WASM_FILES) {
      copyFileSync(path.join(pkgDir, file), path.join(outDir, 'pkg', file));
      assets.push(`pkg/${file}`);
    }
  }

  const hash = createHash('sha256');
  for (const file of assets.sort()) {
    hash.update(file).update(readFileSync(path.join(outDir, file)));
  }
  const precache = ['./', ...assets.map((file) => `./${file}`)];
  const worker = readFileSync(path.join(srcDir, 'sw.js'), 'utf8')
    .replace("'__CACHE_NAME__'", JSON.stringify(`codechisel-${hash.digest('hex').slice(0, 12)}`))
    .replace('__ASSETS__', JSON.stringify(precache));
  writeFileSync(path.join(outDir, 'sw.js'), worker);

  const files = [...assets, 'sw.js'].map((file) => ({ file, bytes: statSync(path.join(outDir, file)).size }));
  return { outDir, hasWasm, files };
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const args = process.argv.slice(2);
  const outIndex = args.indexOf('--out');
  const { outDir, hasWasm, files } = buildPlayground({
    outDir: outIndex >= 0 ? path.resolve(args[outIndex + 1]) : undefined,
    requireWasm: args.includes('--require-wasm'),
  });
  for (const { file, bytes } of files) {
    console.log(`${String(bytes).padStart(9)}  ${file}`);
  }
  if (!hasWasm) {
    console.warn('warning: built without playground/pkg; the page will report that the engine is missing');
  }
  console.log(`wrote ${path.relative(process.cwd(), outDir) || '.'}`);
}
