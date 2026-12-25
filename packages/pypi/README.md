# codechisel (PyPI launcher)

Runs the [CodeChisel](https://github.com/prathamekad/codechisel) CLI and MCP server without a Rust toolchain:

```bash
uvx codechisel scan --base main
pipx run codechisel clean --apply
pip install codechisel && codechisel mcp
```

The package is pure Python with no dependencies and contains no binary. On first run it downloads the prebuilt binary for your platform from the matching GitHub Release (`v<package version>`), then reuses it from the cache.

## Trust model

1. Downloads `SHA256SUMS.txt` and the platform archive over HTTPS (redirects to plain HTTP are refused).
2. Computes the archive's SHA-256 and refuses to install it if the digest is missing or different.
3. Rejects any archive entry with an absolute path, a `..` component, or a link, then reads only the `codechisel` binary.
4. Writes the binary to a temporary file and renames it into the cache.
5. Runs it with your arguments and stdio and exits with its exit code.

Cache location: `%LOCALAPPDATA%\codechisel\cache\<version>\` on Windows, `$XDG_CACHE_HOME/codechisel/<version>/` (default `~/.cache/codechisel/<version>/`) elsewhere.

## Environment variables

| Variable | Effect |
| --- | --- |
| `CODECHISEL_BIN` | Run this binary instead of downloading one. |
| `CODECHISEL_DOWNLOAD_BASE_URL` | Download `SHA256SUMS.txt` and archives from this base URL (a mirror). Plain `http://` is allowed only for loopback hosts. |

`HTTPS_PROXY` and the other standard proxy variables are honored.

## Tests

```bash
python -m unittest discover -s tests   # offline: uses a local mock HTTP server
```
