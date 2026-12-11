#!/bin/sh
# ENS-81: smoke test for installer/install.sh
#
# Sets up a fake file:// manifest pointing at a local fixture binary,
# runs install.sh with --manifest-url and --prefix overrides,
# then asserts the binary lands at the expected path with mode 0755
# and a matching SHA256.
#
# Returns 0 on success, non-zero on failure.
# Cleans up after itself unconditionally.

set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
INSTALL_SH="$SCRIPT_DIR/install.sh"

# ---------------------------------------------------------------------------
# Resolve fixture binary
# Use the enscrive release build from the parent enscrive-cli tree if it
# exists; otherwise fall back to any small executable we can find.
# ---------------------------------------------------------------------------
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
FIXTURE_BIN=""

for candidate in \
    "$REPO_ROOT/target/release/enscrive" \
    "$REPO_ROOT/target/debug/enscrive" \
    "$(command -v sh 2>/dev/null)"; do
    if [ -f "$candidate" ] && [ -x "$candidate" ]; then
        FIXTURE_BIN="$candidate"
        break
    fi
done

if [ -z "$FIXTURE_BIN" ]; then
    echo "SKIP: no fixture binary found (build enscrive first)" >&2
    exit 0
fi

echo "Using fixture binary: $FIXTURE_BIN"

# ---------------------------------------------------------------------------
# Compute SHA256 of fixture
# ---------------------------------------------------------------------------
if command -v sha256sum >/dev/null 2>&1; then
    FIXTURE_SHA="$(sha256sum "$FIXTURE_BIN" | cut -d' ' -f1)"
elif command -v shasum >/dev/null 2>&1; then
    FIXTURE_SHA="$(shasum -a 256 "$FIXTURE_BIN" | cut -d' ' -f1)"
else
    echo "SKIP: no sha256sum/shasum found" >&2
    exit 0
fi

echo "Fixture SHA256: $FIXTURE_SHA"

# ---------------------------------------------------------------------------
# Build a minimal ENS-91 manifest pointing at the fixture via file://
# ---------------------------------------------------------------------------
SMOKE_DIR="$(mktemp -d)"
FIXTURE_SIZE="$(wc -c < "$FIXTURE_BIN" | tr -d ' ')"

# Detect the target triple that install.sh will auto-detect on this machine
# by calling the same logic inline.
_os="$(uname -s)"
_arch="$(uname -m)"
case "$_os" in
    Linux)
        case "$_arch" in
            x86_64|amd64)
                if ls /lib/ld-musl-* >/dev/null 2>&1; then
                    LOCAL_TARGET="x86_64-unknown-linux-musl"
                else
                    LOCAL_TARGET="x86_64-unknown-linux-gnu"
                fi
                ;;
            aarch64|arm64) LOCAL_TARGET="aarch64-unknown-linux-gnu" ;;
            *) LOCAL_TARGET="x86_64-unknown-linux-gnu" ;;
        esac
        ;;
    Darwin)
        case "$_arch" in
            arm64|aarch64) LOCAL_TARGET="aarch64-apple-darwin" ;;
            *)             LOCAL_TARGET="x86_64-apple-darwin" ;;
        esac
        ;;
    *) LOCAL_TARGET="x86_64-unknown-linux-gnu" ;;
esac

echo "Local target triple: $LOCAL_TARGET"

FIXTURE_FILE_URL="file://$FIXTURE_BIN"

cat > "$SMOKE_DIR/latest.json" <<JSON
{
  "schema_version": 1,
  "version": "0.0.0-smoke",
  "released_at": "2026-04-24T00:00:00Z",
  "channel": "dev",
  "binaries": {
    "enscrive": {
      "source_version": "0.0.0-smoke",
      "platforms": {
        "$LOCAL_TARGET": {
          "url": "$FIXTURE_FILE_URL",
          "sha256": "$FIXTURE_SHA",
          "size_bytes": $FIXTURE_SIZE
        }
      }
    }
  },
  "compatibility": {
    "min_cli_version": "0.0.0-smoke"
  },
  "signature": null
}
JSON

MANIFEST_FILE_URL="file://$SMOKE_DIR/latest.json"
INSTALL_PREFIX="$SMOKE_DIR/install-$$"

trap 'rm -rf "$SMOKE_DIR"' EXIT HUP INT TERM

echo ""
echo "Running install.sh ..."
echo "  --manifest-url=$MANIFEST_FILE_URL"
echo "  --prefix=$INSTALL_PREFIX"
echo "  --insecure"
echo ""

sh "$INSTALL_SH" \
    --manifest-url="$MANIFEST_FILE_URL" \
    --prefix="$INSTALL_PREFIX" \
    --insecure

# ---------------------------------------------------------------------------
# Assertions
# ---------------------------------------------------------------------------
INSTALLED_BIN="$INSTALL_PREFIX/enscrive"

if [ ! -f "$INSTALLED_BIN" ]; then
    echo "FAIL: binary not found at $INSTALLED_BIN" >&2
    exit 1
fi

# Mode check (octal 755)
FILE_MODE="$(stat -c '%a' "$INSTALLED_BIN" 2>/dev/null || stat -f '%OLp' "$INSTALLED_BIN" 2>/dev/null)"
if [ "$FILE_MODE" != "755" ]; then
    echo "FAIL: expected mode 755, got $FILE_MODE" >&2
    exit 1
fi

# SHA256 check
if command -v sha256sum >/dev/null 2>&1; then
    INSTALLED_SHA="$(sha256sum "$INSTALLED_BIN" | cut -d' ' -f1)"
elif command -v shasum >/dev/null 2>&1; then
    INSTALLED_SHA="$(shasum -a 256 "$INSTALLED_BIN" | cut -d' ' -f1)"
fi

if [ "$INSTALLED_SHA" != "$FIXTURE_SHA" ]; then
    echo "FAIL: SHA256 mismatch on installed binary" >&2
    echo "  expected: $FIXTURE_SHA" >&2
    echo "  actual:   $INSTALLED_SHA" >&2
    exit 1
fi

echo ""
echo "PASS: binary installed at $INSTALLED_BIN with mode 755 and correct SHA256."

# ---------------------------------------------------------------------------
# Workstation suite smoke test (--suite)
# Verifies that --suite installs `enscrive` PLUS available companion binaries
# listed in the manifest while skipping unavailable companions cleanly, and
# that default mode (without --suite) installs ONLY `enscrive`.
# ---------------------------------------------------------------------------
COMP_CODE="$SMOKE_DIR/enscrive-code-fixture"
COMP_CANVAS="$SMOKE_DIR/enscrive-canvas-fixture"
printf '#!/bin/sh\necho enscrive-code-fixture\n' > "$COMP_CODE"
printf '#!/bin/sh\necho enscrive-canvas-fixture\n' > "$COMP_CANVAS"
chmod 0755 "$COMP_CODE" "$COMP_CANVAS"

if command -v sha256sum >/dev/null 2>&1; then
    COMP_CODE_SHA="$(sha256sum "$COMP_CODE" | cut -d' ' -f1)"
    COMP_CANVAS_SHA="$(sha256sum "$COMP_CANVAS" | cut -d' ' -f1)"
else
    COMP_CODE_SHA="$(shasum -a 256 "$COMP_CODE" | cut -d' ' -f1)"
    COMP_CANVAS_SHA="$(shasum -a 256 "$COMP_CANVAS" | cut -d' ' -f1)"
fi
COMP_CODE_SIZE="$(wc -c < "$COMP_CODE" | tr -d ' ')"
COMP_CANVAS_SIZE="$(wc -c < "$COMP_CANVAS" | tr -d ' ')"

cat > "$SMOKE_DIR/suite.json" <<JSON
{
  "schema_version": 3,
  "version": "0.0.0-smoke",
  "released_at": "2026-12-11T00:00:00Z",
  "channel": "dev",
  "binaries": {
    "enscrive": {
      "source_version": "0.0.0-smoke",
      "platforms": {
        "$LOCAL_TARGET": {
          "url": "$FIXTURE_FILE_URL",
          "sha256": "$FIXTURE_SHA",
          "size_bytes": $FIXTURE_SIZE
        }
      }
    },
    "enscrive-code": {
      "source_version": "0.0.0-smoke",
      "platforms": {
        "$LOCAL_TARGET": {
          "url": "file://$COMP_CODE",
          "sha256": "$COMP_CODE_SHA",
          "size_bytes": $COMP_CODE_SIZE
        }
      }
    },
    "enscrive-canvas": {
      "source_version": "0.0.0-smoke",
      "platforms": {
        "$LOCAL_TARGET": {
          "url": "file://$COMP_CANVAS",
          "sha256": "$COMP_CANVAS_SHA",
          "size_bytes": $COMP_CANVAS_SIZE
        }
      }
    }
  },
  "compatibility": {
    "min_cli_version": "0.0.0-smoke"
  },
  "signature": null
}
JSON

SUITE_MANIFEST_URL="file://$SMOKE_DIR/suite.json"
DEFAULT_SUITE_PREFIX="$SMOKE_DIR/install-default-$$"
SUITE_PREFIX="$SMOKE_DIR/install-suite-$$"

# Default invocation against multi-binary manifest MUST still install ONLY enscrive.
sh "$INSTALL_SH" \
    --manifest-url="$SUITE_MANIFEST_URL" \
    --prefix="$DEFAULT_SUITE_PREFIX" \
    --insecure

if [ ! -f "$DEFAULT_SUITE_PREFIX/enscrive" ] \
    || [ -e "$DEFAULT_SUITE_PREFIX/enscrive-code" ] \
    || [ -e "$DEFAULT_SUITE_PREFIX/enscrive-canvas" ]; then
    echo "FAIL: default install without --suite must install ONLY enscrive" >&2
    exit 1
fi

# Opt-in --suite installs enscrive + available companions, skips absent ones cleanly.
sh "$INSTALL_SH" \
    --manifest-url="$SUITE_MANIFEST_URL" \
    --prefix="$SUITE_PREFIX" \
    --suite \
    --insecure

for _pair in \
    "enscrive:$FIXTURE_SHA" \
    "enscrive-code:$COMP_CODE_SHA" \
    "enscrive-canvas:$COMP_CANVAS_SHA"; do
    _name="${_pair%%:*}"
    _want_sha="${_pair#*:}"
    _path="$SUITE_PREFIX/$_name"
    if [ ! -f "$_path" ]; then
        echo "FAIL: --suite did not install $_path" >&2
        exit 1
    fi
    _mode="$(stat -c '%a' "$_path" 2>/dev/null || stat -f '%OLp' "$_path" 2>/dev/null)"
    if [ "$_mode" != "755" ]; then
        echo "FAIL: expected mode 755 for $_path, got $_mode" >&2
        exit 1
    fi
    if command -v sha256sum >/dev/null 2>&1; then
        _got_sha="$(sha256sum "$_path" | cut -d' ' -f1)"
    else
        _got_sha="$(shasum -a 256 "$_path" | cut -d' ' -f1)"
    fi
    if [ "$_got_sha" != "$_want_sha" ]; then
        echo "FAIL: SHA256 mismatch for $_path" >&2
        exit 1
    fi
done

if [ -e "$SUITE_PREFIX/enscrive-studio" ] || [ -e "$SUITE_PREFIX/enscrive-docs" ]; then
    echo "FAIL: --suite created unexpected files for companions absent from manifest" >&2
    exit 1
fi

echo ""
echo "PASS: --suite installed enscrive + enscrive-code + enscrive-canvas with mode 755 and verified SHA256."
exit 0
