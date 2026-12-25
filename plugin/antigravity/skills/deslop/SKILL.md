---
name: deslop
description: Clean AI-generated code bloat from the current git diff or specified files using CodeChisel without breaking logic or public API contracts. Use after implementing a feature or before opening a pull request.
---

# CodeChisel Safe Cleanup Workflow

Use the `codechisel` MCP tools in this exact order so deterministic AST rules handle mechanical noise and structural refactors stay grounded in repository conventions:

1. **Scan the diff (read-only):**
   Call `scan_slop` with `scope: "git_diff"` (or explicit `paths` if the user targeted specific files). Review Tier 1 (`safe`) and Tier 2 (`diagnostic`) findings.

2. **Apply provably safe Tier 1 cleanups:**
   - First call `clean_safe` with `dry_run: true` to inspect the exact unified diff.
   - Then call `clean_safe` with `dry_run: false`. CodeChisel automatically checks syntax and public export preservation before writing. Only pass `verify_command` if the MCP server was explicitly started with `--allow-exec`; otherwise run the repository's test/typecheck command directly in your terminal after applying.

3. **Address high-signal Tier 2 diagnostics in the repo's own voice:**
   - Call `repo_conventions` to check comment density, formatting conventions, and existing shared utilities (`existing_utils`).
   - Replace reinvented helpers with imports from existing repo utilities, flatten deep nesting with guard clauses, collapse single-use pass-through wrappers, and trim parroting docstrings—without altering runtime behavior, error contracts, or public exports.
   - Skip any diagnostic where changing the code would obscure intent or risk changing behavior.

4. **Verify before reporting done:**
   Call `verify_changes` (omitting `command` unless `--allow-exec` is enabled) to verify AST syntax health, and run the project's test/typecheck suite in the terminal. Never claim tests passed if no test command was executed.
