import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
import zipfile
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PACKAGE_ROOT = Path(__file__).resolve().parents[1]
REPO_ROOT = PACKAGE_ROOT.parents[1]
sys.path.insert(0, str(PACKAGE_ROOT))

import codechisel_bin as launcher  # noqa: E402

BINARY = b"#!/bin/sh\necho fake codechisel\n"


def tar_gz(entries):
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as bundle:
        for name, data, kind in entries:
            info = tarfile.TarInfo(name)
            info.type = kind
            if kind == tarfile.SYMTYPE:
                info.linkname = "/etc/passwd"
            info.size = len(data)
            bundle.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


def zip_bytes(entries):
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as bundle:
        for name, data in entries:
            bundle.writestr(name, data)
    return buffer.getvalue()


def release_files(asset, archive, digest=None):
    digest = digest or hashlib.sha256(archive).hexdigest()
    sums = f"{'0' * 64}  other.tar.gz\n{digest}  {asset}\n".encode()
    return {f"/{launcher.CHECKSUMS}": sums, f"/{asset}": archive}


@contextmanager
def serve(routes):
    hits = {}

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            hits[self.path] = hits.get(self.path, 0) + 1
            route = routes.get(self.path)
            if route is None:
                self.send_response(404)
                self.end_headers()
            elif isinstance(route, dict):
                self.send_response(302)
                self.send_header("Location", route["redirect"])
                self.end_headers()
            else:
                self.send_response(200)
                self.send_header("Content-Length", str(len(route)))
                self.end_headers()
                self.wfile.write(route)

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}", hits
    finally:
        server.shutdown()
        server.server_close()


class LauncherTests(unittest.TestCase):
    def setUp(self):
        self._home = tempfile.TemporaryDirectory()
        self.addCleanup(self._home.cleanup)
        self.env = {"XDG_CACHE_HOME": self._home.name, "LOCALAPPDATA": self._home.name}

    def test_targets_match_the_release_workflow_assets(self):
        workflow = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        released = sorted(re.findall(r"^\s+asset: (\S+)$", workflow, re.MULTILINE))
        self.assertEqual(sorted(launcher.TARGETS.values()), released)
        self.assertEqual(
            launcher.resolve_target("win32", "AMD64"), ("codechisel-x86_64-windows.zip", "codechisel.exe")
        )
        self.assertEqual(
            launcher.resolve_target("darwin", "arm64"), ("codechisel-aarch64-macos.tar.gz", "codechisel")
        )
        with self.assertRaisesRegex(launcher.LauncherError, "no prebuilt binary for linux-i686"):
            launcher.resolve_target("linux", "i686")

    def test_cache_dir_is_versioned_per_user(self):
        self.assertEqual(
            launcher.cache_dir({"XDG_CACHE_HOME": "/c"}, "linux"), Path("/c", "codechisel", launcher.__version__)
        )
        self.assertEqual(
            launcher.cache_dir({"LOCALAPPDATA": "L"}, "win32"),
            Path("L", "codechisel", "cache", launcher.__version__),
        )

    def test_downloads_verifies_installs_and_reuses_cached_binary(self):
        asset = launcher.TARGETS[("linux", "x86_64")]
        archive = tar_gz([("./codechisel", BINARY, tarfile.REGTYPE)])
        with serve(release_files(asset, archive)) as (base, hits):
            env = {**self.env, "CODECHISEL_DOWNLOAD_BASE_URL": base + "/"}
            path = launcher.ensure_binary(env, "linux", "x86_64")
            self.assertEqual(path, launcher.cache_dir(env, "linux") / "codechisel")
            self.assertEqual(path.read_bytes(), BINARY)
            if os.name == "posix":
                self.assertEqual(path.stat().st_mode & 0o111, 0o111)
            self.assertEqual(launcher.ensure_binary(env, "linux", "x86_64"), path)
            self.assertEqual(hits[f"/{asset}"], 1)

    def test_extracts_windows_zip_after_redirect(self):
        asset = launcher.TARGETS[("win32", "x86_64")]
        routes = release_files(asset, zip_bytes([("codechisel.exe", BINARY)]))
        routes[f"/v/{asset}"] = routes[f"/{asset}"]
        routes[f"/{asset}"] = {"redirect": f"/v/{asset}"}
        with serve(routes) as (base, _):
            env = {**self.env, "CODECHISEL_DOWNLOAD_BASE_URL": base}
            path = launcher.ensure_binary(env, "win32", "amd64")
            self.assertEqual(path.name, "codechisel.exe")
            self.assertEqual(path.read_bytes(), BINARY)

    def test_fails_closed_on_checksum_mismatch_or_missing_entry(self):
        asset = launcher.TARGETS[("linux", "x86_64")]
        archive = tar_gz([("codechisel", BINARY, tarfile.REGTYPE)])
        missing = {f"/{launcher.CHECKSUMS}": f"{hashlib.sha256(archive).hexdigest()}  x.zip\n".encode()}
        for routes in (release_files(asset, archive, "f" * 64), {**release_files(asset, archive), **missing}):
            with self.subTest(sums=routes[f"/{launcher.CHECKSUMS}"]), serve(routes) as (base, _):
                env = {**self.env, "CODECHISEL_DOWNLOAD_BASE_URL": base}
                with self.assertRaisesRegex(launcher.LauncherError, "refusing to install"):
                    launcher.ensure_binary(env, "linux", "x86_64")
                self.assertFalse(launcher.cache_dir(env, "linux").exists())

    def test_rejects_traversal_absolute_and_link_entries(self):
        cases = {
            "tar traversal": ("x.tar.gz", tar_gz([("codechisel", BINARY, tarfile.REGTYPE), ("../../evil", BINARY, tarfile.REGTYPE)])),
            "tar absolute": ("x.tar.gz", tar_gz([("/etc/evil", BINARY, tarfile.REGTYPE)])),
            "tar symlink": ("x.tar.gz", tar_gz([("codechisel", b"", tarfile.SYMTYPE)])),
            "zip traversal": ("x.zip", zip_bytes([("..\\..\\evil.exe", BINARY)])),
            "zip drive": ("x.zip", zip_bytes([("C:/Windows/evil.exe", BINARY)])),
        }
        for label, (asset, archive) in cases.items():
            with self.subTest(label), self.assertRaisesRegex(launcher.LauncherError, "refusing"):
                launcher.extract_binary(archive, asset, "codechisel")
        with self.assertRaisesRegex(launcher.LauncherError, "does not contain codechisel"):
            launcher.extract_binary(tar_gz([("README.md", BINARY, tarfile.REGTYPE)]), "x.tar.gz", "codechisel")

    def test_refuses_plain_http_from_non_loopback_hosts(self):
        env = {**self.env, "CODECHISEL_DOWNLOAD_BASE_URL": "http://example.com/releases"}
        with self.assertRaisesRegex(launcher.LauncherError, "refusing to download over http"):
            launcher.ensure_binary(env, "linux", "x86_64")

    def test_malformed_mirror_urls_and_checksum_lists_fail_without_a_traceback(self):
        env = {**self.env, "CODECHISEL_DOWNLOAD_BASE_URL": "https://[::1"}
        with self.assertRaisesRegex(launcher.LauncherError, "failed: Invalid IPv6 URL"):
            launcher.ensure_binary(env, "linux", "x86_64")
        asset = launcher.TARGETS[("linux", "x86_64")]
        archive = tar_gz([("codechisel", BINARY, tarfile.REGTYPE)])
        routes = {f"/{launcher.CHECKSUMS}": b"\xff\xfe not utf-8\n", f"/{asset}": archive}
        with serve(routes) as (base, _):
            env = {**self.env, "CODECHISEL_DOWNLOAD_BASE_URL": base}
            with self.assertRaisesRegex(launcher.LauncherError, "no entry for"):
                launcher.ensure_binary(env, "linux", "x86_64")

    def test_forwards_arguments_stdio_and_exit_code(self):
        script = "import sys, json; sys.stdout.write(sys.stdin.read()); print(json.dumps(sys.argv[1:])); sys.exit(7)"
        result = subprocess.run(
            [sys.executable, "-m", "codechisel_bin", "-c", script, "a b", "--format", "json"],
            cwd=PACKAGE_ROOT,
            env={**os.environ, "CODECHISEL_BIN": sys.executable},
            input="from stdin\n",
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(result.stdout.splitlines(), ["from stdin", json.dumps(["a b", "--format", "json"])])

    def test_main_exits_1_and_never_runs_a_binary_whose_checksum_fails(self):
        asset, _ = launcher.resolve_target()
        archive = tar_gz([("codechisel", BINARY, tarfile.REGTYPE)])
        with serve(release_files(asset, archive, "e" * 64)) as (base, _):
            env = {k: v for k, v in os.environ.items() if k != "CODECHISEL_BIN"}
            env.update(self.env, CODECHISEL_DOWNLOAD_BASE_URL=base)
            result = subprocess.run(
                [sys.executable, "-m", "codechisel_bin", "--version"],
                cwd=PACKAGE_ROOT,
                env=env,
                capture_output=True,
                text=True,
            )
        self.assertEqual(result.returncode, 1)
        self.assertIn("checksum mismatch", result.stderr)


if __name__ == "__main__":
    unittest.main()
