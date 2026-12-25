import init, { clean_snippet, engine_version, scan_snippet } from './pkg/codechisel_wasm.js';

/** Loads the WASM engine. `file` is a file name whose extension selects the language. */
export async function loadEngine() {
  await init();
  return {
    version: engine_version(),
    scan: (file, source) => JSON.parse(scan_snippet(file, source)),
    clean: (file, source) => JSON.parse(clean_snippet(file, source)),
  };
}
