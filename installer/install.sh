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
#   --manifest-url=<url>  Override manifest URL (used by smoke tests and CI)
#   --local               Accept an unsigned locally built binary ONLY when the
#                         manifest (and binary) URL host is strictly localhost,
#                         127.0.0.1, or [::1]. SHA-256 is still verified.
#   --insecure            Skip cosign verification (DANGEROUS — see below, ENS-82/ENS-1014)
#
# cosign verification is MANDATORY by default (ENS-82 keyless signing via
# Fulcio/Rekor is live platform-wide; every release publishes a .bundle).
# install.enscrive.io has no WAF (see above) — verification is the only
# thing standing between a tampered/unsigned binary and an unattended
# `curl | sh`. Missing cosign, a missing bundle, or a failed verification
# now HARD-FAILS the install. `--local` skips cosign ONLY for strict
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
TARGET_OVERRIDE=""
INSECURE=0
LOCAL=0

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------
for arg in "$@"; do
    case "$arg" in
        --target=*)   TARGET_OVERRIDE="${arg#--target=}" ;;
        --prefix=*)   PREFIX="${arg#--prefix=}" ;;
        --manifest-url=*) MANIFEST_URL="${arg#--manifest-url=}" ;;
        --local)      LOCAL=1 ;;
        --insecure)   INSECURE=1 ;;
        --help|-h)
            cat <<'USAGE'
Usage: install.sh [OPTIONS]

Options:
  --target=<triple>     Override platform detection
  --prefix=<dir>        Install directory (default: ~/.local/bin)
  --manifest-url=<url>  Override manifest URL (for testing/CI)
  --local               Accept an unsigned locally built binary ONLY when the
                        manifest URL host is strictly localhost, 127.0.0.1, or
                        [::1] (SHA-256 checksum is still verified)
  --insecure            Skip cosign bundle verification (DANGEROUS, ENS-82/ENS-1014)
  --help                Show this message

cosign bundle verification is mandatory by default. Missing cosign, a
missing/undownloadable .bundle, or a failed verification will abort the
install with a non-zero exit code. For local development against a localhost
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
extract_field() {
    _manifest="$1"   # path to manifest JSON file
    _target="$2"     # target triple string
    _field="$3"      # "url" or "sha256"

    # Prefer python3 (reliable JSON parsing); then jq; then a brace-aware awk
    # scoped to the binaries.enscrive sub-object specifically.
    #
    # CRITICAL: the awk fallback MUST be scope-aware. The cross-repo manifest
    # contains four `binaries.<repo>.platforms.<target>` blocks (enscrive,
    # enscrive-developer, enscrive-observe, enscrive-embed) — each uses the
    # same target triple keys. Earlier this fallback matched the first
    # occurrence of the target string in the file and silently installed the
    # wrong binary (whichever repo happened to appear first in the manifest's
    # JSON), so tracking depth via brace count is required.
    if command -v python3 >/dev/null 2>&1; then
        python3 - "$_manifest" "$_target" "$_field" <<'PY'
import json, sys, pathlib
manifest = json.loads(pathlib.Path(sys.argv[1]).read_text())
target   = sys.argv[2]
field    = sys.argv[3]
try:
    entry = manifest["binaries"]["enscrive"]["platforms"][target]
    print(entry[field])
except KeyError as e:
    print(f"error: manifest key not found: {e}", file=sys.stderr)
    sys.exit(1)
PY
    elif command -v jq >/dev/null 2>&1; then
        jq -er --arg target "$_target" --arg field "$_field" \
            '.binaries.enscrive.platforms[$target][$field]' "$_manifest"
    else
        # Brace-aware awk fallback. Enters enscrive scope on `"enscrive":`
        # (rejecting `"enscrive-developer":` etc. via the trailing `\":`
        # marker plus a length check), counts depth across braces, and only
        # extracts the target's field while inside that scope at depth >= 1.
        awk -v target="$_target" -v field="$_field" '
            BEGIN { in_enscrive = 0; depth = 0; in_target = 0 }
            {
                # Detect entry into the binaries.enscrive object. Match the
                # exact key "enscrive": (NOT enscrive-developer, etc.).
                if (!in_enscrive && match($0, /"enscrive"[[:space:]]*:[[:space:]]*\{/)) {
                    in_enscrive = 1
                    depth = 1
                    next
                }
                if (in_enscrive) {
                    # Count brace depth changes on this line.
                    line = $0
                    n_open = gsub(/\{/, "{", line)
                    n_close = gsub(/\}/, "}", line)
                    depth += n_open - n_close
                    if (depth <= 0) { in_enscrive = 0; in_target = 0; next }

                    # Inside enscrive scope. Watch for the target key.
                    if (match($0, "\"" target "\"[[:space:]]*:[[:space:]]*\\{")) {
                        in_target = 1
                        next
                    }
                    if (in_target && match($0, "\"" field "\"[[:space:]]*:[[:space:]]*\"[^\"]+\"")) {
                        n = split($0, parts, "\"")
                        for (i = 1; i <= n; i++) {
                            if (parts[i] == field) {
                                print parts[i + 2]
                                exit
                            }
                        }
                    }
                    # Leaving the target sub-object on a closing brace at
                    # the right depth: rough heuristic. Once the field is
                    # found and printed the script exits; otherwise the
                    # in_target flag persists until the enscrive-scope
                    # closing brace drops depth back to 0.
                }
            }
        ' "$_manifest"
    fi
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
BINARY_TMP="$TMPDIR_WORK/enscrive"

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
# Parse url + sha256 from manifest
# ---------------------------------------------------------------------------
BINARY_URL="$(extract_field "$MANIFEST_PATH" "$TARGET" "url")"
EXPECTED_SHA="$(extract_field "$MANIFEST_PATH" "$TARGET" "sha256")"

if [ -z "$BINARY_URL" ] || [ "$BINARY_URL" = "error:*" ]; then
    echo "error: could not find binary URL for target '$TARGET' in manifest" >&2
    echo "       manifest: $MANIFEST_URL" >&2
    exit 1
fi

if [ -z "$EXPECTED_SHA" ]; then
    echo "error: could not find sha256 for target '$TARGET' in manifest" >&2
    exit 1
fi

if [ "$LOCAL" -eq 1 ]; then
    if ! is_localhost_url "$BINARY_URL"; then
        echo "" >&2
        echo "error: --local refuses to download an unsigned binary from a non-localhost URL." >&2
        echo "  rejected binary URL: $BINARY_URL" >&2
        echo "  allowed hosts: localhost, 127.0.0.1, [::1] (http:// or https:// only)" >&2
        echo "" >&2
        exit 1
    fi
fi

# ---------------------------------------------------------------------------
# Download binary
# ---------------------------------------------------------------------------
echo "Downloading enscrive ($TARGET) ..."
if [ "$LOCAL" -eq 1 ]; then
    curl -fSL --max-redirs 0 --proto '=http,https' --retry 3 --retry-delay 2 --max-time 0 \
        --progress-bar \
        "$BINARY_URL" -o "$BINARY_TMP"
else
    curl -fSL --retry 3 --retry-delay 2 --max-time 0 \
        --progress-bar \
        "$BINARY_URL" -o "$BINARY_TMP"
fi

# ---------------------------------------------------------------------------
# SHA256 verification (mandatory — enforced in ALL modes including --local)
# ---------------------------------------------------------------------------
echo "Verifying SHA256 ..."
ACTUAL_SHA="$(sha256_file "$BINARY_TMP")"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
    echo "error: SHA256 mismatch" >&2
    echo "  expected: $EXPECTED_SHA" >&2
    echo "  actual:   $ACTUAL_SHA" >&2
    exit 1
fi
echo "SHA256 OK."

# ---------------------------------------------------------------------------
# cosign bundle verification (MANDATORY, ENS-82 — fail-closed, ENS-1014)
#
# ENS-82 keyless signing (Fulcio/Rekor, no COSIGN_* key material) is live
# platform-wide: every release publishes a .bundle alongside its binary
# (.github/workflows/release.yml, "cosign keyless signing" job). This
# installer is served from install.enscrive.io, a CloudFront distribution
# with no WAF (see file header) — cosign verification is the only barrier
# between a tampered/unsigned binary and an unattended `curl | sh`.
#
# Missing cosign, a missing/undownloadable bundle, or a failed verification
# now HARD-FAILS the install (non-zero exit, nothing is installed). The only
# bypasses are `--local` (strictly localhost/127.0.0.1/[::1] manifest and
# binary URLs, still enforcing SHA-256) and `--insecure` (prints a loud
# warning).
#
# The identity regexp below is the same pin enscrive-deploy applies when it
# verifies fleet components (src/signature.rs::identity_regexp) — anchored at
# `^` and `$`, dots escaped, and pinned to the release.yml workflow file
# rather than the repo alone. All these matter: cosign matches the identity
# regexp unanchored, so an unanchored pattern can match a substring of some
# other signer's identity; and a repo-only pin (`.../enscrive-cli/.*`) would
# accept a certificate minted by ANY workflow in this repo that holds
# `id-token: write`, not just the release pipeline. Verified against the
# published v20260710-2039 bundle, whose SAN is
# `https://github.com/enscrive/enscrive-cli/.github/workflows/release.yml@refs/tags/v20260710-2039`.
#
# Anchored to `@refs/tags/` (security wave 3, ENS-6471): release.yml's
# `publish` job now requires `GITHUB_REF == refs/tags/<ref_name>` for EVERY
# successful run, tag-push or workflow_dispatch alike, so no run of the
# hardened pipeline can ever sign from `@refs/heads/<branch>` again — a
# dispatch against a branch now fails before anything is built, let alone
# signed. Before landing this, confirm the CURRENTLY LIVE/pinned dev release
# (enscrive-deploy's channels/dev.toml override for this component) was
# itself signed by the hardened, tag-only pipeline; a still-live release
# signed under the old `@refs/heads/<branch>` identity would fail this
# installer's verification the moment this regexp tightens.
# ---------------------------------------------------------------------------
COSIGN_IDENTITY_REGEXP='^https://github\.com/enscrive/enscrive-cli/\.github/workflows/release\.yml@refs/tags/'
COSIGN_OIDC_ISSUER='https://token.actions.githubusercontent.com'
BUNDLE_URL="${BINARY_URL}.bundle"
BUNDLE_TMP="$TMPDIR_WORK/enscrive.bundle"

if [ "$INSECURE" -eq 1 ]; then
    echo "" >&2
    echo "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" >&2
    echo "!! WARNING: --insecure passed. Skipping cosign signature verification. !!" >&2
    echo "!! The binary about to be installed has NOT been cryptographically     !!" >&2
    echo "!! verified against enscrive's release identity (github.com/enscrive/  !!" >&2
    echo "!! enscrive-cli via Fulcio/Rekor keyless signing). Only proceed if you  !!" >&2
    echo "!! understand and accept the supply-chain risk.                        !!" >&2
    echo "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" >&2
    echo "" >&2
elif [ "$LOCAL" -eq 1 ]; then
    echo "NOTE: --local mode active for localhost manifest ($MANIFEST_URL); skipping cosign verification (SHA256 verified)." >&2
else
    if ! command -v cosign >/dev/null 2>&1; then
        echo "" >&2
        echo "error: cosign is required to verify this binary's signature but was not found on PATH." >&2
        echo "" >&2
        echo "  ENS-82 keyless signing is live for every enscrive-cli release; this" >&2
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

    echo "Fetching cosign bundle ..."
    if ! curl -fsSL --max-time 10 "$BUNDLE_URL" -o "$BUNDLE_TMP"; then
        echo "" >&2
        echo "error: failed to download cosign bundle: $BUNDLE_URL" >&2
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

    echo "Verifying cosign bundle ..."
    if ! cosign verify-blob \
        --bundle "$BUNDLE_TMP" \
        --certificate-identity-regexp "$COSIGN_IDENTITY_REGEXP" \
        --certificate-oidc-issuer "$COSIGN_OIDC_ISSUER" \
        "$BINARY_TMP"; then
        echo "" >&2
        echo "error: cosign bundle verification FAILED." >&2
        echo "" >&2
        echo "  The downloaded binary does not match a valid signature from" >&2
        echo "  github.com/enscrive/enscrive-cli's release workflow. This can mean the" >&2
        echo "  binary was tampered with in transit or at rest. Refusing to install." >&2
        echo "" >&2
        echo "  Do not bypass this with --insecure unless you fully understand and" >&2
        echo "  accept the risk of installing a binary that failed verification." >&2
        echo "" >&2
        exit 1
    fi
    echo "cosign: bundle verified OK."
fi

# ---------------------------------------------------------------------------
# Install
# ---------------------------------------------------------------------------
mkdir -p "$PREFIX"
INSTALL_PATH="$PREFIX/enscrive"
cp "$BINARY_TMP" "$INSTALL_PATH"
chmod 0755 "$INSTALL_PATH"

echo ""
echo "Installed: $INSTALL_PATH"
echo ""

# Check whether PREFIX is on PATH and advise if not.
case ":$PATH:" in
    *":$PREFIX:"*)
        echo "enscrive is ready.  Run: enscrive --version"
        ;;
    *)
        echo "NOTE: $PREFIX is not on your PATH."
        echo "Add it to your shell profile, then run 'enscrive --version':"
        echo ""
        echo "  For bash:   echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.bashrc && source ~/.bashrc"
        echo "  For zsh:    echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.zshrc && source ~/.zshrc"
        echo ""
        ;;
esac

echo "Next steps:"
echo "  enscrive init --mode self-managed # fetch service stack + run locally (supported today)"
echo "  enscrive init --mode managed      # api.enscrive.io (pre-launch — not yet accepting connections)"
echo ""
# Docs home for the public CLI (PUBLIC-CLI-DOCS proposal §4, venue B).
echo "Docs: https://enscrive.io/docs"
