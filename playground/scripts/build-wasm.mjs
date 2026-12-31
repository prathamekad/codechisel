// Builds crates/codechisel-wasm for wasm32-unknown-unknown and writes the wasm-bindgen
// `--target web` bundle to playground/pkg/.
//
// Needs: the wasm32-unknown-unknown Rust target, a clang that can target wasm32 (set
// CC_wasm32_unknown_unknown to override), an llvm-ar (the rustup `llvm-tools` component
// is used when present), and wasm-bindgen-cli at the exact version in Cargo.lock.
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync, rmSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { assertBrowserOnlyImports } from './wasm-imports.mjs';

const TARGET = 'wasm32-unknown-unknown';
const ENV_TARGET = TARGET.replaceAll('-', '_');
const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const outDir = path.join(root, 'playground', 'pkg');

function capture(command, args) {
  return execFileSync(command, args, { cwd: root, encoding: 'utf8' }).trim();
}

function run(command, args, env = process.env) {
  console.log(`> ${command} ${args.join(' ')}`);
  execFileSync(command, args, { cwd: root, env, stdio: 'inherit' });
}

function lockedVersion(name) {
  const lock = readFileSync(path.join(root, 'Cargo.lock'), 'utf8');
  const match = new RegExp(`name = "${name}"\\r?\\nversion = "([^"]+)"`).exec(lock);
  if (!match) {
    throw new Error(`${name} is not in Cargo.lock`);
  }
  return match[1];
}

function rustLlvmAr() {
  const sysroot = capture('rustc', ['--print', 'sysroot']);
  const host = /^host: (\S+)$/m.exec(capture('rustc', ['-vV']))[1];
  const exe = process.platform === 'win32' ? 'llvm-ar.exe' : 'llvm-ar';
  const candidate = path.join(sysroot, 'lib', 'rustlib', host, 'bin', exe);
  return existsSync(candidate) ? candidate : 'llvm-ar';
}

function compilerEnv() {
  const sysroot = path.join(root, 'crates', 'codechisel-wasm', 'wasm-sysroot', 'include');
  if (/\s/.test(sysroot)) {
    throw new Error(`cc-rs splits CFLAGS on whitespace; move the checkout to a path without spaces: ${sysroot}`);
  }
  const cflags = [`-isystem ${sysroot}`, process.env[`CFLAGS_${ENV_TARGET}`]].filter(Boolean).join(' ');
  return {
    ...process.env,
    [`CC_${ENV_TARGET}`]: process.env[`CC_${ENV_TARGET}`] || 'clang',
    [`AR_${ENV_TARGET}`]: process.env[`AR_${ENV_TARGET}`] || rustLlvmAr(),
    [`CFLAGS_${ENV_TARGET}`]: cflags,
    // wasm-bindgen reads the target_features section that a full symbol strip removes;
    // it drops the name section itself with --remove-name-section.
    CARGO_PROFILE_RELEASE_STRIP: 'debuginfo',
  };
}

// Some grammars (C, C#) compile the libc sources tree-sitter-language names in its build
// metadata, and version 0.1.9 ships ones that refuse tree-sitter 0.25. Cargo lets a `links`
// override replace that metadata, so point it at our sysroot; libc_shim.rs has the symbols.
function grammarLibcOverrides() {
  const sysroot = path.join(root, 'crates', 'codechisel-wasm', 'wasm-sysroot');
  const key = `target.${TARGET}.tree-sitter-language`;
  return [
    '--config', `${key}.wasm-headers=${JSON.stringify(path.join(sysroot, 'include'))}`,
    '--config', `${key}.wasm-src=${JSON.stringify(path.join(sysroot, 'src'))}`,
  ];
}

const bindgenVersion = lockedVersion('wasm-bindgen');
let installed = '';
try {
  installed = capture('wasm-bindgen', ['--version']);
} catch {
  installed = 'not installed';
}
if (installed !== `wasm-bindgen ${bindgenVersion}`) {
  throw new Error(
    `wasm-bindgen CLI ${bindgenVersion} is required (found: ${installed}). ` +
      `Install it with: cargo install wasm-bindgen-cli --version ${bindgenVersion} --locked`,
  );
}

run(
  'cargo',
  ['build', '-p', 'codechisel-wasm', '--release', '--locked', '--target', TARGET, ...grammarLibcOverrides()],
  compilerEnv(),
);
rmSync(outDir, { recursive: true, force: true });
const wasm = path.join(root, 'target', TARGET, 'release', 'codechisel_wasm.wasm');
run('wasm-bindgen', ['--target', 'web', '--no-typescript', '--remove-name-section', '--remove-producers-section', '--out-dir', outDir, wasm]);
assertBrowserOnlyImports(readFileSync(path.join(outDir, 'codechisel_wasm_bg.wasm')));
console.log(`wrote ${path.relative(root, outDir)}`);
