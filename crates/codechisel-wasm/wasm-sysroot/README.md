# Minimal libc headers for wasm32-unknown-unknown

Passed as `-isystem` when compiling tree-sitter's C sources for the browser (see `playground/scripts/build-wasm.mjs`). They only declare what tree-sitter 0.25 and the bundled grammars include. `crates/codechisel-wasm/src/libc_shim.rs` defines the functions.

Every header except `time.h` and `unistd.h` comes from the `wasm/include/` directory of [`tree-sitter-language`](https://crates.io/crates/tree-sitter-language) 0.1.9 (MIT License, Copyright (c) 2018 Max Brunsfeld). The only changes are that `assert.h` also defines C11's `static_assert`, and that the headers include `<stddef.h>` for `size_t` instead of defining it in `stdint.h`, so they also work when a compiler's built-in `stdint.h` comes first in the search order.
