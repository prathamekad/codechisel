# Anti-Slop Reference

Concise before/after patterns to prevent common AI-generated bloat in TypeScript, JavaScript, Python, Go, Rust, Java, Kotlin, C, C++, and C# while preserving runtime behavior and public contracts.

## Comments & Docstrings

- **Narration vs rationale:** Delete comments that restate the next line (`// Increment counter`, `# Initialize total to zero`). Keep comments explaining constraints, invariants, quirks, or external API limits (`// Timeout at 29s; API Gateway cuts off at 30s`).
- **Dividers & emojis:** Omit decorative `// ======` / `# ------` banners and leading comment emojis (`🚀`, `✅`). Keep license boxes, ASCII tables, heading underlines, Sphinx-Gallery `####` separators, and paired `✅ Good` / `❌ Bad` comparisons.
- **Doc comments:** Omit JSDoc, Python docstrings, GoDoc, Rust `///`, Javadoc, KDoc, Doxygen, and C# XML `/// <summary>` that only repeat the function and parameter names (`Gets the user. @param userId the user id`). Write one when explaining contracts, units, raised exceptions, or non-obvious side effects.
- **Tool directives are code:** Keep `//go:generate`, `//go:build`, `//nolint`, cgo preambles, Go example `// Output:` blocks, Rust `// SAFETY:` comments, `//noinspection`, `@formatter:off`, `// NOSONAR`, `//region`, ktlint/detekt suppressions, `// NOLINT`, `// clang-format`, `// cppcheck-suppress`, `/* FALLTHROUGH */`, `// ReSharper`, and `codechisel-ignore` / `codechisel-ignore-next-line`. CodeChisel never edits them.

## Control Flow

- **Flat guard clauses:** Avoid nesting >= 4 levels deep.

```ts
// Avoid
if (user) {
  if (user.active) {
    if (hasAccess(user)) {
      if (isVisible(user)) {
        return render(user);
      }
    }
  }
}

// Prefer
if (!user || !user.active || !hasAccess(user) || !isVisible(user)) return;
return render(user);
```

- **Empty `catch` / `except`:** Never silently swallow errors in an empty `catch (e) {}` or `except Exception: pass`. Handle, log, or rethrow the error, or add a comment explaining why ignoring it is intentional.
- **No-op `try/catch`:** Omit `try { ... } catch (err) { throw err; }`, `try: ... except Exception: raise`, Java `catch (E e) { throw e; }`, Kotlin `catch (e: E) { throw e }`, and C++/C# bare `catch (...) { throw; }` / `catch (Exception) { throw; }` unless catching adds context, cleans up resources, or handles the error.
  - **C++ & C# edge case:** `throw e;` in C++ slices derived exceptions and `throw ex;` in C# resets the stack trace; CodeChisel only flags bare `throw;` (and skips C# `when` catch filters and C++ constructor function-try-blocks).
  - **Python edge case:** Do NOT unwrap `except*` (changes `ExceptionGroup` semantics) or `except E as e: raise e` when traceback frame identity matters.
  - **JS/TS edge case:** Unwrapping `try` into surrounding scope can trigger `const` redeclaration, shadowing, braceless `if`, or ASI `[...]` / `(...)` hazards — always re-check carefully.
  - **Go and Rust:** Plain error propagation (`if err != nil { return err }`, `?`) is idiomatic, and CodeChisel never flags it.
- **Redundant `else` after early exit:** Drop an `else` block wrapping multi-statement or nested logic after an `if` branch that unconditionally exits (`return`, `throw`, `raise`, `break`, `continue`, or `goto`) and unindent its body to keep control flow flat. Leave `else if` chains, Go `if` initializers, C++ `if constexpr`, preprocessor branches, expression-position `if/else` (Rust, Kotlin), and symmetric single-statement `else` branches alone.
- **Empty `else`:** Never emit empty `else {}` or `else: pass`. (CodeChisel's auto-fixer intentionally skips removing `else {}` after braceless, semicolon-free `if` bodies to prevent JS ASI re-attachment and dangling-`else` bugs, and keeps any empty branch that holds or follows a comment.)
- **Identical `if`/`else` branches:** Collapse standalone `if`/`else` blocks whose non-empty, comment-free branches execute identical code, or fix the copy-paste bug if one branch was meant to differ. (Tier 2 diagnostic only because the condition may have side effects; skips `else if`/`elif` chains, empty branches, and branches containing comments, and compares AST leaf tokens rather than raw text.)
- **Unreachable statements after early exit:** Remove dead statements immediately following an unconditional `return`, `throw`/`raise`, `break`, `continue`, or `goto` in the same block, or fix the misplaced exit. (Reports once per unreachable block tail and skips hoisted TS/JS declarations, Rust block items, Java/Kotlin local type declarations, Go/C/C++/C# `goto` labels, switch cases, C# local functions, preprocessor directives, empty statements, and standalone Python `pass`.)
- **Boolean literal comparisons:** Simplify single-line, comment-free comparisons of provably non-null boolean expressions against `true` or `false` (e.g., `(age >= 18) === true` → `age >= 18`), preserving operator precedence. Never simplify arbitrary identifiers, calls, Kotlin `Boolean?`, Java boxed `Boolean`, Go `any`/named bools, Rust `PartialEq<bool>` types, TS union/truthy values, or Python chained/rich comparisons.
- **Redundant Python `pass`:** Delete standalone, comment-free Python `pass` lines in blocks that contain at least one other non-`pass` statement so blocks never become empty and inline comments on `pass` are preserved.

## Expressions & Abstractions

- **Redundant booleans:**
  - TS/JS guaranteed booleans: `return age >= 18;` instead of `if (age >= 18) return true; else return false;`.
  - Python provably-`bool` expressions (`is`, `is not`, `in`, `not in`, `not`): `return token is not None`.
  - Python rich comparisons (`>`, `==`, etc.): may return non-`bool` types (e.g., NumPy scalars or ORM query expressions). Keep explicit `if` or `bool(...)` unless you know the operands return `bool`.
  - Go: `return qty >= 100`. CodeChisel rewrites only conditions built from comparisons, `&&`, `||`, and `!`, because a value of a named bool type (`type Flag bool`) does not convert to `bool`, and it skips files that rebind `true` or `false`.
  - Rust: `count < 5` instead of `if count < 5 { true } else { false }`. `if let` is never rewritten.
  - Java: a boxed `Boolean` may be `null`. `if (flag)` throws on `null`, while `return flag;` hands `null` to a `Boolean` caller, so only primitive comparisons and logical operators are rewritten.
  - Kotlin: the same holds for platform types (`Boolean!`) from Java. Only comparisons and logical operators are rewritten, and labeled returns (`return@forEach`) are skipped.
  - C: only comparisons and logical operators returning `true`/`false` are rewritten (never bare `int` truthiness or preprocessor conditionals).
  - C++: only explicit `bool`-returning functions with provably built-in non-overloaded primitive comparisons are auto-rewritten (user-defined types with overloaded operators and `auto` returns are reported as diagnostics; `if constexpr` and `<=>` are skipped).
  - C#: only explicit `bool`-returning methods with non-nullable primitive comparisons or binding-free `is` expressions are auto-rewritten (`bool?`, `SqlBoolean`/overloaded comparisons, and pattern-binding `is` are never auto-rewritten).
- **Single-use return temp:** Write `return buildQuery(id);` instead of `const result = buildQuery(id); return result;` unless the variable name adds domain clarity or holds an explicit type annotation.
- **Single-use pass-through wrappers & reinvented helpers:** Don't create one-line private wrappers called once or reimplement an exported utility already listed in `repo_conventions`.
