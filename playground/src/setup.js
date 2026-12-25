const REPO = 'https://github.com/prathamekad/codechisel';

const MCP_JSON = `{
  "mcpServers": {
    "codechisel": { "command": "codechisel", "args": ["mcp"] }
  }
}`;

/** Copy-bar snippets pinned to the engine's version. path names the file a snippet belongs in. */
export function setupTabs(version) {
  return [
    { id: 'npx', label: 'npx', code: 'npx codechisel scan --base main' },
    { id: 'uvx', label: 'uvx', code: 'uvx codechisel scan --base main' },
    { id: 'brew', label: 'Homebrew', code: 'brew install prathamekad/tap/codechisel\ncodechisel scan --base main' },
    { id: 'cargo', label: 'Cargo', code: `cargo binstall --git ${REPO} codechisel-cli\ncodechisel clean --apply` },
    {
      id: 'action',
      label: 'GitHub Action',
      path: '.github/workflows/codechisel.yml (steps)',
      code: `- uses: actions/checkout@v4
  with:
    fetch-depth: 0
- uses: prathamekad/codechisel@v${version}
  with:
    mode: scan`,
    },
    {
      id: 'pre-commit',
      label: 'pre-commit',
      path: '.pre-commit-config.yaml',
      code: `repos:
  - repo: ${REPO}
    rev: v${version}
    hooks:
      - id: codechisel-scan
      - id: codechisel-clean`,
    },
    { id: 'kiro', label: 'Kiro', path: '.kiro/settings/mcp.json', code: MCP_JSON },
    { id: 'claude', label: 'Claude Code', code: 'claude mcp add codechisel -- codechisel mcp' },
    { id: 'cursor', label: 'Cursor', path: '.cursor/mcp.json', code: MCP_JSON },
  ];
}
