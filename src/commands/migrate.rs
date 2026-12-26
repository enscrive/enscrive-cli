//! Git-native Enscrive Migrations CLI (`enscrive migrate`).
//!
//! Supports dual authoring formats (`.ems.toml` declarative config and `.ems.sql`
//! EnscriveQL DDL) and dual targets:
//! - Local Enscrive Canvas Studio (`--canvas [<URL>]` / `--canvas-url <URL>`, `/api/canvas/migrations*`)
//! - Cloud / self-managed Enscrive API (`/v1/migrations*`)
//!
//! All financial estimates use exact `i128` picodollar arithmetic (zero `f64` drift),
//! all file integrity checks use deterministic SHA-256 digests, and all mutating
//! requests fail closed on RBAC, `enscrive-base` seal, `#750` secret hygiene, or
//! ledger checksum violations.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::client::{ApiError, EnscriveClient};
use crate::local;
use crate::output::{
    CliResponse, EXIT_CONFIG, EXIT_FAILURE, EXIT_SUCCESS, FailureClass, OutputFormat,
};
use crate::unified_cli::{
    DEFAULT_CANVAS_URL, GlobalCliContext, UnifiedEmitMode, validate_path_segment,
};

pub const DEFAULT_MIGRATIONS_DIR: &str = "./enscrive/migrations";
pub const PICO_PER_DOLLAR: i128 = 1_000_000_000_000;

// ---------------------------------------------------------------------------
// CLI argument structures
// ---------------------------------------------------------------------------

/// Shared connection, environment, RBAC testing, and output flags for `enscrive migrate`.
#[derive(Args, Debug, Clone)]
pub struct MigrateTargetArgs {
    /// Target environment slug (default: dev; forwarded via ?env= and X-Enscrive-Environment)
    #[arg(long = "env", default_value = "dev", global = true)]
    pub env: String,

    /// Target a local Enscrive Canvas Studio server (/api/canvas/migrations*); optionally pass a URL (default http://127.0.0.1:4173)
    #[arg(
        long = "canvas",
        value_name = "URL",
        num_args = 0..=1,
        default_missing_value = "",
        hide_default_value = true,
        global = true
    )]
    pub canvas: Option<String>,

    /// Custom Enscrive Canvas Studio base URL (implies --canvas; or set ENSCRIVE_CANVAS_URL)
    #[arg(long = "canvas-url", env = "ENSCRIVE_CANVAS_URL", hide_env_values = true, global = true)]
    pub canvas_url: Option<String>,

    /// Optional RBAC role header (X-Enscrive-Role) for local role testing (admin, power_user, user, auditor, or custom role slug)
    #[arg(
        long = "role",
        env = "ENSCRIVE_ROLE", hide_env_values = true,
        value_name = "ROLE",
        global = true
    )]
    pub role: Option<String>,

    /// Emit raw JSON instead of formatted terminal output
    #[arg(long = "json", global = true)]
    pub json: bool,
}

impl MigrateTargetArgs {
    pub fn is_canvas_mode(&self) -> bool {
        self.canvas.is_some()
            || self
                .canvas_url
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
    }

    pub fn resolved_canvas_url(&self) -> String {
        if let Some(raw) = self.canvas.as_deref() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Some(raw) = self.canvas_url.as_deref() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        DEFAULT_CANVAS_URL.to_string()
    }
}

/// Top-level arguments for `enscrive migrate`.
#[derive(Args, Debug, Clone)]
pub struct MigrateArgs {
    #[command(flatten)]
    pub target: MigrateTargetArgs,

    #[command(subcommand)]
    pub sub: MigrateSubcommand,
}

/// Authoring syntax for migration files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MigrationFormat {
    /// Declarative TOML migration (.ems.toml)
    Toml,
    /// EnscriveQL DDL migration (.ems.sql)
    #[value(alias = "sql")]
    Ddl,
}

impl MigrationFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Toml => "ems.toml",
            Self::Ddl => "ems.sql",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Toml => "toml",
            Self::Ddl => "ddl",
        }
    }
}

/// Subcommands under `enscrive migrate`.
#[derive(Subcommand, Debug, Clone)]
pub enum MigrateSubcommand {
    /// Initialize a local migrations directory with a starter 0001_init_domain.ems.toml file
    Init(MigrateInitArgs),

    /// Compare local migration files against the applied environment ledger and detect checksum drift
    Status(MigrateStatusArgs),

    /// Scaffold the next sequential numbered migration file (.ems.toml or .ems.sql)
    New(MigrateNewArgs),

    /// Export uncaptured workspace or Studio changes as a ready-to-commit migration file
    Diff(MigrateDiffArgs),

    /// Dry-run pending migrations to inspect ops, base-model seal checks, PII lint, and exact picodollar cost
    Plan(MigratePlanArgs),

    /// Atomically and idempotently apply pending migrations to the target environment
    Up(MigrateUpArgs),

    /// Atomically roll back applied migrations down to a target version
    Rollback(MigrateRollbackArgs),
}

#[derive(Args, Debug, Clone)]
pub struct MigrateInitArgs {
    /// Directory to initialize for migration files
    #[arg(long = "dir", default_value = DEFAULT_MIGRATIONS_DIR)]
    pub dir: PathBuf,

    /// Overwrite an existing starter migration file if present
    #[arg(long = "force", default_value_t = false)]
    pub force: bool,
}

#[derive(Args, Debug, Clone)]
pub struct MigrateStatusArgs {
    /// Directory containing local .ems.toml and .ems.sql migration files
    #[arg(long = "dir", default_value = DEFAULT_MIGRATIONS_DIR)]
    pub dir: PathBuf,
}

#[derive(Args, Debug, Clone)]
pub struct MigrateNewArgs {
    /// Short descriptive slug for the new migration (e.g. support_knowledge_and_voice_v2)
    pub slug: String,

    /// Directory containing local migration files
    #[arg(long = "dir", default_value = DEFAULT_MIGRATIONS_DIR)]
    pub dir: PathBuf,

    /// Authoring syntax for the scaffolded file (toml -> .ems.toml, ddl -> .ems.sql)
    #[arg(long = "format", value_enum, default_value_t = MigrationFormat::Toml)]
    pub format: MigrationFormat,

    /// Optional human-readable description written into the migration header
    #[arg(long = "description")]
    pub description: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct MigrateDiffArgs {
    /// Capture live Studio workspace edits not yet recorded in the migration ledger
    #[arg(long = "from-studio", default_value_t = false)]
    pub from_studio: bool,

    /// Directory used when auto-naming the next sequential migration file
    #[arg(long = "dir", default_value = DEFAULT_MIGRATIONS_DIR)]
    pub dir: PathBuf,

    /// Output syntax for the generated migration (toml -> .ems.toml, ddl -> .ems.sql)
    #[arg(long = "format", value_enum, default_value_t = MigrationFormat::Toml)]
    pub format: MigrationFormat,

    /// Write the generated migration to an explicit file path (or pass "auto" to write the next numbered file in --dir)
    #[arg(long = "out", value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Write the generated migration directly to the auto-named next sequential file in --dir
    #[arg(long = "write", default_value_t = false)]
    pub write: bool,

    /// Overwrite the target --out file if it already exists
    #[arg(long = "force", default_value_t = false)]
    pub force: bool,
}

#[derive(Args, Debug, Clone)]
pub struct MigratePlanArgs {
    /// Directory containing local .ems.toml and .ems.sql migration files
    #[arg(long = "dir", default_value = DEFAULT_MIGRATIONS_DIR)]
    pub dir: PathBuf,
}

#[derive(Args, Debug, Clone)]
pub struct MigrateUpArgs {
    /// Directory containing local .ems.toml and .ems.sql migration files
    #[arg(long = "dir", default_value = DEFAULT_MIGRATIONS_DIR)]
    pub dir: PathBuf,

    /// Explicit UUIDv4 Idempotency-Key header (auto-generated when omitted; reuse on retry)
    #[arg(long = "idempotency-key", value_name = "UUID")]
    pub idempotency_key: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct MigrateRollbackArgs {
    /// Target version to roll back to (rolls back all versions strictly greater than this number; 0 rolls back all)
    #[arg(long = "to", value_name = "VERSION")]
    pub to: u64,

    /// Optional explicit UUIDv4 Idempotency-Key header (auto-generated when omitted)
    #[arg(long = "idempotency-key", value_name = "UUID")]
    pub idempotency_key: Option<String>,
}

// ---------------------------------------------------------------------------
// Exact i128 picodollar math (zero f64 drift)
// ---------------------------------------------------------------------------

/// Format an exact `i128` picodollar amount as a USD string using pure integer arithmetic.
///
/// Always prints at least 6 fractional digits (`0` -> `$0.000000`, `-6942500000000` -> `-$6.942500`),
/// and preserves up to all 12 picodollar digits when non-zero sub-microdollar digits are present
/// so zero precision is ever lost.
pub fn format_pico_usd(pico: i128) -> String {
    let neg = pico < 0;
    let abs: u128 = pico.unsigned_abs();
    let unit = PICO_PER_DOLLAR as u128;
    let whole = abs / unit;
    let frac = abs % unit;
    let frac_full = format!("{frac:012}");
    let trimmed = frac_full.trim_end_matches('0');
    let frac_out = if trimmed.len() < 6 {
        &frac_full[..6]
    } else {
        trimmed
    };
    if neg {
        format!("-${whole}.{frac_out}")
    } else {
        format!("${whole}.{frac_out}")
    }
}

/// Parse an exact base-10 integer picodollar value from a JSON `Value` (string or integer).
/// Rejects floating-point numbers and non-integer strings fail-closed.
pub fn parse_pico_value(value: Option<&Value>) -> Result<Option<i128>, String> {
    let Some(v) = value else {
        return Ok(None);
    };
    match v {
        Value::Null => Ok(None),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            trimmed
                .parse::<i128>()
                .map(Some)
                .map_err(|_| format!("invalid integer picodollar value '{trimmed}'"))
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(i128::from(i)))
            } else if let Some(u) = n.as_u64() {
                Ok(Some(i128::from(u)))
            } else {
                Err(format!(
                    "non-integer picodollar value '{n}' rejected to prevent float drift"
                ))
            }
        }
        other => Err(format!("invalid picodollar field type: {other}")),
    }
}

/// Format an optional JSON picodollar field into `$X.XXXXXX` (or fallback label when absent).
pub fn format_pico_field_or(value: Option<&Value>, fallback: &str) -> String {
    match parse_pico_value(value) {
        Ok(Some(pico)) => format_pico_usd(pico),
        Ok(None) => fallback.to_string(),
        Err(_) => "INVALID_PICO".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Local migration discovery, checksumming, scaffolding, and reconciliation
// ---------------------------------------------------------------------------

/// A discovered, checksummed local migration file on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalMigrationFile {
    pub version: u64,
    pub slug: String,
    pub format: MigrationFormat,
    pub filename: String,
    pub path: PathBuf,
    pub checksum_sha256: String,
    pub content: String,
}

/// Result of scaffolding a new migration file (`init` or `new`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScaffoldResult {
    pub version: u64,
    pub slug: String,
    pub format: MigrationFormat,
    pub filename: String,
    pub path: PathBuf,
    pub checksum_sha256: String,
    pub dir_created: bool,
}

/// Reconciliation state of a migration between local disk and remote environment ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MigrationStatusKind {
    Applied,
    Pending,
    ChecksumDrift,
    MissingLocal,
    RolledBack,
    Failed,
}

impl MigrationStatusKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "APPLIED",
            Self::Pending => "PENDING",
            Self::ChecksumDrift => "CHECKSUM_DRIFT",
            Self::MissingLocal => "MISSING_LOCAL",
            Self::RolledBack => "ROLLED_BACK",
            Self::Failed => "FAILED",
        }
    }
}

/// One reconciled row for `enscrive migrate status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusRow {
    pub version: u64,
    pub slug: String,
    pub format: String,
    pub status: MigrationStatusKind,
    pub checksum_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_checksum_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_checksum_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_reembed_pico: Option<String>,
    pub reembed_cost_usd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

/// Compute the deterministic lowercase hex SHA-256 checksum of migration file content.
pub fn compute_migration_checksum(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Validate and normalize a user-supplied migration slug (`[a-z0-9_]`).
pub fn normalize_slug(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("migration slug must not be empty".to_string());
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.chars().any(char::is_control)
    {
        return Err(format!(
            "invalid migration slug '{trimmed}': path separators, '..', '?', '#', and control characters are forbidden"
        ));
    }

    let mut out = String::with_capacity(trimmed.len());
    let mut prev_underscore = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if ch == '_' || ch == '-' || ch == ' ' {
            if !prev_underscore && !out.is_empty() {
                out.push('_');
                prev_underscore = true;
            }
        } else {
            return Err(format!(
                "invalid character '{ch}' in migration slug '{trimmed}': use ASCII letters, digits, '_', or '-'"
            ));
        }
    }

    while out.ends_with('_') {
        out.pop();
    }

    if out.is_empty() {
        return Err(format!(
            "invalid migration slug '{trimmed}': must contain at least one ASCII letter or digit"
        ));
    }

    Ok(out)
}

/// Parse a filename in a migrations directory.
///
/// Returns `None` for non-migration files (e.g. `README.md`, `.gitkeep`).
/// Returns `Some(Ok((version, slug, format)))` for valid `NNNN_<slug>.ems.{toml,sql}` files.
/// Returns `Some(Err(...))` for malformed `.ems.toml`/`.ems.sql` filenames.
pub fn parse_migration_filename(
    filename: &str,
) -> Option<Result<(u64, String, MigrationFormat), String>> {
    let (stem, format) = if let Some(s) = filename.strip_suffix(".ems.toml") {
        (s, MigrationFormat::Toml)
    } else {
        let s = filename.strip_suffix(".ems.sql")?;
        (s, MigrationFormat::Ddl)
    };

    let Some((ver_part, slug_part)) = stem.split_once('_') else {
        return Some(Err(format!(
            "invalid migration filename '{filename}': expected NNNN_<slug>.{}",
            format.extension()
        )));
    };

    if ver_part.is_empty() || !ver_part.chars().all(|c| c.is_ascii_digit()) {
        return Some(Err(format!(
            "invalid migration filename '{filename}': version prefix '{ver_part}' must be numeric digits"
        )));
    }

    let version: u64 = match ver_part.parse() {
        Ok(v) if v >= 1 => v,
        _ => {
            return Some(Err(format!(
                "invalid migration filename '{filename}': version must be an integer >= 1"
            )));
        }
    };

    if slug_part.is_empty()
        || !slug_part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Some(Err(format!(
            "invalid migration filename '{filename}': slug '{slug_part}' must be non-empty ASCII [a-zA-Z0-9_-]"
        )));
    }

    Some(Ok((version, slug_part.to_string(), format)))
}

/// Discover, validate, checksum, and deterministically sort all local migrations in `dir`.
///
/// Returns an empty list if `dir` does not exist yet. Fails closed on malformed
/// `.ems.toml`/`.ems.sql` filenames or duplicate migration version numbers.
pub fn discover_local_migrations(dir: &Path) -> Result<Vec<LocalMigrationFile>, String> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    if !dir.is_dir() {
        return Err(format!(
            "migrations path '{}' is not a directory",
            dir.display()
        ));
    }

    let entries = fs::read_dir(dir).map_err(|e| {
        format!(
            "failed to read migrations directory '{}': {e}",
            dir.display()
        )
    })?;

    let mut parsed_entries: Vec<(u64, String, MigrationFormat, String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed reading directory entry: {e}"))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(filename) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(parsed) = parse_migration_filename(filename) {
            let (version, slug, format) = parsed?;
            parsed_entries.push((version, slug, format, filename.to_string(), path));
        }
    }

    // Sort deterministically by (version, filename) before duplicate checks.
    parsed_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.3.cmp(&b.3)));

    let mut seen_versions: BTreeMap<u64, String> = BTreeMap::new();
    let mut results = Vec::with_capacity(parsed_entries.len());

    for (version, slug, format, filename, path) in parsed_entries {
        if let Some(prev) = seen_versions.insert(version, filename.clone()) {
            return Err(format!(
                "duplicate migration version {version:04}: both '{prev}' and '{filename}' exist in '{}'",
                dir.display()
            ));
        }

        let content = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read migration '{}': {e}", path.display()))?;
        let checksum_sha256 = compute_migration_checksum(&content);

        results.push(LocalMigrationFile {
            version,
            slug,
            format,
            filename,
            path,
            checksum_sha256,
            content,
        });
    }

    Ok(results)
}

/// Starter template for `enscrive migrate init` (`0001_init_domain.ems.toml`).
pub fn render_starter_init_toml() -> String {
    r##"# Enscrive Migrations v1.0 — Starter Baseline Migration
#
# Enscrive supports two first-class migration formats that compile to the same
# canonical MigrationScript IR and tamper-evident SHA-256 ledger:
#   1. Declarative TOML (.ems.toml) — structured IaC config (this file)
#   2. EnscriveQL DDL   (.ems.sql)  — familiar Postgres-style DDL:
#        enscrive migrate new support_knowledge_and_voice_v2 --format ddl
#
# Example .ems.sql DDL equivalent:
#   CREATE SCHEMA support_ticket PACK itsm COLOR '#2aa198'
#     DESCRIPTION 'Customer support tickets indexed for semantic triage';
#   ALTER SCHEMA support_ticket
#     ADD FIELD customer_email STRING REQUIRED PII_CLASS 'email' MASK 'redact_email',
#     ADD FIELD summary STRING REQUIRED,
#     ADD FIELD severity STRING DEFAULT 'normal';
#   EXTEND SCHEMA backlog_issue
#     ADD FIELD migration_ref STRING;
#   CREATE VOICE support_evidence_voice VERSION 1
#     MODEL 'text-embedding-3-large' DIMENSIONS 1024 CHUNK_STRATEGY 'tone_segments';
#   BIND CORPUS support_kb TO VOICE support_evidence_voice@1
#     EVAL_GATE 'ndcg@10 >= 0.90' STRATEGY 'shadow_revision';
#
# Workflow:
#   enscrive migrate status --env dev --canvas
#   enscrive migrate plan   --env dev --canvas
#   enscrive migrate up     --env dev --canvas

version = 1
slug = "init_domain"
description = "Initialize baseline domain schema and extension fields"

[[up]]
op = "create_schema"
id = "support-ticket"
title = "Support Ticket"
pack = "itsm"
color = "#2aa198"
description = "Customer support tickets indexed for semantic triage"
fields = [
  { name = "customer_email", field_type = "string", required = true, pii_class = "email" },
  { name = "summary", field_type = "string", required = true },
  { name = "severity", field_type = "string", required = false }
]

[[up]]
op = "extend_schema"
target_schema = "backlog-issue"
add_fields = [
  { name = "migration_ref", field_type = "string", required = false, description = "Applied Enscrive migration reference" }
]
"##
    .to_string()
}

/// Template for `enscrive migrate new <slug> --format toml|ddl`.
pub fn render_new_migration_template(
    version: u64,
    slug: &str,
    format: MigrationFormat,
    description: Option<&str>,
) -> String {
    let desc = description
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Migration {version:04}: {}", slug.replace('_', " ")));

    match format {
        MigrationFormat::Toml => {
            let escaped_desc = desc.replace('\\', "\\\\").replace('"', "\\\"");
            format!(
                r##"# Enscrive Migration {version:04}_{slug}.ems.toml
# Preview ops, enscrive-base seal checks, PII lint, and exact picodollar cost:
#   enscrive migrate plan --env dev --canvas

version = {version}
slug = "{slug}"
description = "{escaped_desc}"

# Example: create a custom schema (tag sensitive fields with pii_class)
# [[up]]
# op = "create_schema"
# id = "domain-entity"
# title = "Domain Entity"
# pack = "custom"
# color = "#2aa198"
# fields = [
#   {{ name = "summary", field_type = "string", required = true }},
#   {{ name = "contact_email", field_type = "string", required = false, pii_class = "email" }}
# ]

# Example: extend an immutable enscrive-base schema without breaking base locks
# [[up]]
# op = "extend_schema"
# target_schema = "backlog-issue"
# add_fields = [
#   {{ name = "migration_ref", field_type = "string", required = false }}
# ]

# Example: version a Voice and bind a corpus via zero-downtime shadow revision
# [[up]]
# op = "upsert_voice"
# id = "support-evidence-voice"
# version = 2
# embedding_model = "text-embedding-3-large"
# dimensions = 1024
# chunk_strategy = "tone_segments"
# granularity = "precise"
# hybrid_alpha = 0.75
# preserve_citations = true
#
# [[up]]
# op = "bind_corpus_voice"
# corpus_id = "support-kb"
# voice_id = "support-evidence-voice"
# voice_version = 2
# eval_gate = "ndcg@10 >= 0.90"
# strategy = "shadow_revision"
"##
            )
        }
        MigrationFormat::Ddl => {
            let clean_desc = desc.replace(['\n', '\r'], " ");
            format!(
                r#"-- {version:04}_{slug}.ems.sql
-- Description: {clean_desc}
-- EnscriveQL DDL migration (compiles to the same canonical MigrationScript IR as .ems.toml).
-- Preview ops, enscrive-base seal checks, PII lint, and exact picodollar cost:
--   enscrive migrate plan --env dev --canvas

-- Example: create a custom schema with GDPR pii_class metadata
-- CREATE SCHEMA support_ticket PACK itsm COLOR '#2aa198'
--   DESCRIPTION 'Customer support tickets indexed for semantic triage';
--
-- ALTER SCHEMA support_ticket
--   ADD FIELD customer_email STRING REQUIRED PII_CLASS 'email' MASK 'redact_email',
--   ADD FIELD summary STRING REQUIRED,
--   ADD FIELD severity STRING DEFAULT 'normal',
--   ADD RELATION linked_ci -> ci CARDINALITY many_to_one VIA ci_ref INVERSE tickets;

-- Example: extend an immutable enscrive-base schema safely
-- EXTEND SCHEMA backlog_issue
--   ADD FIELD migration_ref STRING;

-- Example: version a Voice and re-bind a corpus with eval gate + shadow revision
-- CREATE VOICE support_evidence_voice VERSION 2
--   MODEL 'text-embedding-3-large'
--   DIMENSIONS 1024
--   CHUNK_STRATEGY 'tone_segments'
--   GRANULARITY 'precise'
--   HYBRID_ALPHA 0.75
--   PRESERVE_CITATIONS true;
--
-- BIND CORPUS support_kb TO VOICE support_evidence_voice@2
--   EVAL_GATE 'ndcg@10 >= 0.90'
--   STRATEGY 'shadow_revision';
"#
            )
        }
    }
}

/// Initialize `dir` and write starter `0001_init_domain.ems.toml`.
/// Refuses overwriting an existing starter file (or an existing version 1 migration) unless `force` is true.
pub fn scaffold_init_dir(dir: &Path, force: bool) -> Result<ScaffoldResult, String> {
    let dir_existed = dir.exists();
    if dir_existed && !dir.is_dir() {
        return Err(format!(
            "target path '{}' exists and is not a directory",
            dir.display()
        ));
    }

    let filename = "0001_init_domain.ems.toml".to_string();
    let target_path = dir.join(&filename);

    if target_path.exists() && !force {
        return Err(format!(
            "starter migration '{}' already exists (pass --force to overwrite, or run `enscrive migrate new <slug>` to create the next migration)",
            target_path.display()
        ));
    }

    if !force && dir_existed {
        let existing = discover_local_migrations(dir)?;
        if let Some(v1) = existing.iter().find(|m| m.version == 1) {
            return Err(format!(
                "migration version 0001 already exists at '{}' (pass --force to write '{}' alongside or run `enscrive migrate new <slug>`)",
                v1.path.display(),
                filename
            ));
        }
    }

    fs::create_dir_all(dir).map_err(|e| {
        format!(
            "failed to create migrations directory '{}': {e}",
            dir.display()
        )
    })?;

    let content = render_starter_init_toml();
    let checksum_sha256 = compute_migration_checksum(&content);

    fs::write(&target_path, &content)
        .map_err(|e| format!("failed to write '{}': {e}", target_path.display()))?;

    Ok(ScaffoldResult {
        version: 1,
        slug: "init_domain".to_string(),
        format: MigrationFormat::Toml,
        filename,
        path: target_path,
        checksum_sha256,
        dir_created: !dir_existed,
    })
}

/// Inspect existing migrations in `dir`, increment to `max_version + 1`, and write a new `.ems.toml` or `.ems.sql`.
pub fn scaffold_new_migration(
    dir: &Path,
    raw_slug: &str,
    format: MigrationFormat,
    description: Option<&str>,
) -> Result<ScaffoldResult, String> {
    let slug = normalize_slug(raw_slug)?;
    let dir_existed = dir.exists();
    let existing = discover_local_migrations(dir)?;
    let next_version = existing.iter().map(|m| m.version).max().unwrap_or(0) + 1;
    let filename = format!("{next_version:04}_{slug}.{}", format.extension());
    let target_path = dir.join(&filename);

    if target_path.exists() {
        return Err(format!(
            "refusing to overwrite existing migration '{}'",
            target_path.display()
        ));
    }

    fs::create_dir_all(dir).map_err(|e| {
        format!(
            "failed to create migrations directory '{}': {e}",
            dir.display()
        )
    })?;

    let content = render_new_migration_template(next_version, &slug, format, description);
    let checksum_sha256 = compute_migration_checksum(&content);

    fs::write(&target_path, &content)
        .map_err(|e| format!("failed to write '{}': {e}", target_path.display()))?;

    Ok(ScaffoldResult {
        version: next_version,
        slug,
        format,
        filename,
        path: target_path,
        checksum_sha256,
        dir_created: !dir_existed,
    })
}

/// Compute the next auto-named migration file path in `dir` for `enscrive migrate diff`.
pub fn next_diff_output_path(
    dir: &Path,
    suggested_slug: Option<&str>,
    format: MigrationFormat,
) -> Result<(u64, String, PathBuf), String> {
    let existing = discover_local_migrations(dir)?;
    let next_version = existing.iter().map(|m| m.version).max().unwrap_or(0) + 1;
    let slug = suggested_slug
        .and_then(|s| normalize_slug(s).ok())
        .unwrap_or_else(|| "studio_diff".to_string());
    let filename = format!("{next_version:04}_{slug}.{}", format.extension());
    Ok((next_version, slug, dir.join(filename)))
}

/// Generate a compliant RFC 4122 UUIDv4 string using `rand::thread_rng()`.
pub fn generate_uuid_v4() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

/// Validate an explicit `--idempotency-key <UUID>` or generate a fresh UUIDv4.
pub fn resolve_idempotency_key(explicit: Option<&str>) -> Result<String, String> {
    match explicit {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("--idempotency-key must not be empty".to_string());
            }
            uuid::Uuid::parse_str(trimmed)
                .map(|_| trimmed.to_string())
                .map_err(|_| {
                    format!(
                        "invalid --idempotency-key '{trimmed}': expected a valid UUID (e.g. 550e8400-e29b-41d4-a716-446655440000)"
                    )
                })
        }
        None => Ok(generate_uuid_v4()),
    }
}

/// Extract ledger entry array from a `GET /migrations` response payload.
pub fn extract_remote_ledger_entries(data: &Value) -> Vec<Value> {
    for key in ["migrations", "entries", "ledger", "applied", "items"] {
        if let Some(arr) = data.get(key).and_then(Value::as_array) {
            return arr.clone();
        }
    }
    data.as_array().cloned().unwrap_or_default()
}

/// Reconcile local migration files against remote ledger entries to classify each version as
/// `APPLIED`, `PENDING`, `CHECKSUM_DRIFT`, `MISSING_LOCAL`, `ROLLED_BACK`, or `FAILED`.
pub fn reconcile_status_rows(
    local: &[LocalMigrationFile],
    remote_entries: &[Value],
) -> Vec<StatusRow> {
    let mut local_by_ver: BTreeMap<u64, &LocalMigrationFile> = BTreeMap::new();
    for m in local {
        local_by_ver.insert(m.version, m);
    }

    // If the ledger contains multiple historical rows for the same version (e.g., applied then rolled_back,
    // or rolled_back then re-applied), keep the latest entry per version.
    let mut remote_by_ver: BTreeMap<u64, &Value> = BTreeMap::new();
    for entry in remote_entries {
        if let Some(ver) = extract_version(entry) {
            remote_by_ver.insert(ver, entry);
        }
    }

    let mut all_versions: BTreeSet<u64> = BTreeSet::new();
    all_versions.extend(local_by_ver.keys().copied());
    all_versions.extend(remote_by_ver.keys().copied());

    let mut rows = Vec::with_capacity(all_versions.len());
    for ver in all_versions {
        let loc = local_by_ver.get(&ver).copied();
        let rem = remote_by_ver.get(&ver).copied();

        match (loc, rem) {
            (Some(l), Some(r)) => {
                let rem_status = r
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("applied")
                    .to_ascii_lowercase();
                let rem_checksum = r
                    .get("checksum_sha256")
                    .or_else(|| r.get("checksum"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let rem_source_script = r
                    .get("source_script")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let applied_at = r
                    .get("applied_at")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let pico_val = r
                    .get("estimated_reembed_pico")
                    .or_else(|| r.get("reembed_cost_pico"));
                let estimated_reembed_pico = parse_pico_value(pico_val)
                    .ok()
                    .flatten()
                    .map(|p| p.to_string());
                let reembed_cost_usd = format_pico_field_or(pico_val, "$0.000000");

                let (status, expected_checksum, local_checksum) = match rem_status.as_str() {
                    "applied" | "" => {
                        let rem_stripped = rem_checksum
                            .strip_prefix("sha256:")
                            .unwrap_or(rem_checksum.as_str());
                        if rem_checksum.is_empty() || rem_stripped == l.checksum_sha256 {
                            (MigrationStatusKind::Applied, None, None)
                        } else if rem_checksum.starts_with("sha256:")
                            && let Some(src) = rem_source_script
                        {
                            let ledger_src_sha = compute_migration_checksum(src);
                            if ledger_src_sha == l.checksum_sha256 {
                                (MigrationStatusKind::Applied, None, None)
                            } else {
                                (
                                    MigrationStatusKind::ChecksumDrift,
                                    Some(ledger_src_sha),
                                    Some(l.checksum_sha256.clone()),
                                )
                            }
                        } else {
                            (
                                MigrationStatusKind::ChecksumDrift,
                                Some(rem_checksum.clone()),
                                Some(l.checksum_sha256.clone()),
                            )
                        }
                    }
                    "rolled_back" => (MigrationStatusKind::Pending, None, None),
                    "failed" => (MigrationStatusKind::Failed, None, None),
                    _ => (MigrationStatusKind::Applied, None, None),
                };

                rows.push(StatusRow {
                    version: ver,
                    slug: l.slug.clone(),
                    format: l.format.as_str().to_string(),
                    status,
                    checksum_sha256: l.checksum_sha256.clone(),
                    expected_checksum_sha256: expected_checksum,
                    local_checksum_sha256: local_checksum,
                    estimated_reembed_pico,
                    reembed_cost_usd,
                    applied_at: if status == MigrationStatusKind::Pending {
                        None
                    } else {
                        applied_at
                    },
                    filename: Some(l.filename.clone()),
                });
            }
            (Some(l), None) => {
                rows.push(StatusRow {
                    version: ver,
                    slug: l.slug.clone(),
                    format: l.format.as_str().to_string(),
                    status: MigrationStatusKind::Pending,
                    checksum_sha256: l.checksum_sha256.clone(),
                    expected_checksum_sha256: None,
                    local_checksum_sha256: None,
                    estimated_reembed_pico: None,
                    reembed_cost_usd: "-".to_string(),
                    applied_at: None,
                    filename: Some(l.filename.clone()),
                });
            }
            (None, Some(r)) => {
                let slug = r
                    .get("slug")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let fmt = normalize_display_format(
                    r.get("format").and_then(Value::as_str).unwrap_or("-"),
                );
                let rem_status = r
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("applied")
                    .to_ascii_lowercase();
                let status = match rem_status.as_str() {
                    "rolled_back" => MigrationStatusKind::RolledBack,
                    "failed" => MigrationStatusKind::Failed,
                    _ => MigrationStatusKind::MissingLocal,
                };
                let checksum = r
                    .get("checksum_sha256")
                    .or_else(|| r.get("checksum"))
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let pico_val = r
                    .get("estimated_reembed_pico")
                    .or_else(|| r.get("reembed_cost_pico"));
                let estimated_reembed_pico = parse_pico_value(pico_val)
                    .ok()
                    .flatten()
                    .map(|p| p.to_string());
                let reembed_cost_usd = format_pico_field_or(pico_val, "$0.000000");
                let applied_at = r
                    .get("applied_at")
                    .or_else(|| r.get("rolled_back_at"))
                    .and_then(Value::as_str)
                    .map(str::to_string);

                rows.push(StatusRow {
                    version: ver,
                    slug,
                    format: fmt,
                    status,
                    checksum_sha256: checksum,
                    expected_checksum_sha256: None,
                    local_checksum_sha256: None,
                    estimated_reembed_pico,
                    reembed_cost_usd,
                    applied_at,
                    filename: None,
                });
            }
            (None, None) => unreachable!(),
        }
    }

    rows
}

fn normalize_display_format(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ems_toml" | "ems.toml" | "toml" => "toml".to_string(),
        "ems_ddl" | "ems.sql" | "ddl" | "sql" => "ddl".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "-".to_string(),
    }
}

fn extract_version(v: &Value) -> Option<u64> {
    let raw = v.get("version")?;
    if let Some(n) = raw.as_u64() {
        return Some(n);
    }
    raw.as_str().and_then(|s| s.trim().parse::<u64>().ok())
}

// ---------------------------------------------------------------------------
// Target resolution, headers, and fail-closed error handling
// ---------------------------------------------------------------------------

struct ResolvedMigrateTarget {
    client: EnscriveClient,
    prefix: &'static str,
    #[allow(dead_code)]
    canvas_mode: bool,
}

fn resolve_migrate_target(
    global: &GlobalCliContext,
    target: &MigrateTargetArgs,
) -> Result<ResolvedMigrateTarget, (String, FailureClass, i32)> {
    if target.is_canvas_mode() {
        let base_url = target.resolved_canvas_url();
        let api_key = global.api_key.clone().unwrap_or_default();
        let client = EnscriveClient::new(base_url, api_key, global.embedding_provider_key.clone());
        return Ok(ResolvedMigrateTarget {
            client,
            prefix: "/api/canvas",
            canvas_mode: true,
        });
    }

    let endpoint_override = global.endpoint.clone().or_else(|| global.api_url.clone());

    let ctx = local::resolve_api_context(
        global.profile.as_deref(),
        endpoint_override,
        global.api_key.clone(),
    )
    .map_err(|e| (e, FailureClass::Config, EXIT_CONFIG))?;

    let api_key = ctx
        .api_key
        .filter(|k| !k.trim().is_empty())
        .ok_or_else(|| {
            (
                "API key is required. Pass --api-key, set ENSCRIVE_API_KEY, configure a profile, \
                 or pass --canvas [<URL>] to target local Canvas Studio."
                    .to_string(),
                FailureClass::Config,
                EXIT_CONFIG,
            )
        })?;

    let client = EnscriveClient::new(ctx.endpoint, api_key, global.embedding_provider_key.clone());
    Ok(ResolvedMigrateTarget {
        client,
        prefix: "/v1",
        canvas_mode: false,
    })
}

fn build_migrate_headers(
    env: &str,
    role: Option<&str>,
    idempotency_key: Option<&str>,
) -> Result<Vec<(&'static str, String)>, String> {
    let clean_env = validate_path_segment("environment", env)?;
    let mut headers = vec![("X-Enscrive-Environment", clean_env)];

    if let Some(raw_role) = role {
        let trimmed = raw_role.trim();
        if trimmed.is_empty() {
            return Err("--role must not be empty".to_string());
        }
        if trimmed.chars().any(char::is_control) {
            return Err("invalid --role: control characters are forbidden".to_string());
        }
        headers.push(("X-Enscrive-Role", trimmed.to_string()));
    }

    if let Some(idem) = idempotency_key {
        headers.push(("Idempotency-Key", idem.to_string()));
    }

    Ok(headers)
}

fn emit_success(mode: UnifiedEmitMode, cmd: &str, data: Value, human: String) -> ! {
    match mode {
        UnifiedEmitMode::EnvelopeJson => CliResponse::success(cmd, data).emit(OutputFormat::Json),
        UnifiedEmitMode::RawJson => {
            println!(
                "{}",
                serde_json::to_string_pretty(&data).expect("serialize JSON")
            );
            std::process::exit(EXIT_SUCCESS);
        }
        UnifiedEmitMode::Human => {
            println!("{human}");
            std::process::exit(EXIT_SUCCESS);
        }
    }
}

fn emit_failure(
    mode: UnifiedEmitMode,
    cmd: &str,
    message: String,
    class: FailureClass,
    exit_code: i32,
) -> ! {
    CliResponse::fail(cmd, message, class, exit_code).emit(mode.as_output_format())
}

/// Format migration-specific fail-closed HTTP errors (`403 capability_denied`,
/// `403 base_model_immutable`, `409 checksum_mismatch`) cleanly without leaking secrets.
pub fn format_migrate_api_error(err: &ApiError) -> Option<(String, FailureClass, i32)> {
    let ApiError::Http4xx {
        status,
        code,
        message,
        body,
    } = err
    else {
        return None;
    };

    let err_code = body
        .get("error")
        .and_then(Value::as_str)
        .or(code.as_deref())
        .unwrap_or("");

    if *status == 403 && err_code == "capability_denied" {
        let required_cap = body
            .get("required_capability")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let detail = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(message.as_str());
        return Some((
            format!(
                "HTTP 403 [capability_denied]: {detail} (required_capability: {required_cap}). \
                 Authenticate with a role granted '{required_cap}' (or pass --role <role> in local Canvas testing)."
            ),
            FailureClass::ApiError,
            EXIT_FAILURE,
        ));
    }

    if *status == 403
        && (err_code == "base_model_immutable"
            || err_code == "base_role_immutable"
            || message.contains("base_model_immutable")
            || message.contains("base_role_immutable"))
    {
        let tag = if err_code == "base_role_immutable" || message.contains("base_role_immutable") {
            "base_role_immutable"
        } else {
            "base_model_immutable"
        };
        let detail = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(message.as_str());
        return Some((
            format!(
                "HTTP 403 [{tag}]: {detail}. Immutable enscrive-base definitions cannot be dropped or \
                 destructively modified; use EXTEND or OVERRIDE instead."
            ),
            FailureClass::ApiError,
            EXIT_FAILURE,
        ));
    }

    if *status == 409
        && (err_code == "checksum_mismatch"
            || message.contains("checksum_mismatch")
            || body.get("expected_checksum_sha256").is_some()
            || body.get("expected_checksum").is_some())
    {
        let detail = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(message.as_str());
        let expected = body
            .get("expected_checksum_sha256")
            .or_else(|| body.get("expected_checksum"))
            .and_then(Value::as_str);
        let observed = body
            .get("observed_checksum_sha256")
            .or_else(|| body.get("observed_checksum"))
            .or_else(|| body.get("actual_checksum_sha256"))
            .and_then(Value::as_str);
        let version_info = extract_version(body)
            .map(|v| format!(" (version {v:04})"))
            .unwrap_or_default();
        let checksum_detail = match (expected, observed) {
            (Some(exp), Some(obs)) => {
                format!(
                    " [expected={}, observed={}]",
                    short_sha(exp),
                    short_sha(obs)
                )
            }
            _ => String::new(),
        };
        return Some((
            format!(
                "HTTP 409 [checksum_mismatch]{version_info}: {detail}{checksum_detail}. \
                 Already-applied migrations are immutable in the tamper-evident ledger; restore the original file \
                 or create a follow-up migration via `enscrive migrate new <slug>`."
            ),
            FailureClass::ApiError,
            EXIT_FAILURE,
        ));
    }

    None
}

fn emit_migrate_api_error(mode: UnifiedEmitMode, cmd: &str, err: ApiError) -> ! {
    if let Some((msg, class, code)) = format_migrate_api_error(&err) {
        emit_failure(mode, cmd, msg, class, code);
    }
    let resp = crate::request_failure(cmd, err);
    resp.emit(mode.as_output_format())
}

// ---------------------------------------------------------------------------
// Command execution dispatcher
// ---------------------------------------------------------------------------

pub async fn run_migrate(global: &GlobalCliContext, args: &MigrateArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);

    match &args.sub {
        MigrateSubcommand::Init(init_args) => run_init(mode, init_args),
        MigrateSubcommand::New(new_args) => run_new(mode, new_args),
        MigrateSubcommand::Status(status_args) => {
            run_status(global, &args.target, status_args, mode).await
        }
        MigrateSubcommand::Diff(diff_args) => run_diff(global, &args.target, diff_args, mode).await,
        MigrateSubcommand::Plan(plan_args) => run_plan(global, &args.target, plan_args, mode).await,
        MigrateSubcommand::Up(up_args) => run_up(global, &args.target, up_args, mode).await,
        MigrateSubcommand::Rollback(rb_args) => {
            run_rollback(global, &args.target, rb_args, mode).await
        }
    }
}

fn run_init(mode: UnifiedEmitMode, args: &MigrateInitArgs) -> ! {
    let cmd = "migrate init";
    let res = match scaffold_init_dir(&args.dir, args.force) {
        Ok(r) => r,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let data = serde_json::to_value(&res).unwrap_or_else(|_| json!({}));
    let human = format!(
        "Initialized Enscrive migrations\n\
         Directory: {}\n\
         Starter:   {}\n\
         Format:    {}\n\
         SHA-256:   {}\n\n\
         Next steps:\n\
         - Author additional migrations with `enscrive migrate new <slug> [--format toml|ddl]`\n\
         - Preview changes & exact picodollar cost with `enscrive migrate plan --env dev --canvas`\n\
         - Apply atomically with `enscrive migrate up --env dev --canvas`",
        args.dir.display(),
        res.path.display(),
        res.format.as_str(),
        res.checksum_sha256,
    );
    emit_success(mode, cmd, data, human);
}

fn run_new(mode: UnifiedEmitMode, args: &MigrateNewArgs) -> ! {
    let cmd = "migrate new";
    let res = match scaffold_new_migration(
        &args.dir,
        &args.slug,
        args.format,
        args.description.as_deref(),
    ) {
        Ok(r) => r,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let data = serde_json::to_value(&res).unwrap_or_else(|_| json!({}));
    let human = format!(
        "Created migration {:04}_{}\n\
         Path:    {}\n\
         Format:  {}\n\
         SHA-256: {}",
        res.version,
        res.slug,
        res.path.display(),
        res.format.as_str(),
        res.checksum_sha256,
    );
    emit_success(mode, cmd, data, human);
}

async fn run_status(
    global: &GlobalCliContext,
    target: &MigrateTargetArgs,
    args: &MigrateStatusArgs,
    mode: UnifiedEmitMode,
) -> ! {
    let cmd = "migrate status";
    let local_files = match discover_local_migrations(&args.dir) {
        Ok(files) => files,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let resolved = match resolve_migrate_target(global, target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, cmd, msg, class, code),
    };

    let headers = match build_migrate_headers(&target.env, target.role.as_deref(), None) {
        Ok(h) => h,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let env_name = target.env.trim().to_string();
    let path = format!("{}/migrations", resolved.prefix);
    let query = vec![("env", env_name.clone())];

    match resolved
        .client
        .get_json_with_query_and_headers(&path, &query, &headers)
        .await
    {
        Ok(remote_data) => {
            let remote_entries = extract_remote_ledger_entries(&remote_data);
            let rows = reconcile_status_rows(&local_files, &remote_entries);
            let manifest_sha = extract_manifest_sha(&remote_data);
            let has_drift = rows
                .iter()
                .any(|r| r.status == MigrationStatusKind::ChecksumDrift);
            let applied_count = rows
                .iter()
                .filter(|r| r.status == MigrationStatusKind::Applied)
                .count();
            let pending_count = rows
                .iter()
                .filter(|r| r.status == MigrationStatusKind::Pending)
                .count();
            let drift_count = rows
                .iter()
                .filter(|r| r.status == MigrationStatusKind::ChecksumDrift)
                .count();

            let data = json!({
                "environment": env_name,
                "dir": args.dir.display().to_string(),
                "manifest_sha256": manifest_sha,
                "has_checksum_drift": has_drift,
                "counts": {
                    "total": rows.len(),
                    "applied": applied_count,
                    "pending": pending_count,
                    "checksum_drift": drift_count,
                },
                "migrations": rows,
            });

            let human = render_status_human(&env_name, manifest_sha.as_deref(), &rows);
            emit_success(mode, cmd, data, human);
        }
        Err(err) => emit_migrate_api_error(mode, cmd, err),
    }
}

async fn run_diff(
    global: &GlobalCliContext,
    target: &MigrateTargetArgs,
    args: &MigrateDiffArgs,
    mode: UnifiedEmitMode,
) -> ! {
    let cmd = "migrate diff";
    let resolved = match resolve_migrate_target(global, target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, cmd, msg, class, code),
    };

    let headers = match build_migrate_headers(&target.env, target.role.as_deref(), None) {
        Ok(h) => h,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let env_name = target.env.trim().to_string();
    let path = format!("{}/migrations/diff", resolved.prefix);
    let mut query = vec![
        ("env", env_name.clone()),
        ("format", args.format.as_str().to_string()),
    ];
    if args.from_studio {
        query.push(("from_studio", "true".to_string()));
    }

    match resolved
        .client
        .get_json_with_query_and_headers(&path, &query, &headers)
        .await
    {
        Ok(remote_data) => {
            let diff_obj = remote_data.get("diff").unwrap_or(&remote_data);
            let content = extract_diff_content(diff_obj).unwrap_or_default();
            let ops_count = diff_obj
                .get("ops")
                .or_else(|| diff_obj.get("operations"))
                .and_then(Value::as_array)
                .map(Vec::len)
                .or_else(|| {
                    diff_obj
                        .get("ops_count")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                });
            let has_changes = diff_obj
                .get("has_changes")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    ops_count
                        .map(|n| n > 0)
                        .unwrap_or(!content.trim().is_empty())
                });
            let suggested_slug = diff_obj
                .get("slug")
                .or_else(|| diff_obj.get("suggested_slug"))
                .and_then(Value::as_str);

            let checksum = if content.is_empty() {
                None
            } else {
                Some(compute_migration_checksum(&content))
            };

            let auto_mode = args.write
                || args
                    .out
                    .as_deref()
                    .and_then(|p| p.to_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("auto"));

            let target_out_path: Option<PathBuf> = if !has_changes || content.trim().is_empty() {
                None
            } else if auto_mode {
                match next_diff_output_path(&args.dir, suggested_slug, args.format) {
                    Ok((_, _, p)) => Some(p),
                    Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
                }
            } else {
                args.out.clone()
            };

            if let Some(ref out_path) = target_out_path {
                if out_path.exists() && !args.force {
                    emit_failure(
                        mode,
                        cmd,
                        format!(
                            "refusing to overwrite existing file '{}' (pass --force to overwrite)",
                            out_path.display()
                        ),
                        FailureClass::Config,
                        EXIT_CONFIG,
                    );
                }
                if let Some(parent) = out_path.parent()
                    && !parent.as_os_str().is_empty()
                    && let Err(e) = fs::create_dir_all(parent)
                {
                    emit_failure(
                        mode,
                        cmd,
                        format!("failed to create directory '{}': {e}", parent.display()),
                        FailureClass::Config,
                        EXIT_CONFIG,
                    );
                }
                if let Err(e) = fs::write(out_path, &content) {
                    emit_failure(
                        mode,
                        cmd,
                        format!("failed to write '{}': {e}", out_path.display()),
                        FailureClass::Config,
                        EXIT_CONFIG,
                    );
                }
            }

            let mut out_json = remote_data.clone();
            if let Value::Object(ref mut map) = out_json {
                map.insert("environment".to_string(), json!(env_name));
                map.insert("format".to_string(), json!(args.format.as_str()));
                map.insert("has_changes".to_string(), json!(has_changes));
                if let Some(ref sha) = checksum {
                    map.insert("checksum_sha256".to_string(), json!(sha));
                }
                if let Some(ref p) = target_out_path {
                    map.insert("written_to".to_string(), json!(p.display().to_string()));
                }
            }

            let human = render_diff_human(
                &env_name,
                args.format,
                has_changes,
                &content,
                target_out_path.as_deref(),
                checksum.as_deref(),
                ops_count,
            );
            emit_success(mode, cmd, out_json, human);
        }
        Err(err) => emit_migrate_api_error(mode, cmd, err),
    }
}

async fn run_plan(
    global: &GlobalCliContext,
    target: &MigrateTargetArgs,
    args: &MigratePlanArgs,
    mode: UnifiedEmitMode,
) -> ! {
    let cmd = "migrate plan";
    let local_files = match discover_local_migrations(&args.dir) {
        Ok(files) => files,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    if local_files.is_empty() {
        emit_failure(
            mode,
            cmd,
            format!(
                "no migration files (.ems.toml or .ems.sql) found in '{}'. Run `enscrive migrate init` first.",
                args.dir.display()
            ),
            FailureClass::Config,
            EXIT_CONFIG,
        );
    }

    let resolved = match resolve_migrate_target(global, target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, cmd, msg, class, code),
    };

    let headers = match build_migrate_headers(&target.env, target.role.as_deref(), None) {
        Ok(h) => h,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let env_name = target.env.trim().to_string();
    let payload = build_migrations_request_body(&env_name, &local_files, None);
    let path = format!("{}/migrations/plan", resolved.prefix);

    match resolved
        .client
        .send_json_with_headers(Method::POST, &path, Some(payload), &headers)
        .await
    {
        Ok(data) => {
            let blocked = is_plan_blocked(&data);
            let human = render_plan_human(&env_name, &data);
            if blocked {
                match mode {
                    UnifiedEmitMode::Human => {
                        eprintln!("{human}");
                        std::process::exit(EXIT_FAILURE);
                    }
                    UnifiedEmitMode::RawJson => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&data).expect("serialize JSON")
                        );
                        std::process::exit(EXIT_FAILURE);
                    }
                    UnifiedEmitMode::EnvelopeJson => {
                        let reason = plan_block_summary(&data);
                        CliResponse::fail(cmd, reason, FailureClass::ApiError, EXIT_FAILURE)
                            .emit(OutputFormat::Json);
                    }
                }
            }
            emit_success(mode, cmd, data, human);
        }
        Err(err) => emit_migrate_api_error(mode, cmd, err),
    }
}

async fn run_up(
    global: &GlobalCliContext,
    target: &MigrateTargetArgs,
    args: &MigrateUpArgs,
    mode: UnifiedEmitMode,
) -> ! {
    let cmd = "migrate up";
    let local_files = match discover_local_migrations(&args.dir) {
        Ok(files) => files,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    if local_files.is_empty() {
        emit_failure(
            mode,
            cmd,
            format!(
                "no migration files (.ems.toml or .ems.sql) found in '{}'. Run `enscrive migrate init` first.",
                args.dir.display()
            ),
            FailureClass::Config,
            EXIT_CONFIG,
        );
    }

    let idempotency_key = match resolve_idempotency_key(args.idempotency_key.as_deref()) {
        Ok(k) => k,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let resolved = match resolve_migrate_target(global, target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, cmd, msg, class, code),
    };

    let headers =
        match build_migrate_headers(&target.env, target.role.as_deref(), Some(&idempotency_key)) {
            Ok(h) => h,
            Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
        };

    let env_name = target.env.trim().to_string();
    let payload = build_migrations_request_body(&env_name, &local_files, Some(&idempotency_key));
    let path = format!("{}/migrations/apply", resolved.prefix);

    match resolved
        .client
        .send_json_with_headers(Method::POST, &path, Some(payload), &headers)
        .await
    {
        Ok(mut data) => {
            if let Value::Object(ref mut map) = data {
                map.entry("idempotency_key".to_string())
                    .or_insert_with(|| json!(idempotency_key));
            }
            let human = render_apply_human(&env_name, &idempotency_key, &data);
            emit_success(mode, cmd, data, human);
        }
        Err(err) => emit_migrate_api_error(mode, cmd, err),
    }
}

async fn run_rollback(
    global: &GlobalCliContext,
    target: &MigrateTargetArgs,
    args: &MigrateRollbackArgs,
    mode: UnifiedEmitMode,
) -> ! {
    let cmd = "migrate rollback";
    let idempotency_key = match resolve_idempotency_key(args.idempotency_key.as_deref()) {
        Ok(k) => k,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let resolved = match resolve_migrate_target(global, target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, cmd, msg, class, code),
    };

    let headers =
        match build_migrate_headers(&target.env, target.role.as_deref(), Some(&idempotency_key)) {
            Ok(h) => h,
            Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
        };

    let env_name = target.env.trim().to_string();
    let payload = json!({
        "env": env_name,
        "environment": env_name,
        "to_version": args.to,
        "target_version": args.to,
        "idempotency_key": idempotency_key,
    });
    let path = format!("{}/migrations/rollback", resolved.prefix);

    match resolved
        .client
        .send_json_with_headers(Method::POST, &path, Some(payload), &headers)
        .await
    {
        Ok(data) => {
            let human = render_rollback_human(&env_name, args.to, &data);
            emit_success(mode, cmd, data, human);
        }
        Err(err) => emit_migrate_api_error(mode, cmd, err),
    }
}

fn build_migrations_request_body(
    env_name: &str,
    files: &[LocalMigrationFile],
    idempotency_key: Option<&str>,
) -> Value {
    let scripts: Vec<Value> = files
        .iter()
        .map(|f| {
            json!({
                "version": f.version,
                "slug": f.slug,
                "filename": f.filename,
                "format": f.format.as_str(),
                "checksum_sha256": f.checksum_sha256,
                "script": f.content,
                "content": f.content,
            })
        })
        .collect();

    let mut body = Map::new();
    body.insert("env".to_string(), json!(env_name));
    body.insert("environment".to_string(), json!(env_name));
    body.insert("scripts".to_string(), Value::Array(scripts.clone()));
    body.insert("migrations".to_string(), Value::Array(scripts));
    if let Some(key) = idempotency_key {
        body.insert("idempotency_key".to_string(), json!(key));
    }
    Value::Object(body)
}

// ---------------------------------------------------------------------------
// Human-readable Postgres-style table & report renderers
// ---------------------------------------------------------------------------

fn short_sha(sha: &str) -> String {
    let trimmed = sha.trim();
    if trimmed.len() <= 12 {
        trimmed.to_string()
    } else {
        trimmed.chars().take(12).collect()
    }
}

fn truncate_cell(s: &str, max_chars: usize) -> String {
    let single_line = s.replace(['\n', '\r', '\t'], " ");
    let count = single_line.chars().count();
    if count <= max_chars {
        single_line
    } else if max_chars > 1 {
        let mut out: String = single_line.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    } else {
        single_line.chars().take(max_chars).collect()
    }
}

/// Render a clean Postgres (`psql`) style aligned table (`Col A | Col B` with `------+------`).
pub fn render_postgres_table(
    headers: &[&str],
    rows: &[Vec<String>],
    max_col_width: usize,
) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let cols = headers.len();
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|h| h.chars().count().min(max_col_width))
        .collect();

    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            (0..cols)
                .map(|i| {
                    let raw = row.get(i).map(String::as_str).unwrap_or("");
                    let t = truncate_cell(raw, max_col_width);
                    let w = t.chars().count();
                    if w > widths[i] {
                        widths[i] = w;
                    }
                    t
                })
                .collect()
        })
        .collect();

    let mut out = String::new();
    // Header
    for (i, h) in headers.iter().enumerate() {
        if i == 0 {
            out.push(' ');
        } else {
            out.push_str(" | ");
        }
        let t = truncate_cell(h, max_col_width);
        let pad = widths[i].saturating_sub(t.chars().count());
        out.push_str(&t);
        if i + 1 < cols {
            for _ in 0..pad {
                out.push(' ');
            }
        }
    }
    out.push('\n');

    // Divider
    for (i, &w) in widths.iter().enumerate() {
        if i > 0 {
            out.push('+');
        }
        let dashes = w + 2;
        for _ in 0..dashes {
            out.push('-');
        }
    }
    out.push('\n');

    // Rows
    for row in &cells {
        for (i, cell) in row.iter().enumerate() {
            if i == 0 {
                out.push(' ');
            } else {
                out.push_str(" | ");
            }
            let pad = widths[i].saturating_sub(cell.chars().count());
            out.push_str(cell);
            if i + 1 < cols {
                for _ in 0..pad {
                    out.push(' ');
                }
            }
        }
        out.push('\n');
    }

    out.trim_end().to_string()
}

pub fn render_status_human(env: &str, manifest_sha: Option<&str>, rows: &[StatusRow]) -> String {
    let mut out = String::new();
    let _ = writeln!(&mut out, "Enscrive Migrations Status (env: {env})");
    if let Some(sha) = manifest_sha.filter(|s| !s.trim().is_empty()) {
        let _ = writeln!(&mut out, "Manifest SHA-256: {sha}");
    }

    if rows.is_empty() {
        let _ = writeln!(
            &mut out,
            "\nNo local or applied migrations found. Run `enscrive migrate init` to get started."
        );
        return out.trim_end().to_string();
    }

    let headers = [
        "Version",
        "Slug",
        "Format",
        "Status",
        "Checksum",
        "Re-Embed Cost",
        "Applied At",
    ];

    let table_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            vec![
                format!("{:04}", r.version),
                r.slug.clone(),
                r.format.clone(),
                r.status.as_str().to_string(),
                short_sha(&r.checksum_sha256),
                r.reembed_cost_usd.clone(),
                r.applied_at.clone().unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();

    out.push('\n');
    let _ = writeln!(
        &mut out,
        "{}",
        render_postgres_table(&headers, &table_rows, 40)
    );

    let applied = rows
        .iter()
        .filter(|r| r.status == MigrationStatusKind::Applied)
        .count();
    let pending = rows
        .iter()
        .filter(|r| r.status == MigrationStatusKind::Pending)
        .count();
    let drift: Vec<&StatusRow> = rows
        .iter()
        .filter(|r| r.status == MigrationStatusKind::ChecksumDrift)
        .collect();
    let missing = rows
        .iter()
        .filter(|r| r.status == MigrationStatusKind::MissingLocal)
        .count();

    let _ = writeln!(
        &mut out,
        "\nSummary: {} total | {} applied | {} pending | {} checksum_drift{}",
        rows.len(),
        applied,
        pending,
        drift.len(),
        if missing > 0 {
            format!(" | {missing} missing_local")
        } else {
            String::new()
        }
    );

    if !drift.is_empty() {
        let _ = writeln!(
            &mut out,
            "\nCHECKSUM_DRIFT DETECTED (fail-closed on plan/up):"
        );
        for row in drift {
            let exp = row
                .expected_checksum_sha256
                .as_deref()
                .map(short_sha)
                .unwrap_or_else(|| "-".to_string());
            let obs = row
                .local_checksum_sha256
                .as_deref()
                .map(short_sha)
                .unwrap_or_else(|| "-".to_string());
            let _ = writeln!(
                &mut out,
                "  - {:04}_{}: ledger={} vs local={}",
                row.version, row.slug, exp, obs
            );
        }
    }

    out.trim_end().to_string()
}

pub fn render_diff_human(
    env: &str,
    format: MigrationFormat,
    has_changes: bool,
    content: &str,
    written_to: Option<&Path>,
    checksum: Option<&str>,
    ops_count: Option<usize>,
) -> String {
    if !has_changes || content.trim().is_empty() {
        return format!("No uncaptured workspace or Studio changes in env '{env}'.");
    }

    if let Some(path) = written_to {
        let ops_str = ops_count
            .map(|n| format!("{n} op(s)"))
            .unwrap_or_else(|| "generated".to_string());
        let sha = checksum.unwrap_or("-");
        return format!(
            "Exported Migration Diff ({})\n\
             Environment: {env}\n\
             Operations:  {ops_str}\n\
             Written To:  {}\n\
             SHA-256:     {sha}",
            format.as_str(),
            path.display()
        );
    }

    content.trim_end().to_string()
}

pub fn render_plan_human(env: &str, data: &Value) -> String {
    let plan = data.get("plan").unwrap_or(data);
    let blocked = is_plan_blocked(data);
    let verdict = if blocked { "BLOCKED" } else { "READY" };

    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "Enscrive Migration Plan (env: {env})  [{verdict}]"
    );

    if let Some(before) = plan
        .get("manifest_sha256_before")
        .or_else(|| plan.get("manifest_sha256_current"))
        .or_else(|| plan.get("current_manifest_sha256"))
        .and_then(Value::as_str)
    {
        if let Some(after) = plan
            .get("manifest_sha256_after")
            .or_else(|| plan.get("projected_manifest_sha256"))
            .and_then(Value::as_str)
        {
            let _ = writeln!(
                &mut out,
                "Manifest SHA-256: {} -> {}",
                short_sha(before),
                short_sha(after)
            );
        } else {
            let _ = writeln!(&mut out, "Manifest SHA-256: {}", short_sha(before));
        }
    }

    // Pending migrations & structural ops
    let ops = collect_plan_ops(plan);
    if ops.is_empty() {
        let _ = writeln!(
            &mut out,
            "\nStructural Ops: none (environment is up to date)"
        );
    } else {
        let _ = writeln!(&mut out, "\nStructural Ops ({}):", ops.len());
        let headers = ["Migration", "Op", "Target", "Detail", "Reversible"];
        let _ = writeln!(&mut out, "{}", render_postgres_table(&headers, &ops, 56));
    }

    // Categorize structured `errors` from MigrationPlanReport (if present)
    let mut seal_violations = extract_string_or_obj_list(
        plan,
        &[
            "base_seal_violations",
            "seal_violations",
            "base_model_violations",
        ],
    );
    let mut secret_blocks = extract_string_or_obj_list(
        plan,
        &["secret_hygiene_errors", "secret_violations", "lint_errors"],
    );
    let mut other_blocking_errors: Vec<String> = Vec::new();
    if let Some(errs) = plan.get("errors").and_then(Value::as_array) {
        for err in errs {
            let code = err.get("code").and_then(Value::as_str).unwrap_or("");
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("blocking plan error")
                .to_string();
            match code {
                "base_model_immutable" | "base_role_immutable" => seal_violations.push(msg),
                "secret_hygiene_750" => secret_blocks.push(msg),
                "" => other_blocking_errors.push(msg),
                c => other_blocking_errors.push(format!("[{c}] {msg}")),
            }
        }
    }

    // enscrive-base seal check
    let seal_ok = plan
        .get("base_seal_ok")
        .or_else(|| plan.get("enscrive_base_seal_ok"))
        .and_then(Value::as_bool)
        .unwrap_or(seal_violations.is_empty());

    let _ = writeln!(
        &mut out,
        "\nenscrive-base Seal Check: {}",
        if seal_ok && seal_violations.is_empty() {
            "PASSED (immutable base models intact)"
        } else {
            "FAILED (base_model_immutable)"
        }
    );
    for v in &seal_violations {
        let _ = writeln!(&mut out, "  [BLOCK] {v}");
    }

    // #750 secret hygiene & GDPR PII lint
    let pii_warnings =
        extract_string_or_obj_list(plan, &["pii_warnings", "lint_warnings", "warnings"]);
    let secret_ok = plan
        .get("secret_hygiene_ok")
        .and_then(Value::as_bool)
        .unwrap_or(secret_blocks.is_empty());

    if secret_ok && secret_blocks.is_empty() && pii_warnings.is_empty() {
        let _ = writeln!(
            &mut out,
            "#750 / PII Lint:          CLEAN (0 errors, 0 warnings)"
        );
    } else {
        let _ = writeln!(
            &mut out,
            "#750 / PII Lint:          {} error(s), {} warning(s)",
            secret_blocks.len(),
            pii_warnings.len()
        );
        for err in &secret_blocks {
            let _ = writeln!(&mut out, "  [BLOCK #750] {err}");
        }
        for warn in &pii_warnings {
            let _ = writeln!(&mut out, "  [WARN PII]   {warn}");
        }
    }

    if !other_blocking_errors.is_empty() {
        let _ = writeln!(
            &mut out,
            "\nBlocking Errors ({}):",
            other_blocking_errors.len()
        );
        for err in &other_blocking_errors {
            let _ = writeln!(&mut out, "  [BLOCK] {err}");
        }
    }

    // Exact i128 picodollar re-embed cost estimate
    let est_tokens = plan
        .get("estimated_reembed_tokens")
        .or_else(|| plan.get("total_estimated_reembed_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let est_pico_val = plan
        .get("estimated_reembed_pico")
        .or_else(|| plan.get("total_estimated_reembed_pico"));
    let (est_pico_raw, est_usd) = match parse_pico_value(est_pico_val) {
        Ok(Some(p)) => (p.to_string(), format_pico_usd(p)),
        Ok(None) => ("0".to_string(), format_pico_usd(0)),
        Err(_) => ("INVALID".to_string(), "INVALID_PICO".to_string()),
    };

    let _ = writeln!(&mut out, "\nRe-Embed Estimate:");
    let _ = writeln!(&mut out, "  Estimated Tokens: {est_tokens}");
    let _ = writeln!(
        &mut out,
        "  Estimated Cost:   {est_usd} ({est_pico_raw} pico)"
    );

    out.trim_end().to_string()
}

pub fn render_apply_human(env: &str, idempotency_key: &str, data: &Value) -> String {
    let res = data.get("result").unwrap_or(data);
    let applied = res
        .get("applied_entries")
        .or_else(|| res.get("applied"))
        .or_else(|| res.get("applied_migrations"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let replayed = res
        .get("idempotent_replay")
        .or_else(|| res.get("replayed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let before = res
        .get("manifest_sha256_before")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let after = res
        .get("manifest_sha256_after")
        .or_else(|| res.get("manifest_sha256"))
        .and_then(Value::as_str)
        .unwrap_or("-");

    let est_tokens = res
        .get("estimated_reembed_tokens")
        .or_else(|| res.get("total_estimated_reembed_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let est_pico_val = res
        .get("estimated_reembed_pico")
        .or_else(|| res.get("total_estimated_reembed_pico"));
    let (est_pico_raw, est_usd) = match parse_pico_value(est_pico_val) {
        Ok(Some(p)) => (p.to_string(), format_pico_usd(p)),
        Ok(None) => ("0".to_string(), format_pico_usd(0)),
        Err(_) => ("INVALID".to_string(), "INVALID_PICO".to_string()),
    };

    let mut out = String::new();
    let tag = if replayed {
        "IDEMPOTENT REPLAY"
    } else if applied.is_empty() {
        "UP TO DATE"
    } else {
        "APPLIED"
    };

    let _ = writeln!(&mut out, "Enscrive Migrations Apply (env: {env})  [{tag}]");
    let _ = writeln!(&mut out, "Idempotency-Key:  {idempotency_key}");
    let _ = writeln!(
        &mut out,
        "Manifest SHA-256: {} -> {}",
        short_sha(before),
        short_sha(after)
    );
    let _ = writeln!(
        &mut out,
        "Re-Embed Estimate: {est_usd} ({est_pico_raw} pico, {est_tokens} tokens)"
    );

    if applied.is_empty() {
        let _ = writeln!(&mut out, "\n0 pending migrations applied.");
    } else {
        let headers = ["Version", "Slug", "Format", "Checksum", "Re-Embed Cost"];
        let rows: Vec<Vec<String>> = applied
            .iter()
            .map(|m| {
                let ver = extract_version(m)
                    .map(|v| format!("{v:04}"))
                    .unwrap_or_else(|| "-".to_string());
                let slug = m
                    .get("slug")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let fmt = normalize_display_format(
                    m.get("format").and_then(Value::as_str).unwrap_or("-"),
                );
                let sha = m
                    .get("checksum_sha256")
                    .or_else(|| m.get("checksum"))
                    .and_then(Value::as_str)
                    .map(short_sha)
                    .unwrap_or_else(|| "-".to_string());
                let cost = format_pico_field_or(
                    m.get("estimated_reembed_pico")
                        .or_else(|| m.get("reembed_cost_pico")),
                    "$0.000000",
                );
                vec![ver, slug, fmt, sha, cost]
            })
            .collect();
        out.push('\n');
        let _ = writeln!(&mut out, "{}", render_postgres_table(&headers, &rows, 40));
    }

    let warnings = extract_string_or_obj_list(res, &["warnings", "pii_warnings"]);
    if !warnings.is_empty() {
        out.push_str("\nWarnings:\n");
        for w in warnings {
            let _ = writeln!(&mut out, "  [WARN] {w}");
        }
    }

    out.trim_end().to_string()
}

pub fn render_rollback_human(env: &str, to_version: u64, data: &Value) -> String {
    let rb = data
        .get("result")
        .or_else(|| data.get("rollback"))
        .unwrap_or(data);
    let rolled_back = rb
        .get("rolled_back_entries")
        .or_else(|| rb.get("rolled_back"))
        .or_else(|| rb.get("rolled_back_migrations"))
        .or_else(|| rb.get("versions"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let before = rb.get("manifest_sha256_before").and_then(Value::as_str);
    let restored = rb
        .get("restored_manifest_sha256")
        .or_else(|| rb.get("manifest_sha256_after"))
        .or_else(|| rb.get("manifest_sha256"))
        .and_then(Value::as_str)
        .unwrap_or("-");

    let current_version = rb
        .get("current_version")
        .or_else(|| rb.get("target_version"))
        .or_else(|| rb.get("to_version"))
        .and_then(Value::as_u64)
        .unwrap_or(to_version);

    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "Enscrive Migrations Rollback (env: {env}, target: {to_version:04})"
    );
    let _ = writeln!(&mut out, "Current Version:           {current_version:04}");
    if let Some(prev) = before {
        let _ = writeln!(
            &mut out,
            "Restored Manifest SHA-256: {} -> {}",
            short_sha(prev),
            short_sha(restored)
        );
    } else {
        let _ = writeln!(&mut out, "Restored Manifest SHA-256: {restored}");
    }

    if rolled_back.is_empty() {
        let _ = writeln!(&mut out, "\nNo migrations needed rollback.");
    } else {
        let headers = ["Version", "Slug", "Status", "Rolled Back At"];
        let rows: Vec<Vec<String>> = rolled_back
            .iter()
            .map(|m| {
                if let Some(v) = m.as_u64() {
                    return vec![
                        format!("{v:04}"),
                        "-".to_string(),
                        "ROLLED_BACK".to_string(),
                        "-".to_string(),
                    ];
                }
                let ver = extract_version(m)
                    .map(|v| format!("{v:04}"))
                    .unwrap_or_else(|| "-".to_string());
                let slug = m
                    .get("slug")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let status = m
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("rolled_back")
                    .to_ascii_uppercase();
                let ts = m
                    .get("rolled_back_at")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                vec![ver, slug, status, ts]
            })
            .collect();
        out.push('\n');
        let _ = writeln!(&mut out, "{}", render_postgres_table(&headers, &rows, 40));
    }

    out.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// Response extraction helpers
// ---------------------------------------------------------------------------

fn extract_manifest_sha(data: &Value) -> Option<String> {
    for key in [
        "manifest_sha256",
        "current_manifest_sha256",
        "manifest_sha",
        "manifest_hash",
    ] {
        if let Some(s) = data.get(key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_string());
        }
    }
    None
}

fn extract_diff_content(data: &Value) -> Option<String> {
    for key in [
        "content",
        "source_script",
        "script",
        "source",
        "migration_source",
        "toml",
        "ddl",
    ] {
        if let Some(s) = data.get(key).and_then(Value::as_str) {
            return Some(s.to_string());
        }
    }
    None
}

fn collect_plan_ops(plan: &Value) -> Vec<Vec<String>> {
    let mut rows = Vec::new();

    if let Some(ops) = plan
        .get("ops")
        .or_else(|| plan.get("operations"))
        .and_then(Value::as_array)
    {
        for op in ops {
            rows.push(format_plan_op_row(None, op));
        }
        return rows;
    }

    if let Some(migs) = plan
        .get("items")
        .or_else(|| plan.get("pending"))
        .or_else(|| plan.get("migrations"))
        .and_then(Value::as_array)
    {
        for m in migs {
            let label = match (extract_version(m), m.get("slug").and_then(Value::as_str)) {
                (Some(v), Some(s)) => format!("{v:04}_{s}"),
                (Some(v), None) => format!("{v:04}"),
                (None, Some(s)) => s.to_string(),
                (None, None) => "-".to_string(),
            };
            let reversible = m
                .get("reversible")
                .and_then(Value::as_bool)
                .map(|b| if b { "yes" } else { "no" })
                .unwrap_or("yes");
            let disposition = m
                .get("disposition")
                .and_then(Value::as_str)
                .unwrap_or("pending");

            if let Some(m_ops) = m
                .get("ops")
                .or_else(|| m.get("operations"))
                .and_then(Value::as_array)
            {
                for op in m_ops {
                    rows.push(format_plan_op_row(Some(&label), op));
                }
            } else if let Some(diffs) = m.get("structural_diff").and_then(Value::as_array)
                && !diffs.is_empty()
            {
                for line in diffs {
                    if let Some(summary) = line.as_str() {
                        rows.push(vec![
                            label.clone(),
                            disposition.to_string(),
                            "-".to_string(),
                            summary.to_string(),
                            reversible.to_string(),
                        ]);
                    }
                }
            }
        }
    }

    rows
}

fn format_plan_op_row(migration_label: Option<&str>, op: &Value) -> Vec<String> {
    let mig = migration_label
        .map(str::to_string)
        .or_else(|| {
            op.get("migration")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| extract_version(op).map(|v| format!("{v:04}")))
        .unwrap_or_else(|| "-".to_string());

    let kind = op
        .get("op")
        .or_else(|| op.get("kind"))
        .or_else(|| op.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("-")
        .to_string();

    let target = op
        .get("target")
        .or_else(|| op.get("target_schema"))
        .or_else(|| op.get("corpus_id"))
        .or_else(|| op.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("-")
        .to_string();

    let detail = op
        .get("summary")
        .or_else(|| op.get("detail"))
        .or_else(|| op.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let reversible = op
        .get("reversible")
        .or_else(|| op.get("has_down"))
        .and_then(Value::as_bool)
        .map(|b| if b { "yes" } else { "no" })
        .unwrap_or("yes")
        .to_string();

    vec![mig, kind, target, detail, reversible]
}

fn extract_string_or_obj_list(obj: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for key in keys {
        if let Some(arr) = obj.get(*key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    out.push(s.to_string());
                } else if let Some(msg) = item.get("message").and_then(Value::as_str) {
                    let code = item
                        .get("code")
                        .or_else(|| item.get("rule"))
                        .and_then(Value::as_str);
                    if let Some(c) = code {
                        out.push(format!("[{c}] {msg}"));
                    } else {
                        out.push(msg.to_string());
                    }
                } else if !item.is_null() {
                    out.push(item.to_string());
                }
            }
        }
    }
    out
}

fn is_plan_blocked(data: &Value) -> bool {
    let plan = data.get("plan").unwrap_or(data);
    if plan.get("blocked").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    if plan.get("can_apply").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if plan.get("ok").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if plan
        .get("base_seal_ok")
        .or_else(|| plan.get("enscrive_base_seal_ok"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return true;
    }
    if plan.get("secret_hygiene_ok").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if plan.get("checksum_ok").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if plan
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return true;
    }
    let seal_violations = extract_string_or_obj_list(
        plan,
        &[
            "base_seal_violations",
            "seal_violations",
            "base_model_violations",
        ],
    );
    let secret_blocks = extract_string_or_obj_list(
        plan,
        &["secret_hygiene_errors", "secret_violations", "lint_errors"],
    );
    !seal_violations.is_empty() || !secret_blocks.is_empty()
}

fn plan_block_summary(data: &Value) -> String {
    let plan = data.get("plan").unwrap_or(data);
    let mut reasons = Vec::new();
    reasons.extend(extract_string_or_obj_list(
        plan,
        &[
            "errors",
            "base_seal_violations",
            "seal_violations",
            "base_model_violations",
        ],
    ));
    reasons.extend(extract_string_or_obj_list(
        plan,
        &["secret_hygiene_errors", "secret_violations", "lint_errors"],
    ));
    if reasons.is_empty() {
        plan.get("message")
            .or_else(|| plan.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("migration plan blocked by safety gate")
            .to_string()
    } else {
        format!("migration plan blocked: {}", reasons.join("; "))
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_pico_usd_exact_i128_zero_float_drift() {
        assert_eq!(format_pico_usd(0), "$0.000000");
        assert_eq!(format_pico_usd(-6_942_500_000_000), "-$6.942500");
        assert_eq!(format_pico_usd(6_942_500_000_000), "$6.942500");
        assert_eq!(format_pico_usd(1_000_000_000_000), "$1.000000");
        assert_eq!(format_pico_usd(500_000_000), "$0.000500");
        assert_eq!(format_pico_usd(1), "$0.000000000001");
        assert_eq!(format_pico_usd(-1), "-$0.000000000001");
        assert_eq!(format_pico_usd(1_234_567_890_123), "$1.234567890123");
        // Verify i128::MIN never panics on abs()
        let min_str = format_pico_usd(i128::MIN);
        assert!(min_str.starts_with("-$170141183460469231731687303."));
    }

    #[test]
    fn parse_pico_value_accepts_strings_and_integers_rejects_floats() {
        assert_eq!(parse_pico_value(None).unwrap(), None);
        assert_eq!(parse_pico_value(Some(&json!(null))).unwrap(), None);
        assert_eq!(
            parse_pico_value(Some(&json!("-6942500000000"))).unwrap(),
            Some(-6_942_500_000_000)
        );
        assert_eq!(parse_pico_value(Some(&json!(0))).unwrap(), Some(0));
        assert_eq!(
            parse_pico_value(Some(&json!(42_000_000))).unwrap(),
            Some(42_000_000)
        );
        // Reject float to prevent IEEE-754 drift
        assert!(parse_pico_value(Some(&json!(1.25))).is_err());
        assert!(parse_pico_value(Some(&json!("not-a-number"))).is_err());
    }

    #[test]
    fn parse_migration_filename_handles_toml_ddl_and_invalid_names() {
        assert_eq!(
            parse_migration_filename("0001_init_domain.ems.toml"),
            Some(Ok((1, "init_domain".to_string(), MigrationFormat::Toml)))
        );
        assert_eq!(
            parse_migration_filename("0002_support_knowledge_and_voice_v2.ems.sql"),
            Some(Ok((
                2,
                "support_knowledge_and_voice_v2".to_string(),
                MigrationFormat::Ddl
            )))
        );
        // Non-migration files ignored
        assert_eq!(parse_migration_filename("README.md"), None);
        assert_eq!(parse_migration_filename(".gitkeep"), None);
        // Malformed migration files rejected
        assert!(
            parse_migration_filename("badname.ems.toml")
                .unwrap()
                .is_err()
        );
        assert!(
            parse_migration_filename("0000_zero.ems.toml")
                .unwrap()
                .is_err()
        );
        assert!(parse_migration_filename("0001_.ems.sql").unwrap().is_err());
        assert!(
            parse_migration_filename("abc_slug.ems.toml")
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn discover_sorts_numerically_and_rejects_duplicate_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        fs::write(dir.join("0010_ten.ems.toml"), "version = 10\n").unwrap();
        fs::write(dir.join("0002_two.ems.sql"), "-- two\n").unwrap();
        fs::write(dir.join("0001_one.ems.toml"), "version = 1\n").unwrap();
        fs::write(dir.join("README.md"), "ignored").unwrap();

        let found = discover_local_migrations(dir).unwrap();
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].version, 1);
        assert_eq!(found[0].format, MigrationFormat::Toml);
        assert_eq!(found[1].version, 2);
        assert_eq!(found[1].format, MigrationFormat::Ddl);
        assert_eq!(found[2].version, 10);
        assert_eq!(found[0].checksum_sha256.len(), 64);
        assert_eq!(
            found[0].checksum_sha256,
            compute_migration_checksum("version = 1\n")
        );

        // Duplicate version 0002 fails closed
        fs::write(dir.join("0002_conflict.ems.toml"), "version = 2\n").unwrap();
        let err = discover_local_migrations(dir).unwrap_err();
        assert!(err.contains("duplicate migration version 0002"), "{err}");
    }

    #[test]
    fn checksum_is_deterministic_and_sensitive_to_single_byte_tamper() {
        let orig = "version = 1\nslug = \"init_domain\"\n";
        let tampered = "version = 1\nslug = \"init_domain \"\n";
        let c1 = compute_migration_checksum(orig);
        let c2 = compute_migration_checksum(orig);
        let c3 = compute_migration_checksum(tampered);

        assert_eq!(c1, c2);
        assert_ne!(c1, c3);
        assert_eq!(c1.len(), 64);
        assert!(
            c1.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn scaffold_init_and_new_increment_and_refuse_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("enscrive/migrations");

        // Init creates directory + 0001_init_domain.ems.toml
        let r1 = scaffold_init_dir(&dir, false).unwrap();
        assert_eq!(r1.version, 1);
        assert_eq!(r1.filename, "0001_init_domain.ems.toml");
        assert!(r1.path.exists());
        assert!(r1.dir_created);
        let starter = fs::read_to_string(&r1.path).unwrap();
        assert!(starter.contains(".ems.sql"));
        assert!(starter.contains("version = 1"));

        // Second init without --force refuses overwrite
        let err = scaffold_init_dir(&dir, false).unwrap_err();
        assert!(err.contains("already exists"), "{err}");

        // Init with --force succeeds
        let r1_force = scaffold_init_dir(&dir, true).unwrap();
        assert_eq!(r1_force.checksum_sha256, r1.checksum_sha256);

        // `new` in TOML format -> 0002
        let r2 =
            scaffold_new_migration(&dir, "add-customer-sla", MigrationFormat::Toml, None).unwrap();
        assert_eq!(r2.version, 2);
        assert_eq!(r2.slug, "add_customer_sla");
        assert_eq!(r2.filename, "0002_add_customer_sla.ems.toml");
        let c2 = fs::read_to_string(&r2.path).unwrap();
        assert!(c2.contains("version = 2"));
        assert!(c2.contains("slug = \"add_customer_sla\""));

        // `new` in DDL format -> 0003
        let r3 = scaffold_new_migration(
            &dir,
            "voice_v2_upgrade",
            MigrationFormat::Ddl,
            Some("Upgrade support KB voice to v2"),
        )
        .unwrap();
        assert_eq!(r3.version, 3);
        assert_eq!(r3.filename, "0003_voice_v2_upgrade.ems.sql");
        let c3 = fs::read_to_string(&r3.path).unwrap();
        assert!(c3.contains("-- 0003_voice_v2_upgrade.ems.sql"));
        assert!(c3.contains("Upgrade support KB voice to v2"));
        assert!(c3.contains("BIND CORPUS"));
    }

    #[test]
    fn reconcile_status_detects_applied_pending_and_checksum_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let m1_text = "version = 1\nslug = \"init_domain\"\n";
        let m2_orig = "-- original v2\n";
        let m2_tampered = "-- TAMPERED v2\n";
        let m3_text = "version = 3\nslug = \"pending_voice\"\n";

        fs::write(dir.join("0001_init_domain.ems.toml"), m1_text).unwrap();
        fs::write(dir.join("0002_support_kb.ems.sql"), m2_tampered).unwrap();
        fs::write(dir.join("0003_pending_voice.ems.toml"), m3_text).unwrap();

        let local = discover_local_migrations(dir).unwrap();
        let remote = vec![
            json!({
                "version": 1,
                "slug": "init_domain",
                "format": "toml",
                "status": "applied",
                "checksum_sha256": compute_migration_checksum(m1_text),
                "estimated_reembed_pico": "0",
                "applied_at": "2026-12-08T10:00:00Z"
            }),
            json!({
                "version": 2,
                "slug": "support_kb",
                "format": "ddl",
                "status": "applied",
                "checksum_sha256": compute_migration_checksum(m2_orig),
                "estimated_reembed_pico": "6942500000000",
                "applied_at": "2026-12-08T11:00:00Z"
            }),
        ];

        let rows = reconcile_status_rows(&local, &remote);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].status, MigrationStatusKind::Applied);
        assert_eq!(rows[0].reembed_cost_usd, "$0.000000");

        assert_eq!(rows[1].status, MigrationStatusKind::ChecksumDrift);
        assert_eq!(rows[1].reembed_cost_usd, "$6.942500");
        assert_eq!(
            rows[1].expected_checksum_sha256.as_deref(),
            Some(compute_migration_checksum(m2_orig).as_str())
        );
        assert_eq!(
            rows[1].local_checksum_sha256.as_deref(),
            Some(compute_migration_checksum(m2_tampered).as_str())
        );

        assert_eq!(rows[2].status, MigrationStatusKind::Pending);
        assert_eq!(rows[2].reembed_cost_usd, "-");

        let rendered = render_status_human("dev", Some("abcdef1234567890"), &rows);
        assert!(rendered.contains("Version | Slug"));
        assert!(rendered.contains("APPLIED"));
        assert!(rendered.contains("CHECKSUM_DRIFT"));
        assert!(rendered.contains("PENDING"));
        assert!(rendered.contains("$6.942500"));
        assert!(rendered.contains("CHECKSUM_DRIFT DETECTED"));
    }

    #[test]
    fn normalize_slug_rejects_traversal_and_normalizes_hyphens() {
        assert_eq!(normalize_slug("add-support-kb").unwrap(), "add_support_kb");
        assert_eq!(normalize_slug("Voice_V2").unwrap(), "voice_v2");
        assert!(normalize_slug("").is_err());
        assert!(normalize_slug("../escape").is_err());
        assert!(normalize_slug("a/b").is_err());
        assert!(normalize_slug("bad?query").is_err());
        assert!(normalize_slug("___").is_err());
    }

    #[test]
    fn idempotency_key_generates_valid_uuid_v4_and_validates_explicit_uuid() {
        let generated = resolve_idempotency_key(None).unwrap();
        let parsed = uuid::Uuid::parse_str(&generated).expect("must be valid UUID");
        assert_eq!(parsed.get_version_num(), 4);

        let explicit = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(resolve_idempotency_key(Some(explicit)).unwrap(), explicit);
        assert!(resolve_idempotency_key(Some("not-a-uuid")).is_err());
        assert!(resolve_idempotency_key(Some("   ")).is_err());
    }

    #[test]
    fn format_migrate_api_error_handles_403_capability_denied_and_409_checksum_mismatch() {
        let cap_err = ApiError::Http4xx {
            status: 403,
            code: None,
            message: "missing required capability: env.prod.promote".to_string(),
            body: json!({
                "error": "capability_denied",
                "required_capability": "env.prod.promote",
                "message": "missing required capability: env.prod.promote"
            }),
        };
        let (msg, class, exit) = format_migrate_api_error(&cap_err).unwrap();
        assert_eq!(class, FailureClass::ApiError);
        assert_eq!(exit, EXIT_FAILURE);
        assert!(msg.contains("capability_denied"), "{msg}");
        assert!(msg.contains("env.prod.promote"), "{msg}");
        assert!(msg.contains("--role"), "{msg}");
        assert!(!msg.contains("--issue-key"), "{msg}");

        let drift_err = ApiError::Http4xx {
            status: 409,
            code: Some("checksum_mismatch".to_string()),
            message: "migration 0001 checksum diverged from applied ledger".to_string(),
            body: json!({
                "error": "checksum_mismatch",
                "version": 1,
                "expected_checksum_sha256": "111111111111aaaa",
                "observed_checksum_sha256": "222222222222bbbb",
                "message": "migration 0001 checksum diverged from applied ledger"
            }),
        };
        let (msg, _, _) = format_migrate_api_error(&drift_err).unwrap();
        assert!(msg.contains("checksum_mismatch"), "{msg}");
        assert!(msg.contains("version 0001"), "{msg}");
        assert!(msg.contains("expected=111111111111"), "{msg}");
        assert!(msg.contains("observed=222222222222"), "{msg}");
    }
}
