#!/usr/bin/env python3
"""Deterministic offline tests for installer/install.sh and scripts/installer_channel.py.

Covers:
  - `--local` mode against a real 127.0.0.1 / localhost / [::1] HTTP server
    (unsigned binary + valid SHA-256 succeeds; bad SHA-256 fails; non-localhost
    binary URL fails; HTTP redirects fail).
  - `--local` strict rejection of non-localhost & deceptive manifest URLs.
  - Non-`--local` mandatory fail-closed cosign verification remains intact.
  - Per-channel installer rendering (`dev`, `stage`, `prod`), deterministic
    single-line rewrite, byte-for-byte body identity, SHA-256 readback, and
    mock S3 `publish-dev` / `promote` isolation.
  - Workflow wiring checks for `.github/workflows/release.yml` and
    `.github/workflows/manifest.yml`.

Run:
    python3 -m unittest discover -s scripts -p test_installer.py -v
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import stat
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch

import installer_channel as ic

REPO_ROOT = Path(__file__).resolve().parent.parent
INSTALL_SH = REPO_ROOT / "installer" / "install.sh"
RELEASE_YML = REPO_ROOT / ".github" / "workflows" / "release.yml"
MANIFEST_YML = REPO_ROOT / ".github" / "workflows" / "manifest.yml"
TEST_TARGET = "x86_64-unknown-linux-gnu"


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _make_manifest(binary_url: str, sha256_hex: str, size_bytes: int) -> bytes:
    payload = {
        "schema_version": 3,
        "version": "v20261201-0000",
        "released_at": "2026-12-01T00:00:00Z",
        "channel": "dev",
        "binaries": {
            "enscrive": {
                "source_version": "v20261201-0000",
                "kind": "binary",
                "platforms": {
                    TEST_TARGET: {
                        "url": binary_url,
                        "sha256": sha256_hex,
                        "size_bytes": size_bytes,
                    }
                },
            }
        },
        "compatibility": {"min_cli_version": "v20261201-0000"},
        "signature": None,
    }
    return json.dumps(payload).encode("utf-8")


class _IPv6ThreadingHTTPServer(ThreadingHTTPServer):
    address_family = socket.AF_INET6


def _start_fixture_server(
    routes: dict[str, tuple[int, bytes, dict[str, str]]],
    *,
    bind_host: str = "127.0.0.1",
    ipv6: bool = False,
):
    hits: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            hits.append(self.path)
            entry = routes.get(self.path)
            if entry is None:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            status, body, headers = entry
            self.send_response(status)
            for k, v in headers.items():
                self.send_header(k, v)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server_cls = _IPv6ThreadingHTTPServer if ipv6 else ThreadingHTTPServer
    httpd = server_cls((bind_host, 0), Handler)
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    return httpd, hits


def _make_clean_bin_dir(tmp_dir: Path, *, cosign_exit: int | None) -> str:
    """Build a minimal PATH directory that either omits cosign or injects a stub."""
    bin_dir = tmp_dir / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    required_tools = [
        "sh", "curl", "sha256sum", "shasum", "mktemp", "uname", "rm",
        "mkdir", "cp", "mv", "dirname", "chmod", "cut", "awk", "python3", "jq", "ls", "cat",
        "tr", "printf", "tar", "gzip",
    ]
    for tool in required_tools:
        found = shutil.which(tool)
        if found:
            link = bin_dir / tool
            if not link.exists():
                link.symlink_to(found)
    if cosign_exit is not None:
        stub = bin_dir / "cosign"
        stub.write_text(f"#!/bin/sh\necho 'stub cosign invoked' >&2\nexit {cosign_exit}\n")
        stub.chmod(0o755)
    return str(bin_dir)


def _packed(program: bytes) -> bytes:
    """As cosign's own release packs it."""
    import io
    import tarfile

    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for name, data in (("usr/bin/cosign-linux-amd64", program), ("../../escaped", b"x")):
            info = tarfile.TarInfo(name=name)
            info.size, info.mode = len(data), 0o755
            tf.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def _with_details(proc: subprocess.CompletedProcess[str]) -> subprocess.CompletedProcess[str]:
    """What the installer kept when it failed, behind what it said."""
    lines = proc.stderr.splitlines()
    if lines and lines[-1].startswith("Details: "):
        kept = Path(lines[-1].removeprefix("Details: "))
        proc.stderr += kept.read_text(encoding="utf-8")
        kept.unlink()
    return proc


class LocalModeInstallerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="test-installer-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.fixture_binary = b"#!/bin/sh\necho 'enscrive local test binary'\n"
        self.fixture_sha = _sha256_bytes(self.fixture_binary)

    def _run_installer(
        self,
        args: list[str],
        *,
        env_extra: dict[str, str] | None = None,
        cosign_exit: int | None = 99,
    ) -> subprocess.CompletedProcess[str]:
        clean_path = _make_clean_bin_dir(self.tmp, cosign_exit=cosign_exit)
        env = {
            "PATH": clean_path,
            "HOME": str(self.tmp / "home"),
            "LC_ALL": "C",
        }
        if env_extra:
            env.update(env_extra)
        return _with_details(subprocess.run(
            ["sh", str(INSTALL_SH), "--cli-only", *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        ))

    def _github_serves(self, cosign: bytes | None) -> None:
        """The installer's curl gets `cosign` from GitHub, or a failed download for None.
        Every other URL goes to the real curl."""
        bin_dir = Path(_make_clean_bin_dir(self.tmp, cosign_exit=None))
        served = self.tmp / "served-cosign"
        served.unlink(missing_ok=True)
        if cosign is not None:
            served.write_bytes(_packed(cosign))
        stub = bin_dir / "curl"
        stub.unlink()
        stub.write_text(
            "#!/bin/sh\n"
            f'case "$*" in *//github.com/sigstore/*) for o; do :; done; exec cp "{served}" "$o";; esac\n'
            f'exec {shutil.which("curl")} "$@"\n'
        )
        stub.chmod(0o755)

    def test_missing_cosign_is_fetched_pinned_and_installed(self):
        routes: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        httpd, _hits = _start_fixture_server(routes)
        self.addCleanup(httpd.shutdown)
        self.addCleanup(httpd.server_close)
        base = f"http://127.0.0.1:{httpd.server_address[1]}"
        routes["/enscrive"] = (200, self.fixture_binary, {})
        routes["/enscrive.bundle"] = (200, b"{}", {})
        routes["/latest.json"] = (
            200, _make_manifest(f"{base}/enscrive", self.fixture_sha, len(self.fixture_binary)), {})
        script = INSTALL_SH.read_text()
        pin = "ae1ecd212663f3693ad9edf8b1a183900c9a52d3155ba6e354237f9a0f6463fc"
        self.assertEqual(script.count(pin), 1)

        def install(name: str, cosign: bytes, pinned: bytes | None):
            """`pinned`: the bytes whose checksum the script carries; None keeps the real pin."""
            self._github_serves(cosign)
            sh = self.tmp / f"{name}.sh"
            sh.write_text(script if pinned is None else script.replace(pin, _sha256_bytes(pinned)))
            prefix = self.tmp / name
            proc = _with_details(subprocess.run(
                ["sh", str(sh), "--cli-only", f"--target={TEST_TARGET}", f"--prefix={prefix}",
                 f"--manifest-url={base}/latest.json"],
                env={"PATH": str(self.tmp / "bin"), "HOME": str(self.tmp / "home"), "LC_ALL": "C"},
                capture_output=True, text=True, timeout=30, check=False))
            return proc, prefix

        ran = self.tmp / "ran"
        good = f"#!/bin/sh\necho fetched cosign ran >> '{ran}'\nexit 0\n".encode()
        proc, prefix = install("good", good, good)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("fetched cosign ran", ran.read_text())
        ran.unlink()
        self.assertEqual((prefix / "cosign").read_bytes(), good)
        self.assertTrue((prefix / "enscrive").exists())

        self.assertFalse(list(self.tmp.rglob("escaped")))

        # Other bytes than the pinned ones are never run and nothing is installed.
        proc, prefix = install("wrong-bytes", good, None)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("does not match its pinned SHA256", proc.stderr)
        self.assertFalse(ran.exists())
        self.assertFalse(prefix.exists())

        # The fetched one verifies for real: its refusal stops the install.
        bad = b"#!/bin/sh\nexit 1\n"
        proc, prefix = install("refuses", bad, bad)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("cosign bundle verification FAILED", proc.stderr)
        self.assertFalse(prefix.exists())

    def test_local_succeeds_with_127_0_0_1_unsigned_binary_and_valid_sha256(self):
        routes: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        httpd, hits = _start_fixture_server(routes)
        self.addCleanup(httpd.shutdown)
        self.addCleanup(httpd.server_close)
        port = httpd.server_address[1]
        base = f"http://127.0.0.1:{port}"
        routes["/enscrive"] = (200, self.fixture_binary, {})
        routes["/latest.json"] = (
            200,
            _make_manifest(f"{base}/enscrive", self.fixture_sha, len(self.fixture_binary)),
            {"Content-Type": "application/json"},
        )

        prefix = self.tmp / "prefix-ok"
        # cosign stub exits 99 if invoked — proves cosign is skipped under --local.
        proc = self._run_installer(
            [
                f"--target={TEST_TARGET}",
                f"--prefix={prefix}",
                f"--manifest-url={base}/latest.json",
                "--local",
            ],
            cosign_exit=99,
        )
        self.assertEqual(proc.returncode, 0, f"stdout={proc.stdout}\nstderr={proc.stderr}")
        installed = prefix / "enscrive"
        self.assertTrue(installed.is_file())
        self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
        self.assertEqual(installed.read_bytes(), self.fixture_binary)
        self.assertIn("The enscrive command: downloaded, checksum checked, signature not", proc.stdout)
        self.assertIn("--local mode active", proc.stderr)
        self.assertNotIn("stub cosign invoked", proc.stderr)
        self.assertIn("/latest.json", hits)
        self.assertIn("/enscrive", hits)
        self.assertNotIn("/enscrive.bundle", hits)

    def test_local_succeeds_with_localhost_hostname_and_env_var(self):
        routes: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        httpd, _hits = _start_fixture_server(routes)
        self.addCleanup(httpd.shutdown)
        self.addCleanup(httpd.server_close)
        port = httpd.server_address[1]
        base = f"http://localhost:{port}"
        routes["/enscrive"] = (200, self.fixture_binary, {})
        routes["/latest.json"] = (
            200,
            _make_manifest(f"{base}/enscrive", self.fixture_sha, len(self.fixture_binary)),
            {"Content-Type": "application/json"},
        )

        prefix = self.tmp / "prefix-localhost"
        proc = self._run_installer(
            [f"--target={TEST_TARGET}", f"--prefix={prefix}", "--local"],
            env_extra={"ENSCRIVE_MANIFEST_URL": f"{base}/latest.json"},
            cosign_exit=None,
        )
        self.assertEqual(proc.returncode, 0, f"stdout={proc.stdout}\nstderr={proc.stderr}")
        self.assertEqual((prefix / "enscrive").read_bytes(), self.fixture_binary)

    def test_local_succeeds_with_ipv6_loopback_bracket_url(self):
        routes: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        try:
            httpd, _hits = _start_fixture_server(routes, bind_host="::1", ipv6=True)
        except OSError:
            self.skipTest("IPv6 loopback ::1 not available in this environment")
        self.addCleanup(httpd.shutdown)
        self.addCleanup(httpd.server_close)
        port = httpd.server_address[1]
        base = f"http://[::1]:{port}"
        routes["/enscrive"] = (200, self.fixture_binary, {})
        routes["/latest.json"] = (
            200,
            _make_manifest(f"{base}/enscrive", self.fixture_sha, len(self.fixture_binary)),
            {"Content-Type": "application/json"},
        )

        prefix = self.tmp / "prefix-ipv6"
        proc = self._run_installer(
            [
                f"--target={TEST_TARGET}",
                f"--prefix={prefix}",
                f"--manifest-url={base}/latest.json",
                "--local",
            ],
            cosign_exit=None,
        )
        self.assertEqual(proc.returncode, 0, f"stdout={proc.stdout}\nstderr={proc.stderr}")
        self.assertEqual((prefix / "enscrive").read_bytes(), self.fixture_binary)

    def test_local_fails_on_bad_sha256_and_installs_nothing(self):
        routes: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        httpd, _hits = _start_fixture_server(routes)
        self.addCleanup(httpd.shutdown)
        self.addCleanup(httpd.server_close)
        port = httpd.server_address[1]
        base = f"http://127.0.0.1:{port}"
        routes["/enscrive"] = (200, self.fixture_binary, {})
        routes["/latest.json"] = (
            200,
            _make_manifest(f"{base}/enscrive", "0" * 64, len(self.fixture_binary)),
            {"Content-Type": "application/json"},
        )

        prefix = self.tmp / "prefix-bad-sha"
        proc = self._run_installer(
            [
                f"--target={TEST_TARGET}",
                f"--prefix={prefix}",
                f"--manifest-url={base}/latest.json",
                "--local",
            ],
            cosign_exit=None,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("SHA256 mismatch", proc.stderr)
        self.assertFalse((prefix / "enscrive").exists())

    def test_local_rejects_non_localhost_binary_url_in_local_manifest(self):
        routes: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        httpd, _hits = _start_fixture_server(routes)
        self.addCleanup(httpd.shutdown)
        self.addCleanup(httpd.server_close)
        port = httpd.server_address[1]
        base = f"http://127.0.0.1:{port}"
        routes["/latest.json"] = (
            200,
            _make_manifest("https://evil.example/enscrive", self.fixture_sha, len(self.fixture_binary)),
            {"Content-Type": "application/json"},
        )

        prefix = self.tmp / "prefix-evil-bin"
        proc = self._run_installer(
            [
                f"--target={TEST_TARGET}",
                f"--prefix={prefix}",
                f"--manifest-url={base}/latest.json",
                "--local",
            ],
            cosign_exit=None,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("non-localhost URL", proc.stderr)
        self.assertFalse((prefix / "enscrive").exists())

    def test_local_refuses_http_redirects(self):
        target_routes: dict[str, tuple[int, bytes, dict[str, str]]] = {
            "/enscrive": (200, self.fixture_binary, {}),
        }
        target_httpd, target_hits = _start_fixture_server(target_routes)
        self.addCleanup(target_httpd.shutdown)
        self.addCleanup(target_httpd.server_close)
        target_port = target_httpd.server_address[1]
        target_base = f"http://127.0.0.1:{target_port}"
        target_routes["/latest.json"] = (
            200,
            _make_manifest(f"{target_base}/enscrive", self.fixture_sha, len(self.fixture_binary)),
            {"Content-Type": "application/json"},
        )

        origin_routes: dict[str, tuple[int, bytes, dict[str, str]]] = {
            "/latest.json": (302, b"", {"Location": f"{target_base}/latest.json"}),
        }
        origin_httpd, _origin_hits = _start_fixture_server(origin_routes)
        self.addCleanup(origin_httpd.shutdown)
        self.addCleanup(origin_httpd.server_close)
        origin_port = origin_httpd.server_address[1]

        prefix = self.tmp / "prefix-redir"
        proc = self._run_installer(
            [
                f"--target={TEST_TARGET}",
                f"--prefix={prefix}",
                f"--manifest-url=http://127.0.0.1:{origin_port}/latest.json",
                "--local",
            ],
            cosign_exit=None,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(target_hits, [], "redirect target must never be contacted in --local mode")
        self.assertFalse((prefix / "enscrive").exists())

    def test_local_rejects_default_remote_manifest_url(self):
        prefix = self.tmp / "prefix-default"
        proc = self._run_installer(
            [f"--target={TEST_TARGET}", f"--prefix={prefix}", "--local"],
            cosign_exit=None,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("--local is ONLY permitted with a localhost manifest URL", proc.stderr)
        self.assertIn("install.enscrive.io", proc.stderr)
        self.assertFalse((prefix / "enscrive").exists())

    def test_local_rejects_non_localhost_and_sneaky_urls(self):
        rejected_urls = [
            "https://evil.example/latest.json",
            "https://localhost.evil.example/latest.json",
            "http://evil.localhost/latest.json",
            "http://localhost@evil.example/latest.json",
            "http://user@localhost@evil.example/latest.json",
            "http://localhost:80@evil.example/latest.json",
            "http://user:pass@127.0.0.1:8080/latest.json",
            "https://127.0.0.1.evil.example/latest.json",
            "http://127.0.0.2:8080/latest.json",
            "http://0.0.0.0:8080/latest.json",
            "http://[::1].evil.example/latest.json",
            "http://[::1]evil/latest.json",
            r"http://localhost\@evil.example/latest.json",
            "http://localhost%2e.evil.example/latest.json",
            "http://localhost%40evil.example/latest.json",
            "http://localhost./latest.json",
            "http://localhost:/latest.json",
            "http://[::1]:/latest.json",
            "http://localhost:0/latest.json",
            "http://localhost:080/latest.json",
            "http://localhost:65536/latest.json",
            "http://localhost:999999999999/latest.json",
            "http://localhost:abc/latest.json",
            "http://localhost:80:90/latest.json",
            "file:///tmp/latest.json",
            "file://localhost/tmp/latest.json",
            "ftp://localhost/latest.json",
            "http://localhost /latest.json",
            "http://localhost\n/latest.json",
            "http://localhost/latest.json\n",
            "http://localhost\t/latest.json",
            "",
        ]
        for url in rejected_urls:
            with self.subTest(url=url):
                prefix = self.tmp / "prefix-reject"
                proc = self._run_installer(
                    [
                        f"--target={TEST_TARGET}",
                        f"--prefix={prefix}",
                        f"--manifest-url={url}",
                        "--local",
                    ],
                    cosign_exit=None,
                )
                self.assertNotEqual(
                    proc.returncode,
                    0,
                    f"expected --local to reject {url!r}, stdout={proc.stdout!r} stderr={proc.stderr!r}",
                )
                self.assertIn("--local is ONLY permitted with a localhost manifest URL", proc.stderr)
                self.assertFalse((prefix / "enscrive").exists())

        # Also reject sneaky URL supplied via ENSCRIVE_MANIFEST_URL env var.
        prefix_env = self.tmp / "prefix-reject-env"
        proc_env = self._run_installer(
            [f"--target={TEST_TARGET}", f"--prefix={prefix_env}", "--local"],
            env_extra={"ENSCRIVE_MANIFEST_URL": "https://localhost.evil.example/latest.json"},
            cosign_exit=None,
        )
        self.assertNotEqual(proc_env.returncode, 0)
        self.assertIn("--local is ONLY permitted with a localhost manifest URL", proc_env.stderr)
        self.assertFalse((prefix_env / "enscrive").exists())

    def test_non_local_still_fails_closed_on_cosign(self):
        routes: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        httpd, _hits = _start_fixture_server(routes)
        self.addCleanup(httpd.shutdown)
        self.addCleanup(httpd.server_close)
        port = httpd.server_address[1]
        base = f"http://127.0.0.1:{port}"
        routes["/enscrive"] = (200, self.fixture_binary, {})
        routes["/latest.json"] = (
            200,
            _make_manifest(f"{base}/enscrive", self.fixture_sha, len(self.fixture_binary)),
            {"Content-Type": "application/json"},
        )

        # Case 1: missing cosign, and none can be fetched -> hard fail.
        self._github_serves(None)
        prefix1 = self.tmp / "prefix-no-cosign"
        proc1 = self._run_installer(
            [
                f"--target={TEST_TARGET}",
                f"--prefix={prefix1}",
                f"--manifest-url={base}/latest.json",
            ],
            cosign_exit=None,
        )
        self.assertNotEqual(proc1.returncode, 0)
        self.assertIn("cosign is required", proc1.stderr)
        self.assertFalse((prefix1 / "enscrive").exists())

        # Case 2: cosign present, bundle missing -> hard fail.
        prefix2 = self.tmp / "prefix-no-bundle"
        proc2 = self._run_installer(
            [
                f"--target={TEST_TARGET}",
                f"--prefix={prefix2}",
                f"--manifest-url={base}/latest.json",
            ],
            cosign_exit=0,
        )
        self.assertNotEqual(proc2.returncode, 0)
        self.assertIn("failed to download cosign bundle", proc2.stderr)
        self.assertFalse((prefix2 / "enscrive").exists())

        # Case 3: cosign present, bundle present, verification fails -> hard fail.
        routes["/enscrive.bundle"] = (200, b"{}", {"Content-Type": "application/json"})
        prefix3 = self.tmp / "prefix-bad-sig"
        proc3 = self._run_installer(
            [
                f"--target={TEST_TARGET}",
                f"--prefix={prefix3}",
                f"--manifest-url={base}/latest.json",
            ],
            cosign_exit=1,
        )
        self.assertNotEqual(proc3.returncode, 0)
        self.assertIn("cosign bundle verification FAILED", proc3.stderr)
        self.assertFalse((prefix3 / "enscrive").exists())


class FakeS3Store:
    def __init__(self):
        self.objects: dict[str, tuple[bytes, str]] = {}
        self.puts: list[str] = []
        self.copies: list[tuple[str, str]] = []
        self.corrupt_next_get_key: str | None = None
        self.corrupt_etag_key: str | None = None

    def seed(self, key: str, data: bytes) -> str:
        etag = f'"{hashlib.md5(data).hexdigest()}"'
        self.objects[key] = (data, etag)
        return etag

    def get(self, key: str) -> tuple[bytes, str] | None:
        entry = self.objects.get(key)
        if entry is None:
            return None
        data, etag = entry
        if self.corrupt_next_get_key == key:
            self.corrupt_next_get_key = None
            return data + b"# tampered\n", etag
        if self.corrupt_etag_key == key:
            self.corrupt_etag_key = None
            return data, '"different-etag"'
        return data, etag

    def put(self, key: str, data: bytes, *, content_type: str, cache_control: str) -> None:
        assert content_type == ic.CONTENT_TYPE
        assert cache_control == ic.CACHE_CONTROL
        self.puts.append(key)
        self.seed(key, data)

    def copy(
        self,
        source_key: str,
        dest_key: str,
        *,
        content_type: str,
        cache_control: str,
    ) -> None:
        assert content_type == ic.CONTENT_TYPE
        assert cache_control == ic.CACHE_CONTROL
        self.copies.append((source_key, dest_key))
        data, etag = self.objects[source_key]
        self.objects[dest_key] = (data, etag)


class InstallerChannelTests(unittest.TestCase):
    def test_channel_default_manifest_urls_are_exact_and_deterministic(self):
        dev_bytes = INSTALL_SH.read_bytes()
        dev_sha = ic.verify_channel(dev_bytes, "dev")

        stage_bytes_1 = ic.rewrite_channel(dev_bytes, "dev", "stage")
        stage_bytes_2 = ic.rewrite_channel(dev_bytes, "dev", "stage")
        self.assertEqual(stage_bytes_1, stage_bytes_2)

        prod_bytes_1 = ic.rewrite_channel(stage_bytes_1, "stage", "prod")
        prod_bytes_2 = ic.rewrite_channel(stage_bytes_1, "stage", "prod")
        self.assertEqual(prod_bytes_1, prod_bytes_2)

        # Exact expected DEFAULT_MANIFEST_URL in each rendered channel script.
        expected = {
            "dev": (dev_bytes, 'DEFAULT_MANIFEST_URL="https://install.enscrive.io/releases/dev/latest.json"'),
            "stage": (stage_bytes_1, 'DEFAULT_MANIFEST_URL="https://install.enscrive.io/releases/stage/latest.json"'),
            "prod": (prod_bytes_1, 'DEFAULT_MANIFEST_URL="https://install.enscrive.io/releases/prod/latest.json"'),
        }
        with tempfile.TemporaryDirectory(prefix="test-ch-render-") as tmp:
            for ch, (script_bytes, expected_line) in expected.items():
                text = script_bytes.decode("utf-8")
                lines = [ln for ln in text.splitlines() if ln.startswith("DEFAULT_MANIFEST_URL=")]
                self.assertEqual(lines, [expected_line], f"unexpected default manifest URL for {ch}")

                # Verify valid POSIX sh syntax and --help on every channel variant.
                p = Path(tmp) / f"{ch}-install.sh"
                p.write_bytes(script_bytes)
                chk = subprocess.run(["sh", "-n", str(p)], capture_output=True, text=True)
                self.assertEqual(chk.returncode, 0, f"sh -n failed for {ch}: {chk.stderr}")
                hlp = subprocess.run(["sh", str(p), "--help"], capture_output=True, text=True)
                self.assertEqual(hlp.returncode, 0, f"--help failed for {ch}: {hlp.stderr}")

        # Reversing prod -> stage -> dev recovers the exact SHA-256 of git installer/install.sh.
        roundtrip_stage = ic.rewrite_channel(prod_bytes_1, "prod", "stage")
        roundtrip_dev = ic.rewrite_channel(roundtrip_stage, "stage", "dev")
        self.assertEqual(_sha256_bytes(roundtrip_dev), dev_sha)
        self.assertEqual(roundtrip_dev, dev_bytes)

        # CLI `render` subcommand produces identical bytes to rewrite_channel.
        with tempfile.TemporaryDirectory(prefix="test-ch-cli-") as tmp:
            out_stage = Path(tmp) / "stage-install.sh"
            rc = ic.main([
                "render",
                "--source", str(INSTALL_SH),
                "--source-channel", "dev",
                "--target-channel", "stage",
                "--output", str(out_stage),
            ])
            self.assertEqual(rc, 0)
            self.assertEqual(out_stage.read_bytes(), stage_bytes_1)

    def test_publish_dev_writes_only_dev_and_never_overwrites_prod(self):
        store = FakeS3Store()
        existing_prod = b"#!/bin/sh\n# existing prod untouched\n"
        store.seed("install.sh", existing_prod)
        store.seed("install", existing_prod)

        receipt = ic.publish_dev(store, INSTALL_SH)
        self.assertEqual(store.puts, ["dev/install.sh"])
        self.assertEqual(store.copies, [])
        self.assertEqual(receipt["s3_key"], "dev/install.sh")
        self.assertEqual(receipt["sha256"], _sha256_bytes(INSTALL_SH.read_bytes()))
        # Public /install.sh and /install must remain completely untouched.
        self.assertEqual(store.get("install.sh")[0], existing_prod)
        self.assertEqual(store.get("install")[0], existing_prod)
        self.assertIsNone(store.get("stage/install.sh"))

    def test_publish_dev_fails_closed_on_readback_mismatch_or_symlink(self):
        store = FakeS3Store()
        store.corrupt_next_get_key = "dev/install.sh"
        with self.assertRaises(ic.InstallerChannelError):
            ic.publish_dev(store, INSTALL_SH)

        with tempfile.TemporaryDirectory(prefix="test-symlink-") as tmp:
            link = Path(tmp) / "install.sh"
            link.symlink_to(INSTALL_SH)
            with self.assertRaises(ic.InstallerChannelError):
                ic.publish_dev(FakeS3Store(), link)

    def test_promote_dev_to_stage_to_prod_protocol(self):
        store = FakeS3Store()
        existing_prod = b"#!/bin/sh\n# previous prod\n"
        store.seed("install.sh", existing_prod)
        store.seed("install", existing_prod)

        # Cannot promote stage before dev/install.sh exists.
        with self.assertRaises(ic.InstallerChannelError):
            ic.promote(store, "stage")

        # Publish dev.
        dev_receipt = ic.publish_dev(store, INSTALL_SH)
        self.assertEqual(store.get("install.sh")[0], existing_prod)

        # Promote dev -> stage.
        stage_receipt = ic.promote(store, "stage")
        self.assertEqual(stage_receipt["source_channel"], "dev")
        self.assertEqual(stage_receipt["target_channel"], "stage")
        self.assertEqual(stage_receipt["source_sha256"], dev_receipt["sha256"])
        self.assertEqual(stage_receipt["target_key"], "stage/install.sh")
        self.assertIsNone(stage_receipt["alias_key"])
        self.assertEqual(
            stage_receipt["manifest_url"],
            "https://install.enscrive.io/releases/stage/latest.json",
        )
        # Prod is STILL untouched after stage promotion.
        self.assertEqual(store.get("install.sh")[0], existing_prod)
        self.assertEqual(store.get("install")[0], existing_prod)

        # Promote stage -> prod.
        prod_receipt = ic.promote(store, "prod")
        self.assertEqual(prod_receipt["source_channel"], "stage")
        self.assertEqual(prod_receipt["target_channel"], "prod")
        self.assertEqual(prod_receipt["source_sha256"], stage_receipt["target_sha256"])
        self.assertEqual(prod_receipt["target_key"], "install.sh")
        self.assertEqual(prod_receipt["alias_key"], "install")
        self.assertEqual(prod_receipt["alias_etag"], prod_receipt["target_etag"])
        self.assertEqual(
            prod_receipt["manifest_url"],
            "https://install.enscrive.io/releases/prod/latest.json",
        )
        self.assertEqual(store.copies, [("install.sh", "install")])
        self.assertEqual(store.get("install.sh")[0], store.get("install")[0])
        self.assertEqual(
            _sha256_bytes(store.get("install.sh")[0]),
            prod_receipt["target_sha256"],
        )

    def test_promote_prod_fails_closed_if_stage_missing_or_alias_diverges(self):
        store = FakeS3Store()
        ic.publish_dev(store, INSTALL_SH)
        # Missing stage/install.sh must fail closed (cannot skip stage!).
        with self.assertRaises(ic.InstallerChannelError):
            ic.promote(store, "prod")

        ic.promote(store, "stage")
        store.corrupt_etag_key = "install"
        with self.assertRaises(ic.InstallerChannelError):
            ic.promote(store, "prod")

    @patch("installer_channel.subprocess.run")
    def test_s3_adapter_arguments(self, mock_run):
        mock_run.return_value = subprocess.CompletedProcess([], 0, "{}", "")
        s3 = ic.S3("enscrive-install-artifacts-dev")
        s3.copy("install.sh", "install", content_type=ic.CONTENT_TYPE, cache_control=ic.CACHE_CONTROL)
        cmd = mock_run.call_args.args[0]
        self.assertEqual(cmd[:3], ["aws", "s3api", "copy-object"])
        self.assertEqual(cmd[cmd.index("--copy-source") + 1], "enscrive-install-artifacts-dev/install.sh")
        self.assertEqual(cmd[cmd.index("--key") + 1], "install")
        self.assertEqual(cmd[cmd.index("--metadata-directive") + 1], "REPLACE")

    def test_workflow_wiring_contracts(self):
        release_text = RELEASE_YML.read_text(encoding="utf-8")
        # Extract publish-installer job body.
        m = re.search(r"(?m)^  publish-installer:\n(.*?)(?=^  [a-zA-Z0-9_-]+:\n|\Z)", release_text, re.DOTALL)
        self.assertIsNotNone(m, "publish-installer job missing from release.yml")
        pub_job = m.group(1)
        self.assertIn("scripts/installer_channel.py publish-dev", pub_job)
        self.assertIn('"/dev/install.sh"', pub_job)
        self.assertNotIn('"/install.sh"', pub_job)
        self.assertNotIn('s3://${S3_BUCKET}/install.sh', pub_job)

        manifest_text = MANIFEST_YML.read_text(encoding="utf-8")
        self.assertIn("scripts/installer_channel.py promote", manifest_text)
        self.assertIn("if: inputs.channel == 'stage' || inputs.channel == 'prod'", manifest_text)
        self.assertIn('"/stage/install.sh"', manifest_text)
        self.assertIn('"/install.sh" "/install"', manifest_text)

        # ENS-6527 / enscrive-cli#124: namespaced enscrive-SHA256SUMS is
        # authoritative so same-minute fleet releases cannot collide on the
        # shared bare SHA256SUMS S3 key.
        agg_m = re.search(r"(?m)^  aggregate:\n(.*?)(?=^  [a-zA-Z0-9_-]+:\n|\Z)", release_text, re.DOTALL)
        self.assertIsNotNone(agg_m, "aggregate job missing from release.yml")
        agg_job = agg_m.group(1)
        self.assertIn(
            'put_or_verify_existing "releases/${CHANNEL}/${REF_NAME}/${BINARY_NAME}-SHA256SUMS" "dist/${BINARY_NAME}-SHA256SUMS"',
            agg_job,
        )
        self.assertIn(
            'put_compat_copy "releases/${CHANNEL}/${REF_NAME}/SHA256SUMS" "dist/SHA256SUMS"',
            agg_job,
        )
        self.assertIn("/enscrive-SHA256SUMS", agg_job)

        sign_m = re.search(r"(?m)^  sign:\n(.*?)(?=^  [a-zA-Z0-9_-]+:\n|\Z)", release_text, re.DOTALL)
        self.assertIsNotNone(sign_m, "sign job missing from release.yml")
        sign_job = sign_m.group(1)
        self.assertIn('NS_KEY="releases/${CHANNEL}/${REF_NAME}/${BINARY_NAME}-SHA256SUMS"', sign_job)
        self.assertIn('put_bundle_or_verify_existing "${NS_KEY}.bundle" "${NS_LOCAL}.bundle" "${NS_LOCAL}"', sign_job)
        self.assertIn('put_bundle_or_verify_existing "${BARE_KEY}.bundle" "${BARE_LOCAL}.bundle" "${BARE_LOCAL}" warning', sign_job)


def _make_suite_manifest(entries: dict[str, tuple[str, str, int]], *, indent: int | None = None) -> bytes:
    binaries = {}
    for name, (url, sha, size) in entries.items():
        binaries[name] = {
            "source_version": "v20261211-0000",
            "kind": "binary",
            "platforms": {
                TEST_TARGET: {
                    "url": url,
                    "sha256": sha,
                    "size_bytes": size,
                }
            },
        }
    payload = {
        "schema_version": 3,
        "version": "v20261211-0000",
        "released_at": "2026-12-11T00:00:00Z",
        "channel": "dev",
        "binaries": binaries,
        "compatibility": {"min_cli_version": "v20261211-0000"},
        "signature": None,
    }
    return json.dumps(payload, indent=indent).encode("utf-8")


class WholeInstallerTests(unittest.TestCase):
    """The normal case: Studio, its terminal service, Code, Docs and the program, all or nothing."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="test-installer-suite-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.fixtures = {
            "enscrive": b"#!/bin/sh\necho 'enscrive cli'\n",
            "enscrive-code": b"#!/bin/sh\necho 'enscrive-code companion'\n",
            "enscrive-canvas": f"#!/bin/sh\necho \"$0 $*\" >> '{self.tmp}/menu.log'\necho in the menu\n".encode(),
            "enscrive-studio": b"#!/bin/sh\necho 'enscrive-studio companion'\n",
            "enscrive-sessiond": b"#!/bin/sh\necho 'enscrive-sessiond companion'\n",
            "enscrive-docs": b"#!/bin/sh\necho 'enscrive-docs companion'\n",
        }
        self.shas = {k: _sha256_bytes(v) for k, v in self.fixtures.items()}

    def _run_with_custom_cosign(
        self,
        args: list[str],
        *,
        cosign_script: str | None,
        omit_tools: set[str] | None = None,
        shell: str = "/bin/bash",
        stubs: tuple[str, ...] = (),
        path_too: tuple[str, ...] = (),
        script: Path = INSTALL_SH,
        github: Path | None = None,
    ) -> subprocess.CompletedProcess[str]:
        bin_dir = self.tmp / f"bin-{len(list(self.tmp.glob('bin-*')))}"
        bin_dir.mkdir(parents=True, exist_ok=True)
        omit = omit_tools or set()
        required_tools = [
            "sh", "curl", "sha256sum", "shasum", "mktemp", "uname", "rm",
            "mkdir", "cp", "mv", "chmod", "cut", "awk", "python3", "jq", "ls", "cat",
            "tr", "printf", "tar", "gzip", "git", "dirname", "readlink", "date", "ln", "head", "sed", "grep",
        ]
        for tool in required_tools:
            if tool in omit:
                continue
            found = shutil.which(tool)
            if found:
                link = bin_dir / tool
                if not link.exists():
                    link.symlink_to(found)
        for name in stubs:
            (bin_dir / name).write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
            (bin_dir / name).chmod(0o755)
        if "curl" in omit and "wget" not in omit:
            (bin_dir / "wget").symlink_to(shutil.which("wget"))
        if github is not None:
            (bin_dir / "curl").unlink()
            (bin_dir / "curl").write_text(
                "#!/bin/sh\n"
                f'case "$*" in *//github.com/sigstore/*) echo x >> "{github}.asked"; for o; do :; done; exec cp "{github}" "$o";; esac\n'
                f'exec {shutil.which("curl")} "$@"\n')
            (bin_dir / "curl").chmod(0o755)
        if cosign_script is not None:
            stub = bin_dir / "cosign"
            stub.write_text(cosign_script, encoding="utf-8")
            stub.chmod(0o755)
        env = {
            "PATH": os.pathsep.join([str(bin_dir), *path_too]),
            "HOME": str(self.tmp / "home"),
            "LC_ALL": "C",
            "SHELL": shell,
        }
        return _with_details(subprocess.run(
            ["sh", str(script), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        ))

    def _of(self, version: str) -> dict[str, bytes]:
        """Programs that differ from those of any other version."""
        return {name: data + f"# {version}\n".encode() for name, data in self.fixtures.items()}

    def _serve(self, *, leave_out: str = "", version: str = "v1", wrong: str = "", elsewhere: str = "",
               fixtures: dict[str, bytes] | None = None, indent: int | None = None, archive: bytes | None = None,
               releases: dict[str, str] | None = None):
        """A list and its files on localhost. Returns (address of the list, what was asked for)."""
        routes: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        httpd, hits = _start_fixture_server(routes)
        self.addCleanup(httpd.shutdown)
        self.addCleanup(httpd.server_close)
        base = f"http://127.0.0.1:{httpd.server_address[1]}"
        entries = {}
        for name, data in (fixtures or self.fixtures).items():
            path = f"/releases/dev/{releases[name]}/{TEST_TARGET}/{name}" if releases else f"/{name}"
            if name == "enscrive-code" and archive is not None:
                data, path = archive, f"/{name}.tar.gz"
            routes[path] = (200, data, {})
            routes[f"{path}.bundle"] = (200, b"{}", {})
            url = f"https://evil.example/{name}" if name == elsewhere else base + path
            if name != leave_out:
                entries[name] = (url, "0" * 64 if name == wrong else _sha256_bytes(data), len(data))
        listed = _make_suite_manifest(entries, indent=indent).replace(b"v20261211-0000", version.encode())
        routes["/latest.json"] = (200, listed, {"Content-Type": "application/json"})
        return f"{base}/latest.json", hits

    def _install(self, manifest: str, *args: str, prefix: Path | None = None, cosign: str | None = "#!/bin/sh\nexit 0\n", **kw):
        prefix = prefix or self.tmp / "home" / ".local" / "bin"
        (self.tmp / "home").mkdir(exist_ok=True)
        return self._run_with_custom_cosign(
            [f"--target={TEST_TARGET}", f"--prefix={prefix}", f"--manifest-url={manifest}", *args], cosign_script=cosign, **kw), prefix

    def _nothing_changed(self, proc, prefix: Path, says: str):
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn(says, proc.stderr)
        self.assertFalse(prefix.exists(), list(prefix.iterdir()) if prefix.exists() else "")
        self.assertFalse((prefix.parent / "share").exists())
        self.assertEqual([p.name for p in (self.tmp / "home").iterdir() if p.name.startswith(".") and p.name != ".local"], [])

    def test_everything_comes_checked_against_its_own_signer(self):
        manifest, hits = self._serve()
        log = self.tmp / "cosign-calls.log"
        proc, prefix = self._install(manifest, cosign=f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{log}"\nexit 0\n')
        self.assertEqual(proc.returncode, 0, proc.stderr)
        for name, data in self.fixtures.items():
            self.assertEqual((prefix / name).read_bytes(), data)
            self.assertEqual(stat.S_IMODE((prefix / name).stat().st_mode), 0o755)
            self.assertIn(f"/{name}.bundle", hits)
        calls = log.read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(calls), 6)
        repo = {"enscrive": "cli", "enscrive-canvas": "canvas", "enscrive-studio": "canvas", "enscrive-sessiond": "canvas",
                "enscrive-code": "code", "enscrive-docs": "docs"}
        for call in calls:
            name = call.rsplit("/", 1)[1]
            self.assertIn(rf"^https://github\.com/enscrive/enscrive-{repo.pop(name)}/\.github/workflows/release\.yml@refs/tags/", call)
            self.assertIn("https://token.actions.githubusercontent.com", call)
        self.assertEqual(repo, {})
        said = [line for line in proc.stdout.splitlines() if line]
        good_news, version = said.index("in the menu"), f"  version v1, in {prefix.parent}/share/enscrive/studio-releases/v1"
        self.assertEqual(said[good_news + 1], "Open Enscrive Studio from your programs, or type in a new terminal: enscrive studio")
        self.assertEqual(said[-1], version)

    def test_a_missing_part_or_a_bad_one_changes_nothing(self):
        for part, known in (("enscrive-studio", "Enscrive Studio"), ("enscrive-sessiond", "Enscrive Studio"),
                            ("enscrive-canvas", "Enscrive Studio"), ("enscrive-code", "Enscrive Code"),
                            ("enscrive-docs", "Enscrive Docs"), ("enscrive", "The enscrive command")):
            manifest, hits = self._serve(leave_out=part)
            self._nothing_changed(*self._install(manifest),
                                  f"{known} is not available for this computer yet (Linux on Intel or AMD). Nothing was installed.")
            self.assertEqual(hits, ["/latest.json"])
        manifest, hits = self._serve()
        for target, known in (("aarch64-apple-darwin", "macOS on Apple silicon"), ("x86_64-apple-darwin", "macOS on Intel"),
                              ("aarch64-unknown-linux-gnu", "Linux on ARM"), ("x86_64-unknown-linux-musl", "Alpine Linux on Intel or AMD")):
            self._nothing_changed(*self._install(manifest, f"--target={target}"), f"is not available for this computer yet ({known}).")
        manifest, _ = self._serve(wrong="enscrive-docs")
        self._nothing_changed(*self._install(manifest), "SHA256 mismatch for enscrive-docs")
        manifest, _ = self._serve()
        self._nothing_changed(*self._install(manifest, cosign='#!/bin/sh\ncase "$*" in *enscrive-docs*) exit 1;; esac\n'),
                              "cosign bundle verification FAILED for enscrive-docs")
        manifest, _ = self._serve(elsewhere="enscrive-code")
        self._nothing_changed(*self._install(manifest, "--local", cosign=None), "non-localhost URL")
        for version in ("../../x", ".hidden", "a b"):
            manifest, _ = self._serve(version=version)
            proc, prefix = self._install(manifest)
            self.assertIn("no usable version", proc.stderr)
            self.assertEqual(list(prefix.iterdir()), [])

    def test_an_archive_is_unpacked_and_cannot_write_elsewhere(self):
        import io
        import tarfile

        def packed(member: str) -> bytes:
            buf = io.BytesIO()
            with tarfile.open(fileobj=buf, mode="w:gz") as tf:
                info = tarfile.TarInfo(name=member)
                info.size, info.mode = len(self.fixtures["enscrive-code"]), 0o755
                tf.addfile(info, io.BytesIO(self.fixtures["enscrive-code"]))
            return buf.getvalue()

        manifest, _ = self._serve(archive=packed("../escape/enscrive-code"))
        self._nothing_changed(*self._install(manifest), "unsafe path in archive")
        manifest, _ = self._serve(archive=packed("enscrive-code-v1/enscrive-code"))
        proc, prefix = self._install(manifest)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual((prefix / "enscrive-code").read_bytes(), self.fixtures["enscrive-code"])

    def test_a_new_version_keeps_the_one_before_and_a_failed_one_changes_nothing(self):
        proc, prefix = self._install(self._serve(version="v1")[0])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        releases = prefix.parent / "share" / "enscrive" / "studio-releases"
        newer = {name: data + b"# two\n" for name, data in self.fixtures.items()}
        proc, _ = self._install(self._serve(version="v2", fixtures=newer, wrong="enscrive-docs")[0])
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual((releases / "current").resolve().name, "v1")
        self.assertEqual(sorted(p.name for p in releases.iterdir()), ["current", "v1"])
        proc, _ = self._install(self._serve(version="v2", fixtures=newer)[0])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        for name in self.fixtures:
            self.assertEqual((prefix / name).read_bytes(), newer[name])
            self.assertEqual((releases / "previous" / name).read_bytes(), self.fixtures[name])
        # The same version, but a file was damaged: it is brought again, into a folder of its own, so what runs keeps its files.
        (releases / "v2" / "enscrive-docs").write_text("damaged")
        proc, _ = self._install(self._serve(version="v2", fixtures=newer)[0])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotEqual((releases / "current").resolve(), releases / "v2")
        self.assertEqual((releases / "previous").resolve(), releases / "v2")
        self.assertEqual([p.name for p in releases.iterdir() if p.name.startswith(".")], [])

    def test_a_list_that_is_older_than_what_is_here_changes_nothing(self):
        def offered(list_version: str, **other: str) -> tuple[str, list[str]]:
            """A list that has all parts from the same day, but for the ones that are named."""
            days = {name: "v20261228-1142" for name in self.fixtures}
            days |= {name.replace("_", "-"): day for name, day in other.items()}
            fixtures = {name: data + f"# {days[name]}\n".encode() for name, data in self.fixtures.items()}
            return self._serve(version=list_version, fixtures=fixtures, releases=days, indent=2)

        def studio(day: str) -> dict[str, str]:
            return dict.fromkeys(("enscrive_canvas", "enscrive_studio", "enscrive_sessiond"), day)

        # The enscrive command is newer too: Studio is what is named, for there something can be lost.
        proc, prefix = self._install(offered("l1", enscrive="v20261230-0700", **studio("v20261230-0629"))[0])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        current = (prefix.parent / "share" / "enscrive" / "studio-releases" / "current")
        self.assertEqual(current.resolve().name, "l1")
        # The list was named later, and it has something newer too; still it would take the newer Studio away.
        for without in (set(), {"python3"}, {"python3", "jq"}):
            manifest, hits = offered("l2", enscrive_code="v20261229-2322", **studio("v20261227-2014"))
            proc, _ = self._install(manifest, omit_tools=without)
            self.assertEqual((proc.returncode, proc.stderr), (0, ""), without)
            self.assertEqual(proc.stdout.splitlines()[1:], [
                "Enscrive Studio on this computer is newer (v20261230-0629) than the one offered here (v20261227-2014). "
                "Nothing was changed.",
                "To install the older one all the same, end the line with: | sh -s -- --older",
                "An older Studio may not open what the newer one has saved."])
            self.assertEqual([h for h in hits if "latest.json" not in str(h)], [])
            self.assertEqual(current.resolve().name, "l1")
        # On purpose it goes back.
        proc, _ = self._install(offered("l2", **studio("v20261227-2014"))[0], "--older")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(current.resolve().name, "l2")
        # And forward again without a word.
        proc, _ = self._install(offered("l3", **studio("v20261230-0629"))[0])
        self.assertEqual((proc.returncode, current.resolve().name), (0, "l3"), proc.stderr)
        # Only Studio saves what an older one may not open: for another program that is not said.
        proc, _ = self._install(offered("l4", enscrive_code="v20261227-2014", **studio("v20261230-0629"))[0])
        self.assertEqual((proc.returncode, current.resolve().name), (0, "l3"), proc.stderr)
        self.assertEqual(proc.stdout.splitlines()[1:], [
            "Enscrive Code on this computer is newer (v20261228-1142) than the one offered here (v20261227-2014). "
            "Nothing was changed.",
            "To install the older one all the same, end the line with: | sh -s -- --older"])

    def test_a_cosign_that_was_brought_stays_through_every_installation(self):
        pin = "ae1ecd212663f3693ad9edf8b1a183900c9a52d3155ba6e354237f9a0f6463fc"
        source = INSTALL_SH.read_text()
        self.assertEqual(source.count(pin), 1)
        ran = self.tmp / "verified"
        bytes_of = [f"#!/bin/sh\necho by {n} >> '{ran}'\nexit 0\n".encode() for n in (1, 2)]
        scripts, served = [], []
        for n, data in enumerate(bytes_of):
            scripts.append(self.tmp / f"install-{n}.sh")
            scripts[n].write_text(source.replace(pin, _sha256_bytes(data)))
            served.append(self.tmp / f"cosign-{n}")
            served[n].write_bytes(_packed(data))
        bin_ = self.tmp / "home" / ".local" / "bin"

        def go(version: str, *args: str, pinned: int = 0, on_path: bool = True, own: str | None = None):
            ran.write_text("")
            manifest, _ = self._serve(version=version, fixtures=self._of(version))
            proc, _ = self._install(manifest, *args, cosign=own, script=scripts[pinned], github=served[pinned],
                                    path_too=(str(bin_),) if on_path else ())
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue((bin_ / "cosign").is_symlink(), version)
            self.assertEqual((bin_ / "cosign").read_bytes(), bytes_of[pinned], version)
            return ran.read_text().split()[1::2]

        def asked(n: int) -> int:
            log = Path(f"{served[n]}.asked")
            return len(log.read_text().splitlines()) if log.exists() else 0

        for version in ("v1", "v2", "v3", "v4", "v5"):
            self.assertEqual(go(version), ["1"] * 6)
        self.assertEqual(go("v5"), [])  # nothing is new
        go("v6", on_path=False)
        go("v7", "--local")
        go("v8", "--insecure")
        # The machine got one of its own meanwhile: ours stays whole beside it.
        go("v9", own="#!/bin/sh\nexit 0\n")
        self.assertEqual(asked(0), 1)
        # The same folder by another name: /home is a link on some systems, and `enscrive update` knows the real one.
        (self.tmp / "linked").symlink_to(self.tmp / "home")
        manifest, _ = self._serve(version="v9b", fixtures=self._of("v9b"))
        proc, _ = self._install(manifest, cosign=None, script=scripts[0], github=served[0], path_too=(str(bin_),),
                                prefix=self.tmp / "linked" / ".local" / "bin")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual((bin_ / "cosign").read_bytes(), bytes_of[0])
        go("v9c")
        self.assertEqual(asked(0), 1)
        # A newer installer trusts another cosign, and so does not run the one it finds.
        self.assertEqual(go("v10", pinned=1), ["2"] * 6)
        go("v11", pinned=1)
        self.assertEqual(asked(1), 1)
        # Something else was put into its place on the disk: it is not run, and is replaced.
        (bin_ / "cosign").resolve().write_text(f"#!/bin/sh\necho by planted >> '{ran}'\nexit 0\n")
        self.assertEqual(go("v12", pinned=1), ["2"] * 6)
        self.assertEqual(asked(1), 2)
        # The same list again. Damaged, without its name, or gone behind it: it comes again. Whole: nothing is new.
        for n, spoil in enumerate((lambda: (bin_ / "cosign").resolve().write_text("damaged"), lambda: (bin_ / "cosign").unlink(),
                                   lambda: (bin_ / "cosign").resolve().unlink())):
            spoil()
            self.assertEqual(go("v12", pinned=1), ["2"] * 6)
            self.assertEqual(asked(1), 3 + n)
            self.assertEqual(go("v12", pinned=1), [])

    def test_a_cosign_of_the_machine_is_kept_and_none_is_brought(self):
        for version in ("v1", "v2", "v3"):
            manifest, _ = self._serve(version=version, fixtures=self._of(version))
            proc, prefix = self._install(manifest)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertFalse(os.path.lexists(prefix / "cosign"))

    def test_it_takes_the_place_of_an_older_plain_program(self):
        prefix = self.tmp / "home" / ".local" / "bin"
        prefix.mkdir(parents=True)
        (prefix / "enscrive").write_bytes(b"old")
        proc, _ = self._install(self._serve()[0])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual((prefix / "enscrive").read_bytes(), self.fixtures["enscrive"])

    def test_wget_without_curl_and_neither_python_nor_jq(self):
        manifest, _ = self._serve(indent=2)
        proc, prefix = self._install(manifest, omit_tools={"curl", "python3", "jq"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual((prefix / "enscrive-studio").read_bytes(), self.fixtures["enscrive-studio"])
        self.assertIn("About 1 MB to download.", proc.stdout)

    def test_what_a_person_reads(self):
        """From the first line to the last, and nothing else."""
        manifest, _ = self._serve()
        proc, prefix = self._install(manifest)
        folder = prefix.parent / "share" / "enscrive" / "studio-releases" / "v1"
        self.assertEqual(proc.stderr, "")
        self.assertEqual(proc.stdout.splitlines(), [
            "Installing Enscrive for Linux on Intel or AMD.",
            "About 1 MB to download.",
            "The enscrive command: downloaded, signature checked",
            "Enscrive Studio: downloaded, signature checked",
            "Enscrive Code: downloaded, signature checked",
            "Enscrive Docs: downloaded, signature checked",
            "",
            "in the menu",
            "Open Enscrive Studio from your programs, or type in a new terminal: enscrive studio",
            "",
            f"Added {prefix} to your PATH in {self.tmp}/home/.bashrc. It counts in every terminal you open from now on.",
            "",
            "Docs: https://enscrive.io/docs",
            "",
            f"  version v1, in {folder}",
        ])

    def test_a_studio_that_is_open_in_the_old_version_is_named(self):
        # A program under this name that stays open until its input ends; a script would run as its shell.
        window = Path(shutil.which("bash")).read_bytes()

        def version(name: str) -> dict[str, bytes]:
            return self._of(name) | {"enscrive-studio": window + name.encode()}

        def says(name: str) -> str:
            return (f"Studio is still open in the old version. Save what you are writing, close Studio, "
                    f"and open it again to use {name}.")

        def installed(name: str, again: str = "") -> list[str]:
            """The last two lines, of this version or of a list that only has another number."""
            proc, _ = self._install(self._serve(version=again or name, fixtures=version(name))[0])
            self.assertEqual((proc.returncode, proc.stderr), (0, ""))
            return proc.stdout.splitlines()[-2:]

        def open_studio(program: Path) -> subprocess.Popen:
            studio = subprocess.Popen([program, "-c", "echo open; read x; :"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            self.addCleanup(studio.communicate)
            self.assertEqual(studio.stdout.readline(), b"open\n")
            return studio

        prefix = self.tmp / "home" / ".local" / "bin"
        self.assertNotIn("still open", "".join(installed("v1")))
        studio = open_studio(prefix / "enscrive-studio")
        self.assertNotIn("still open", "".join(installed("v1", again="v1b")), "it is the same Studio")
        self.assertEqual(installed("v2"), ["", says("v2")])
        # Whoever types the line again has the newest version, and the old one is still open.
        self.assertEqual(installed("v2"), ["", says("v2")])
        studio.communicate()
        self.assertIn("Nothing was changed.", installed("v2")[-1])
        # The new one is open: nothing to say. One of somebody else's folder is no business of ours.
        new = open_studio(prefix / "enscrive-studio")
        other = self.tmp / "elsewhere" / "enscrive-studio"
        other.parent.mkdir()
        shutil.copy(prefix.parent / "share/enscrive/studio-releases/v1/enscrive-studio", other)
        open_studio(other)
        self.assertIn("Nothing was changed.", installed("v2")[-1])
        new.communicate()

    def test_a_plain_studio_from_before_the_folders_is_named_too(self):
        prefix = self.tmp / "home" / ".local" / "bin"
        prefix.mkdir(parents=True)
        plain = prefix / "enscrive-studio"
        shutil.copy(shutil.which("bash"), plain)
        plain.chmod(0o755)
        studio = subprocess.Popen([plain, "-c", "echo open; read x; :"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.addCleanup(studio.communicate)
        self.assertEqual(studio.stdout.readline(), b"open\n")
        proc, _ = self._install(self._serve(version="v2")[0])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Studio is still open in the old version.", proc.stdout.splitlines()[-1])

    def test_the_size_counts_a_cosign_that_has_to_come_too(self):
        big = dict(self.fixtures)
        big["enscrive-canvas"] += b"#" * 2_400_000
        manifest, _ = self._serve(fixtures=big)
        self.assertIn("\nAbout 3 MB to download.\n", self._install(manifest)[0].stdout)
        never = self.tmp / "never"
        proc, _ = self._install(self._serve(fixtures=self._of("v2"))[0], cosign=None, github=never)
        self.assertIn("\nAbout 59 MB to download.\n", proc.stdout)

    def test_the_second_run_downloads_and_changes_nothing(self):
        def state(root: Path):
            return sorted((str(p), p.lstat().st_mtime_ns) for p in root.rglob("*"))

        self._install(self._serve(version="v1")[0])
        before = state(self.tmp / "home")
        # The list has a new version, for a program that is not installed here.
        manifest, hits = self._serve(version="v2")
        proc, prefix = self._install(manifest)
        self.assertEqual((proc.returncode, proc.stderr), (0, ""))
        self.assertEqual(proc.stdout, "Installing Enscrive for Linux on Intel or AMD.\nYou have the newest version, v1. Nothing was changed.\n")
        self.assertEqual(hits, ["/latest.json"])
        self.assertEqual(state(self.tmp / "home"), before)
        # What was installed without a check of its signature does not count, and neither does what is gone.
        for spoil in (lambda: (prefix / "enscrive-code").unlink(),
                      lambda: self._install(self._serve(version="v3", fixtures=self._of("v3"))[0], "--insecure")):
            spoil()
            fixtures = self._of("v3") if (prefix / "enscrive").read_bytes() != self.fixtures["enscrive"] else None
            manifest, hits = self._serve(version="v3" if fixtures else "v1", fixtures=fixtures)
            proc, _ = self._install(manifest)
            self.assertIn("/enscrive-code", hits)
            self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_a_failure_says_what_happened_what_to_do_and_where_the_details_are(self):
        manifest, _ = self._serve(wrong="enscrive-docs")
        proc, prefix = self._install(manifest)
        said = proc.stderr.splitlines()
        self.assertEqual(said[:3], [
            "",
            "Enscrive Docs did not arrive complete, or not as we published it. Nothing was installed.",
            "Run the same line again. If it says this again, please do not install it another way: write to inquire@enscrive.io and send the details.",
        ])
        self.assertRegex(said[3], r"^Details: /\S+/enscrive-install-\w+$")
        self.assertIn("error: SHA256 mismatch for enscrive-docs", said)
        self.assertNotIn("Enscrive Docs: downloaded", proc.stdout)
        # A stop that nobody foresaw is not silent either.
        broken = self.tmp / "broken.sh"
        source = INSTALL_SH.read_text()
        self.assertEqual(source.count('    _bin_tmp="$TMPDIR_WORK/$_bin"\n'), 1)
        broken.write_text(source.replace('    _bin_tmp="$TMPDIR_WORK/$_bin"\n', '    _bin_tmp="$TMPDIR_WORK/$_bin"\n    false\n'))
        proc, prefix = self._install(self._serve()[0], script=broken)
        self._nothing_changed(proc, prefix, "The installation stopped. Nothing was installed.")

    def test_what_is_missing_is_named_with_the_line_that_repairs_it(self):
        manifest, hits = self._serve()
        for omit, managers, what, line in (
                ({"git"}, ("apt-get",), "git", "sudo apt install git"),
                ({"git", "curl", "wget"}, ("dnf",), "git and curl", "sudo dnf install git curl"),
                ({"curl", "wget"}, ("pacman",), "curl", "sudo pacman -S curl"),
                ({"tar", "gzip", "git", "curl", "wget"}, ("dnf",), "git, tar, gzip and curl", "sudo dnf install git tar gzip curl"),
                ({"tar"}, ("dnf",), "tar", "sudo dnf install tar"),
                ({"git"}, (), "git", None)):
            proc, prefix = self._install(manifest, omit_tools=omit, stubs=managers)
            self._nothing_changed(proc, prefix, f"Enscrive needs {what}, which this computer does not have.")
            self.assertEqual(line is not None, "Type this line" in proc.stderr)
            if line:
                self.assertIn(f"\n  {line}\n", proc.stderr)
            self.assertEqual(proc.stdout, "")
        proc, prefix = self._install(manifest, "--cli-only", omit_tools={"git", "tar"}, stubs=("dnf",), cosign=None)
        self._nothing_changed(proc, prefix, "Enscrive needs tar, which this computer does not have.")
        self.assertEqual(hits, [])

    def test_only_the_program_for_servers(self):
        manifest, hits = self._serve(leave_out="enscrive-studio")
        proc, prefix = self._install(manifest, "--cli-only", omit_tools={"git"})
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual([p.name for p in prefix.iterdir()], ["enscrive"])
        self.assertFalse((prefix / "enscrive").is_symlink())
        self.assertFalse((prefix.parent / "share").exists())
        self.assertEqual([h for h in hits if "enscrive-" in h], [])
        self.assertFalse((self.tmp / "home" / ".bashrc").exists())

    def test_the_path_is_added_once_and_studio_is_in_the_menu(self):
        prefix = self.tmp / "home" / "my bin"
        for version in ("v1", "v2"):
            proc, _ = self._install(self._serve(version=version, fixtures=self._of(version))[0], prefix=prefix)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertNotIn("NOTE:", proc.stdout)
            self.assertIn("in the menu", proc.stdout)
        text = (self.tmp / "home" / ".bashrc").read_text(encoding="utf-8")
        self.assertEqual(text.count("added by the Enscrive installer"), 1)
        found = subprocess.run(["sh", "-c", f'. "{self.tmp}/home/.bashrc"; command -v enscrive-canvas'],
                               capture_output=True, text=True, check=True)
        self.assertEqual(found.stdout.strip(), f"{prefix}/enscrive-canvas")
        # By the name that stays, not by today's folder.
        self.assertEqual((self.tmp / "menu.log").read_text(encoding="utf-8"), f"{prefix}/enscrive-canvas menu add\n" * 2)

    def test_the_profile_is_left_alone_when_asked_or_unknown(self):
        for shell, extra in (("/bin/bash", ("--no-modify-path",)), ("/usr/bin/fish", ())):
            proc, _ = self._install(self._serve(fixtures=self._of(shell))[0], *extra, shell=shell)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("NOTE:", proc.stdout)
            self.assertEqual([p.name for p in (self.tmp / "home").iterdir()], [".local"])


if __name__ == "__main__":
    unittest.main()
