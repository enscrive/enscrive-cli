#!/bin/sh
# ENS-81 CLI-REL-010: enscrive CLI installer
#
# Canonical per-channel install commands:
#   prod (public):  curl -fsSL https://install.enscrive.io/install.sh | sh
#   stage:          curl -fsSL https://install.enscrive.io/stage/install.sh | sh
#   dev:            curl -fsSL https://install.enscrive.io/dev/install.sh | sh
#
# install.enscrive.io is a public alias on CloudFront distribution
# EWE9BH1POOS0A fronting s3://enscrive-install-artifacts-dev. WAF was
# dropped 2026-04-27; the path is open from anywhere on Earth.
#
# Publishing & channel promotion are automated — do NOT hand-upload this file:
#   - Normal releases (.github/workflows/release.yml, `publish-installer`)
#     publish ONLY `/dev/install.sh` (pointing at `releases/dev/latest.json`).
#     Merging or tagging on `main` NEVER overwrites public `/install.sh`.
#   - Stage promotion (.github/workflows/manifest.yml with channel=stage)
#     fetches the tested `/dev/install.sh` from S3, deterministically rewrites
#     ONLY the single `DEFAULT_MANIFEST_URL` line to `releases/stage/latest.json`
#     via scripts/installer_channel.py (verifying byte-for-byte body identity
#     and SHA-256 readback), and publishes `/stage/install.sh`.
#   - Prod promotion (.github/workflows/manifest.yml with channel=prod)
#     fetches `/stage/install.sh`, rewrites ONLY `DEFAULT_MANIFEST_URL` to
#     `releases/prod/latest.json` with the same SHA-256 verification, publishes
#     `/install.sh`, and server-side-copies it to the extensionless `/install`
#     alias key (asserting identical ETag + SHA-256 so the two cannot drift).
#     `install.sh` is the canonical key; `install` is an alias retained only
#     for one-liners already in the wild.
#
# Design decision — CLI-only install (ENS-81 resolved):
#   install.sh fetches ONLY the `enscrive` CLI binary.  The three service binaries
#   (enscrive-developer, enscrive-observe, enscrive-embed) are NOT installed here;
#   they are fetched later by `enscrive init --mode self-managed`, which consumes
#   the cross-repo manifest published by the Factory Squad (ENS-91).
#   Governance memo: installer/DESIGN-DECISIONS.md §1.
#
# Manifest schema (ENS-91 cross-repo manifest, §2.3 of RELEASE-INDUSTRIALIZATION-2026-04-23):
#   binaries.enscrive.platforms[<target>] -> { url, sha256 }
#
# Supported flags:
#   --target=<triple>     Override platform detection (e.g. for cross-machine prep)
#   --prefix=<dir>        Override install directory (default: ~/.local/bin)
#   --no-modify-path      With --suite: leave the shell profile alone
#   --manifest-url=<url>  Override manifest URL (used by smoke tests and CI)
#   --suite               Also install any available workstation companion binaries
#                         listed in the manifest (enscrive-code, enscrive-canvas,
#                         enscrive-studio, enscrive-sessiond, enscrive-docs), enforcing mandatory
#                         SHA-256 + Fulcio/Rekor cosign .bundle verification on
#                         every binary identically to enscrive
#   --local               Accept an unsigned locally built binary ONLY when the
#                         manifest (and binary) URL host is strictly localhost,
#                         127.0.0.1, or [::1]. SHA-256 is still verified.
#   --insecure            Skip cosign verification (DANGEROUS — see below, ENS-82/ENS-1014)
#
# cosign verification is MANDATORY by default (ENS-82 keyless signing via
# Fulcio/Rekor is live platform-wide; every release publishes a .bundle).
# install.enscrive.io has no WAF (see above) — verification is the only
# thing standing between a tampered/unsigned binary and an unattended
# `curl | sh`. Where cosign is missing, a pinned release is fetched on Linux
# x86_64; without a usable cosign, with a missing bundle, or after a failed
# verification the install HARD-FAILS. `--local` skips cosign ONLY for strict
# localhost URLs (still enforcing SHA-256); `--insecure` is the sole general
# bypass.
#
# Supported platforms (Rust target triples):
#   x86_64-unknown-linux-gnu   Linux  x86_64 (glibc — default for non-musl Linux)
#   x86_64-unknown-linux-musl  Linux  x86_64 (musl — Alpine and similar)
#   aarch64-unknown-linux-gnu  Linux  aarch64 (glibc)
#   aarch64-apple-darwin       macOS  Apple Silicon
#   x86_64-apple-darwin        macOS  Intel

set -eu

# ---------------------------------------------------------------------------
# Defaults
#
# CHANNEL PARAMETERIZATION CONTRACT:
# The `DEFAULT_MANIFEST_URL` assignment directly below MUST remain a single
# canonical line of the form:
#   DEFAULT_MANIFEST_URL="https://install.enscrive.io/releases/<channel>/latest.json"
# In git this points at `dev`. scripts/installer_channel.py rewrites ONLY this
# single line during dev -> stage -> prod promotion and verifies byte-for-byte
# identity of the rest of the script.
# ---------------------------------------------------------------------------
DEFAULT_MANIFEST_URL="https://install.enscrive.io/releases/dev/latest.json"
DEFAULT_PREFIX="$HOME/.local/bin"
MANIFEST_URL="${ENSCRIVE_MANIFEST_URL:-$DEFAULT_MANIFEST_URL}"
PREFIX="${ENSCRIVE_INSTALL_PREFIX:-$DEFAULT_PREFIX}"
MODIFY_PATH=1
TARGET_OVERRIDE=""
INSECURE=0
LOCAL=0
SUITE=0
SUITE_COMPANIONS="enscrive-code enscrive-canvas enscrive-studio enscrive-sessiond enscrive-docs"

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------
for arg in "$@"; do
    case "$arg" in
        --target=*)   TARGET_OVERRIDE="${arg#--target=}" ;;
        --prefix=*)   PREFIX="${arg#--prefix=}" ;;
        --no-modify-path) MODIFY_PATH=0 ;;
        --manifest-url=*) MANIFEST_URL="${arg#--manifest-url=}" ;;
        --suite)      SUITE=1 ;;
        --local)      LOCAL=1 ;;
        --insecure)   INSECURE=1 ;;
        --help|-h)
            cat <<'USAGE'
Usage: install.sh [OPTIONS]

Options:
  --target=<triple>     Override platform detection
  --prefix=<dir>        Install directory (default: ~/.local/bin)
  --no-modify-path      With --suite: do not add that directory to your PATH
  --manifest-url=<url>  Override manifest URL (for testing/CI)
  --suite               Also install available workstation companion binaries
                        from the manifest (enscrive-code, enscrive-canvas,
                        enscrive-studio, enscrive-sessiond, enscrive-docs) with mandatory SHA-256
                        and Fulcio/Rekor cosign verification on every binary
  --local               Accept an unsigned locally built binary ONLY when the
                        manifest URL host is strictly localhost, 127.0.0.1, or
                        [::1] (SHA-256 checksum is still verified)
  --insecure            Skip cosign bundle verification (DANGEROUS, ENS-82/ENS-1014)
  --help                Show this message

cosign bundle verification is mandatory by default. If cosign is not installed,
a pinned release is fetched on Linux x86_64 and installed next to enscrive.
Without a usable cosign, a missing/undownloadable .bundle, or a failed
verification will abort the install with a non-zero exit code. For local development against a localhost
manifest server, pass --local with --manifest-url=http://127.0.0.1:<port>/...
(SHA-256 is still enforced). Pass --insecure only if you explicitly accept
the risk of installing an unverified remote binary.
USAGE
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

# ---------------------------------------------------------------------------
# Utilities
# ---------------------------------------------------------------------------
require_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "error: missing required command: $1" >&2
        exit 1
    fi
}

# Strict localhost URL validation for --local mode (pure POSIX sh).
# Accepts ONLY http:// or https:// URLs whose authority has:
#   - no userinfo (`@`), no percent-encoding (`%`), no backslashes, no whitespace/control chars
#   - host strictly `localhost` (ASCII case-insensitive), `127.0.0.1`, or `[::1]`
#   - optional numeric port in 1..65535 (no leading zero, no empty port)
is_localhost_url() {
    _url="$1"

    # Reject empty string, ASCII control chars (incl. tab/CR/LF), spaces, or backslashes.
    # Uses `tr` + a trailing sentinel instead of `case` `[[:space:]]` because some
    # POSIX /bin/sh (dash) builds do not support bracket character classes.
    _cleaned="$(printf '%sx' "$_url" | LC_ALL=C tr -d '\000-\037\177 ')"
    if [ -z "$_url" ] || [ "$_cleaned" != "${_url}x" ]; then
        return 1
    fi
    case "$_url" in
        *\\*)
            return 1
            ;;
    esac

    # Require explicit http:// or https:// scheme.
    case "$_url" in
        *://*)
            _scheme="${_url%%://*}"
            _rest="${_url#*://}"
            ;;
        *)
            return 1
            ;;
    esac

    case "$_scheme" in
        [Hh][Tt][Tt][Pp]|[Hh][Tt][Tt][Pp][Ss]) ;;
        *) return 1 ;;
    esac

    # Authority is everything up to the earliest '/', '?', or '#'.
    _authority="${_rest%%/*}"
    _authority="${_authority%%\?*}"
    _authority="${_authority%%#*}"

    # Reject empty authority, userinfo ('@'), or percent-encoding ('%').
    case "$_authority" in
        ""|*@*|*%*)
            return 1
            ;;
    esac

    # Split authority into host and optional port.
    _has_port=0
    case "$_authority" in
        "["*"]")
            _host="$_authority"
            _port=""
            ;;
        "["*"]":*)
            _host="${_authority%%"]:"*}]"
            _port="${_authority#*"]":}"
            _has_port=1
            ;;
        "["*)
            return 1
            ;;
        *:*)
            _host="${_authority%%:*}"
            _port="${_authority#*:}"
            _has_port=1
            ;;
        *)
            _host="$_authority"
            _port=""
            ;;
    esac

    # Host must be strictly localhost, 127.0.0.1, or [::1].
    case "$_host" in
        [Ll][Oo][Cc][Aa][Ll][Hh][Oo][Ss][Tt]|127.0.0.1|"[::1]")
            ;;
        *)
            return 1
            ;;
    esac

    # If a port delimiter was present, validate port is ASCII digits in 1..65535.
    if [ "$_has_port" -eq 1 ]; then
        case "$_port" in
            ""|*[!0123456789]*|0*)
                return 1
                ;;
        esac
        if [ "${#_port}" -gt 5 ] || [ "$_port" -gt 65535 ]; then
            return 1
        fi
    fi

    return 0
}

# ---------------------------------------------------------------------------
# Platform detection → Rust target triple
#
# Maps `uname -sm` output to the canonical Rust target triple:
#   Linux x86_64  → x86_64-unknown-linux-gnu  (or musl on Alpine)
#   Linux aarch64 → aarch64-unknown-linux-gnu
#   Darwin arm64  → aarch64-apple-darwin
#   Darwin x86_64 → x86_64-apple-darwin
# ---------------------------------------------------------------------------
detect_target() {
    _os="$(uname -s)"
    _arch="$(uname -m)"

    case "$_os" in
        Linux)
            case "$_arch" in
                x86_64|amd64)
                    # Detect musl: Alpine and similar distros install the musl dynamic linker
                    # at /lib/ld-musl-x86_64.so.1 (or similar).
                    if ls /lib/ld-musl-* >/dev/null 2>&1; then
                        printf "x86_64-unknown-linux-musl"
                    else
                        printf "x86_64-unknown-linux-gnu"
                    fi
                    ;;
                aarch64|arm64)
                    # aarch64 musl is less common; default to gnu for now.
                    printf "aarch64-unknown-linux-gnu"
                    ;;
                *)
                    echo "error: unsupported Linux architecture: $_arch" >&2
                    exit 1
                    ;;
            esac
            ;;
        Darwin)
            case "$_arch" in
                arm64|aarch64) printf "aarch64-apple-darwin" ;;
                x86_64)        printf "x86_64-apple-darwin" ;;
                *)
                    echo "error: unsupported macOS architecture: $_arch" >&2
                    exit 1
                    ;;
            esac
            ;;
        *)
            echo "error: unsupported operating system: $_os" >&2
            exit 1
            ;;
    esac
}

# ---------------------------------------------------------------------------
# SHA256 verification (pure POSIX sh — no Python required)
# ---------------------------------------------------------------------------
sha256_file() {
    _path="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$_path" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$_path" | cut -d' ' -f1
    else
        echo "error: neither sha256sum nor shasum found; cannot verify download" >&2
        exit 1
    fi
}

# ---------------------------------------------------------------------------
# JSON field extraction (pure awk — no jq/python required)
# Reads the manifest JSON and extracts url/sha256 for the given binary+target.
#
# Expected manifest shape (ENS-91 schema, §2.3 RELEASE-INDUSTRIALIZATION):
# {
#   "binaries": {
#     "enscrive": {
#       "platforms": {
#         "x86_64-unknown-linux-gnu": { "url": "...", "sha256": "..." }
#       }
#     }
#   }
# }
# ---------------------------------------------------------------------------
extract_binary_field() {
    _manifest="$1"   # path to manifest JSON file
    _binary="$2"     # binary key under binaries (e.g. "enscrive", "enscrive-canvas")
    _target="$3"     # target triple string
    _field="$4"      # "url" or "sha256"

    # Prefer python3 (reliable JSON parsing); then jq; then a brace-aware awk
    # scoped to the exact binaries.<binary> sub-object specifically.
    #
    # CRITICAL: the awk fallback MUST be scope-aware. The cross-repo manifest
    # contains multiple `binaries.<name>.platforms.<target>` blocks — each uses
    # the same target triple keys. Tracking brace depth inside the exact quoted
    # binary key prevents matching another binary's entry.
    if command -v python3 >/dev/null 2>&1; then
        python3 - "$_manifest" "$_binary" "$_target" "$_field" <<'PY'
import json, sys, pathlib
manifest = json.loads(pathlib.Path(sys.argv[1]).read_text())
binary   = sys.argv[2]
target   = sys.argv[3]
field    = sys.argv[4]
try:
    entry = manifest["binaries"][binary]["platforms"][target]
    val = entry[field]
    if not isinstance(val, str) or not val:
        raise KeyError(field)
    print(val)
except (KeyError, TypeError) as e:
    print(f"error: manifest key not found: {e}", file=sys.stderr)
    sys.exit(1)
PY
    elif command -v jq >/dev/null 2>&1; then
        jq -er --arg binary "$_binary" --arg target "$_target" --arg field "$_field" \
            '.binaries[$binary].platforms[$target][$field]' "$_manifest"
    else
        # Brace-aware awk fallback scoped to `"<binary>": { ... }`.
        awk -v bin="$_binary" -v target="$_target" -v field="$_field" '
            BEGIN { in_bin = 0; depth = 0; in_target = 0; target_depth = 0 }
            {
                if (!in_bin && match($0, "\"" bin "\"[[:space:]]*:[[:space:]]*\\{")) {
                    in_bin = 1
                    line = $0
                    n_open = gsub(/\{/, "{", line)
                    n_close = gsub(/\}/, "}", line)
                    depth = n_open - n_close
                    if (depth <= 0) { in_bin = 0 }
                    next
                }
                if (in_bin) {
                    line = $0
                    n_open = gsub(/\{/, "{", line)
                    n_close = gsub(/\}/, "}", line)
                    if (!in_target && match($0, "\"" target "\"[[:space:]]*:[[:space:]]*\\{")) {
                        in_target = 1
                        target_depth = depth + n_open - n_close
                        depth = target_depth
                        next
                    }
                    depth += n_open - n_close
                    if (in_target && match($0, "\"" field "\"[[:space:]]*:[[:space:]]*\"[^\"]+\"")) {
                        n = split($0, parts, "\"")
                        for (i = 1; i <= n; i++) {
                            if (parts[i] == field) {
                                print parts[i + 2]
                                exit
                            }
                        }
                    }
                    if (in_target && depth < target_depth) {
                        in_target = 0
                    }
                    if (depth <= 0) { in_bin = 0; in_target = 0; next }
                }
            }
        ' "$_manifest"
    fi
}

# Backwards-compatible wrapper for extracting `enscrive` fields.
extract_field() {
    extract_binary_field "$1" "enscrive" "$2" "$3"
}

# Check whether binaries.<binary>.platforms.<target> is listed in the manifest.
manifest_has_binary_target() {
    _manifest="$1"
    _binary="$2"
    _target="$3"

    if command -v python3 >/dev/null 2>&1; then
        python3 - "$_manifest" "$_binary" "$_target" <<'PY'
import json, sys, pathlib
manifest = json.loads(pathlib.Path(sys.argv[1]).read_text())
binary   = sys.argv[2]
target   = sys.argv[3]
entry = (manifest.get("binaries") or {}).get(binary)
if isinstance(entry, dict) and isinstance(entry.get("platforms"), dict) and target in entry["platforms"]:
    sys.exit(0)
sys.exit(1)
PY
    elif command -v jq >/dev/null 2>&1; then
        jq -e --arg binary "$_binary" --arg target "$_target" \
            '((.binaries[$binary].platforms // {}) | type == "object") and ((.binaries[$binary].platforms // {}) | has($target))' \
            "$_manifest" >/dev/null 2>&1
    else
        _probe="$(extract_binary_field "$_manifest" "$_binary" "$_target" "url" 2>/dev/null || true)"
        [ -n "$_probe" ]
    fi
}

# ---------------------------------------------------------------------------
# cosign identity pins (MANDATORY, ENS-82 — fail-closed, ENS-1014)
#
# Anchored at `^`, dots escaped, pinned to `.github/workflows/release.yml`
# and `@refs/tags/` (security wave 3, ENS-6471) for every installable binary.
# ---------------------------------------------------------------------------
COSIGN_IDENTITY_REGEXP='^https://github\.com/enscrive/enscrive-cli/\.github/workflows/release\.yml@refs/tags/'
COSIGN_OIDC_ISSUER='https://token.actions.githubusercontent.com'

cosign_identity_for_binary() {
    case "$1" in
        enscrive)
            printf '%s' "$COSIGN_IDENTITY_REGEXP"
            ;;
        enscrive-code)
            printf '%s' '^https://github\.com/enscrive/enscrive-code/\.github/workflows/release\.yml@refs/tags/'
            ;;
        enscrive-canvas|enscrive-studio|enscrive-sessiond)
            printf '%s' '^https://github\.com/enscrive/enscrive-canvas/\.github/workflows/release\.yml@refs/tags/'
            ;;
        enscrive-docs)
            printf '%s' '^https://github\.com/enscrive/enscrive-docs/\.github/workflows/release\.yml@refs/tags/'
            ;;
        *)
            echo "error: no pinned cosign release identity for binary '$1'" >&2
            return 1
            ;;
    esac
}

# ---------------------------------------------------------------------------
# cosign itself. A machine that has one keeps it. On Linux x86_64 without one,
# the release below is fetched and used only if its bytes match this checksum:
# the pin comes with this script, not from the server that serves the file. It is
# installed next to enscrive, because `enscrive init` verifies with it too.
# Anywhere else, or if the download fails, the install stops as before.
# ---------------------------------------------------------------------------
COSIGN="cosign"
COSIGN_FETCHED=0
COSIGN_VERSION="v3.1.1"
COSIGN_SHA256="ae1ecd212663f3693ad9edf8b1a183900c9a52d3155ba6e354237f9a0f6463fc"

fetch_cosign_if_missing() {
    if command -v "$COSIGN" >/dev/null 2>&1; then
        return 0
    fi
    [ "$(uname -s)/$(uname -m)" = "Linux/x86_64" ] || return 1
    echo "cosign is not installed; fetching cosign $COSIGN_VERSION to verify signatures ..."
    curl -fsSL --proto '=https' --retry 2 --max-time 300 \
        "https://github.com/sigstore/cosign/releases/download/$COSIGN_VERSION/cosign-linux-amd64" \
        -o "$TMPDIR_WORK/cosign" || return 1
    if [ "$(sha256_file "$TMPDIR_WORK/cosign")" != "$COSIGN_SHA256" ]; then
        echo "error: the downloaded cosign $COSIGN_VERSION does not match its pinned SHA256; it was not run." >&2
        exit 1
    fi
    chmod 0755 "$TMPDIR_WORK/cosign"
    COSIGN="$TMPDIR_WORK/cosign"
    COSIGN_FETCHED=1
}

# ---------------------------------------------------------------------------
# Stage, SHA-256 verify, and cosign-verify a single binary into TMPDIR_WORK.
# Fails closed (exits 1) before anything is copied to PREFIX.
# ---------------------------------------------------------------------------
stage_and_verify_binary() {
    _bin="$1"
    _bin_tmp="$TMPDIR_WORK/$_bin"
    _bundle_tmp="$TMPDIR_WORK/${_bin}.bundle"

    _bin_url="$(extract_binary_field "$MANIFEST_PATH" "$_bin" "$TARGET" "url")"
    _expected_sha="$(extract_binary_field "$MANIFEST_PATH" "$_bin" "$TARGET" "sha256")"

    if [ -z "$_bin_url" ] || [ "$_bin_url" = "error:*" ]; then
        echo "error: could not find binary URL for '$_bin' (target '$TARGET') in manifest" >&2
        echo "       manifest: $MANIFEST_URL" >&2
        exit 1
    fi

    if [ -z "$_expected_sha" ]; then
        echo "error: could not find sha256 for '$_bin' (target '$TARGET') in manifest" >&2
        exit 1
    fi

    if [ "$LOCAL" -eq 1 ]; then
        if ! is_localhost_url "$_bin_url"; then
            echo "" >&2
            echo "error: --local refuses to download an unsigned binary from a non-localhost URL." >&2
            echo "  binary:              $_bin" >&2
            echo "  rejected binary URL: $_bin_url" >&2
            echo "  allowed hosts: localhost, 127.0.0.1, [::1] (http:// or https:// only)" >&2
            echo "" >&2
            exit 1
        fi
    fi

    echo "Downloading $_bin ($TARGET) ..."
    if [ "$LOCAL" -eq 1 ]; then
        curl -fSL --max-redirs 0 --proto '=http,https' --retry 3 --retry-delay 2 --max-time 0 \
            --progress-bar \
            "$_bin_url" -o "$_bin_tmp"
    else
        curl -fSL --retry 3 --retry-delay 2 --max-time 0 \
            --progress-bar \
            "$_bin_url" -o "$_bin_tmp"
    fi

    # SHA256 verification (mandatory — enforced in ALL modes including --local)
    echo "Verifying SHA256 ($_bin) ..."
    _actual_sha="$(sha256_file "$_bin_tmp")"
    if [ "$_actual_sha" != "$_expected_sha" ]; then
        echo "error: SHA256 mismatch for $_bin" >&2
        echo "  expected: $_expected_sha" >&2
        echo "  actual:   $_actual_sha" >&2
        exit 1
    fi
    echo "SHA256 OK."

    # cosign bundle verification (MANDATORY, ENS-82 — fail-closed, ENS-1014)
    _bundle_url="${_bin_url}.bundle"
    _bin_identity="$(cosign_identity_for_binary "$_bin")"

    if [ "$INSECURE" -eq 1 ]; then
        echo "" >&2
        echo "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" >&2
        echo "!! WARNING: --insecure passed. Skipping cosign signature verification. !!" >&2
        echo "!! The binary ($_bin) about to be installed has NOT been verified      !!" >&2
        echo "!! against enscrive's release identity via Fulcio/Rekor keyless        !!" >&2
        echo "!! signing. Only proceed if you understand and accept the risk.        !!" >&2
        echo "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" >&2
        echo "" >&2
    elif [ "$LOCAL" -eq 1 ]; then
        echo "NOTE: --local mode active for localhost manifest ($MANIFEST_URL); skipping cosign verification for $_bin (SHA256 verified)." >&2
    else
        if ! fetch_cosign_if_missing; then
            echo "" >&2
            echo "error: cosign is required to verify this binary's signature but was not found on PATH." >&2
            echo "" >&2
            echo "  ENS-82 keyless signing is live for every enscrive release; this" >&2
            echo "  installer fails closed rather than install an unverified binary from" >&2
            echo "  a distribution with no WAF (see install.sh header)." >&2
            echo "" >&2
            echo "  Install cosign, then re-run this installer:" >&2
            echo "    https://docs.sigstore.dev/cosign/system_config/installation/" >&2
            echo "    macOS (Homebrew):  brew install cosign" >&2
            echo "    Linux:             see the sigstore install docs above for your distro" >&2
            echo "" >&2
            echo "  If you explicitly accept the risk of installing an UNVERIFIED binary," >&2
            echo "  re-run with --insecure. This is NOT recommended." >&2
            echo "" >&2
            exit 1
        fi

        echo "Fetching cosign bundle ($_bin) ..."
        if ! curl -fsSL --max-time 10 "$_bundle_url" -o "$_bundle_tmp"; then
            echo "" >&2
            echo "error: failed to download cosign bundle: $_bundle_url" >&2
            echo "" >&2
            echo "  ENS-82 keyless signing is live; every release is expected to publish a" >&2
            echo "  .bundle alongside its binary. A missing/unreachable bundle means either" >&2
            echo "  the release was not signed or the download path is compromised — this" >&2
            echo "  installer fails closed rather than install an unverified binary." >&2
            echo "" >&2
            echo "  If you explicitly accept the risk of installing an UNVERIFIED binary," >&2
            echo "  re-run with --insecure. This is NOT recommended." >&2
            echo "" >&2
            exit 1
        fi

        echo "Verifying cosign bundle ($_bin) ..."
        if ! "$COSIGN" verify-blob \
            --bundle "$_bundle_tmp" \
            --certificate-identity-regexp "$_bin_identity" \
            --certificate-oidc-issuer "$COSIGN_OIDC_ISSUER" \
            "$_bin_tmp"; then
            echo "" >&2
            echo "error: cosign bundle verification FAILED for $_bin." >&2
            echo "" >&2
            echo "  The downloaded binary does not match a valid signature from" >&2
            echo "  Enscrive's pinned GitHub Actions release workflow. This can mean the" >&2
            echo "  binary was tampered with in transit or at rest. Refusing to install." >&2
            echo "" >&2
            echo "  Do not bypass this with --insecure unless you fully understand and" >&2
            echo "  accept the risk of installing a binary that failed verification." >&2
            echo "" >&2
            exit 1
        fi
        echo "cosign: bundle verified OK."
    fi

    # If the verified manifest artifact is a .tar.gz archive (e.g. enscrive-code.tar.gz),
    # safely unpack it AFTER SHA-256 + cosign verification and extract the target binary.
    case "$_bin_url" in
        *.tar.gz)
            require_cmd tar
            _archive_tmp="$TMPDIR_WORK/${_bin}.tar.gz"
            _unpack_dir="$TMPDIR_WORK/unpack-${_bin}"
            mv "$_bin_tmp" "$_archive_tmp"

            # Fail closed on absolute paths or `..` traversal segments inside the tarball.
            _tar_entries="$(tar -tzf "$_archive_tmp")" || {
                echo "error: failed to inspect archive for $_bin" >&2
                exit 1
            }
            printf '%s\n' "$_tar_entries" | while IFS= read -r _entry; do
                case "$_entry" in
                    /*|..|../*|*/..|*/../*)
                        echo "error: unsafe path in archive for $_bin: $_entry" >&2
                        exit 1
                        ;;
                esac
            done || exit 1

            mkdir -p "$_unpack_dir"
            tar -xzf "$_archive_tmp" -C "$_unpack_dir"

            _extracted=""
            if [ -f "$_unpack_dir/$_bin" ] && [ ! -L "$_unpack_dir/$_bin" ]; then
                _extracted="$_unpack_dir/$_bin"
            else
                for _cand in "$_unpack_dir"/*/"$_bin"; do
                    if [ -f "$_cand" ] && [ ! -L "$_cand" ]; then
                        _extracted="$_cand"
                        break
                    fi
                done
            fi
            if [ -z "$_extracted" ]; then
                echo "error: archive for $_bin did not contain a regular '$_bin' executable" >&2
                exit 1
            fi
            mv "$_extracted" "$_bin_tmp"
            echo "Extracted $_bin from verified archive."
            ;;
    esac
}

# ---------------------------------------------------------------------------
# --local localhost-only guard (fail closed before any network access)
# ---------------------------------------------------------------------------
if [ "$LOCAL" -eq 1 ]; then
    if ! is_localhost_url "$MANIFEST_URL"; then
        echo "" >&2
        echo "error: --local is ONLY permitted with a localhost manifest URL." >&2
        echo "  rejected manifest URL: $MANIFEST_URL" >&2
        echo "  allowed hosts: localhost, 127.0.0.1, [::1] (http:// or https:// only)" >&2
        echo "" >&2
        exit 1
    fi
fi

# ---------------------------------------------------------------------------
# Prerequisites
# ---------------------------------------------------------------------------
require_cmd curl

# ---------------------------------------------------------------------------
# Resolve target triple
# ---------------------------------------------------------------------------
if [ -n "$TARGET_OVERRIDE" ]; then
    TARGET="$TARGET_OVERRIDE"
    echo "Target override: $TARGET"
else
    TARGET="$(detect_target)"
    echo "Detected platform: $TARGET"
fi

# ---------------------------------------------------------------------------
# Temporary workspace
# ---------------------------------------------------------------------------
TMPDIR_WORK="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_WORK"' EXIT HUP INT TERM

MANIFEST_PATH="$TMPDIR_WORK/latest.json"

# ---------------------------------------------------------------------------
# Fetch manifest
# ---------------------------------------------------------------------------
echo "Fetching manifest from $MANIFEST_URL ..."
if [ "$LOCAL" -eq 1 ]; then
    # Refuse redirects in --local mode so a localhost server cannot redirect
    # an unsigned install to a remote host.
    curl -fsSL --max-redirs 0 --proto '=http,https' "$MANIFEST_URL" -o "$MANIFEST_PATH"
else
    curl -fsSL "$MANIFEST_URL" -o "$MANIFEST_PATH"
fi

# ---------------------------------------------------------------------------
# Stage and verify `enscrive` (always required) plus optional `--suite` binaries.
# All selected binaries are verified BEFORE anything is copied into PREFIX so
# a tampered or unsigned companion aborts cleanly with nothing installed.
# ---------------------------------------------------------------------------
STAGED_BINARIES="enscrive"
stage_and_verify_binary "enscrive"

if [ "$SUITE" -eq 1 ]; then
    echo ""
    echo "Workstation suite mode (--suite): checking available companion binaries ..."
    for _comp in $SUITE_COMPANIONS; do
        if manifest_has_binary_target "$MANIFEST_PATH" "$_comp" "$TARGET"; then
            stage_and_verify_binary "$_comp"
            STAGED_BINARIES="$STAGED_BINARIES $_comp"
        else
            echo "Skipping $_comp (not published for $TARGET in this manifest)."
        fi
    done
fi

# ---------------------------------------------------------------------------
# Install all verified binaries
# ---------------------------------------------------------------------------
mkdir -p "$PREFIX"
echo ""
if [ "$COSIGN_FETCHED" -eq 1 ]; then
    STAGED_BINARIES="$STAGED_BINARIES cosign"
fi
for _inst_bin in $STAGED_BINARIES; do
    _install_path="$PREFIX/$_inst_bin"
    cp "$TMPDIR_WORK/$_inst_bin" "$_install_path"
    chmod 0755 "$_install_path"
    echo "Installed: $_install_path"
done
echo ""

# --suite is also for people who never open a shell profile: write the line for
# them, once, and say so. Fails for a shell this does not know.
add_prefix_to_path() {
    case "${SHELL:-}" in
        */bash) _rc="$HOME/.bashrc" ;;
        */zsh)  _rc="${ZDOTDIR:-$HOME}/.zshrc" ;;
        *) return 1 ;;
    esac
    # Only a path that needs no quoting inside double quotes.
    case "$PREFIX" in
        /*) ;;
        *) return 1 ;;
    esac
    case "$PREFIX" in
        *[!A-Za-z0-9/._\ -]*) return 1 ;;
    esac
    _line="export PATH=\"$PREFIX:\$PATH\" # added by the Enscrive installer"
    if ! grep -qsxF "$_line" "$_rc"; then
        printf '\n%s\n' "$_line" >> "$_rc" || return 1
    fi
    echo "Added $PREFIX to your PATH in $_rc. It counts in every terminal you open from now on."
    echo ""
}

# Check whether PREFIX is on PATH and advise if not.
case ":$PATH:" in
    *":$PREFIX:"*)
        echo "enscrive is ready.  Run: enscrive --version"
        ;;
    *)
        if [ "$SUITE" -eq 0 ] || [ "$MODIFY_PATH" -eq 0 ] || ! add_prefix_to_path; then
            echo "NOTE: $PREFIX is not on your PATH."
            echo "Add it to your shell profile, then run 'enscrive --version':"
            echo ""
            echo "  For bash:   echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.bashrc && source ~/.bashrc"
            echo "  For zsh:    echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.zshrc && source ~/.zshrc"
            echo ""
        fi
        ;;
esac

# Studio among the programs of the desktop. An older Studio does not know the
# command; the installation is complete without it.
if [ "$SUITE" -eq 1 ] && [ -x "$PREFIX/enscrive-canvas" ] && [ -x "$PREFIX/enscrive-studio" ]; then
    "$PREFIX/enscrive-canvas" menu add 2>/dev/null || true
fi

echo "Next steps:"
echo "  enscrive init --mode self-managed # fetch service stack + run locally (supported today)"
echo "  enscrive init --mode managed      # api.enscrive.io (pre-launch — not yet accepting connections)"
if [ "$SUITE" -eq 1 ]; then
    echo "  enscrive studio                   # launch Unified Enscrive Studio (Developer / Canvas / Code / Docs)"
    echo "  Workstation suite installed: $STAGED_BINARIES"
fi
echo ""
# Docs home for the public CLI (PUBLIC-CLI-DOCS proposal §4, venue B).
echo "Docs: https://enscrive.io/docs"
