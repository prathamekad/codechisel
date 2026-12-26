# CodeChisel for Codex

| File | Copy to | What it does |
| --- | --- | --- |
| `config.toml` | Append to `~/.codex/config.toml` | Registers the `codechisel mcp` server under `[mcp_servers.codechisel]`. |
| `AGENTS.md` | Append to your project's `AGENTS.md` | Clean coding rules, including the scan, clean, and test steps to run before reporting done. |

```bash
cat plugin/codex/config.toml >> ~/.codex/config.toml
cat plugin/codex/AGENTS.md >> AGENTS.md
```

Codex has no stop hook, so the rules ask the agent to run `codechisel scan` and `codechisel clean --apply` (or the `scan_slop` and `clean_safe` MCP tools) itself. The MCP server needs `codechisel` on `PATH`. Both the CLI and the MCP tools apply the repository's `.codechisel.toml` (ignore globs, rule modes, thresholds).
