// A missing libc symbol links as an import from `env` (or WASI) instead of failing the
// build, and the browser then refuses to instantiate the module. Only wasm-bindgen's own
// glue module may be imported.
const ALLOWED_MODULES = new Set(['wbg', './codechisel_wasm_bg.js']);

export function assertBrowserOnlyImports(bytes) {
  const imports = WebAssembly.Module.imports(new WebAssembly.Module(bytes));
  const foreign = imports.filter(({ module }) => !ALLOWED_MODULES.has(module));
  if (foreign.length > 0) {
    const names = foreign.map(({ module, name }) => `${module}.${name}`).join(', ');
    throw new Error(`codechisel_wasm_bg.wasm imports symbols the browser cannot provide: ${names}`);
  }
  return imports.length;
}
