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
```

## Fail-Open Stop Hook

Automatically checks the working-tree git diff before an agent ends a turn, skipping non-git repos, clean diffs, canceled turns, and duplicate findings for the same conversation:

```bash
# Antigravity format (emits {"decision":"continue","reason":"..."} or {})
codechisel hook stop --format antigravity

# Claude Code format (emits {"decision":"block","reason":"..."} or {})
codechisel hook stop --format claude-code
```
