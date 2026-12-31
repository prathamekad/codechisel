# codechisel-wasm

`wasm-bindgen` exports of the pure CodeChisel engine for the browser playground. It depends on `codechisel-core` with `default-features = false`, so the filesystem, git, and process modules are not compiled in.

| Export | Returns (JSON string) |
| --- | --- |
| `scan_snippet(language, source)` | `language`, `path`, `parse_errors`, `findings`, `total_findings`, `safe_fixable`, `diagnostics` |
| `clean_snippet(language, source)` | Everything above plus `cleaned`, `diff`, `edits_applied`, `rule_counts`, `lines_removed`, `lines_added`, `net_lines_saved`, `bytes_saved`, `exports_preserved`, `skipped_reason` |
| `engine_version()` | The `codechisel-core` version |

`language` is a file name (`handlers/users.ts`), a dotted extension (`.py`), or a bare one (`tsx`), resolved with `Language::from_path`. Unsupported names throw a JS `Error`.

`clean_snippet` calls `codechisel_core::clean_source_snippet`, which applies the same Tier 1 passes and fail-closed syntax and export checks as a dry-run `codechisel clean` on one file. Without a repository, findings that need the utility index (`duplication/reinvented-util`) never appear.

## Building for wasm32

Use `node playground/scripts/build-wasm.mjs`. Tree-sitter 0.25 and its grammars are C code that expects a libc, which `wasm32-unknown-unknown` lacks:

- `wasm-sysroot/include/` has the minimal headers they include (most are from `tree-sitter-language`, MIT).
- `wasm-sysroot/src/` has empty `stdio.c`, `stdlib.c`, and `string.c` files. The C and C# grammars compile whatever libc sources `tree-sitter-language` points them at, and the ones it ships reject tree-sitter 0.25, so `build-wasm.mjs` points them here instead.
- `src/libc_shim.rs` defines the symbols they link against. Allocation goes to Rust's allocator. The stdio functions are stubs because only tree-sitter's debug output uses them.

The build fails if the bundle imports anything except wasm-bindgen glue, which is what a newly needed but missing libc symbol looks like.

## Tests

`cargo test -p codechisel-wasm` runs natively and covers language resolution and the JSON contract. `playground/tests` loads the real WASM build.
