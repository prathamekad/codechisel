# CodeChisel for Kiro

These files mirror the layout of a workspace `.kiro/` directory. Copy them into your project (or into `~/.kiro/` for every workspace):

| File | Copy to | What it does |
| --- | --- | --- |
| `hooks/codechisel.json` | `.kiro/hooks/codechisel.json` | `UserPromptSubmit` records findings that already exist; `Stop` hands the agent any new SAFE-FIX findings it introduced, which starts one more turn. Works in Kiro IDE 1.x and Kiro CLI. |
| `settings/mcp.json` | `.kiro/settings/mcp.json` | Starts the `codechisel mcp` server (`scan_slop`, `clean_safe`, `explain_rule`, `repo_conventions`, `verify_changes`). Merge the `codechisel` entry if the file exists. |
| `steering/codechisel.md` | `.kiro/steering/codechisel.md` | Clean coding rules, included when the agent works on TypeScript, JavaScript, Python, Go, Rust, Java, Kotlin, C, C++, or C# files. |

```bash
mkdir -p .kiro/hooks .kiro/settings .kiro/steering
cp plugin/kiro/hooks/codechisel.json .kiro/hooks/
cp plugin/kiro/settings/mcp.json .kiro/settings/
cp plugin/kiro/steering/codechisel.md .kiro/steering/
```

The hooks need `codechisel` on `PATH` (`npm i -g codechisel`, `pipx install codechisel`, or `cargo binstall --git https://github.com/prathamekad/codechisel codechisel-cli`). Both hooks fail open: they print `{}` when there is nothing to report, outside a Git worktree, or when the input has no session ID.

The hooks and MCP tools apply the repository's `.codechisel.toml` (ignore globs, rule modes, thresholds), so agents see the same findings as `codechisel scan`.

Custom Kiro CLI agents load steering only through `resources`. Add `"file://.kiro/steering/codechisel.md"` to the agent's `resources` and set `"includeMcpJson": true` to use the MCP server.
