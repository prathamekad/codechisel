---
inclusion: fileMatch
fileMatchPattern: ["**/*.ts", "**/*.tsx", "**/*.mts", "**/*.cts", "**/*.js", "**/*.jsx", "**/*.mjs", "**/*.cjs", "**/*.py", "**/*.pyi", "**/*.go", "**/*.rs", "**/*.java", "**/*.kt", "**/*.kts", "**/*.c", "**/*.h", "**/*.cpp", "**/*.cc", "**/*.cxx", "**/*.hpp", "**/*.hh", "**/*.hxx", "**/*.cs"]
---
# CodeChisel Clean Coding Rules

When writing or editing TypeScript, JavaScript, Python, Go, Rust, Java, Kotlin, C, C++, or C# code, prevent AI-generated bloat at the source:

- **Reuse before writing:** Check existing helpers (`repo_conventions` or `codechisel conventions`) before creating a new utility; extend or import existing repo helpers instead of duplicating them.
- **Match repository style:** Follow the repo's dominant quote style, semicolon convention, comment density, and function size.
- **Comment *why*, never *what*:** Do not add line-restating narration comments, ASCII divider banners (`// ======`, `# ------`), decorative comment emojis, or doc comments that merely echo function and parameter names. Keep `TODO`/`FIXME`, license headers, tool directives (`eslint-disable`, `@ts-`, `noqa`, `type: ignore`, `//go:generate`, `//nolint`, `// SAFETY:`, `//noinspection`, `@formatter:off`), invariants, and edge-case rationale.
- **Keep control flow flat:** Prefer guard clauses / early returns over nesting >= 4 levels deep.
- **Return provable booleans directly:** Write `return cond;` instead of `if (cond) return true; else return false;`. In Python, keep `if` or `bool(...)` for rich comparisons (`>`, `==`) unless operands are guaranteed to return `bool` (NumPy scalars and custom `__gt__`/`__eq__` may return non-`bool`). In Java, keep the branch when `cond` is a boxed `Boolean` that may be `null`.
- **Avoid empty and pass-through scaffolding:** Omit empty `else {}` / `else: pass` blocks, no-op `try/catch` blocks that only rethrow unchanged, unnecessary single-use pass-through wrappers, and temporaries that are assigned and immediately returned (`const result = expr; return result;`).
- **Finish with deterministic verification:** Before reporting done, run `scan_slop` / `codechisel scan` on the diff, apply safe fixes with `clean_safe` / `codechisel clean --apply`, and run the project's tests.
