---
name: codechisel
description: >-
  Write clean, idiomatic TypeScript, JavaScript, Python, Go, Rust, Java, Kotlin, C, C++, and C# code free
  of AI-generated bloat, and deterministically scan, clean, and verify diffs using CodeChisel.
  Use when implementing new features or refactors to match repository conventions and reuse
  existing utilities, or when cleaning AI slop from a git diff or target files before opening
  a PR.
---

# CodeChisel — Clean Code & Safe Diff Cleanup

Prevent AI-generated bloat while writing code, match the repository's existing voice, and verify every diff deterministically with CodeChisel (MCP tools preferred, CLI fallback documented below).

If the MCP server started outside the target repository, pass the workspace directory path explicitly as `root` to `repo_conventions`, `scan_slop`, `clean_safe`, and `verify_changes`. Otherwise the tools default to the server’s working directory.

## Phase 1 — Before Writing Code (Profile & Reuse)

1. Call `repo_conventions` (CLI: `codechisel conventions`) to inspect:
   - `existing_utils` — exported helpers already in the repo (reuse instead of reinventing).
   - Quote style, semicolon rate, comment ratio, and average function size.
2. When adding a helper, search the repo and `existing_utils` first. Extend or import an existing helper rather than creating a near-duplicate.

## Phase 2 — While Writing Code (Prevent Slop at the Source)

- **Comment *why*, never *what*:** Skip narration comments restating the next line, ASCII divider banners (`// ======`, `# ------`), decorative comment emojis, and doc comments that just echo function/parameter names. Preserve `TODO`/`FIXME`, license boxes, tool directives (`eslint-disable`, `@ts-`, `noqa`, `type: ignore`, `//go:generate`, `//nolint`, `// SAFETY:`, `//noinspection`, `@formatter:off`), rationale, and protocol steps.
- **Keep control flow flat:** Prefer early returns / guard clauses over nesting >= 4 levels.
- **Return provable booleans directly:** Write `return age >= 18;` instead of `if (age >= 18) return true; else return false;`. In Python, watch for rich comparisons (`>`, `==`) that may return non-`bool` types (e.g., NumPy scalars) — keep `if`/`bool(...)` unless the expression is provably `bool` (`is`, `in`, `not`).
- **Skip empty scaffolding:** Omit empty `else {}` / `else: pass` blocks, no-op `try/catch` blocks that only rethrow unchanged, single-use pass-through wrappers, and temporaries assigned and immediately returned (`const result = expr; return result;`).

For concise before/after examples and per-language safety edge cases, read [anti-patterns.md](./references/anti-patterns.md).

## Phase 3 — Before Finishing (Deterministic Verify & Clean)

1. **Scan the diff (read-only):**
   Call `scan_slop` with `scope: "git_diff"` (or explicit `paths` if targeting specific files). CLI fallback: `codechisel scan`.
2. **Preview and apply Tier 1 safe fixes:**
   - First call `clean_safe` with `dry_run: true` to inspect the exact unified diff.
   - Then call `clean_safe` with `dry_run: false`. Only pass `verify_command` if the MCP server was started with `--allow-exec`; otherwise run tests in the terminal.
   - CLI fallback: `codechisel clean` then `codechisel clean --apply --verify "<test-cmd>"`.
3. **Address high-signal Tier 2 diagnostics in the repo's voice:**
   - Replace reinvented helpers with imports from existing utilities.
   - Simplify genuine no-op `try/catch` blocks (skip Python `except*` or handlers that alter tracebacks/control flow), flatten deep nesting, and trim parroting docstrings.
   - Skip any diagnostic where changing the code obscures intent or risks altering behavior.
4. **Verify before reporting done:**
   Call `verify_changes` (omitting `command` unless `--allow-exec` is enabled) to verify AST parse health, and run the repository's test/typecheck suite. Never claim tests passed if no test command ran.

For exact MCP tool schemas, CLI flags, `.codechisel.toml` settings, SARIF output, and Stop hook setup, see [cli-and-mcp.md](./references/cli-and-mcp.md).
