# codechisel (npm launcher)

Runs the [CodeChisel](https://github.com/prathamekad/codechisel) CLI and MCP server without a Rust toolchain:

```bash
npx codechisel scan --base main
npx codechisel clean --apply
npx codechisel mcp
```

The package has no dependencies and contains no binary. On first run it downloads the prebuilt binary for your platform from the matching GitHub Release (`v<package version>`), then reuses it from the cache.

## Trust model

1. Downloads `SHA256SUMS.txt` and the platform archive over HTTPS.
2. Computes the archive's SHA-256 and refuses to install it if the digest is missing or different.
3. Rejects any archive entry with an absolute path, a `..` component, or a link, then extracts only the `codechisel` binary.
4. Writes the binary to a temporary file and renames it into the cache, so an interrupted download never leaves a partial binary.
5. Runs it with your arguments, stdin, stdout, and stderr, and exits with its exit code.

| Platform | Archive |
| --- | --- |
| Linux x64 / arm64 | `codechisel-x86_64-linux.tar.gz` / `codechisel-aarch64-linux.tar.gz` |
| macOS arm64 / x64 | `codechisel-aarch64-macos.tar.gz` / `codechisel-x86_64-macos.tar.gz` |
| Windows x64 | `codechisel-x86_64-windows.zip` |

Cache location: `%LOCALAPPDATA%\codechisel\cache\<version>\` on Windows, `$XDG_CACHE_HOME/codechisel/<version>/` (default `~/.cache/codechisel/<version>/`) elsewhere.

## Environment variables

| Variable | Effect |
| --- | --- |
| `CODECHISEL_BIN` | Run this binary instead of downloading one. |
| `CODECHISEL_DOWNLOAD_BASE_URL` | Download `SHA256SUMS.txt` and archives from this base URL (a mirror). Plain `http://` is allowed only for loopback hosts. |

## Tests

```bash
npm test   # offline: uses a local mock HTTP server
```
