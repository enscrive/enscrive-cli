#!/usr/bin/env bash
#
# The public quickstart (https://enscrive.io/docs/quickstart/), word for word, on a machine that
# has only what the page names: curl and a container runtime. Runs on every pull request.
#
#   quickstart.sh <the enscrive binary built from this pull request>
#
# Covered: steps 1 to 5, and `corpus ensure` of step 6, against the released, signed services.
# NOT covered: ingest, recall and retire (the rest of 6, 7 and 8). They call the embedding
# provider, and the released services accept no stand-in for it. The paid campaign in ci.yml
# (clean-room-onboard) covers them, when the Founder starts it.
set -euo pipefail

built="$1"
here="$(cd "$(dirname "$0")/../.." && pwd)"
# Not a key. The page needs one; nothing below may reach the provider with success.
OPENAI_API_KEY="invented-not-a-key"

for tool in enscrive esm cosign; do
  if command -v "$tool" >/dev/null; then
    echo "FAIL: $tool is already here, so this machine is not empty"; exit 1
  fi
done

echo "::group::1. Install the CLI"
sh "$here/installer/install.sh"
# From here on the pull request's own binary, not the last release.
install -m 0755 "$built" "$HOME/.local/bin/enscrive"
export PATH="$HOME/.local/bin:$PATH"
enscrive --version
echo "::endgroup::"

echo "::group::2. Set up a self-managed profile"
enscrive init --mode self-managed --set-default \
  --openai-api-key "$OPENAI_API_KEY" | tee /tmp/init.txt
runtime="$HOME/.local/share/enscrive/runtime/local"
for f in "$runtime/.esm-master-key" "$runtime"/secrets/*/.esm/secrets.esm; do
  test "$(stat -c %a "$f")" = 600 || { echo "FAIL: $f is not private"; exit 1; }
done
if grep -qF -f "$runtime/.esm-master-key" /tmp/init.txt; then
  echo "FAIL: init printed the key file"; exit 1
fi
echo "::endgroup::"

echo "::group::3. Start the stack"
enscrive start
echo "::endgroup::"

echo "::group::4. Check it came up"
enscrive health
echo "::endgroup::"

echo "::group::5. Give this project a memory"
mkdir -p ~/projects/my-project
cd ~/projects/my-project
enscrive project init --name my-project
test -f .enscrive/config.toml
test -f .enscrive/AGENT.md
echo "::endgroup::"

echo "::group::6. Remember (the corpus only)"
enscrive corpus ensure \
  --name "my-project-memory" \
  --embedding-model text-embedding-3-large \
  --description "Durable memory for my-project" | tee /tmp/ensure.txt
grep -qE '"created": *true' /tmp/ensure.txt \
  || { echo "FAIL: the page promises \"created\": true on the first run"; exit 1; }
echo "::endgroup::"

echo "::notice title=quickstart::Steps 1 to 5 and 'corpus ensure' work. NOT run: ingest, recall, retire (they need a provider key)."
