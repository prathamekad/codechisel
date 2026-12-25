# CodeChisel MCP Tools, CLI & Hooks Reference

## MCP Tools (Preferred)

| Tool | Purpose | Safety Notes |
| --- | --- | --- |
| `repo_conventions` | Profiles quote style, semicolon rate, comment density, avg function size, and `existing_utils` | Read-only |
| `scan_slop` | AST scan for Tier 1 (`safe`) and Tier 2 (`diagnostic`) findings | Read-only; defaults to `scope: "git_diff"` |
| `clean_safe` | Deterministic Tier 1 AST edits with syntax + export signature guards | Defaults to `dry_run: true`; `verify_command` requires `--allow-exec` |
| `verify_changes` | AST syntax health check across scoped files | Optional `command` requires `--allow-exec` |

**MCP startup flags:**
- `codechisel mcp` — default (shell execution disabled; uses CWD as default root).
- `codechisel mcp --root <DIR>` — pins server so tool calls cannot escape `<DIR>`.
- `codechisel mcp --allow-exec` — opts in to running `verify_command` / `command`.

## CLI Fallback

```bash
# Profile conventions and existing shared helpers
codechisel conventions

# Read-only scan (uncommitted git diff by default)
codechisel scan
codechisel scan --base main
codechisel scan src/api.ts
codechisel scan --all --format json
codechisel scan --base main --fail-on-findings   # exit 2 on findings or parse-error skips

# Preview (dry-run default) and apply Tier 1 safe edits
codechisel clean
codechisel clean --apply --verify "npm test" --verify-timeout 60
codechisel clean --base main --apply

# Measured impact of past applied cleanups (local history, read-only)
codechisel stats
codechisel stats --days 7 --repo . --format json
codechisel stats --html                          # writes an offline dashboard and prints its path
```

`codechisel stats` reads `history.jsonl` in the per-user cache directory. Applied `clean --apply` and `clean_safe` runs that change files or roll back are recorded there; dry runs are not. Report its numbers as they are, and do not turn them into a quality score. Run `codechisel stats --reset`, which deletes all history, only when the user asks for it.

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
