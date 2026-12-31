# CodeChisel MCP Tools, CLI & Hooks Reference

## MCP Tools (Preferred)

| Tool | Purpose | Safety Notes |
| --- | --- | --- |
| `repo_conventions` | Profiles quote style, semicolon rate, comment density, avg function size, and `existing_utils` | Read-only |
| `scan_slop` | AST scan for Tier 1 (`safe`) and Tier 2 (`diagnostic`) findings | Read-only; defaults to `scope: "git_diff"`; omits clean zero-finding files by default (`include_clean_files: false`) and accepts optional `tier` and `rules` filters |
| `clean_safe` | Deterministic Tier 1 AST edits with syntax + export signature guards | Defaults to `dry_run: true`; accepts optional `rules` (Tier 1 rule IDs); `verify_command` requires `--allow-exec` |
| `explain_rule` | Get safety guards, examples, and rule metadata without shelling out | Read-only; supports one rule or all known rules |
| `verify_changes` | AST syntax health check across scoped files | Optional `command` requires `--allow-exec` |

**MCP startup flags:**
- `codechisel mcp` — default (shell execution disabled; uses CWD as default root).
- `codechisel mcp --root <DIR>` — pins server so tool calls cannot escape `<DIR>`.
- `codechisel mcp --allow-exec` — opts in to running `verify_command` / `command`. Their timeout is `--verify-timeout <SECS>` when given, else `[verify] timeout_secs` from the tool call root's `.codechisel.toml`, else 30 seconds.

The MCP tools and the hooks read `.codechisel.toml` from the root they scan, so ignore globs, rule modes, and thresholds apply to agent runs as well as the CLI.

## Supported Files

TypeScript (`.ts`, `.tsx`, `.mts`, `.cts`), JavaScript (`.js`, `.jsx`, `.mjs`, `.cjs`), Python (`.py`, `.pyi`), Go (`.go`), Rust (`.rs`), Java (`.java`), Kotlin (`.kt`, `.kts`), C (`.c`, `.h`), C++ (`.cpp`, `.cc`, `.cxx`, `.hpp`, `.hh`, `.hxx`), and C# (`.cs`). Headers ending in .h that only parse as C++ are read as C++. Other files are ignored.

## CLI Fallback

```bash
# Profile conventions and existing shared helpers
codechisel conventions

# Read-only scan (uncommitted git diff by default)
codechisel scan
codechisel scan --base main
codechisel scan src/api.ts
codechisel scan --all --format json
codechisel scan --tier safe
codechisel scan --rule <rule-id>                 # repeatable; filter by rule ID
codechisel scan --base main --fail-on-findings   # exit 2 on findings or parse-error skips
codechisel scan --base main --format sarif > codechisel.sarif   # SARIF 2.1.0 for GitHub Code Scanning

# Preview (dry-run default) and apply Tier 1 safe edits
codechisel clean
codechisel clean --rule <rule-id>                # repeatable; filter Tier 1 rule IDs
codechisel clean --apply --verify "npm test" --verify-timeout 60
codechisel clean --base main --apply

# Measured impact of past applied cleanups (local history, read-only)
codechisel stats
codechisel stats --days 7 --repo . --format json
codechisel stats --html                          # writes an offline dashboard and prints its path

# Rule rationale, safety guards, and examples (read-only)
codechisel explain                               # list every rule
codechisel explain expr/redundant-bool           # one rule; add --format json if parsing it

# Scaffold and validate .codechisel.toml
codechisel init                                  # generate starter config (--dry-run, --force)
codechisel check-config --format json            # validate config and print effective settings

# Editor integration (LSP 3.17 over stdio: live diagnostics + quick-fix / suppression code actions)
codechisel lsp
```

`codechisel stats` reads `history.jsonl` in the per-user cache directory. Applied `clean --apply` and `clean_safe` runs that change files or roll back are recorded there; dry runs are not. Report its numbers as they are, and do not turn them into a quality score. Run `codechisel stats --reset`, which deletes all history, only when the user asks for it.

## Inline Suppressions

`codechisel-ignore` (findings starting on the same line) and `codechisel-ignore-next-line` (on the next line) work in `//`, single-line `/* ... */`, and Python `#` comments. Place the directive on or directly above the line `codechisel scan` reports. Name the rule and give a reason after `--` or `—`:

```ts
// codechisel-ignore-next-line complexity/deep-nesting -- state machine
```

Without a rule ID, every rule is suppressed. Separate several IDs with commas or spaces. An unknown or malformed rule token fails closed (suppresses nothing) and emits non-blocking suppression warnings.

Fix the code when a fix is genuine. Suppress only a finding that is wrong or intentional for that line, and do not add suppressions just to get a clean scan.

## Project Configuration (`.codechisel.toml`)

`scan`, `clean`, `conventions`, `codechisel lsp`, the MCP tools, and the hooks read `.codechisel.toml` from the root (CLI: `--config <PATH>` picks another file). Every key is optional:

```toml
ignore = ["generated/**", "**/*.pb.ts"]   # excluded in addition to .gitignore

[rules]
"comment/narration" = "off"               # never report
"expr/redundant-bool" = "diagnostic"      # report, never auto-fix

[thresholds]
deep_nesting = 4        # 2..=12
max_clean_passes = 5    # 1..=20

[verify]
timeout_secs = 120      # an explicit --verify-timeout wins

[profile]
utility_dirs = ["utils", "helpers", "common", "shared"]
```

A Tier 2 diagnostic can never be promoted to `"safe"`. An invalid file stops `scan`, `clean`, `conventions`, and `check-config` with exit code 1 and an error naming the file and key, and makes MCP tool calls return an error. Do not edit the user's `.codechisel.toml` to silence findings unless they ask.

## Fail-Open Baseline and Stop Hooks

At the start of each prompt, `codechisel hook baseline` records existing Tier 1 findings in the working-tree diff and returns `{}`. `codechisel hook stop` reports only new `SAFE-FIX` findings in that session. A changed line number alone does not count. Tier 2 diagnostics never interrupt a turn.

**Antigravity:** The plugin registers `PreInvocation` (baseline, 10 seconds) and `Stop` (15 seconds). Nonzero `invocationNum` skips the baseline scan. Stop returns `{"decision":"continue","reason":"..."}` or `{}`.

**Claude Code:** Use both handlers below. Stop returns `{"decision":"block","reason":"..."}` or `{}`. Without a session ID or a Git worktree, the hooks return `{}`.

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
