#!/usr/bin/env python3
"""Deterministic per-channel installer publishing and promotion.

Channel layout on s3://enscrive-install-artifacts-dev (https://install.enscrive.io):
  - dev:   key `dev/install.sh`   -> defaults to releases/dev/latest.json
           Published by .github/workflows/release.yml (`publish-installer`).
           Never overwrites public `/install.sh` or `/install`.
  - stage: key `stage/install.sh` -> defaults to releases/stage/latest.json
           Promoted from `dev/install.sh` by .github/workflows/manifest.yml
           when dispatched with channel=stage.
  - prod:  key `install.sh` (+ byte-identical server-side alias `install`)
           -> defaults to releases/prod/latest.json
           Promoted from `stage/install.sh` by .github/workflows/manifest.yml
           when dispatched with channel=prod.

Promotion rewrites ONLY the single canonical `DEFAULT_MANIFEST_URL` line,
verifying byte-for-byte identity of the rest of the script and SHA-256
readback of every uploaded/copied S3 object.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tempfile
import urllib.parse

CONTENT_TYPE = "text/x-shellscript; charset=utf-8"
CACHE_CONTROL = "public, max-age=300"

CHANNELS: dict[str, dict[str, object]] = {
    "dev": {
        "s3_key": "dev/install.sh",
        "alias_key": None,
        "manifest_url": "https://install.enscrive.io/releases/dev/latest.json",
        "source_channel": None,
        "cf_paths": ["/dev/install.sh"],
    },
    "stage": {
        "s3_key": "stage/install.sh",
        "alias_key": None,
        "manifest_url": "https://install.enscrive.io/releases/stage/latest.json",
        "source_channel": "dev",
        "cf_paths": ["/stage/install.sh"],
    },
    "prod": {
        "s3_key": "install.sh",
        "alias_key": "install",
        "manifest_url": "https://install.enscrive.io/releases/prod/latest.json",
        "source_channel": "stage",
        "cf_paths": ["/install.sh", "/install"],
    },
}

DEFAULT_MANIFEST_LINE_RE = re.compile(
    r'^DEFAULT_MANIFEST_URL="https://install\.enscrive\.io/releases/(dev|stage|prod)/latest\.json"$',
    re.MULTILINE,
)


class InstallerChannelError(RuntimeError):
    pass


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _decode_script(script_bytes: bytes) -> str:
    if not script_bytes.startswith(b"#!/bin/sh\n"):
        raise InstallerChannelError("installer script must start with POSIX shebang '#!/bin/sh'")
    try:
        return script_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise InstallerChannelError(f"installer script is not valid UTF-8: {exc}") from exc


def verify_channel(script_bytes: bytes, expected_channel: str) -> str:
    """Validate script structure and default manifest channel; return its SHA-256 hex digest."""
    if expected_channel not in CHANNELS:
        raise InstallerChannelError(f"unknown channel: {expected_channel!r}")
    text = _decode_script(script_bytes)
    matches = list(DEFAULT_MANIFEST_LINE_RE.finditer(text))
    if len(matches) != 1:
        raise InstallerChannelError(
            f"expected exactly 1 DEFAULT_MANIFEST_URL assignment line, found {len(matches)}"
        )
    actual_channel = matches[0].group(1)
    if actual_channel != expected_channel:
        raise InstallerChannelError(
            f"installer default channel mismatch: expected {expected_channel!r}, found {actual_channel!r}"
        )
    return _sha256(script_bytes)


def rewrite_channel(
    script_bytes: bytes,
    expected_source_channel: str,
    target_channel: str,
) -> bytes:
    """Deterministically rewrite ONLY the single DEFAULT_MANIFEST_URL line.

    Verifies that every byte outside that line is identical to the source
    channel script and that reversing the transformation reproduces the exact
    source SHA-256.
    """
    if expected_source_channel not in CHANNELS:
        raise InstallerChannelError(f"unknown source channel: {expected_source_channel!r}")
    if target_channel not in CHANNELS:
        raise InstallerChannelError(f"unknown target channel: {target_channel!r}")

    source_sha = verify_channel(script_bytes, expected_source_channel)
    source_text = _decode_script(script_bytes)
    match = DEFAULT_MANIFEST_LINE_RE.search(source_text)
    assert match is not None

    prefix = source_text[: match.start()]
    suffix = source_text[match.end() :]
    target_url = CHANNELS[target_channel]["manifest_url"]
    replacement = f'DEFAULT_MANIFEST_URL="{target_url}"'
    target_text = prefix + replacement + suffix
    target_bytes = target_text.encode("utf-8")

    # Self-check: rendered script must validate for target_channel and match
    # prefix/suffix byte-for-byte.
    verify_channel(target_bytes, target_channel)
    out_match = DEFAULT_MANIFEST_LINE_RE.search(target_text)
    assert out_match is not None
    if target_text[: out_match.start()] != prefix or target_text[out_match.end() :] != suffix:
        raise InstallerChannelError("channel rewrite altered bytes outside DEFAULT_MANIFEST_URL")

    # Self-check: reversing the single-line rewrite must recover exact source SHA-256.
    source_url = CHANNELS[expected_source_channel]["manifest_url"]
    reversed_bytes = (
        target_text[: out_match.start()]
        + f'DEFAULT_MANIFEST_URL="{source_url}"'
        + target_text[out_match.end() :]
    ).encode("utf-8")
    if _sha256(reversed_bytes) != source_sha:
        raise InstallerChannelError("channel rewrite failed reverse SHA-256 identity check")

    return target_bytes


class S3:
    def __init__(self, bucket: str):
        self.bucket = bucket

    def _command(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["aws", "s3api", *args, "--bucket", self.bucket, "--output", "json"],
            capture_output=True,
            text=True,
            check=False,
        )

    def get(self, key: str) -> tuple[bytes, str] | None:
        with tempfile.TemporaryDirectory(prefix="installer-get-") as tmp:
            dest = Path(tmp) / "object"
            result = self._command("get-object", "--key", key, str(dest))
            if result.returncode:
                if re.search(r"\((NoSuchKey|404)\)", result.stderr):
                    return None
                raise InstallerChannelError(f"S3 read failed for {key}: {result.stderr.strip()}")
            metadata = json.loads(result.stdout)
            return dest.read_bytes(), metadata["ETag"]

    def put(self, key: str, data: bytes, *, content_type: str, cache_control: str) -> None:
        with tempfile.TemporaryDirectory(prefix="installer-put-") as tmp:
            source = Path(tmp) / "object"
            source.write_bytes(data)
            result = self._command(
                "put-object",
                "--key",
                key,
                "--body",
                str(source),
                "--content-type",
                content_type,
                "--cache-control",
                cache_control,
            )
            if result.returncode:
                raise InstallerChannelError(f"S3 upload failed for {key}: {result.stderr.strip()}")

    def copy(
        self,
        source_key: str,
        dest_key: str,
        *,
        content_type: str,
        cache_control: str,
    ) -> None:
        copy_source = urllib.parse.quote(f"{self.bucket}/{source_key}", safe="/")
        result = self._command(
            "copy-object",
            "--copy-source",
            copy_source,
            "--key",
            dest_key,
            "--metadata-directive",
            "REPLACE",
            "--content-type",
            content_type,
            "--cache-control",
            cache_control,
        )
        if result.returncode:
            raise InstallerChannelError(
                f"S3 copy failed ({source_key} -> {dest_key}): {result.stderr.strip()}"
            )


def publish_dev(store: S3, source_path: Path) -> dict[str, object]:
    """Upload installer/install.sh to dev/install.sh ONLY and verify SHA-256 readback."""
    if not source_path.is_file() or source_path.is_symlink():
        raise InstallerChannelError(f"{source_path} is missing or not a regular file")
    source_bytes = source_path.read_bytes()
    expected_sha = verify_channel(source_bytes, "dev")

    dev_key = str(CHANNELS["dev"]["s3_key"])
    store.put(dev_key, source_bytes, content_type=CONTENT_TYPE, cache_control=CACHE_CONTROL)

    readback = store.get(dev_key)
    if readback is None:
        raise InstallerChannelError(f"readback of uploaded {dev_key} returned missing object")
    readback_bytes, etag = readback
    actual_sha = _sha256(readback_bytes)
    if readback_bytes != source_bytes or actual_sha != expected_sha:
        raise InstallerChannelError(
            f"readback SHA-256 mismatch for {dev_key}: expected {expected_sha}, got {actual_sha}"
        )
    if not etag:
        raise InstallerChannelError(f"empty ETag returned for {dev_key}")

    return {
        "action": "publish-dev",
        "channel": "dev",
        "s3_key": dev_key,
        "alias_key": None,
        "manifest_url": CHANNELS["dev"]["manifest_url"],
        "sha256": expected_sha,
        "size_bytes": len(source_bytes),
        "etag": etag,
    }


def promote(store: S3, target_channel: str) -> dict[str, object]:
    """Promote tested installer from lower channel (dev -> stage, stage -> prod).

    Downloads the lower channel's live S3 object, rewrites ONLY
    DEFAULT_MANIFEST_URL to target_channel, uploads to target_channel's S3 key,
    and verifies SHA-256 readback (plus byte/ETag identity on prod's /install
    alias).
    """
    if target_channel not in ("stage", "prod"):
        raise InstallerChannelError(
            f"promotion target must be 'stage' or 'prod', got {target_channel!r}"
        )
    spec = CHANNELS[target_channel]
    source_channel = str(spec["source_channel"])
    source_key = str(CHANNELS[source_channel]["s3_key"])
    target_key = str(spec["s3_key"])
    alias_key = spec["alias_key"]

    source_obj = store.get(source_key)
    if source_obj is None:
        raise InstallerChannelError(
            f"source installer '{source_key}' not found in S3; "
            f"publish the '{source_channel}' channel before promoting to '{target_channel}'"
        )
    source_bytes, source_etag = source_obj
    source_sha = verify_channel(source_bytes, source_channel)

    target_bytes = rewrite_channel(source_bytes, source_channel, target_channel)
    target_sha = _sha256(target_bytes)

    store.put(target_key, target_bytes, content_type=CONTENT_TYPE, cache_control=CACHE_CONTROL)
    target_readback = store.get(target_key)
    if target_readback is None:
        raise InstallerChannelError(f"readback of promoted '{target_key}' returned missing object")
    readback_bytes, target_etag = target_readback
    actual_sha = _sha256(readback_bytes)
    if readback_bytes != target_bytes or actual_sha != target_sha:
        raise InstallerChannelError(
            f"readback SHA-256 mismatch for '{target_key}': expected {target_sha}, got {actual_sha}"
        )
    if not target_etag:
        raise InstallerChannelError(f"empty ETag returned for '{target_key}'")

    alias_etag: str | None = None
    if alias_key is not None:
        alias_key_str = str(alias_key)
        store.copy(
            target_key,
            alias_key_str,
            content_type=CONTENT_TYPE,
            cache_control=CACHE_CONTROL,
        )
        alias_readback = store.get(alias_key_str)
        if alias_readback is None:
            raise InstallerChannelError(
                f"readback of alias '{alias_key_str}' returned missing object"
            )
        alias_bytes, alias_etag = alias_readback
        alias_sha = _sha256(alias_bytes)
        if alias_bytes != target_bytes or alias_sha != target_sha:
            raise InstallerChannelError(
                f"alias '{alias_key_str}' SHA-256 mismatch: expected {target_sha}, got {alias_sha}"
            )
        if not alias_etag or alias_etag != target_etag:
            raise InstallerChannelError(
                f"alias '{alias_key_str}' ETag ({alias_etag!r}) differs from "
                f"canonical '{target_key}' ETag ({target_etag!r})"
            )

    return {
        "action": "promote",
        "source_channel": source_channel,
        "target_channel": target_channel,
        "source_key": source_key,
        "source_sha256": source_sha,
        "source_etag": source_etag,
        "target_key": target_key,
        "target_sha256": target_sha,
        "target_etag": target_etag,
        "alias_key": alias_key,
        "alias_etag": alias_etag,
        "manifest_url": spec["manifest_url"],
        "size_bytes": len(target_bytes),
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_dev = sub.add_parser("publish-dev", help="Publish installer/install.sh to dev/install.sh")
    p_dev.add_argument("--source", type=Path, required=True)
    p_dev.add_argument("--bucket", required=True)
    p_dev.add_argument("--receipt", type=Path)

    p_prom = sub.add_parser("promote", help="Promote installer to stage or prod")
    p_prom.add_argument("--bucket", required=True)
    p_prom.add_argument("--target-channel", choices=["stage", "prod"], required=True)
    p_prom.add_argument("--receipt", type=Path)

    p_render = sub.add_parser("render", help="Render a channel installer offline")
    p_render.add_argument("--source", type=Path, required=True)
    p_render.add_argument("--source-channel", choices=["dev", "stage", "prod"], required=True)
    p_render.add_argument("--target-channel", choices=["dev", "stage", "prod"], required=True)
    p_render.add_argument("--output", type=Path, required=True)

    args = parser.parse_args(argv)

    if args.cmd == "publish-dev":
        receipt = publish_dev(S3(args.bucket), args.source)
        text = json.dumps(receipt, indent=2) + "\n"
        if args.receipt is not None:
            args.receipt.parent.mkdir(parents=True, exist_ok=True)
            args.receipt.write_text(text, encoding="utf-8")
        print(text, end="")
        return 0

    if args.cmd == "promote":
        receipt = promote(S3(args.bucket), args.target_channel)
        text = json.dumps(receipt, indent=2) + "\n"
        if args.receipt is not None:
            args.receipt.parent.mkdir(parents=True, exist_ok=True)
            args.receipt.write_text(text, encoding="utf-8")
        print(text, end="")
        return 0

    if args.cmd == "render":
        source_bytes = args.source.read_bytes()
        rendered = rewrite_channel(source_bytes, args.source_channel, args.target_channel)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_bytes(rendered)
        print(
            json.dumps(
                {
                    "source_channel": args.source_channel,
                    "target_channel": args.target_channel,
                    "source_sha256": _sha256(source_bytes),
                    "target_sha256": _sha256(rendered),
                    "manifest_url": CHANNELS[args.target_channel]["manifest_url"],
                },
                indent=2,
            )
        )
        return 0

    raise AssertionError(f"unhandled command: {args.cmd}")


if __name__ == "__main__":
    raise SystemExit(main())
