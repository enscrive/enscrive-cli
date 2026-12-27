# Enscrive CLI

Thin, honest command-line client for the Enscrive memory + search platform. Runs against a managed tenant at `api.enscrive.io`, or against a full Enscrive stack you host yourself on one machine.

One binary. Same commands either way.

> **Status — pre-launch beta.** Managed mode against `api.enscrive.io` is coming soon (the `/v1` plane is not yet serving production traffic). Self-hosted local mode is the supported path today. Binary releases will land at [github.com/enscrive/enscrive-cli/releases](https://github.com/enscrive/enscrive-cli/releases) once v0.1.0-beta.1 is cut.

---

## What you can do

- **Search + embed**: semantic search over your documents with hybrid ranking and adaptive resolution. Choose from OpenAI, Voyage, or Nebius (BGE) embedding models.
- **Structured ingestion**: chunk, segment, and index long-form content with SHA256 deduplication and change detection.
- **Voice authoring**: define and compare chunking strategies (Baseline / Story Beats / Tone Segments). Optimize voices with eval campaigns against your own datasets or HuggingFace corpora *(Professional plan)*.
- **Operational primitives**: corpora CRUD, staging/commit, background jobs, usage metering.
- **Data portability**: backup, restore, and full tenant export *(Professional plan)*.

---

## Install

### One-liner

```sh
curl -fsSL https://install.enscrive.io/install.sh | sh
```

or, without curl:

```sh
wget -qO- https://install.enscrive.io/install.sh | sh
```

Installs Enscrive Studio with its terminal service, Enscrive Code, Enscrive Docs and the
`enscrive` program. Every part is checked against its signature, and if one is missing or
wrong, nothing is changed. No sudo required. It needs `git`; if it is not there, the
installer names the line that installs it.

The programs lie in `~/.local/share/enscrive/studio-releases`, one folder for each version;
`~/.local/bin` leads to the one in use. The version before is kept.

**Channels:**
- Production (default): `https://install.enscrive.io/install.sh`
- Stage: `https://install.enscrive.io/stage/install.sh`
- Dev: `https://install.enscrive.io/dev/install.sh`

**Platforms published today: `x86_64-unknown-linux-gnu` only.** The installer detects
`aarch64` Linux, musl, and both macOS architectures, and will install them as soon as
they are released — but the release pipeline currently builds the one Linux target, so
on any other platform the one-liner will tell you no binary is available. Build from
source (below) works everywhere Rust does.

**Options:**

```sh
# Override install directory (default: ~/.local/bin)
curl -fsSL https://install.enscrive.io/install.sh | sh -s -- --prefix=/usr/local/bin

# Override platform detection. Only resolves for a target the manifest
# actually publishes — today that is x86_64-unknown-linux-gnu alone, so
# this flag is here for cross-machine prep once more targets ship.
curl -fsSL https://install.enscrive.io/install.sh | sh -s -- --target=x86_64-unknown-linux-gnu

# Install an unsigned local dev build from a strict localhost server (SHA-256 still verified)
curl -fsSL http://127.0.0.1:8080/install.sh | sh -s -- --local --manifest-url=http://127.0.0.1:8080/latest.json

# Only the command line program, for servers and CI
curl -fsSL https://install.enscrive.io/install.sh | sh -s -- --cli-only

# Skip cosign bundle verification (debug only — NOT recommended)
curl -fsSL https://install.enscrive.io/install.sh | sh -s -- --insecure
```

If `~/.local/bin` is not on your `PATH`, the installer adds it to `~/.bashrc` or `~/.zshrc`
and says so (`--no-modify-path` leaves the file alone).

### Build from source

```bash
# Prerequisites: Rust 1.85+ (rustup recommended)
git clone https://github.com/enscrive/enscrive-cli.git
cd enscrive-cli
cargo build --release
install -m 0755 target/release/enscrive ~/.local/bin/enscrive
enscrive --version
```

---

## Quickstart

### Managed (against `api.enscrive.io`)

```bash
enscrive init --mode managed \
  --api-key ens_live_XXXXXXXXXXXX \
  --endpoint https://api.enscrive.io \
  --set-default

enscrive health
enscrive corpus list
```

API keys will be available at [enscrive.io/pricing](https://enscrive.io/pricing) once the managed plane is live.

### Self-hosted local stack

You run the full stack on your machine: `enscrive-developer` + `enscrive-observe` + `enscrive-embed` + Postgres, Keycloak, Qdrant, and Loki, under Docker or Podman.

Everything listens on `127.0.0.1` only: no other machine can reach the stack. The passwords made by `init` are in `~/.config/enscrive/profiles/<profile>/infra.env`; with `--with-grafana`, Grafana's user is `admin` and its password is `GRAFANA_ADMIN_PASSWORD` there.

**Prerequisites.** A container runtime — **Docker or rootless Podman, both supported natively** — plus its compose implementation, and provider API key(s) for at least one embedding backend. The CLI probes `docker` first, then `podman`, and resolves the first compose implementation it finds (`docker compose` → `podman compose` → `podman-compose` → `docker-compose`). Podman needs no Docker shim and no `DOCKER_HOST` of your own: when Podman is selected the CLI wires the rootless socket itself. Both runtimes are exercised on every pull request by the clean-room onboard gate.

On Fedora (Podman is preinstalled on most Fedora/RHEL systems):

```bash
sudo dnf install -y podman podman-compose
systemctl --user enable --now podman.socket   # enscrive start offers to do this for you
```

On Debian/Ubuntu:

```bash
sudo apt-get install -y podman podman-compose
systemctl --user enable --now podman.socket
```

To use Docker instead, install Docker Engine + the Compose plugin — [docs.docker.com/engine/install](https://docs.docker.com/engine/install/) — and add yourself to the `docker` group (`sudo usermod -aG docker $USER`, then log out/in or run `newgrp docker`). Rootless Podman needs no group membership.

Then run the **60-second local quickstart**:

```bash
# 0. Initialize and start your local stack
enscrive init --mode self-managed \
  --openai-api-key sk-... \
  --set-default
enscrive start

# 1. Create a corpus and ingest locally
enscrive corpus ensure --name notes --embedding-model text-embedding-3-small
enscrive ingest documents --corpus-id notes --document-id hello \
  --content "Enscrive gives agents persistent semantic memory." --mode replace

# 2. Search locally
enscrive search --corpus notes --query "persistent semantic memory"

# 3. Ready for cloud? Switch to api.enscrive.io in 1 line (same commands, zero code changes)
enscrive init --mode managed --endpoint https://api.enscrive.io --api-key <YOUR_API_KEY> --set-default
```

Check stack health at any time with `enscrive status` or `enscrive health`.

`init` walks you through missing provider configuration interactively if you don't pass flags. You can mix providers:

| Flag | Enables |
|---|---|
| `--openai-api-key` | OpenAI embeddings + LLM-reasoned chunking |
| `--voyage-api-key` | Voyage AI embeddings |
| `--nebius-api-key` | Nebius Token Factory embeddings (BGE) |
| `--anthropic-api-key` | Anthropic LLM-reasoned chunking |

Bring-your-own-key for embeddings works on every plan.

---

## Updating a document

`ingest documents --mode replace` reconciles each supplied document ID, including
retiring stale trailing chunks when the new version is shorter. A document ID
alone specifies identity. `--mode` is required on `ingest documents` and on
`ingest prepared`: the server has no default and refuses a request without it.
`--mode append` adds chunks without requesting full replacement. `--mode upsert`
is an alias for `replace`.

Use the same explicit ID for successive versions:

```bash
enscrive ingest documents --corpus-id notes --document-id daily-note \
  --content 'Morning: discuss the launch. Afternoon: review the budget.' --mode replace
enscrive ingest documents --corpus-id notes --document-id daily-note \
  --content 'Morning: discuss the launch.' --mode replace
```

The second request replaces `daily-note` with the shorter content; it does not
replace other documents in `notes`. Without an explicit ID, single-document
text/file input derives an ID from content, so edited content gets a different
identity. For `--documents-json` or `--documents-file`, each document's `id` controls
its identity and the selected mode applies to every supplied document.

## Commands

Local stack and project setup:

```
enscrive init            Configure a managed or self-hosted profile
enscrive start           Start the local self-hosted stack
enscrive stop            Stop the local self-hosted stack
enscrive status          Resolved profile and local stack status
enscrive health          Check stack health through /v1/health
enscrive bootstrap       Re-run tenant/key bootstrap on a running stack
enscrive project init    Give this directory its own isolated memory
```

Working with memory:

```
enscrive search                  Search corpora through /v1/search
enscrive ingest                  Add documents to a corpus
enscrive corpus                  Manage corpora
enscrive corpus ensure           Idempotently get-or-create a corpus by name
enscrive segment                 Chunk a document
enscrive preview-chunking        Preview how content chunks, without ingesting it
enscrive preview-with-template   Preview template-driven segmentation      [Pro]
enscrive segmentation-templates  Manage segmentation templates
enscrive embeddings              Embedding primitives
enscrive analyze                 Inspect content
enscrive models                  List available models
enscrive records                 Bounded structural store (/v1/records)
```

Reasoning over your memory:

```
enscrive complete        Open-ended completion through /v1/complete
enscrive agents          Persistent, corpus-bound agents (/v1/agents)
```

Voices and evaluation:

```
enscrive voices          Author and compare voices
enscrive evals           Run eval campaigns                    [Pro]
enscrive datasets        Manage datasets                       [Pro]
enscrive eval-defs       Define and run eval suites            [Pro]
```

Operations and account:

```
enscrive jobs            Inspect background jobs
enscrive batch-sets      Inspect batch staging
enscrive logs            Stream and search logs
enscrive revisions       List point-in-time restore points
enscrive restore         Restore tenant data to a revision
enscrive backup          Operator backup surface (admin)       [Pro]
enscrive export          Data portability                      [Pro]
enscrive usage           Usage + metering
enscrive wallet          Wallet balance + debit history
enscrive ratecard        Published rate card (public, no auth required)
enscrive license         Activate/check a self-managed license
enscrive admin           Operator admin surface (requires Admin capability)
```

`enscrive <command> --help` shows the full flag set for any command. All commands support `--output json` for scripting.

---

## Configuration

Profiles live at `~/.config/enscrive/profiles.toml`. You can have multiple profiles (e.g., one per managed tenant, one for local dev) and switch between them with `enscrive init --profile-name NAME --set-default ...`.

Set once and forget:

```bash
# Global override on any invocation
enscrive --profile my-tenant corpus list

# Switch default
enscrive init --profile-name local --set-default --mode self-managed ...
```

Runtime state (Docker Compose volumes, container IDs, logs) for self-hosted profiles lives at `~/.local/share/enscrive/runtime/<profile>/`.

### The key file

`~/.config/enscrive/profiles.toml` is the **only** place the CLI stores API keys. Each profile holds its endpoint, its mode (`managed` or `local`), and its key in plaintext:

```toml
version = 1
default_profile = "local"

[profiles.local]
mode = "local"
endpoint = "http://127.0.0.1:3000"
api_key = "..."          # secret — never commit this file
```

Treat it like `~/.ssh/id_ed25519`:

```bash
chmod 600 ~/.config/enscrive/profiles.toml
```

Keys reach this file two ways — `enscrive init` (you paste one, or `enscrive start` bootstraps one for a local stack) and `enscrive project init` (which mints a per-project tenant key and stores it under a `project-<name>` profile). Nothing else writes keys, and no command ever prints one.

**Per-project markers hold no secrets.** `enscrive project init` writes a committable `.enscrive/config.toml` next to your code that references its key *by profile name*, never by value — so the marker is safe to commit while the key stays in the file above. See `.enscrive/AGENT.md`, dropped in the same directory, for how an agent uses it.

To rotate a key, re-run `enscrive init` for that profile (or `enscrive project init` in the project directory) — both overwrite the stored key in place.

---

## Search score calibration

`--score-threshold` filters results by similarity score. The single most common way to conclude "search is broken" is to set it by intuition:

```bash
# Looks reasonable. Returns nothing.
enscrive search --query "how are auth tokens minted" --corpus <CORPUS_ID> --score-threshold 0.9
```

Scores are cosine similarity over embedding vectors, and **genuinely relevant matches land nowhere near 1.0.** A threshold of `0.8`–`0.9` filters out results you would have considered correct.

Measured on a real corpus (51 documents of engineering notes), six differently-worded queries for the same defect matched at **0.57–0.70**, while unrelated content sat at **≤0.39**. The separation is clean and wide, but the whole useful band lives below 0.75. **`~0.50` is a reasonable starting threshold** — comfortably under the true matches, comfortably over the noise.

Treat that as a starting point, not a constant: the band shifts with the embedding model, your chunk sizes, and how queries are phrased. Calibrate against your own corpus:

```bash
# 1. Search with NO threshold and read the scores you actually get back.
enscrive search --query "how are auth tokens minted" --corpus <CORPUS_ID> --limit 10 --output json \
  | jq '.data.results[] | {score, document_id}'

# 2. Find where genuinely relevant results stop and noise starts.
# 3. Set the threshold just below that, then re-check as the corpus grows.
enscrive search --query "how are auth tokens minted" --corpus <CORPUS_ID> --score-threshold 0.50
```

Leaving `--score-threshold` unset returns the top `--limit` matches ranked by score, which is the right default for most retrieval — including agent memory, where a weak-but-relevant hit still beats no context at all. Reach for a threshold when you specifically need "return nothing rather than something marginal".

---

## Plans

Enscrive runs on three plans:

- **Free self-hosted** — run signed Enscrive binaries on your machine for free forever for personal non-commercial use and learning, plus a **30-day commercial evaluation right** on real internal work repositories and datasets (under [ESL-1.0](https://enscrive.io/license); see [License](#license)). You pay your own embedding-provider costs. Chunking, embedding, and neural search are the core loop you get. Commercial, production, or institutional use requires a paid Solo, Pro, or Enterprise subscription.
- **Professional** — adds first-class evals, voice-gated promotion across Dev/Staging/Prod, daily backups, structured data portability, and extended audit retention. Cloud-managed or self-hosted with a license.
- **Enterprise** — adds dedicated tenancy, SSO enforcement, BYOK encryption-at-rest, VPC peering, compliance attestations, and an uptime SLA.

Feature comparison and pricing: [enscrive.io/pricing](https://enscrive.io/pricing).

When you run a Pro-gated command on a free profile, the CLI tells you so clearly — no silent limitations.

---

## Capability tiers

**Free self-hosted** commands:
- `enscrive search`, `enscrive corpus list`, `enscrive ingest`

**Professional** commands add:
- `enscrive evals run`, `enscrive voices promote`, `enscrive backup`

**Enterprise** commands add:
- `enscrive admin rate-limits`

License activation and plan validation:
- `enscrive license activate` — activate a Pro or Enterprise license on self-hosted
- `enscrive license status` — check current plan and expiry
- `enscrive license deactivate` — deactivate the current license

Managed mode automatically derives the plan from your Enscrive account.

For a complete feature matrix: [enscrive.io/pricing](https://enscrive.io/pricing).

---

## Output contract

Every command supports a stable JSON output shape for automation:

```json
{
  "ok": true,
  "command": "search",
  "data": { "...": "..." },
  "exit_code": 0
}
```

On failure:

```json
{
  "ok": false,
  "command": "search",
  "error": "human-readable message",
  "failure_class": "FAIL_UNSUPPORTED",
  "exit_code": 2
}
```

Exit codes: `0` success, `1` bug, `2` unsupported, `3` config error, `4` plan required, `5` confirmation required.

`3` (`FAIL_CONFIG`) covers a bad argument *and* an endpoint the CLI could not
reach — connection refused or timed out. If your stack is down or `--endpoint`
points somewhere wrong, you get `3`, not `1`; `1` means the CLI itself
misbehaved. Scripts that treat any non-zero exit as a defect should special-case
`3` as "check the stack/endpoint first".

With `--output json`, **stdout carries exactly one JSON document and nothing else** — on success and on failure alike. Human-readable prose, progress ticks, and warnings all go to stderr, so `enscrive ... --output json | jq` is always safe and never needs filtering. This is enforced by a test (`tests/json_output_purity.rs`), not just a convention.

---

## Delivery evidence

Pull requests expose build, test, onboarding, secret-scan, and independent-review results in [GitHub Actions](https://github.com/enscrive/enscrive-cli/actions). Merges to `main` enter the automated development delivery path; published binaries, checksums, and release notes are recorded on the [Releases page](https://github.com/enscrive/enscrive-cli/releases).

---

## Contributing

Issues and PRs welcome at [github.com/enscrive/enscrive-cli](https://github.com/enscrive/enscrive-cli). See the issue tracker for open work.

---

## License

`enscrive-cli` (this repository — the CLI, installer, open surface contract, and
client-side Picodollar invoice verifier) is open source under the **[Apache License, Version 2.0](LICENSE)** (`SPDX-License-Identifier: Apache-2.0`). See
[NOTICE](NOTICE) for copyright attribution and [TRADEMARKS.md](TRADEMARKS.md)
for brand and trademark policy.

Official signed workstation applications and self-managed engine binaries
downloaded by this CLI (via `install.enscrive.io` or `enscrive init`) are
governed separately by the **[Enscrive Software License 1.0 (ESL-1.0)](https://enscrive.io/license)**
(Copyright © 2026 Enscrive IO LLC):

- **Personal Non-Commercial Use & Learning:** free forever for individuals on
  their own devices.
- **30-Day Commercial Evaluation:** evaluate on real internal work repositories
  and datasets for up to 30 calendar days, non-production.
- **Commercial, Production, and Institutional Use:** requires an active paid
  **Solo**, **Pro**, or **Enterprise** subscription, or a separate written
  Commercial License / Enterprise Agreement (academic, research, and nonprofit
  grants available upon written request via `inquire@enscrive.io`).

Terms, full `ESL-1.0` text, and pricing: [enscrive.io/license](https://enscrive.io/license) and [enscrive.io/pricing](https://enscrive.io/pricing).

### Signed artifacts for self-managed init

The Linux release resolver verifies the exact aggregate manifest with an independently installed, operator-trusted `cosign`, then checks each downloaded component against that signed aggregate. Set `ENSCRIVE_COSIGN_BIN` to select the verifier explicitly; an invalid explicit selection fails without PATH fallback. The CLI never downloads its own verifier. This authenticates the aggregate publisher's selection, not separate component-workflow identities, freshness, antirollback, or application correctness.

`--expected-manifest-sha256` (or `ENSCRIVE_EXPECTED_MANIFEST_SHA256`) requires an exact 64-character lowercase digest. Without `--manifest-url`, it directly selects the immutable pinset at `--pinset-origin` / `ENSCRIVE_PINSET_ORIGIN` (default `https://developer.enscrive.io`). An explicit manifest URL plus a digest must match. With neither supplied, the existing discovery URL selects a signed but independently unpinned aggregate. Production runbooks should supply an independently reviewed expected digest.

HTTPS redirects and ambiguous URLs are refused. Explicit file roots receive the same signature checks; component file paths must stay within that operator-trusted root. The verifier's environment contains only explicit PATH, operator HOME, private temporary directory, and locale. Arbitrary remote/verifier diagnostics are not rendered.

Accepted binaries and Developer site assets live in new private generation directories. Cached component bytes are checked against a freshly authenticated selection; archives are always extracted anew. A failed force-refetch leaves earlier generations and profile references intact. Old generations are retained without automatic garbage collection. This preservation covers artifact resolution, not rollback of subsequent local-stack initialization. Exclusive same-user operator ownership is required; this is not coordination against arbitrary concurrent local writers.

Explicit component overrides remain operator-trusted and are recorded separately from signed components. Supplying release-policy inputs when every component is overridden is rejected. Other platforms must use explicit operator binaries until an equally bounded release resolver is implemented. No unsigned production bypass is provided.

Artifact verification authenticates the selected release bytes. It does not establish application correctness or validate a complete running self-managed stack; those require separate platform acceptance checks.

Archive extraction accepts one complete gzip member, including trailer validation and compressed EOF. It requires two zero tar termination blocks and permits only zero padding afterward. The 8 GiB decoded limit includes headers, metadata, file bodies and padding. Concatenated gzip members, nonzero suffixes, malformed termination and damaged trailers are rejected. URL controls and surrounding whitespace are rejected before normalization.
