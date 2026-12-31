# CodeChisel Playground

A static page that runs CodeChisel's Rust AST engine in the browser through WebAssembly. Paste TypeScript, JavaScript, Python, Go, Rust, Java, Kotlin, C, C++, or C#, and it shows Tier 1 / Tier 2 findings, the cleaned source, a unified diff, and lines and bytes saved. Nothing leaves the tab: the Content-Security-Policy allows only same-origin requests, there is no analytics, and a service worker caches the site for offline use.

No npm dependencies and no bundler: `src/` is plain ES modules and CSS.

| Path | Purpose |
| --- | --- |
| `src/app.js` | DOM wiring, keyboard shortcuts, theme, copy bar |
| `src/view.js` | Pure HTML renderers (unit-tested in Node) |
| `src/engine.js` | Loads `pkg/codechisel_wasm.js` |
| `src/samples.js` | Preloaded samples. The file name picks the language, so new engine languages only need a sample entry. |
| `scripts/build-wasm.mjs` | Builds `crates/codechisel-wasm` and runs `wasm-bindgen --target web` into `pkg/` |
| `scripts/build.mjs` | Assembles `dist/` and writes the precaching service worker |

## Build and run

```bash
rustup target add wasm32-unknown-unknown
rustup component add llvm-tools            # provides llvm-ar
cargo install wasm-bindgen-cli --version <version in Cargo.lock> --locked

node playground/scripts/build-wasm.mjs     # needs a clang that targets wasm32
node playground/scripts/build.mjs --require-wasm
python3 -m http.server -d playground/dist 8000
```

`build-wasm.mjs` uses `clang` by default. Set `CC_wasm32_unknown_unknown` to use another wasm-capable C compiler. Tree-sitter's C sources compile against the minimal headers in `crates/codechisel-wasm/wasm-sysroot/`.

## Test

```bash
cd playground && npm test
```

The tests cover the renderers, the samples, the absence of external URLs, and the build output. With `pkg/` present they also load the real WASM module and check each sample's results and that the median clean of each sample takes under 10 ms.

`.github/workflows/pages.yml` builds, tests, and deploys `dist/` to GitHub Pages on pushes to `main`.

## Keyboard shortcuts

| Keys | Action |
| --- | --- |
| `Ctrl`/`⌘` + `Enter` | Re-run |
| `Alt` + `1` / `2` / `3` | Side by side / cleaned output / unified diff |
| `Alt` + `S` | Toggle safe clean |
| `Alt` + `N` | Next sample |
| `Alt` + `T` | Toggle light/dark theme |
| `Tab` in the editor | Indent (press `Esc` first to move focus instead) |
