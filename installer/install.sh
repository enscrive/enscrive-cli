#!/bin/sh
# ENS-81 CLI-REL-010: enscrive CLI installer
#
# Canonical per-channel install commands:
#   prod (public):  curl -fsSL https://install.enscrive.io/install.sh | sh
#              or:  wget -qO- https://install.enscrive.io/install.sh | sh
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
#   --no-modify-path      Leave the shell profile alone
#   --cli-only            Only the program `enscrive`, for servers and CI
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
TARGET_OVERRIDE=""
INSECURE=0
LOCAL=0
CLI_ONLY=0
MODIFY_PATH=1
OLDER=0
# What one installation is made of. All of it is checked and put in place, or nothing.
EVERYTHING="enscrive enscrive-canvas enscrive-studio enscrive-sessiond enscrive-code enscrive-docs"

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------
for arg in "$@"; do
    case "$arg" in
        --target=*)   TARGET_OVERRIDE="${arg#--target=}" ;;
        --prefix=*)   PREFIX="${arg#--prefix=}" ;;
        --manifest-url=*) MANIFEST_URL="${arg#--manifest-url=}" ;;
        --suite)      ;; # what older programs told people to type; it is the normal case now
        --cli-only)   CLI_ONLY=1 ;;
        --no-modify-path) MODIFY_PATH=0 ;;
        --older)      OLDER=1 ;;
        --local)      LOCAL=1 ;;
        --insecure)   INSECURE=1 ;;
        --help|-h)
            cat <<'USAGE'
Usage: install.sh [OPTIONS]

Options:
  --target=<triple>     Override platform detection
  --prefix=<dir>        Where the programs can be started (default: ~/.local/bin)
  --manifest-url=<url>  Override manifest URL (for testing/CI)
  --no-modify-path      Do not add the install directory to your PATH
  --cli-only            Install only the command line program, for servers and CI
  --older               Install what is offered also where a program here is newer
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

# Stop with the one line that repairs it, before anything is fetched.
need_programs() {
    _missing=""
    _needs="git tar gzip"
    if [ "$CLI_ONLY" -eq 1 ]; then
        # One plain file; but a cosign that has to come too is packed.
        _needs="tar gzip"
        if [ "$INSECURE$LOCAL" != 00 ] || command -v cosign >/dev/null 2>&1; then _needs=""; fi
    fi
    for _p in $_needs; do
        command -v "$_p" >/dev/null 2>&1 || _missing="${_missing:+$_missing }$_p"
    done
    if ! command -v curl >/dev/null 2>&1 && ! command -v wget >/dev/null 2>&1; then
        _missing="${_missing:+$_missing }curl"
    fi
    [ -n "$_missing" ] || return 0
    if command -v apt-get >/dev/null 2>&1; then _how="sudo apt install $_missing"
    elif command -v dnf >/dev/null 2>&1; then _how="sudo dnf install $_missing"
    elif command -v pacman >/dev/null 2>&1; then _how="sudo pacman -S $_missing"
    elif command -v zypper >/dev/null 2>&1; then _how="sudo zypper install $_missing"
    else _how=""
    fi
    # "git", "git and curl", "git, tar and curl"
    _what="$(echo "$_missing" | sed 's/ /, /g; s/, \([^,]*\)$/ and \1/')"
    echo "Enscrive needs $_what, which this computer does not have. Nothing was installed." >&2
    if [ -n "$_how" ]; then
        echo "Type this line, then start the installer again:" >&2
        echo "" >&2
        echo "  $_how" >&2
    fi
    exit 1
}

# The names a person knows.
name_of() {
    case "$1" in
        enscrive-canvas|enscrive-studio|enscrive-sessiond) printf 'Enscrive Studio' ;;
        enscrive-code) printf 'Enscrive Code' ;;
        enscrive-docs) printf 'Enscrive Docs' ;;
        enscrive)      printf 'The enscrive command' ;;
        *)             printf '%s' "$1" ;;
    esac
}
system_of() {
    case "$1" in
        x86_64-unknown-linux-gnu)  printf 'Linux on Intel or AMD' ;;
        x86_64-unknown-linux-musl) printf 'Alpine Linux on Intel or AMD' ;;
        aarch64-*-linux-*)         printf 'Linux on ARM' ;;
        aarch64-apple-darwin)      printf 'macOS on Apple silicon' ;;
        x86_64-apple-darwin)       printf 'macOS on Intel' ;;
        *)                         printf '%s' "$1" ;;
    esac
}

# What a person can do. The details are in the log.
WRITE_TO="inquire@enscrive.io"
AGAIN="Run the same line again. If it says this again, please do not install it another way: write to $WRITE_TO and send the details."
LATER="This is our mistake, not yours. Run the same line again later."

# fail WHAT_HAPPENED WHAT_TO_DO: for the time in which all output goes to the log, which is kept only for this.
SAID=0
fail() {
    SAID=1
    _kept="$(mktemp "${TMPDIR:-/tmp}/enscrive-install-XXXXXX" 2>/dev/null)" && cp "$LOG" "$_kept" || _kept=""
    {
        echo ""
        echo "$1 Nothing was installed."
        echo "$2"
        [ -z "$_kept" ] || echo "Details: $_kept"
    } >&3
    exit 1
}
# On every way out. A stop that nobody has explained is one of ours, except when the person stopped it.
leave() {
    _status=$?
    trap - EXIT
    [ "$STAGING" -eq 0 ] || [ "$SAID" -eq 1 ] || [ "$_status" -eq 0 ] || [ "$_status" -eq 130 ] || (fail "The installation stopped." "$LATER") || true
    rm -rf "$TMPDIR_WORK"
    [ -z "$_new" ] || rm -rf "$_new"
    exit "$_status"
}

# fetch URL FILE: with curl, or with wget where there is no curl.
fetch() {
    if command -v curl >/dev/null 2>&1; then
        if [ "$LOCAL" -eq 1 ]; then
            # No redirects in --local mode: a localhost server cannot send an unsigned install elsewhere.
            curl -fsSL --max-redirs 0 --proto '=http,https' --retry 3 --retry-delay 2 "$1" -o "$2"
        else
            curl -fsSL --retry 3 --retry-delay 2 "$1" -o "$2"
        fi
    elif [ "$LOCAL" -eq 1 ]; then
        wget -q --max-redirect=0 -O "$2" "$1"
    else
        wget -q -O "$2" "$1"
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
    _field="$4"      # "url", "sha256" or "size_bytes"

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
    if not isinstance(val, (str, int)) or not val:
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
                    if (in_target && match($0, "\"" field "\"[[:space:]]*:[[:space:]]*[0-9]+")) {
                        number = substr($0, RSTART, RLENGTH)
                        sub(/.*:[[:space:]]*/, "", number)
                        print number
                        exit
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
# installed with enscrive, because `enscrive init` verifies with it too.
# Anywhere else, or if the download fails, the install stops as before.
# ---------------------------------------------------------------------------
COSIGN="cosign"
COSIGN_FETCHED=0
COSIGN_VERSION="v3.1.1"
# Its own release has the same program packed too (59 MB, not 141). The checksum is that of the program itself.
COSIGN_BYTES=58751428
COSIGN_SHA256="ae1ecd212663f3693ad9edf8b1a183900c9a52d3155ba6e354237f9a0f6463fc"

# The one an installation before this brought. It goes into each new version's folder too:
# its name in PREFIX leads through `current`, and would lead to nothing there.
# By the end of the path: the same folder may have been named another way (/home is a link on some systems).
cosign_is_ours() {
    case "$(readlink "$PREFIX/cosign" 2>/dev/null)" in */share/enscrive/studio-releases/current/cosign) ;; *) return 1 ;; esac
}
keep_our_cosign() {
    cosign_is_ours && [ -f "$PREFIX/cosign" ] || return 0
    cp "$PREFIX/cosign" "$TMPDIR_WORK/cosign.kept" || return 0
    [ "$(sha256_file "$TMPDIR_WORK/cosign.kept")" = "$COSIGN_SHA256" ] || return 0
    mv "$TMPDIR_WORK/cosign.kept" "$TMPDIR_WORK/cosign"
    chmod 0755 "$TMPDIR_WORK/cosign"
    COSIGN="$TMPDIR_WORK/cosign"
    COSIGN_FETCHED=1
}

cosign_is_missing() {
    [ "$COSIGN_FETCHED" -eq 0 ] || return 1
    # Ours is run only when it has the pinned checksum, so one that was not kept is fetched again.
    cosign_is_ours || ! command -v "$COSIGN" >/dev/null 2>&1
}
fetch_cosign_if_missing() {
    cosign_is_missing || return 0
    [ "$(uname -s)/$(uname -m)" = "Linux/x86_64" ] || return 1
    echo "cosign is not installed; fetching cosign $COSIGN_VERSION to verify signatures ..."
    fetch "https://github.com/sigstore/cosign/releases/download/$COSIGN_VERSION/cosign_${COSIGN_VERSION#v}_x86_64.apk" \
        "$TMPDIR_WORK/cosign.packed" || return 1
    # One file by its name, into ours: whatever else the package holds is written nowhere.
    tar -xzOf "$TMPDIR_WORK/cosign.packed" usr/bin/cosign-linux-amd64 > "$TMPDIR_WORK/cosign" || true
    rm -f "$TMPDIR_WORK/cosign.packed"
    if [ "$(sha256_file "$TMPDIR_WORK/cosign")" != "$COSIGN_SHA256" ]; then
        echo "error: the downloaded cosign $COSIGN_VERSION does not match its pinned SHA256; it was not run." >&2
        fail "cosign, which checks the signatures, did not arrive complete, or not as it was published, and was not run." "$AGAIN"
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
        fail "The list of programs is not complete." "$LATER"
    fi

    if [ -z "$_expected_sha" ]; then
        echo "error: could not find sha256 for '$_bin' (target '$TARGET') in manifest" >&2
        fail "The list of programs is not complete." "$LATER"
    fi

    if [ "$LOCAL" -eq 1 ]; then
        if ! is_localhost_url "$_bin_url"; then
            echo "error: --local refuses to download an unsigned binary from a non-localhost URL." >&2
            echo "  binary:              $_bin" >&2
            echo "  rejected binary URL: $_bin_url" >&2
            echo "  allowed hosts: localhost, 127.0.0.1, [::1] (http:// or https:// only)" >&2
            fail "--local refuses a non-localhost URL for $_bin: $_bin_url" "The list must name files on this computer."
        fi
    fi

    echo "Downloading $_bin ($TARGET) ..."
    if ! fetch "$_bin_url" "$_bin_tmp"; then
        fail "$(name_of "$_bin") could not be downloaded." "Check your connection to the internet, then run the same line again."
    fi

    # SHA256 verification (mandatory — enforced in ALL modes including --local)
    echo "Verifying SHA256 ($_bin) ..."
    _actual_sha="$(sha256_file "$_bin_tmp")"
    if [ "$_actual_sha" != "$_expected_sha" ]; then
        echo "error: SHA256 mismatch for $_bin" >&2
        echo "  expected: $_expected_sha" >&2
        echo "  actual:   $_actual_sha" >&2
        fail "$(name_of "$_bin") did not arrive complete, or not as we published it." "$AGAIN"
    fi
    echo "SHA256 OK."

    # cosign bundle verification (MANDATORY, ENS-82 — fail-closed, ENS-1014)
    _bundle_url="${_bin_url}.bundle"
    _bin_identity="$(cosign_identity_for_binary "$_bin")"

    if [ "$INSECURE" -eq 1 ]; then
        echo "--insecure: the signature of $_bin was not checked."
    elif [ "$LOCAL" -eq 1 ]; then
        echo "NOTE: --local mode active for localhost manifest ($MANIFEST_URL); skipping cosign verification for $_bin (SHA256 verified)." >&2
    else
        if ! fetch_cosign_if_missing; then
            echo "error: cosign is required to verify this binary's signature and could not be fetched." >&2
            fail "The signatures cannot be checked, because cosign is not on this computer and could not be downloaded." \
                "Check your connection and run the same line again, or install cosign first: https://docs.sigstore.dev/cosign/system_config/installation/"
        fi

        echo "Fetching cosign bundle ($_bin) ..."
        if ! fetch "$_bundle_url" "$_bundle_tmp"; then
            # Every release has one. Without it nothing is installed.
            echo "error: failed to download cosign bundle: $_bundle_url" >&2
            fail "The signature of $(name_of "$_bin") could not be downloaded." "Check your connection to the internet, then run the same line again."
        fi

        echo "Verifying cosign bundle ($_bin) ..."
        if ! "$COSIGN" verify-blob \
            --bundle "$_bundle_tmp" \
            --certificate-identity-regexp "$_bin_identity" \
            --certificate-oidc-issuer "$COSIGN_OIDC_ISSUER" \
            "$_bin_tmp"; then
            echo "error: cosign bundle verification FAILED for $_bin." >&2
            fail "$(name_of "$_bin") does not have Enscrive's signature. It may have been changed on its way to you." "$AGAIN"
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
                fail "$(name_of "$_bin") cannot be unpacked." "$LATER"
            }
            printf '%s\n' "$_tar_entries" | while IFS= read -r _entry; do
                case "$_entry" in
                    /*|..|../*|*/..|*/../*)
                        echo "error: unsafe path in archive for $_bin: $_entry" >&2
                        exit 1
                        ;;
                esac
            done || fail "$(name_of "$_bin") cannot be unpacked safely." "$LATER"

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
                fail "$(name_of "$_bin") cannot be unpacked." "$LATER"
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
need_programs
case "$PREFIX" in /*) ;; *) PREFIX="$PWD/$PREFIX" ;; esac
RELEASES="$(dirname "$PREFIX")/share/enscrive/studio-releases"

# ---------------------------------------------------------------------------
# Resolve target triple
# ---------------------------------------------------------------------------
if [ -n "$TARGET_OVERRIDE" ]; then
    TARGET="$TARGET_OVERRIDE"
else
    TARGET="$(detect_target)"
fi
[ "$CLI_ONLY" -eq 0 ] || EVERYTHING="enscrive"
if [ "$CLI_ONLY" -eq 1 ]; then _what="the enscrive command"; else _what="Enscrive"; fi
echo "Installing $_what for $(system_of "$TARGET")."

# ---------------------------------------------------------------------------
# Temporary workspace
# ---------------------------------------------------------------------------
TMPDIR_WORK="$(mktemp -d)"
_new=""
STAGING=0
trap leave EXIT
trap 'exit 130' HUP INT TERM

MANIFEST_PATH="$TMPDIR_WORK/latest.json"
LOG="$TMPDIR_WORK/log"
exec 3>&2

# ---------------------------------------------------------------------------
# Fetch manifest
# ---------------------------------------------------------------------------
echo "$TARGET, list $MANIFEST_URL" > "$LOG"
fetch "$MANIFEST_URL" "$MANIFEST_PATH" || {
    echo "error: the list of programs could not be downloaded. Nothing was installed." >&2
    exit 1
}

# ---------------------------------------------------------------------------
# Everything or nothing: each part must be in the list, and each is downloaded
# and verified, BEFORE anything is changed on this computer.
# ---------------------------------------------------------------------------
for _part in $EVERYTHING; do
    if ! manifest_has_binary_target "$MANIFEST_PATH" "$_part" "$TARGET"; then
        echo "$(name_of "$_part") is not available for this computer yet ($(system_of "$TARGET")). Nothing was installed." >&2
        exit 1
    fi
done

# Is all of it here already, whole and with its signature checked? By its parts: the list gets a new version also for
# programs that are not installed here.
is_whole() { [ -x "$PREFIX/$1" ] && grep -qxF "$(sha256_file "$PREFIX/$1") $1" "$RELEASES/current/checked"; }
is_here() {
    [ -f "$RELEASES/current/checked" ] && [ -f "$RELEASES/current/list.json" ] || return 1
    for _part in $EVERYTHING; do
        _old="$(extract_binary_field "$RELEASES/current/list.json" "$_part" "$TARGET" "sha256" 2>/dev/null)" || return 1
        [ "$_old" = "$(extract_binary_field "$MANIFEST_PATH" "$_part" "$TARGET" "sha256" 2>/dev/null)" ] || return 1
        is_whole "$_part" || return 1
    done
    # The cosign that was brought belongs to it.
    ! grep -q ' cosign$' "$RELEASES/current/checked" || is_whole cosign
}
version_in() { sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$1" | head -n 1; }
# A Studio that is open goes on in the version in which it was started. Only the programs of this installation are
# looked at, by their file; nothing else of them is read or shown.
say_when_studio_is_old() {
    _ours="$(cd "$RELEASES" && pwd -P)" && _names="$(cd "$PREFIX" && pwd -P)" || return 0
    for _proc in /proc/[0-9]*; do
        _exe="$(readlink "$_proc/exe" 2>/dev/null)" || continue
        case "${_exe% (deleted)}" in
            "$_ours"/*/enscrive-studio|"$_names"/enscrive-studio) ;;
            *) continue ;;
        esac
        _runs="$(sha256_file "$_proc/exe" 2>/dev/null)"
        if [ -n "$_runs" ] && [ "$_runs" != "$(sha256_file "$RELEASES/current/enscrive-studio")" ]; then
            echo ""
            echo "Studio is still open in the old version. Save what you are writing, close Studio, and open it again to use $(version_in "$RELEASES/current/list.json")."
            return 0
        fi
    done
}
if [ "$CLI_ONLY" -eq 0 ] && is_here; then
    echo "You have the newest version, $(version_in "$RELEASES/current/list.json"). Nothing was changed."
    say_when_studio_is_old
    exit 0
fi

# A list can be older than what is here: it was set back, or somebody got a version that is not in it yet. Then it would
# take the newer program away, and an older Studio cannot open what a newer one has saved. Each address names its day.
day_of() {
    extract_binary_field "$1" "$2" "$TARGET" "url" 2>/dev/null | sed -n 's#.*/\(v[0-9]\{8\}-[0-9]\{4\}\)[^/]*/.*#\1#p'
}
if [ "$CLI_ONLY$OLDER" = 00 ] && [ -f "$RELEASES/current/list.json" ]; then
    # Studio first: of all that is older, it is the one that must be named.
    for _part in enscrive-canvas enscrive-studio enscrive-sessiond $EVERYTHING; do
        _here="$(day_of "$RELEASES/current/list.json" "$_part")" && _offered="$(day_of "$MANIFEST_PATH" "$_part")" || continue
        [ -n "$_here" ] && [ -n "$_offered" ] || continue
        if [ "$(echo "$_here" | tr -d v-)" -gt "$(echo "$_offered" | tr -d v-)" ]; then
            echo "$(name_of "$_part") on this computer is newer ($_here) than the one offered here ($_offered). Nothing was changed."
            echo "To install the older one all the same, end the line with: | sh -s -- --older"
            [ "$(name_of "$_part")" != "Enscrive Studio" ] || echo "An older Studio may not open what the newer one has saved."
            exit 0
        fi
    done
fi

if [ "$INSECURE" -eq 1 ]; then
    echo "WARNING: --insecure: no signature is checked. Whoever can change the download can run programs on this computer." >&2
    _checked="signature NOT checked"
elif [ "$LOCAL" -eq 1 ]; then
    echo "NOTE: --local mode active: files of this computer, no signature is checked." >&2
    _checked="checksum checked, signature not"
else
    _checked="signature checked"
fi

keep_our_cosign
_bytes=0
[ "$INSECURE$LOCAL" != 00 ] || ! cosign_is_missing || _bytes="$COSIGN_BYTES"
for _part in $EVERYTHING; do
    _size="$(extract_binary_field "$MANIFEST_PATH" "$_part" "$TARGET" "size_bytes" 2>/dev/null)" || _size=""
    case "$_size" in ""|*[!0-9]*) _bytes=""; break ;; esac
    _bytes=$((_bytes + _size))
done
[ -z "$_bytes" ] || echo "About $(((_bytes + 999999) / 1000000)) MB to download."

STAGING=1
_name=""
for _part in $EVERYTHING; do
    # Three programs are one thing to a person: said when the last of them is there.
    [ -z "$_name" ] || [ "$_name" = "$(name_of "$_part")" ] || echo "$_name: downloaded, $_checked"
    _name="$(name_of "$_part")"
    stage_and_verify_binary "$_part" >> "$LOG" 2>&1
done
echo "$_name: downloaded, $_checked"
STAGING=0
[ "$COSIGN_FETCHED" -eq 0 ] || EVERYTHING="$EVERYTHING cosign"

# ---------------------------------------------------------------------------
# Put them in place. One version is one folder; `current` names the one in use,
# and the names in PREFIX lead through it, so that all parts change at once and
# the version before stays whole (`previous`). The place beside ~/.local/bin is
# the one from which Studio's terminal service takes over running terminals.
# ---------------------------------------------------------------------------
cannot() { echo "error: $1 Nothing was changed." >&2; exit 1; }
mkdir -p "$PREFIX" 2>/dev/null && [ -w "$PREFIX" ] || cannot "$PREFIX cannot be written."
for _part in $EVERYTHING; do
    [ ! -d "$PREFIX/$_part" ] || cannot "$PREFIX/$_part is a folder."
    chmod 0755 "$TMPDIR_WORK/$_part"
done
if [ "$CLI_ONLY" -eq 1 ]; then
    echo ""
    for _part in $EVERYTHING; do
        cp "$TMPDIR_WORK/$_part" "$PREFIX/.$_part.new" || { rm -f "$PREFIX/.$_part.new"; cannot "$_part could not be copied."; }
    done
    for _part in $EVERYTHING; do
        mv -f "$PREFIX/.$_part.new" "$PREFIX/$_part"
        echo "Installed: $PREFIX/$_part"
    done
else
    VERSION="$(version_in "$MANIFEST_PATH")"
    case "$VERSION" in ""|.*|*[!A-Za-z0-9._-]*) cannot "The list has no usable version." ;; esac
    mkdir -p "$RELEASES" 2>/dev/null && [ -w "$RELEASES" ] || cannot "$RELEASES cannot be written."
    _new="$RELEASES/.new-$$"
    mkdir "$_new" || cannot "$_new could not be made."
    for _part in $EVERYTHING; do
        cp "$TMPDIR_WORK/$_part" "$_new/$_part" || cannot "$_part could not be copied."
    done
    cp "$MANIFEST_PATH" "$_new/list.json" || cannot "The list could not be copied."
    if [ "$INSECURE$LOCAL" = 00 ]; then
        for _part in $EVERYTHING; do echo "$(sha256_file "$_new/$_part") $_part"; done > "$_new/checked" || cannot "The checksums could not be written."
    fi
    # The same version once more: programs that run keep their files, the folder is a new one.
    _dir="$RELEASES/$VERSION"
    [ ! -e "$_dir" ] || _dir="$_dir-$(date -u +%Y%m%dT%H%M%SZ)"
    mv "$_new" "$_dir" || cannot "$_dir could not be made."
    _new=""
    if [ -e "$RELEASES/current" ]; then
        ln -sfn "$(readlink "$RELEASES/current")" "$RELEASES/previous"
    fi
    ln -sfn "$_dir" "$RELEASES/current"
    for _part in $EVERYTHING; do
        rm -f "$PREFIX/.$_part.new"
        ln -s "$RELEASES/current/$_part" "$PREFIX/.$_part.new" && mv -f "$PREFIX/.$_part.new" "$PREFIX/$_part"
    done
fi
echo ""

# For people who never open a shell profile: write the line for them, once, and
# say so. Fails for a shell this does not know.
add_prefix_to_path() {
    case "${SHELL:-}" in
        */bash) _rc="$HOME/.bashrc" ;;
        */zsh)  _rc="${ZDOTDIR:-$HOME}/.zshrc" ;;
        *) return 1 ;;
    esac
    # Only a path that needs no quoting inside double quotes.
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

if [ "$CLI_ONLY" -eq 0 ]; then
    # The good news first. The program says itself whether Studio is among the programs of the desktop now.
    "$PREFIX/enscrive-canvas" menu add || true
    echo "Open Enscrive Studio from your programs, or type in a new terminal: enscrive studio"
    echo ""
fi

case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *)
        if [ "$CLI_ONLY" -eq 1 ] || [ "$MODIFY_PATH" -eq 0 ] || ! add_prefix_to_path; then
            echo "NOTE: $PREFIX is not on your PATH."
            echo "Add it to your shell profile, then run 'enscrive --version':"
            echo ""
            echo "  For bash:   echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.bashrc && source ~/.bashrc"
            echo "  For zsh:    echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.zshrc && source ~/.zshrc"
            echo ""
        fi
        ;;
esac

if [ "$CLI_ONLY" -eq 1 ]; then
    echo "Next steps:"
    echo "  enscrive init --mode self-managed # fetch service stack + run locally (supported today)"
    echo "  enscrive init --mode managed      # api.enscrive.io (pre-launch — not yet accepting connections)"
    echo ""
fi
# Docs home for the public CLI (PUBLIC-CLI-DOCS proposal §4, venue B).
echo "Docs: https://enscrive.io/docs"
if [ "$CLI_ONLY" -eq 0 ]; then
    printf '\n  version %s, in %s\n' "$VERSION" "$_dir"
    say_when_studio_is_old
fi
