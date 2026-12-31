# Contributing to CodeChisel

Thanks for helping keep CodeChisel fast, conservative, and trustworthy.

## Core Rule Standard

Every rule must obey three principles:

1. **Zero guesswork in Tier 1:** A Tier 1 auto-fix rule must be provably behavior-preserving from syntax alone. If a transform could ever alter runtime types, truthiness, evaluation order, or public signatures, keep it in Tier 2 (`Tier::Diagnostic`) instead.
2. **Negative controls first:** Every new rule PR must add both a positive test case (caught and cleaned) and a negative control (legitimate human code that produces zero findings).
3. **Fail closed:** Never rewrite files that contain Tree-sitter parse errors or unrecognized constructs.

## Development Checks

Run all three gates before opening a PR:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## Workspace Layout

- `crates/codechisel-core` — Git diff scoping, Tree-sitter parsers, Tier 1/2 rules, repo convention profiler, byte-exact rewriter, verification harness, and local cleanup history.
- `crates/codechisel-mcp` — Lightweight stdio MCP JSON-RPC 2.0 server.
- `crates/codechisel-wasm` — WebAssembly bindings for the browser playground.
- `crates/codechisel-cli` — Single binary entrypoint (`scan`, `clean`, `explain`, `init`, `check-config`, `conventions`, `stats`, `lsp`, `mcp`, `hook`).
- `playground/` — Static browser playground powered by `codechisel-wasm`.
- `packages/`, `packaging/`, `plugin/`, `skills/` — npm/PyPI/Homebrew distribution wrappers, editor/agent integration packs, and portable agent skills.
- `fixtures/` — Synthetic AI-slop test files and strict negative controls.
