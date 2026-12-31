# CodeChisel

**Fast, deterministic CLI and MCP server that strips AI-generated code bloat without changing logic.**

AI coding agents ship working code quickly and leave behind rough edges: narration comments restating every line, decorative divider banners, emoji prefixes, redundant `if (...) return true; else return false;`, empty `else {}` blocks, no-op `try/catch` rethrows, parroting docstrings, and reinvented helpers.

CodeChisel cleans those edges deterministically using **Tree-sitter AST analysis** (single static Rust binary, zero Node/Python/LLM runtime dependencies (diff scoping uses `git`), zero LLM API keys required) and pairs with your existing coding agent over **MCP** for convention-aware refactors.

---

## Why CodeChisel Is Safe on Real Repos

- **Diff-scoped by default:** Diffs your working tree directly against `HEAD` (or the merge-base of `--base main`) with exact working-tree line numbers, respecting `--root` confinement and `.gitignore`.
- **Two strict safety tiers:**
  - **Tier 1 (`SAFE-FIX`):** Provably behavior-preserving AST edits only (comments, redundant boolean wrappers and boolean literal comparisons, empty `else` blocks, and redundant Python `pass` lines). Never alters strings/template literals, mixed line endings, `TODO`/`FIXME`, license headers/boxes, shebangs, doc comments (JSDoc, GoDoc on exported declarations, Rust `///`, Javadoc, KDoc, Doxygen, C# XML `///`), tool directives (`eslint-disable`, `@ts-`, `noqa`, `//go:generate`, `//nolint`, Go example `// Output:` blocks, Rust `// SAFETY:`, `//noinspection`, `@formatter:off`, `// NOLINT`, `// clang-format`, `// ReSharper`), rationale comments, preprocessor conditionals (`#if`/`#endif`), Python rich comparisons (`>`/`==` that may return non-`bool` like NumPy scalars), C++/C# user-defined overloaded operators or `bool?`, or dangling `else` structures.
  - **Tier 2 (`DIAGNOSTIC`):** Evidence-backed findings with exact source spans (empty `catch`/`except`, identical `if`/`else` branches, no-op `try/catch`, redundant `else`, unreachable code after unconditional exits, Python rich-comparison and C++/C# non-primitive boolean wrappers, reinvented same-language utilities, deep nesting, single-use pass-through wrappers, parroting docstrings, single-use return temporaries). Reported for guided review, never auto-rewritten blindly.
- **Fail-closed:** Files with syntax parse errors are skipped (and `--fail-on-findings` exits non-zero when any file is skipped).
- **Transactional apply, export guard, and auto-rollback:** Before and after `--apply`, CodeChisel verifies AST parse health, confirms exported public signatures did not change, and optionally runs your test/typecheck suite (`--verify "npm test"` with configurable timeout). Any write error, spawn error, timeout, or non-zero exit rolls back unmodified files, deliberately skips overwriting any file modified externally while `--verify` was running, and explicitly reports any skipped or failed restore in `rollback_errors`.

---

## Before & After (Tier 1 Deterministic Cleanup)

```ts
// Before
// ==========================================
// Helper Utilities
// ==========================================
export function isAdult(age: number): boolean {
  // Check if age is at least 18
  if (age >= 18) {
    return true;
  } else {
    return false;
  }
}

// 🚀 Fetch user profile safely
export function parseAge(raw: string): number {
  const parsed = Number.parseInt(raw, 10);
  // Validate parsed value
  if (Number.isNaN(parsed)) {
    throw new Error("Invalid age");
  } else {
  }
  return parsed;
}
```

```ts
// After `codechisel clean --apply`
// Helper Utilities
export function isAdult(age: number): boolean {
  return age >= 18;
}

// Fetch user profile safely
export function parseAge(raw: string): number {
  const parsed = Number.parseInt(raw, 10);
  if (Number.isNaN(parsed)) {
    throw new Error("Invalid age");
  }
  return parsed;
}
```

---

## Supported Languages

- TypeScript (`.ts`, `.tsx`, `.mts`, `.cts`)
- JavaScript (`.js`, `.jsx`, `.mjs`, `.cjs`)
- Python (`.py`, `.pyi`)
- Go (`.go`)
- Rust (`.rs`)
- Java (`.java`)
- Kotlin (`.kt`, `.kts`)
- C (`.c`, `.h`)
- C++ (`.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx`). A .h header that only parses as C++ is treated as C++.
- C# (`.cs`)

---

## Known Limits (C and C++)

CodeChisel parses C and C++ without running the preprocessor or following `#include`s.

- **Annotation macros are masked for parsing only.** When a C or C++ file fails to parse as written, all-caps annotation macros in declaration positions (`class LEVELDB_EXPORT Cache`, `FMT_CONSTEXPR auto f()`, `int FMT_CAPI f()`, `void f() LOCKS_EXCLUDED(mu_)`, `int n_ GUARDED_BY(mu_);`, a lone `FMT_BEGIN_NAMESPACE` line, trailing `__attribute__((...))`) are blanked to spaces and the file is parsed again. Byte offsets and line numbers stay the same, rules and rewrites read the original text, and the macros are never edited. The masked parse is used only if it has no parse errors and no masked macro sits inside a function body, expression, parameter list, or preprocessor directive.
- **Unparseable files are skipped.** A C or C++ file that still cannot be parsed (macros inside function bodies such as `if FMT_CONSTEXPR20 (...)`, macro template parameters such as `FMT_ENABLE_IF(...)`, or `#if` inside a declaration) is skipped and never modified, and its reported parse errors come from the unmasked source.
- **Same-repo header macros are indexed during repo scans.** When a `scan`, `clean`, or LSP session includes at least one C or C++ file, CodeChisel reads every `#define` in the repository's `.h`, `.hpp`, `.hh`, `.hxx`, `.h++`, `.inl`, `.inc`, `.ipp`, `.tcc`, and `.tpp` headers (with the same ignore rules and skipped directories as the scan, skipping headers over 2 MiB, and replacing bytes that are not UTF-8 instead of dropping the header). Arguments of a function-like macro such as `#define wrap(x) #x` are never rewritten, an operand that a header defines as a multi-token macro such as `#define flag 1 || other` blocks boolean rewrites, and a header that `#define`s `true`, `false`, or (in C++) `bool` disables boolean rewrites, the same as a `#define` in the file itself. `NULL` and `nullptr` count as null pointers only while every definition of them in the file and the headers is a null literal such as `0`, `0L`, `((void*)0)`, `nullptr`, or `__null`. The index only blocks rewrites and never enables one. Repositories without C or C++ files never read headers. The LSP server applies unsaved edits to open headers as you type, without re-reading the repository.
- **Macros from outside the repository are invisible.** Lowercase macros from system or third-party headers that are not in the repository, headers in ignored or skipped directories (`.codechisel.toml` `ignore` paths, `.gitignore`d paths, and the always-skipped `build/`, `dist/`, `target/`, `vendor/`, and `node_modules/`), `-D` compiler flags, and every header when analyzing a single snippet (`analyze_source_snippet`, `clean_source_snippet`, WASM) cannot be distinguished from a regular function or variable. Review the `clean` diff, or use `--verify`, in codebases that rely on such macros.

## Known Limits (Line Numbers)

- **Files that read their own line numbers keep every line in place.** In a C or C++ file that uses `__LINE__`, `__builtin_LINE()`, or (C++) `std::source_location`, including inside `#define` bodies and inside annotation macros masked for parsing, or that uses a repository header macro whose body reads one of them directly or through other macros, a C# file that uses `[CallerLineNumber]`, or a Rust file that uses `line!()` or `Location::caller()`, every Tier 1 edit that adds or removes a line becomes a diagnostic. Same-line edits still apply, and config cannot turn the guard off.
- **The guard only sees the file being edited.** A C# method in another file with a `[CallerLineNumber]` parameter, a C++ helper declared elsewhere with a default `std::source_location::current()` argument, and a Rust `#[track_caller]` function defined in another file all record the line of their call site without the calling file naming them. Review the `clean` diff in code that logs call-site lines this way.
- **Columns are not guarded.** Rust `column!()` and `std::source_location::column()` are not tracked, so a same-line edit before one (such as `(a > 0) == true` -> `a > 0`) can change the column it reports.

## Known Limits (C#)

- **`var` inference stops at the file boundary.** CodeChisel treats `var x = 1;` as an `int` local unless the file itself declares or references a type named `var` (`class var`, `class @var`, `using var = ...;`). A `class var` in another file or a `global using var = ...;` alias elsewhere in the project is not seen. Such a type breaks C# conventions and is rare in practice.

---

## Install & Build

Requires Rust **1.88+** (`edition = "2024"`).

```bash
git clone https://github.com/prathamekad/codechisel.git
cd codechisel
cargo install --path crates/codechisel-cli
```

Restart Antigravity or your IDE if it was already running when you added `~/.cargo/bin` to `PATH`.

---

## CLI Usage

```bash
# 1. Read-only scan of your current uncommitted git diff
codechisel scan

# Scan branch diff against main (or scan specific files / whole repo)
codechisel scan --base main
codechisel scan src/api.ts
codechisel scan --all --format json

# Filter by safety tier or rule ID (repeatable)
codechisel scan --tier safe
codechisel scan --rule expr/redundant-bool

# Fail CI / pre-commit if findings exist or any file is skipped (exit code 2)
codechisel scan --base main --fail-on-findings

# 2. Preview Tier 1 safe AST edits as a unified diff (dry-run by default)
codechisel clean
codechisel clean --rule comment/divider-banner  # filter to specific Tier 1 rule ID(s)

# Apply edits and automatically roll back if tests fail (default timeout: 30s)
codechisel clean --apply --verify "npm test" --verify-timeout 60

# 3. Inspect repo style profile and shared utilities
codechisel conventions

# 4. See what past cleanups changed
codechisel stats
codechisel stats --html --open

# 5. Look up rules: rationale, safety guards, and before/after examples
codechisel explain                       # list every rule
codechisel explain expr/redundant-bool   # one rule
codechisel explain expr/redundant-bool --format json   # the same, for tooling

# 6. Scaffold and validate .codechisel.toml
codechisel init                          # generate starter .codechisel.toml (--dry-run, --force)
codechisel check-config                  # validate config and print effective settings
codechisel check-config --format json

# 7. Start the Language Server Protocol (LSP 3.17) stdio server for editor integration
codechisel lsp                           # live diagnostics, Tier 1 quick-fixes, and suppression actions
```

---

## Configuration (`.codechisel.toml`)

`scan`, `clean`, and `conventions` read `.codechisel.toml` from `--root` (or the file given with `--config <PATH>`). The MCP tools, `codechisel lsp`, and `codechisel hook` read it from the root they scan. Without the file, nothing changes. Run `codechisel init` to scaffold a starter `.codechisel.toml`, and `codechisel check-config` to validate it in CI. Every key is optional:

```toml
# Globs relative to --root, excluded in addition to .gitignore. A matching directory
# excludes everything below it.
ignore = ["generated/**", "**/*.pb.ts"]

[rules]
"comment/narration" = "off"          # never report
"expr/redundant-bool" = "diagnostic" # report, never auto-fix
# Tier 2 diagnostics can never be set to "safe".

[thresholds]
deep_nesting = 4      # 2..=12
max_clean_passes = 5  # 1..=20

[verify]
timeout_secs = 120    # an explicit --verify-timeout wins

[profile]
utility_dirs = ["utils", "helpers", "common", "shared"]
```

An invalid file (bad TOML, unknown key or rule ID, out-of-range value, or a diagnostic promoted to `"safe"`) stops the command with exit code 1 and names the file and key, and MCP tool calls return the same error. `codechisel hook` is the exception: it still prints `{}` so agents are never blocked.

---

## Inline Suppressions

Silence a finding where it occurs with a comment in the file's own syntax, in all ten languages: `//`, a single-line `/* ... */`, or `#` in Python.

```ts
const user = loadUser(id); // codechisel-ignore

// codechisel-ignore-next-line complexity/deep-nesting -- state machine
function step(state: State) {
  // ...
}
```

- `codechisel-ignore` covers findings that start on the same line. `codechisel-ignore-next-line` covers findings that start on the very next line.
- With no rule ID, every rule is suppressed. To narrow it, list one or more IDs separated by commas or spaces. `--` or `—` starts a rationale.
- Stacked `codechisel-ignore-next-line` comments all apply to the same line, and they still reach it when stacked above another tool directive such as `eslint-disable-next-line`. On annotated Java and Kotlin methods, the directive also works on the method header below the annotation. Above Rust `#[...]` attributes, Python, TypeScript, or JVM `@...` decorators and annotations, or Go `//go:` directives, they also reach the declaration that follows. In Python, suppressing `docs/parroting-docstring` on or above the `def` line covers its docstring.

**Safety:** directives are read only from parsed comments, never from string literals or `///` and `/** */` doc comments. An unknown or malformed rule token (such as a typo or a missing `--` before an inline note) still fails closed—it suppresses nothing and never widens to all rules—and emits non-blocking `suppression_warnings` in CLI text/JSON, MCP `scan_slop`, SARIF warning notifications, and WASM `scan_json`. `clean` never deletes a suppression comment, and emoji stripping never changes a comment in a way that would turn it into one.

---

## GitHub Code Scanning (SARIF)

```bash
codechisel scan --base origin/main --format sarif --fail-on-findings > codechisel.sarif
```

The output is SARIF 2.1.0 with artifact URIs relative to `--root`, so run it from the repository root for Code Scanning. Rule descriptors include rich `fullDescription` and `help.markdown` with safety guards and examples. `--fail-on-findings` still exits with code 2 and writes the full log to stdout; skipped files set `executionSuccessful` to `false` and appear as tool notifications.

---

## Impact Dashboard

`codechisel stats` shows what your applied cleanups changed: edits per rule, net lines removed, bytes saved, `--verify` passes, and automatic rollbacks. Every number is a count or a byte difference taken from the files themselves. There are no quality scores.

```bash
codechisel stats                      # all time, all repos
codechisel stats --days 7 --repo .    # last week, this repo
codechisel stats --format json
codechisel stats --html               # writes dashboard.html and prints its path
codechisel stats --html report.html --open
codechisel stats --reset              # deletes the local history
```

The HTML dashboard is one file with no scripts, fonts, or network requests, so it works offline.

**What is stored:** each applied `clean --apply` or MCP `clean_safe` run that changes files or rolls back adds one JSON line to `history.jsonl`: the time, repo path, counts, and verify result. It never includes source code or file names, and CodeChisel never sends it anywhere. Dry runs are not recorded. If the history cannot be written, the cleanup still succeeds.

| Platform | Location |
| --- | --- |
| Windows | `%LOCALAPPDATA%\codechisel\history.jsonl` |
| macOS, Linux | `$XDG_CACHE_HOME/codechisel/history.jsonl`, or `~/.cache/codechisel/history.jsonl` |

Set `CODECHISEL_HISTORY_PATH` to use a different file.

---

## MCP Server Setup (Antigravity, Claude Code, Cursor, Windsurf)

CodeChisel ships a built-in stdio MCP server inside the same binary, so no Node runtime or external API key is needed. Shell verification commands are **disabled by default** in MCP mode (pass `--allow-exec` only if you want agents to execute verification commands through CodeChisel; `--verify-timeout <SECS>` overrides the `[verify] timeout_secs` default). Passing `--root <DIR>` pins the MCP server so tool calls cannot target directories outside `<DIR>`; omitting `--root` uses the current working directory as a default.

```json
{
  "mcpServers": {
    "codechisel": {
      "command": "codechisel",
      "args": ["mcp"]
    }
  }
}
```

### Exposed MCP Tools & Prompt

| Primitive | Kind | What it does |
| --- | --- | --- |
| `scan_slop` | Tool | Read-only AST scan of git diff or explicit paths inside root (supports `tier`/`rules` filters; omits clean files by default with `include_clean_files: false`) |
| `clean_safe` | Tool | Tier 1 deterministic AST cleanup (`dry_run: true` default; optional `rules` Tier 1 rule ID filter) with syntax, export, and optional test verification |
| `explain_rule` | Tool | Return full rationale, safety guards, before/after examples, and metadata for one rule or all known rules |
| `repo_conventions` | Tool | Profiles comment ratio, function size, JS style, and existing shared utilities |
| `verify_changes` | Tool | Verifies AST parse health and optionally runs a verification command (requires `--allow-exec`) |
| `deslop-diff` | Prompt | Guided 4-step workflow for coding agents to clean a diff safely |

A 3-layer Antigravity plugin bundle (`rules/AGENTS.md` always-on writing rules, full-lifecycle `skills/codechisel/` Agent Skill, `mcp_config.json`, and `hooks.json` baseline and Stop hooks) is included under `plugin/antigravity/`.

---

## Agent Skill, Always-On Rules & Automatic Stop Hook

CodeChisel works **proactively while agents write code** as well as reactively on diffs:

1. **Always-on writing rules (`plugin/antigravity/rules/AGENTS.md`):** Guides agents to reuse existing repo utilities, match local style, comment *why* not *what*, keep control flow flat, and skip empty/pass-through scaffolding before writing a single line.
2. **Portable Agent Skill (`skills/codechisel/`):** Compatible with Antigravity, Claude Code, Cursor, Codex, and Windsurf using progressive disclosure (`SKILL.md` + `references/anti-patterns.md` + `references/cli-and-mcp.md`). Install via:
   ```bash
   npx skills add prathamekad/codechisel
   ```
   Or copy `skills/codechisel/` into your agent's skills directory (e.g., `.agents/skills/codechisel/` or `.claude/skills/codechisel/`).
3. **Fail-open hooks:** `codechisel hook baseline` records existing uncommitted findings at the start of each prompt. `codechisel hook stop` reports only new Tier 1 (`SAFE-FIX`) findings. Moving lines or fixing just some findings does not repeat a warning. Tier 2 diagnostics remain available in `scan`.

**Antigravity** ships both handlers in `plugin/antigravity/hooks.json`: `PreInvocation` runs the baseline on invocation zero, and `Stop` asks the agent to `continue` if needed.

**Claude Code:** Add both `UserPromptSubmit` and `Stop` to your settings. Only Stop can return `block`. Both hooks return `{}` when no action is needed, including outside Git or without a session ID.

```json
{
  "hooks": {
    "UserPromptSubmit": [
      { "hooks": [{ "type": "command", "command": "codechisel hook baseline --format claude-code", "timeout": 10 }] }
    ],
    "Stop": [
      { "hooks": [{ "type": "command", "command": "codechisel hook stop --format claude-code", "timeout": 15 }] }
    ]
  }
}
```

---

## Rule Catalog

Run `codechisel explain <rule-id>` for a rule's full safety guards and examples.

### Tier 1: Safe Auto-Fixable
- `comment/divider-banner`: Decorative ASCII divider lines (`// ======`, `# ------`), preserving license boxes, tables, and heading underlines
- `comment/emoji-noise`: Decorative emoji prefixes on comments (preserving paired `✅`/`❌` comparisons)
- `comment/narration`: Standalone single-line boilerplate comments restating the next line of code
- `expr/bool-literal-compare`: Single-line, comment-free comparison of a provably non-null boolean expression against `true` or `false` (all 10 languages), preserving operator precedence. Never rewrites arbitrary identifiers, calls, Kotlin `Boolean?`, Java boxed `Boolean`, Go `any`/named bools, Rust `PartialEq<bool>` types, TS union/truthy values, Python chained/rich comparisons, C preprocessor/`sizeof` or macro-redefined `true`/`false`, the C/C++ macros `TRUE`/`FALSE`, anything inside a C/C++ macro call, C# call arguments, expression lambdas, and queries (whose spelling a callee or expression tree can observe), C operands that may be macros with an unknown or unparenthesized body, `.h` operands not locally proven primitive (or, for `==`/`!=`, proven pointers and null literals), C++ user-defined overloaded operators or `<=>`, or C# nullable `bool?`, `SqlBoolean`, or pattern-binding `is`
- `expr/redundant-bool`: Single-line `if (<bool>) return true; else return false;` where the condition is provably boolean: TS/JS guaranteed booleans; Python strictly `not`/`is`/`in`/`True`/`False`; Go, Java, Kotlin, and C comparisons and logical operators; Rust comparison, logical, and literal conditions; C++ and C# explicit `bool`-returning functions with provably built-in non-nullable primitive comparisons/logicals (or binding-free C# `is`). C `.h` files also need locally proven primitive operands, or pointer locals and null literals compared with `==`/`!=`, since C++ may include them, C conditions using a macro with an unknown or unparenthesized body are reported as Tier 2 instead, and the macros `TRUE`/`FALSE` are never treated as literals. Go, Java, Kotlin, C, C++, and C# also rewrite `if (<bool>) return true;` followed by `return false;`, and Rust rewrites `if c { true } else { false }` where its value is used. `else if` chains, C++ `if constexpr`, preprocessor conditionals, and the last rung of a multi-guard ladder such as `equals()` are left alone.
- `syntax/empty-block`: Empty `else {}` (TS/JS, Go, Rust, Java, Kotlin, C, C++, C#; only where removal can never re-attach a dangling `else`, break C++ `if constexpr` or preprocessor conditionals, and never when a comment sits inside or before it) and `else: pass` (Python)
- `syntax/redundant-pass`: Standalone, comment-free Python `pass` line in a block that contains at least one other non-`pass` statement (Python only; blocks can never become empty and inline comments on `pass` are preserved)

### Tier 2: Evidence-Backed Diagnostics
- `control/empty-catch`: Empty `catch` / `except` handlers that silently swallow errors with no comment (including trailing same-line comments) explaining why, skipping expected-exception `try { ... fail(...) }` test blocks (TS/JS, Python, Java, Kotlin, C++, C#)
- `control/identical-branches`: Standalone `if`/`else` whose non-empty, comment-free branches execute identical code (all 10 languages; compares AST leaf tokens rather than raw text so string literals and node kinds stay exact, and skips `else if` / `elif` chains and C++ `if constexpr`)
- `control/noop-try-catch`: `try/catch` or `try/except` blocks that solely rethrow/re-raise (TS/JS, Java, Kotlin, Python excluding `except*`, C++ bare `throw;` only so slicing `throw e;` is skipped, and C# bare `throw;` without `when` filter so stack-resetting `throw ex;` is skipped)
- `control/redundant-else`: Unnecessary braced `else` block (or Python `else:` suite) wrapping multi-statement or nested logic after an `if` branch that unconditionally exits (`return`/`throw`/`raise`/`break`/`continue`/`goto`), skipping `else if` chains, expression-position `if/else` in Rust/Kotlin, Go and C++ `if` initializers, C++ `if constexpr`, C# pattern-binding/`out var` conditions, preprocessor conditionals, braceless outer statements, and symmetric single-statement `else` branches
- `control/unreachable-code`: Statement immediately following an unconditional exit (`return`, `throw`/`raise`, `break`, `continue`, `goto`) in the same block (all 10 languages; reports once per unreachable block tail and skips hoisted TS/JS declarations, Rust block items, Java/Kotlin local type declarations, C# local functions, Go/C/C++/C# `goto` labels and switch cases, preprocessor directives, empty statements, and standalone Python `pass` handled by `syntax/redundant-pass`)
- `expr/redundant-bool`: Python rich-comparison (`>`, `==`, etc.) or multi-line redundant boolean `if/else`, and C++/C# redundant boolean `if/else` with non-primitive/unknown operand types or `auto`/`bool?` return types
- `duplication/reinvented-util`: Newly defined function duplicating an exported repo utility in the same language family (Java/Kotlin and C/C++ each share one). Instance methods and `override`, `expect`, or `actual` declarations are never compared. Test files, test source sets (`src/*Test/`, `src/testFixtures/`), and generic names (`main`, `get`, `parse`, `equals`) are not indexed. Under the default `utility_dirs`, JVM `shared/` or `common/` module roots and Gradle source sets such as `commonMain/` do not by themselves mark a file as a utility, while utility packages such as `packages/utils/src/` and inner `utils/` folders are still indexed
- `abstraction/single-use-wrapper`: Private thin pass-through wrapper used at most once (TS/JS, Python, Go, Rust, and file-local `static`/anonymous-namespace functions in C/C++ source files). Header files and forwards that span lines, chain or nest calls, or pass closures are skipped
- `complexity/deep-nesting`: Control-flow nesting depth >= 4 (`[thresholds] deep_nesting`)
- `docs/parroting-docstring`: JSDoc, Python docstring, GoDoc, Rust `///`, Javadoc, KDoc, Doxygen (`/**`/`/*!`/`///`), or C# XML `/// <summary>` merely echoing function and parameter names
- `expr/single-use-return-temp`: Temporary assigned and immediately returned on the next line (TS/JS, Python, Rust, C++ non-`auto`, and C# non-`var`/`using var` skip explicitly typed or storage-qualified declarations)

---

## License

MIT. See [LICENSE](LICENSE).
