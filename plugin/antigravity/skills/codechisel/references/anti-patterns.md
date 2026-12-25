# Anti-Slop Reference (TypeScript/JavaScript & Python)

Concise before/after patterns to prevent common AI-generated bloat while preserving runtime behavior and public contracts.

## Comments & Docstrings

- **Narration vs rationale:** Delete comments that restate the next line (`// Increment counter`, `# Initialize total to zero`). Keep comments explaining constraints, invariants, quirks, or external API limits (`// Timeout at 29s; API Gateway cuts off at 30s`).
- **Dividers & emojis:** Omit decorative `// ======` / `# ------` banners and leading comment emojis (`🚀`, `✅`). Keep license boxes, ASCII tables, heading underlines, Sphinx-Gallery `####` separators, and paired `✅ Good` / `❌ Bad` comparisons.
- **Docstrings:** Omit JSDoc/Python docstrings that only repeat the function name and parameter names. Write a docstring when explaining contracts, units, raised exceptions, or non-obvious side effects.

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

- **No-op `try/catch`:** Omit `try { ... } catch (err) { throw err; }` and `try: ... except Exception: raise` unless catching adds context, cleans up resources, or handles the error.
  - **Python edge case:** Do NOT unwrap `except*` (changes `ExceptionGroup` semantics) or `except E as e: raise e` when traceback frame identity matters.
  - **JS/TS edge case:** Unwrapping `try` into surrounding scope can trigger `const` redeclaration, shadowing, braceless `if`, or ASI `[...]` / `(...)` hazards — always re-check carefully.
- **Empty `else`:** Never emit empty `else {}` or `else: pass`. (CodeChisel's auto-fixer intentionally skips removing `else {}` after braceless, semicolon-free `if` bodies to prevent JS ASI re-attachment and dangling-`else` bugs.)

## Expressions & Abstractions

- **Redundant booleans:**
  - TS/JS guaranteed booleans: `return age >= 18;` instead of `if (age >= 18) return true; else return false;`.
  - Python provably-`bool` expressions (`is`, `is not`, `in`, `not in`, `not`): `return token is not None`.
  - Python rich comparisons (`>`, `==`, etc.): may return non-`bool` types (e.g., NumPy scalars or ORM query expressions). Keep explicit `if` or `bool(...)` unless you know the operands return `bool`.
- **Single-use return temp:** Write `return buildQuery(id);` instead of `const result = buildQuery(id); return result;` unless the variable name adds domain clarity or holds an explicit type annotation.
- **Single-use pass-through wrappers & reinvented helpers:** Don't create one-line private wrappers called once or reimplement an exported utility already listed in `repo_conventions`.
