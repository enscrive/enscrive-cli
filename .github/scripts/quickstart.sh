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
# Only the program: dev's own list does not name Studio.
sh "$here/installer/install.sh" --cli-only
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

# OPS-26: nothing of the stack listens beyond this machine, and a stack from before that says so
# on start, with a command that closes it.
echo "::group::After the page: the ports are open on this machine only"
compose="$HOME/.config/enscrive/profiles/local/docker-compose.yml"
infra=':(55432|8180|6333|6334|3100)$'
open_ports() { ss -Hltn | awk '{print $4}' | grep -E "$infra" | grep -v '^127\.0\.0\.1:' || true; }
test "$(ss -Hltn | awk '{print $4}' | grep -cE "^127\.0\.0\.1$infra")" = 5 \
  || { echo "FAIL: not all five ports listen on 127.0.0.1"; ss -ltn; exit 1; }
test -z "$(open_ports)" || { echo "FAIL: open to the network: $(open_ports)"; exit 1; }
enscrive stop >/dev/null
sed -i 's/"127\.0\.0\.1:/"/' "$compose"
enscrive start >/dev/null 2>/tmp/notice.txt
test -n "$(open_ports)" || { echo "FAIL: the planted old stack is not open, so this proves nothing"; exit 1; }
closing="$(sed -n 's/^To close them, run: //p' /tmp/notice.txt)"
test -n "$closing" || { echo "FAIL: start did not say that the stack is open"; cat /tmp/notice.txt; exit 1; }
echo "running what start said: $closing"
bash -euo pipefail -c "$closing" >/dev/null 2>/tmp/after.txt
test -z "$(open_ports)" || { echo "FAIL: still open after that: $(open_ports)"; exit 1; }
if grep -q "To close them" /tmp/after.txt; then echo "FAIL: start still warns"; exit 1; fi
enscrive health
echo "::endgroup::"

echo "::notice title=quickstart::Steps 1 to 5 and 'corpus ensure' work. NOT run: ingest, recall, retire (they need a provider key)."
