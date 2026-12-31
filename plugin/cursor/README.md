# CodeChisel for Cursor

Copy the `.cursor/` directory into your project root:

| File | What it does |
| --- | --- |
| `.cursor/mcp.json` | Registers the `codechisel mcp` server. Merge the `codechisel` entry if the file exists, or put it in `~/.cursor/mcp.json` for every project. |
| `.cursor/rules/codechisel.mdc` | Clean coding rules, attached when the agent works on TypeScript, JavaScript, Python, Go, Rust, Java, Kotlin, C, C++, or C# files. |

```bash
mkdir -p .cursor/rules
cp plugin/cursor/.cursor/mcp.json .cursor/
cp plugin/cursor/.cursor/rules/codechisel.mdc .cursor/rules/
```

The MCP server needs `codechisel` on `PATH`. Before finishing a change, ask the agent to run `scan_slop` and `clean_safe` on the diff, or run `codechisel scan` yourself. The MCP tools apply the repository's `.codechisel.toml` (ignore globs, rule modes, thresholds).
