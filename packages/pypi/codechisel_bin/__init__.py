"""Launcher for the CodeChisel binary.

Downloads the GitHub Release archive for this platform once, verifies it against the
release's SHA256SUMS.txt, caches the binary, and runs it with the caller's arguments.
Standard library only.
"""

from __future__ import annotations

import hashlib
import http.client
import io
import os
import platform
import re
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
from pathlib import Path, PurePosixPath
from typing import Mapping, Optional, Sequence
from urllib.parse import urlsplit

__version__ = "0.1.0"

RELEASES = "https://github.com/prathamekad/codechisel/releases/download"
CHECKSUMS = "SHA256SUMS.txt"
MAX_DOWNLOAD_BYTES = 100 * 1024 * 1024
TIMEOUT_SECONDS = 60
LOOPBACK_HOSTS = {"localhost", "127.0.0.1", "::1"}

#: (sys.platform, normalized machine) -> GitHub Release asset name.
TARGETS = {
    ("linux", "x86_64"): "codechisel-x86_64-linux.tar.gz",
    ("linux", "aarch64"): "codechisel-aarch64-linux.tar.gz",
    ("darwin", "aarch64"): "codechisel-aarch64-macos.tar.gz",
    ("darwin", "x86_64"): "codechisel-x86_64-macos.tar.gz",
    ("win32", "x86_64"): "codechisel-x86_64-windows.zip",
}
_MACHINE_ALIASES = {"amd64": "x86_64", "x64": "x86_64", "arm64": "aarch64"}
_CHECKSUM_LINE = re.compile(r"^([0-9a-fA-F]{64}) [ *](.+)$")


class LauncherError(Exception):
    """The binary could not be resolved, downloaded, or verified."""


def resolve_target(system: Optional[str] = None, machine: Optional[str] = None) -> tuple[str, str]:
    system = system or sys.platform
    machine = (machine or platform.machine()).lower()
    machine = _MACHINE_ALIASES.get(machine, machine)
    asset = TARGETS.get((system, machine))
    if asset is None:
        raise LauncherError(
            f"no prebuilt binary for {system}-{machine}; build from source: "
            "https://github.com/prathamekad/codechisel#install--build"
        )
    return asset, "codechisel.exe" if system == "win32" else "codechisel"


def cache_dir(env: Mapping[str, str], system: str) -> Path:
    if system == "win32":
        local = env.get("LOCALAPPDATA") or str(Path.home() / "AppData" / "Local")
        return Path(local) / "codechisel" / "cache" / __version__
    base = env.get("XDG_CACHE_HOME") or str(Path.home() / ".cache")
    return Path(base) / "codechisel" / __version__


def check_url(url: str) -> None:
    parts = urlsplit(url)
    if parts.scheme == "https" or (parts.scheme == "http" and parts.hostname in LOOPBACK_HOSTS):
        return
    raise LauncherError(f"refusing to download over {parts.scheme}: from {parts.hostname}; use https")


class _CheckedRedirects(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        check_url(newurl)
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def download(url: str) -> bytes:
    try:
        check_url(url)
        opener = urllib.request.build_opener(_CheckedRedirects())
        request = urllib.request.Request(url, headers={"User-Agent": f"codechisel-pypi/{__version__}"})
        with opener.open(request, timeout=TIMEOUT_SECONDS) as response:
            data = response.read(MAX_DOWNLOAD_BYTES + 1)
    # ValueError covers malformed URLs; HTTPException covers truncated bodies (IncompleteRead).
    except (OSError, ValueError, http.client.HTTPException) as err:
        raise LauncherError(f"GET {url} failed: {err}") from err
    if len(data) > MAX_DOWNLOAD_BYTES:
        raise LauncherError(f"{url} is larger than {MAX_DOWNLOAD_BYTES} bytes")
    return data


def expected_digest(sums: str, asset: str) -> str:
    for line in sums.splitlines():
        match = _CHECKSUM_LINE.match(line.rstrip())
        if match and match.group(2) == asset:
            return match.group(1).lower()
    raise LauncherError(f"{CHECKSUMS} has no entry for {asset}; refusing to install it")


def verify_checksum(archive: bytes, sums: str, asset: str) -> None:
    expected = expected_digest(sums, asset)
    actual = hashlib.sha256(archive).hexdigest()
    if actual != expected:
        raise LauncherError(
            f"checksum mismatch for {asset} (expected {expected}, got {actual}); refusing to install it"
        )


def safe_entry_name(raw: str) -> str:
    name = raw.replace("\\", "/")
    if name.startswith("/") or re.match(r"^[A-Za-z]:", name) or ".." in name.split("/"):
        raise LauncherError(f"refusing archive with unsafe entry path {raw!r}")
    return str(PurePosixPath(*[part for part in name.split("/") if part not in ("", ".")]))


def _zip_binary(archive: bytes, binary: str) -> Optional[bytes]:
    found = None
    with zipfile.ZipFile(io.BytesIO(archive)) as bundle:
        for info in bundle.infolist():
            name = safe_entry_name(info.filename)
            if info.flag_bits & 0x1:
                raise LauncherError(f"refusing encrypted zip entry {info.filename!r}")
            if (info.external_attr >> 16) & 0o170000 == 0o120000:
                raise LauncherError(f"refusing zip symlink entry {info.filename!r}")
            if not info.is_dir() and name == binary:
                found = bundle.read(info)
    return found


def _tar_binary(archive: bytes, binary: str) -> Optional[bytes]:
    found = None
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as bundle:
        for member in bundle.getmembers():
            name = safe_entry_name(member.name)
            if not (member.isfile() or member.isdir()):
                raise LauncherError(f"refusing tar entry {member.name!r} that is not a file or directory")
            if member.isfile() and name == binary:
                extracted = bundle.extractfile(member)
                found = extracted.read() if extracted else None
    return found


def extract_binary(archive: bytes, asset: str, binary: str) -> bytes:
    """Returns `binary` from the archive after checking every entry, not just that one."""
    found = _zip_binary(archive, binary) if asset.endswith(".zip") else _tar_binary(archive, binary)
    if found is None:
        raise LauncherError(f"{asset} does not contain {binary}")
    return found

def install_binary(contents: bytes, target: Path) -> None:
    """Writes to a temp file and renames it so a crash never leaves a partial binary."""
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, temp = tempfile.mkstemp(dir=target.parent, prefix=f"{target.name}.", suffix=".tmp")
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(contents)
        os.chmod(temp, 0o755)
        os.replace(temp, target)
    except OSError:
        Path(temp).unlink(missing_ok=True)
        # A concurrent launcher may have installed (and be running) the same binary.
        if not target.exists():
            raise


def ensure_binary(
    env: Optional[Mapping[str, str]] = None,
    system: Optional[str] = None,
    machine: Optional[str] = None,
) -> Path:
    env = os.environ if env is None else env
    if env.get("CODECHISEL_BIN"):
        return Path(env["CODECHISEL_BIN"])
    system = system or sys.platform
    asset, binary = resolve_target(system, machine)
    target = cache_dir(env, system) / binary
    if target.exists():
        return target
    base = (env.get("CODECHISEL_DOWNLOAD_BASE_URL") or f"{RELEASES}/v{__version__}").rstrip("/")
    print(f"codechisel: downloading v{__version__} ({asset})", file=sys.stderr)
    # A checksum list that is not UTF-8 simply has no matching entry.
    sums = download(f"{base}/{CHECKSUMS}").decode("utf-8", errors="replace")
    archive = download(f"{base}/{asset}")
    verify_checksum(archive, sums, asset)
    install_binary(extract_binary(archive, asset, binary), target)
    return target


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    try:
        binary = ensure_binary()
    except (LauncherError, OSError, tarfile.TarError, zipfile.BadZipFile, NotImplementedError) as err:
        print(f"codechisel: {err}", file=sys.stderr)
        return 1
    try:
        code = subprocess.call([str(binary), *args])
    except OSError as err:
        print(f"codechisel: cannot run {binary}: {err}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130
    # A negative code means the child died from that signal; report it like a shell does.
    return 128 - code if code < 0 else code
