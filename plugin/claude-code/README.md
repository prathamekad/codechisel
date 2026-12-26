# CodeChisel for Claude Code

| File | Copy to | What it does |
| --- | --- | --- |
| `settings.json` | Merge into `.claude/settings.json` (project) or `~/.claude/settings.json` (user) | `UserPromptSubmit` records findings that already exist; `Stop` returns `{"decision":"block"}` with any new SAFE-FIX findings so Claude fixes them before finishing. |
| `.mcp.json` | `.mcp.json` at the project root | Registers the `codechisel mcp` server for everyone who opens the project. |

To register the MCP server for yourself only:

```bash
claude mcp add codechisel -- codechisel mcp
```

For the full Agent Skill, copy `skills/codechisel/` from this repository into `.claude/skills/codechisel/`.

The hooks need `codechisel` on `PATH`. They fail open and print `{}` when there is nothing to report.

The hooks and MCP tools apply the repository's `.codechisel.toml` (ignore globs, rule modes, thresholds), so Claude sees the same findings as `codechisel scan`.
