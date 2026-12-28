//! Unified human & agent CLI command surface for:
//! - `enscrive ql` (EnscriveQL Gear 1 deterministic + opt-in Gear 2 `INFER(...)` + `EXPLAIN`)
//! - `enscrive env` (Environments, diff, Git-shaped CI promotions, atomic rollback, GDPR Semantic Twins)
//! - `enscrive pack` (Domain Packs list, portable export, idempotent import)
//! - `enscrive workflow` (Visual/executable DAG workflows, runs, Approval Gates)
//!
//! Seamlessly targets either the cloud/self-managed Enscrive API (`/v1/*`)
//! or a local Enscrive Canvas Studio server (`--canvas` / `--canvas-url`, `/api/canvas/*`).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::client::{ApiError, EnscriveClient};
use crate::local;
use crate::output::{
    CliResponse, EXIT_CONFIG, EXIT_CONFIRMATION_REQUIRED, EXIT_FAILURE, EXIT_SUCCESS, FailureClass,
    OutputFormat,
};

pub const DEFAULT_CANVAS_URL: &str = "http://127.0.0.1:4173";

// ---------------------------------------------------------------------------
// Shared target & output flags
// ---------------------------------------------------------------------------

/// Shared connection and output flags for `ql`, `env`, `pack`, and `workflow`.
#[derive(Args, Debug, Clone, Default)]
pub struct UnifiedTargetArgs {
    /// Target environment slug or id (forwarded via X-Enscrive-Environment)
    #[arg(long = "env", global = true)]
    pub env: Option<String>,

    /// Target the local Enscrive Canvas Studio server (/api/canvas/*)
    #[arg(long = "canvas", global = true)]
    pub canvas: bool,

    /// Custom Enscrive Canvas Studio base URL (implies --canvas; default http://127.0.0.1:4173)
    #[arg(long = "canvas-url", env = "ENSCRIVE_CANVAS_URL", hide_env_values = true, global = true)]
    pub canvas_url: Option<String>,

    /// Emit raw JSON instead of formatted terminal output
    #[arg(long = "json", global = true)]
    pub json: bool,
}

impl UnifiedTargetArgs {
    pub fn is_canvas_mode(&self) -> bool {
        self.canvas || self.canvas_url.is_some()
    }

    pub fn resolved_canvas_url(&self) -> String {
        self.canvas_url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CANVAS_URL.to_string())
    }
}

/// Global CLI context passed from `main()` into unified command handlers.
#[derive(Debug, Clone)]
pub struct GlobalCliContext {
    pub profile: Option<String>,
    pub endpoint: Option<String>,
    pub api_url: Option<String>,
    pub api_key: Option<String>,
    pub embedding_provider_key: Option<String>,
    pub output_format: OutputFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnifiedEmitMode {
    Human,
    RawJson,
    EnvelopeJson,
}

impl UnifiedEmitMode {
    pub fn resolve(global_fmt: OutputFormat, raw_json_flag: bool) -> Self {
        match global_fmt {
            OutputFormat::Json => Self::EnvelopeJson,
            OutputFormat::Human if raw_json_flag => Self::RawJson,
            OutputFormat::Human => Self::Human,
        }
    }

    pub fn as_output_format(self) -> OutputFormat {
        match self {
            Self::Human => OutputFormat::Human,
            Self::RawJson | Self::EnvelopeJson => OutputFormat::Json,
        }
    }
}

struct ResolvedTarget {
    client: EnscriveClient,
    prefix: &'static str,
    canvas_mode: bool,
}

fn resolve_target(
    global: &GlobalCliContext,
    target: &UnifiedTargetArgs,
) -> Result<ResolvedTarget, (String, FailureClass, i32)> {
    if target.is_canvas_mode() {
        let base_url = target.resolved_canvas_url();
        let api_key = global.api_key.clone().unwrap_or_default();
        let client = EnscriveClient::new(base_url, api_key, global.embedding_provider_key.clone());
        return Ok(ResolvedTarget {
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
             or pass --canvas to query local Canvas Studio."
                    .to_string(),
                FailureClass::Config,
                EXIT_CONFIG,
            )
        })?;

    let client = EnscriveClient::new(ctx.endpoint, api_key, global.embedding_provider_key.clone());
    Ok(ResolvedTarget {
        client,
        prefix: "/v1",
        canvas_mode: false,
    })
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

fn emit_api_error(mode: UnifiedEmitMode, cmd: &str, err: ApiError, is_ql: bool) -> ! {
    if is_ql
        && let ApiError::Http4xx {
            status: 402,
            ref body,
            ..
        } = err
    {
        let est = extract_pico_display(body.get("estimated_cost_pico"));
        let msg = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("INFER(...) requires explicit Gear 2 opt-in");
        let full = format!(
            "{msg} (estimated cost: {est} pico). Preview at 0 pico with `--explain`, \
             or re-run with `--allow-infer` to authorize Gear 2 execution."
        );
        emit_failure(
            mode,
            cmd,
            full,
            FailureClass::ConfirmationRequired,
            EXIT_CONFIRMATION_REQUIRED,
        );
    }

    let resp = crate::request_failure(cmd, err);
    resp.emit(mode.as_output_format())
}

// ---------------------------------------------------------------------------
// Deterministic Idempotency-Key & validation helpers
// ---------------------------------------------------------------------------

/// Compute a deterministic SHA-256 `Idempotency-Key` for `enscrive ql --allow-infer`.
pub fn deterministic_ql_idempotency_key(query: &str, env: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"enscrive-ql:v1\n");
    hasher.update(env.unwrap_or("default").trim().as_bytes());
    hasher.update(b"\n");
    hasher.update(query.trim().as_bytes());
    let digest = hasher.finalize();
    format!("eql-{}", encode_hex(&digest))
}

/// Compute a deterministic SHA-256 `Idempotency-Key` for metered Gear 2 `clone-twin`.
pub fn deterministic_clone_twin_idempotency_key(
    from: &str,
    to: &str,
    gear: u8,
    k_min: usize,
    count: usize,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"enscrive-clone-twin:v1\n");
    hasher.update(from.trim().as_bytes());
    hasher.update(b"->");
    hasher.update(to.trim().as_bytes());
    hasher.update(format!("\ngear={gear}\nk_min={k_min}\ncount={count}").as_bytes());
    let digest = hasher.finalize();
    format!("twin-{}", encode_hex(&digest))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_hex(&hasher.finalize())
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Reject empty or unsafe path segments before interpolating into URL paths.
pub fn validate_path_segment(label: &str, value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(format!(
            "invalid {label} '{trimmed}': must be a single path segment without '/', '..', '?', '#', or whitespace"
        ));
    }
    Ok(trimmed.to_string())
}

fn base_headers(env: Option<&str>) -> Vec<(&'static str, String)> {
    let mut headers = Vec::new();
    if let Some(env_name) = env.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("X-Enscrive-Environment", env_name.to_string()));
    }
    headers
}

// ---------------------------------------------------------------------------
// 1. `enscrive ql`
// ---------------------------------------------------------------------------

/// Arguments for `enscrive ql`.
#[derive(Args, Debug, Clone)]
pub struct QlArgs {
    /// Read-only EnscriveQL statement (SELECT / FROM / FOLLOW / NEURAL_MATCH; INFER in Studio only)
    pub query: String,

    /// Preview execution plan and exact picodollar cost at 0 pico without executing
    #[arg(long)]
    pub explain: bool,

    /// Explicitly opt in to metered Gear 2 INFER(...) shadow columns (Studio only; defaults to Gear 1)
    #[arg(long = "allow-infer")]
    pub allow_infer: bool,

    /// Idempotency-Key header (auto-derived via SHA-256 of query + env when --allow-infer is set)
    #[arg(long = "idempotency-key")]
    pub idempotency_key: Option<String>,

    /// Optional row cap override
    #[arg(long)]
    pub limit: Option<usize>,

    #[command(flatten)]
    pub target: UnifiedTargetArgs,
}

pub async fn run_ql(global: &GlobalCliContext, args: &QlArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    let resolved = match resolve_target(global, &args.target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, "ql", msg, class, code),
    };

    let mut headers = base_headers(args.target.env.as_deref());
    let effective_idem = if let Some(ref explicit) = args.idempotency_key {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            Some(trimmed.to_string())
        } else {
            None
        }
    } else if args.allow_infer {
        Some(deterministic_ql_idempotency_key(
            &args.query,
            args.target.env.as_deref(),
        ))
    } else {
        None
    };

    if let Some(ref key) = effective_idem {
        headers.push(("Idempotency-Key", key.clone()));
    }

    let path = if args.explain {
        format!("{}/enscriveql/explain", resolved.prefix)
    } else {
        format!("{}/enscriveql", resolved.prefix)
    };

    let mut body = Map::new();
    body.insert("query".to_string(), json!(args.query));
    if !args.explain {
        body.insert("allow_infer".to_string(), json!(args.allow_infer));
    }
    if let Some(limit) = args.limit {
        body.insert("limit".to_string(), json!(limit));
    }

    match resolved
        .client
        .send_json_with_headers(Method::POST, &path, Some(Value::Object(body)), &headers)
        .await
    {
        Ok(data) => {
            let human = render_ql_human(&data, args.explain, effective_idem.as_deref());
            emit_success(mode, "ql", data, human);
        }
        Err(err) => emit_api_error(mode, "ql", err, true),
    }
}

// ---------------------------------------------------------------------------
// 2. `enscrive env`
// ---------------------------------------------------------------------------

#[derive(Args, Debug, Clone)]
pub struct EnvArgs {
    #[command(flatten)]
    pub target: UnifiedTargetArgs,

    #[command(subcommand)]
    pub sub: EnvSubcommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum EnvSubcommand {
    /// List environments (dev, test, stage, prod, and custom environments) with protection and manifest SHA
    List,

    /// Create a custom environment with optional protection and approval gate
    Create(EnvCreateArgs),

    /// Display the exact structural diff between two environments
    Diff(EnvDiffArgs),

    /// Promote definitions between environments with internal CI gates (or approve/reject a pending gate)
    Promote(EnvPromoteArgs),

    /// Atomically roll back an environment to a prior immutable manifest snapshot
    Rollback(EnvRollbackArgs),

    /// Generate a downward-only GDPR-safe Semantic Twin with a signed SanitizationAttestation receipt
    CloneTwin(EnvCloneTwinArgs),
}

#[derive(Args, Debug, Clone)]
pub struct EnvCreateArgs {
    /// Unique environment slug (e.g. uat, sandbox-finance, region-eu)
    pub slug: String,

    /// Human-readable environment name
    #[arg(long)]
    pub name: String,

    /// Optional downstream promotion target environment slug
    #[arg(long = "promotion-target")]
    pub promotion_target: Option<String>,

    /// Mark environment as branch-protected (blocks direct unpromoted mutations)
    #[arg(long)]
    pub protected: bool,

    /// Require an explicit Approval Gate before promotions apply to this environment
    #[arg(long = "requires-approval")]
    pub requires_approval: bool,
}

#[derive(Args, Debug, Clone)]
pub struct EnvDiffArgs {
    /// Source environment slug
    pub from: String,

    /// Target environment slug
    pub to: String,
}

#[derive(Args, Debug, Clone)]
pub struct EnvPromoteArgs {
    /// Source environment slug (required unless --approve or --reject is passed)
    #[arg(required_unless_present_any = ["approve", "reject"])]
    pub from: Option<String>,

    /// Target environment slug (required unless --approve or --reject is passed)
    #[arg(required_unless_present_any = ["approve", "reject"])]
    pub to: Option<String>,

    /// Approve a pending promotion approval gate by promotion id
    #[arg(long, conflicts_with = "reject")]
    pub approve: Option<String>,

    /// Reject a pending promotion approval gate by promotion id
    #[arg(long, conflicts_with = "approve")]
    pub reject: Option<String>,

    /// Optional actor name recorded on approval or rejection
    #[arg(long)]
    pub actor: Option<String>,

    /// Optional note recorded on approval or rejection
    #[arg(long)]
    pub note: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct EnvRollbackArgs {
    /// Target environment slug to roll back
    pub env: String,

    /// Prior promotion id / manifest snapshot to restore atomically
    pub promotion_id: String,
}

#[derive(Args, Debug, Clone)]
pub struct EnvCloneTwinArgs {
    /// Source environment slug (higher tier, e.g. prod)
    pub from: String,

    /// Target environment slug (lower tier, e.g. stage, test, or dev)
    pub to: String,

    /// Synthesis gear: 1 = structural twin (0 pico, default), 2 = semantic meaning twin (metered, requires --allow-metered)
    #[arg(long, default_value_t = 1)]
    pub gear: u8,

    /// Minimum k-anonymity cluster floor for topic synthesis
    #[arg(long = "k-min", default_value_t = 10)]
    pub k_min: usize,

    /// Number of synthetic records to generate per schema
    #[arg(long, default_value_t = 25)]
    pub count: usize,

    /// Explicitly authorize metered Gear 2 Semantic Twin synthesis
    #[arg(long = "allow-metered")]
    pub allow_metered: bool,

    /// Optional explicit Idempotency-Key header (auto-derived via SHA-256 for Gear 2)
    #[arg(long = "idempotency-key")]
    pub idempotency_key: Option<String>,
}

pub async fn run_env(global: &GlobalCliContext, args: &EnvArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    let cmd = match &args.sub {
        EnvSubcommand::List => "env list",
        EnvSubcommand::Create(_) => "env create",
        EnvSubcommand::Diff(_) => "env diff",
        EnvSubcommand::Promote(_) => "env promote",
        EnvSubcommand::Rollback(_) => "env rollback",
        EnvSubcommand::CloneTwin(_) => "env clone-twin",
    };

    // Fail-closed client-side metering guard BEFORE any network call.
    if let EnvSubcommand::CloneTwin(ct) = &args.sub {
        if ct.gear != 1 && ct.gear != 2 {
            emit_failure(
                mode,
                cmd,
                format!(
                    "invalid --gear {}: expected 1 (structural, 0 pico) or 2 (semantic, metered)",
                    ct.gear
                ),
                FailureClass::Config,
                EXIT_CONFIG,
            );
        }
        if ct.gear == 2 && !ct.allow_metered {
            emit_failure(
                mode,
                cmd,
                "Gear 2 Semantic Twin synthesis is metered and requires explicit `--allow-metered` opt-in. \
                 Use default `--gear 1` for an instant 0 pico structural twin, or pass `--gear 2 --allow-metered`."
                    .to_string(),
                FailureClass::ConfirmationRequired,
                EXIT_CONFIRMATION_REQUIRED,
            );
        }
    }

    let resolved = match resolve_target(global, &args.target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, cmd, msg, class, code),
    };
    let mut headers = base_headers(args.target.env.as_deref());

    match &args.sub {
        EnvSubcommand::List => {
            let path = format!("{}/environments", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::GET, &path, None, &headers)
                .await
            {
                Ok(data) => emit_success(mode, cmd, data.clone(), render_env_list_human(&data)),
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        EnvSubcommand::Create(c) => {
            let slug = match validate_path_segment("environment slug", &c.slug) {
                Ok(s) => s,
                Err(e) => emit_failure(mode, cmd, e, FailureClass::Config, EXIT_CONFIG),
            };
            let mut body = json!({
                "slug": slug,
                "name": c.name,
                "protected": c.protected,
                "requires_approval": c.requires_approval,
            });
            if let Some(ref target_env) = c.promotion_target {
                body["promotion_target"] = json!(target_env);
            }
            let path = format!("{}/environments", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::POST, &path, Some(body), &headers)
                .await
            {
                Ok(data) => emit_success(mode, cmd, data.clone(), render_env_create_human(&data)),
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        EnvSubcommand::Diff(d) => {
            let path = format!("{}/environments/diff", resolved.prefix);
            let query = vec![("from", d.from.clone()), ("to", d.to.clone())];
            match resolved
                .client
                .get_json_with_query_and_headers(&path, &query, &headers)
                .await
            {
                Ok(data) => {
                    let human = render_env_diff_human(&d.from, &d.to, &data);
                    emit_success(mode, cmd, data, human);
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        EnvSubcommand::Promote(p) => {
            if let Some(ref promo_id) = p.approve {
                let promo_id = match validate_path_segment("promotion id", promo_id) {
                    Ok(s) => s,
                    Err(e) => emit_failure(mode, cmd, e, FailureClass::Config, EXIT_CONFIG),
                };
                let path = format!(
                    "{}/environments/promotions/{promo_id}/approve",
                    resolved.prefix
                );
                let mut body = Map::new();
                if let Some(ref from) = p.from {
                    body.insert("from".to_string(), json!(from));
                }
                if let Some(ref to) = p.to {
                    body.insert("to".to_string(), json!(to));
                }
                if let Some(ref actor) = p.actor {
                    body.insert("actor".to_string(), json!(actor));
                }
                if let Some(ref note) = p.note {
                    body.insert("note".to_string(), json!(note));
                }
                match resolved
                    .client
                    .send_json_with_headers(
                        Method::POST,
                        &path,
                        Some(Value::Object(body)),
                        &headers,
                    )
                    .await
                {
                    Ok(data) => {
                        let human = render_env_promote_human(&data, resolved.canvas_mode);
                        emit_success(mode, cmd, data, human);
                    }
                    Err(err) => emit_api_error(mode, cmd, err, false),
                }
            } else if let Some(ref promo_id) = p.reject {
                let promo_id = match validate_path_segment("promotion id", promo_id) {
                    Ok(s) => s,
                    Err(e) => emit_failure(mode, cmd, e, FailureClass::Config, EXIT_CONFIG),
                };
                let path = format!(
                    "{}/environments/promotions/{promo_id}/reject",
                    resolved.prefix
                );
                let mut body = Map::new();
                if let Some(ref from) = p.from {
                    body.insert("from".to_string(), json!(from));
                }
                if let Some(ref to) = p.to {
                    body.insert("to".to_string(), json!(to));
                }
                if let Some(ref actor) = p.actor {
                    body.insert("actor".to_string(), json!(actor));
                }
                if let Some(ref note) = p.note {
                    body.insert("note".to_string(), json!(note));
                }
                match resolved
                    .client
                    .send_json_with_headers(
                        Method::POST,
                        &path,
                        Some(Value::Object(body)),
                        &headers,
                    )
                    .await
                {
                    Ok(data) => {
                        let human = render_env_promote_human(&data, resolved.canvas_mode);
                        emit_success(mode, cmd, data, human);
                    }
                    Err(err) => emit_api_error(mode, cmd, err, false),
                }
            } else {
                let from = p.from.as_deref().unwrap_or_default();
                let to = p.to.as_deref().unwrap_or_default();
                let path = format!("{}/environments/promote", resolved.prefix);
                let body = json!({
                    "from": from,
                    "to": to,
                });
                match resolved
                    .client
                    .send_json_with_headers(Method::POST, &path, Some(body), &headers)
                    .await
                {
                    Ok(data) => {
                        let human = render_env_promote_human(&data, resolved.canvas_mode);
                        emit_success(mode, cmd, data, human);
                    }
                    Err(err) => emit_api_error(mode, cmd, err, false),
                }
            }
        }
        EnvSubcommand::Rollback(r) => {
            let env_slug = match validate_path_segment("environment", &r.env) {
                Ok(s) => s,
                Err(e) => emit_failure(mode, cmd, e, FailureClass::Config, EXIT_CONFIG),
            };
            let path = format!("{}/environments/{env_slug}/rollback", resolved.prefix);
            let body = json!({
                "promotion_id": r.promotion_id,
            });
            match resolved
                .client
                .send_json_with_headers(Method::POST, &path, Some(body), &headers)
                .await
            {
                Ok(data) => {
                    let human = render_env_rollback_human(&env_slug, &r.promotion_id, &data);
                    emit_success(mode, cmd, data, human);
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        EnvSubcommand::CloneTwin(ct) => {
            let idem_key = if let Some(ref explicit) = ct.idempotency_key {
                let trimmed = explicit.trim();
                if !trimmed.is_empty() {
                    Some(trimmed.to_string())
                } else {
                    None
                }
            } else if ct.gear == 2 {
                Some(deterministic_clone_twin_idempotency_key(
                    &ct.from, &ct.to, ct.gear, ct.k_min, ct.count,
                ))
            } else {
                None
            };
            if let Some(ref key) = idem_key {
                headers.push(("Idempotency-Key", key.clone()));
            }
            let path = format!("{}/environments/clone-twin", resolved.prefix);
            let body = json!({
                "from": ct.from,
                "to": ct.to,
                "gear": ct.gear,
                "k_min": ct.k_min,
                "count": ct.count,
                "allow_metered": ct.allow_metered,
            });
            match resolved
                .client
                .send_json_with_headers(Method::POST, &path, Some(body), &headers)
                .await
            {
                Ok(data) => {
                    let human = render_clone_twin_human(
                        &ct.from,
                        &ct.to,
                        ct.gear,
                        &data,
                        idem_key.as_deref(),
                    );
                    emit_success(mode, cmd, data, human);
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. `enscrive pack`
// ---------------------------------------------------------------------------

#[derive(Args, Debug, Clone)]
pub struct PackArgs {
    #[command(flatten)]
    pub target: UnifiedTargetArgs,

    #[command(subcommand)]
    pub sub: PackSubcommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum PackSubcommand {
    /// List live domain-pack records (enscrive_base, tenant_override, tenant_custom)
    List,

    /// Export a portable Domain Pack JSON bundle (schemas, relations, hooks, workflows)
    Export(PackExportArgs),

    /// Import a Domain Pack JSON bundle into the target environment
    Import(PackImportArgs),
}

#[derive(Args, Debug, Clone)]
pub struct PackExportArgs {
    /// Domain pack identifier (e.g. itsm, authoring, code, developer)
    pub pack_id: String,

    /// Optional output file path for the exported JSON bundle (defaults to stdout)
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Args, Debug, Clone)]
pub struct PackImportArgs {
    /// Path to a portable Domain Pack JSON bundle file
    pub file: PathBuf,
}

pub async fn run_pack(global: &GlobalCliContext, args: &PackArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    let cmd = match &args.sub {
        PackSubcommand::List => "pack list",
        PackSubcommand::Export(_) => "pack export",
        PackSubcommand::Import(_) => "pack import",
    };

    let resolved = match resolve_target(global, &args.target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, cmd, msg, class, code),
    };
    let headers = base_headers(args.target.env.as_deref());

    match &args.sub {
        PackSubcommand::List => {
            let path = format!("{}/packs", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::GET, &path, None, &headers)
                .await
            {
                Ok(data) => emit_success(mode, cmd, data.clone(), render_pack_list_human(&data)),
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        PackSubcommand::Export(e) => {
            let pack_id = match validate_path_segment("pack id", &e.pack_id) {
                Ok(s) => s,
                Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
            };
            let path = format!("{}/packs/{pack_id}/export", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::GET, &path, None, &headers)
                .await
            {
                Ok(bundle) => {
                    if let Some(ref out_path) = e.out {
                        let serialized = match serde_json::to_string_pretty(&bundle) {
                            Ok(s) => format!("{s}\n"),
                            Err(err) => emit_failure(
                                mode,
                                cmd,
                                format!("failed to serialize pack bundle: {err}"),
                                FailureClass::Bug,
                                EXIT_FAILURE,
                            ),
                        };
                        if let Err(err) = fs::write(out_path, &serialized) {
                            emit_failure(
                                mode,
                                cmd,
                                format!("failed to write {}: {err}", out_path.display()),
                                FailureClass::Config,
                                EXIT_FAILURE,
                            );
                        }
                        let digest = sha256_hex(serialized.as_bytes());
                        let summary = json!({
                            "pack_id": pack_id,
                            "written_to": out_path.display().to_string(),
                            "sha256": digest,
                            "format": bundle.get("format").cloned().unwrap_or(Value::Null),
                            "schema_count": bundle.get("schemas").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                            "hook_count": bundle.get("hooks").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                            "workflow_count": bundle.get("workflows").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                        });
                        let human =
                            render_pack_export_summary(&pack_id, out_path, &bundle, &digest);
                        emit_success(mode, cmd, summary, human);
                    } else {
                        let pretty = serde_json::to_string_pretty(&bundle)
                            .expect("serialize exported pack bundle");
                        emit_success(mode, cmd, bundle, pretty);
                    }
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        PackSubcommand::Import(i) => {
            let raw = match fs::read_to_string(&i.file) {
                Ok(s) => s,
                Err(err) => emit_failure(
                    mode,
                    cmd,
                    format!("failed to read {}: {err}", i.file.display()),
                    FailureClass::Config,
                    EXIT_CONFIG,
                ),
            };
            let bundle: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => emit_failure(
                    mode,
                    cmd,
                    format!("invalid JSON in {}: {err}", i.file.display()),
                    FailureClass::Config,
                    EXIT_CONFIG,
                ),
            };
            let path = format!("{}/packs/import", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::POST, &path, Some(bundle), &headers)
                .await
            {
                Ok(data) => emit_success(mode, cmd, data.clone(), render_pack_import_human(&data)),
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. `enscrive workflow`
// ---------------------------------------------------------------------------

#[derive(Args, Debug, Clone)]
pub struct WorkflowArgs {
    #[command(flatten)]
    pub target: UnifiedTargetArgs,

    #[command(subcommand)]
    pub sub: WorkflowSubcommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum WorkflowSubcommand {
    /// List base, overridden, and custom workflow definitions
    List,

    /// Execute a workflow DAG with an optional JSON payload and inspect step traces
    Run(WorkflowRunArgs),

    /// List recent workflow runs and Approval Gate statuses
    Runs(WorkflowRunsArgs),

    /// Approve a paused Approval Gate and resume workflow execution
    Approve(WorkflowDecisionArgs),

    /// Reject a paused Approval Gate
    Reject(WorkflowDecisionArgs),
}

#[derive(Args, Debug, Clone)]
pub struct WorkflowRunArgs {
    /// Workflow definition identifier (e.g. wf-sev1-incident-response)
    pub workflow_id: String,

    /// Optional JSON payload object to feed into the workflow trigger
    #[arg(long)]
    pub payload: Option<String>,

    /// Optional triggering record identifier
    #[arg(long = "trigger-record-id")]
    pub trigger_record_id: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct WorkflowRunsArgs {
    /// Maximum number of recent workflow runs to return
    #[arg(long)]
    pub limit: Option<usize>,
}

#[derive(Args, Debug, Clone)]
pub struct WorkflowDecisionArgs {
    /// Workflow run identifier (e.g. wfr-3699dd03)
    pub run_id: String,

    /// Optional approver or reviewer name recorded on the decision
    #[arg(long)]
    pub actor: Option<String>,

    /// Optional approval or rejection note
    #[arg(long)]
    pub note: Option<String>,
}

pub async fn run_workflow(global: &GlobalCliContext, args: &WorkflowArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    let cmd = match &args.sub {
        WorkflowSubcommand::List => "workflow list",
        WorkflowSubcommand::Run(_) => "workflow run",
        WorkflowSubcommand::Runs(_) => "workflow runs",
        WorkflowSubcommand::Approve(_) => "workflow approve",
        WorkflowSubcommand::Reject(_) => "workflow reject",
    };

    let resolved = match resolve_target(global, &args.target) {
        Ok(r) => r,
        Err((msg, class, code)) => emit_failure(mode, cmd, msg, class, code),
    };
    let headers = base_headers(args.target.env.as_deref());

    match &args.sub {
        WorkflowSubcommand::List => {
            let path = format!("{}/workflows", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::GET, &path, None, &headers)
                .await
            {
                Ok(data) => {
                    emit_success(mode, cmd, data.clone(), render_workflow_list_human(&data))
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        WorkflowSubcommand::Run(r) => {
            let workflow_id = match validate_path_segment("workflow id", &r.workflow_id) {
                Ok(s) => s,
                Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
            };
            let payload_val = match &r.payload {
                Some(raw) => match serde_json::from_str::<Value>(raw) {
                    Ok(v) => v,
                    Err(err) => emit_failure(
                        mode,
                        cmd,
                        format!("invalid JSON in --payload: {err}"),
                        FailureClass::Config,
                        EXIT_CONFIG,
                    ),
                },
                None => json!({}),
            };
            let mut body = Map::new();
            body.insert("payload".to_string(), payload_val);
            if let Some(ref rec_id) = r.trigger_record_id {
                body.insert("trigger_record_id".to_string(), json!(rec_id));
            }
            let path = format!("{}/workflows/{workflow_id}/run", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::POST, &path, Some(Value::Object(body)), &headers)
                .await
            {
                Ok(data) => {
                    let human = render_workflow_run_human(&data, resolved.canvas_mode);
                    emit_success(mode, cmd, data, human);
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        WorkflowSubcommand::Runs(r) => {
            let path = format!("{}/workflow-runs", resolved.prefix);
            let mut query: Vec<(&str, String)> = Vec::new();
            if let Some(limit) = r.limit {
                query.push(("limit", limit.to_string()));
            }
            match resolved
                .client
                .get_json_with_query_and_headers(&path, &query, &headers)
                .await
            {
                Ok(data) => {
                    let human = render_workflow_runs_human(&data, resolved.canvas_mode);
                    emit_success(mode, cmd, data, human);
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        WorkflowSubcommand::Approve(d) => {
            let run_id = match validate_path_segment("run id", &d.run_id) {
                Ok(s) => s,
                Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
            };
            let mut body = Map::new();
            if let Some(ref actor) = d.actor {
                body.insert("actor".to_string(), json!(actor));
            }
            if let Some(ref note) = d.note {
                body.insert("note".to_string(), json!(note));
            }
            let path = format!("{}/workflow-runs/{run_id}/approve", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::POST, &path, Some(Value::Object(body)), &headers)
                .await
            {
                Ok(data) => {
                    let human = render_workflow_run_human(&data, resolved.canvas_mode);
                    emit_success(mode, cmd, data, human);
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
        WorkflowSubcommand::Reject(d) => {
            let run_id = match validate_path_segment("run id", &d.run_id) {
                Ok(s) => s,
                Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
            };
            let mut body = Map::new();
            if let Some(ref actor) = d.actor {
                body.insert("actor".to_string(), json!(actor));
            }
            if let Some(ref note) = d.note {
                body.insert("note".to_string(), json!(note));
            }
            let path = format!("{}/workflow-runs/{run_id}/reject", resolved.prefix);
            match resolved
                .client
                .send_json_with_headers(Method::POST, &path, Some(Value::Object(body)), &headers)
                .await
            {
                Ok(data) => {
                    let human = render_workflow_run_human(&data, resolved.canvas_mode);
                    emit_success(mode, cmd, data, human);
                }
                Err(err) => emit_api_error(mode, cmd, err, false),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Human-readable formatters & aligned terminal tables
// ---------------------------------------------------------------------------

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

pub fn render_table(headers: &[String], rows: &[Vec<String>], max_col_width: usize) -> String {
    if headers.is_empty() {
        return String::new();
    }
    let cols = headers.len();
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|h| h.chars().count().min(max_col_width))
        .collect();

    let truncated_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            (0..cols)
                .map(|i| {
                    let cell = row.get(i).map(String::as_str).unwrap_or("");
                    let t = truncate_cell(cell, max_col_width);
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
    // Header row
    for (i, h) in headers.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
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

    // Separator
    for (i, &w) in widths.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        for _ in 0..w.max(1) {
            out.push('-');
        }
    }
    out.push('\n');

    // Data rows
    for row in &truncated_rows {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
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

    out.trim_end_matches('\n').to_string()
}

fn value_scalar_string(v: &Value) -> String {
    match v {
        Value::Null => "-".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            if arr.is_empty() {
                "[]".to_string()
            } else {
                arr.iter()
                    .map(value_scalar_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        Value::Object(_) => serde_json::to_string(v).unwrap_or_else(|_| "{...}".to_string()),
    }
}

fn extract_pico_display(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => "0".to_string(),
    }
}

fn provenance_tag(origin: Option<&str>, confidence: Option<f64>) -> &'static str {
    let _ = confidence;
    match origin.unwrap_or("asserted") {
        "verbatim" => "[V]",
        "asserted" => "[A]",
        "inferred" => "[I]",
        "masked" => "[M]",
        "hook_mutated" => "[H]",
        _ => "[A]",
    }
}

fn format_cell_with_provenance(cell: &Value, row_provenance: Option<&str>) -> String {
    if let Some(obj) = cell.as_object()
        && obj.contains_key("value")
    {
        let val = value_scalar_string(obj.get("value").unwrap_or(&Value::Null));
        let origin = obj.get("origin").and_then(Value::as_str).or(row_provenance);
        let conf = obj.get("confidence").and_then(Value::as_f64);
        let tag = provenance_tag(origin, conf);
        if origin == Some("inferred")
            && let Some(c) = conf
        {
            return format!("[I {:.0}%] {val}", c * 100.0);
        }
        return format!("{tag} {val}");
    }
    let val = value_scalar_string(cell);
    let tag = provenance_tag(row_provenance, None);
    format!("{tag} {val}")
}

/// Format an `EnscriveQL` execute or explain JSON payload for terminal display.
pub fn render_ql_human(data: &Value, is_explain: bool, effective_idem_key: Option<&str>) -> String {
    let gear = data.get("gear").and_then(Value::as_u64).unwrap_or(1);
    let explain_only = is_explain
        || data
            .get("explain_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let query_mode = data
        .get("query_mode")
        .and_then(Value::as_str)
        .unwrap_or("relational");
    let target = data
        .get("target_table")
        .or_else(|| data.get("source_table"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let est_pico = extract_pico_display(data.get("estimated_cost_pico"));
    let charged_pico = extract_pico_display(
        data.get("charged_cost_pico")
            .or_else(|| data.get("cost_pico")),
    );
    let elapsed_ms = data.get("elapsed_ms").and_then(Value::as_f64);
    let idem = data
        .get("idempotency_key")
        .and_then(Value::as_str)
        .or(effective_idem_key);

    let banner = match (explain_only, gear) {
        (true, 2) => "[EXPLAIN · GEAR 2 (OPT-IN INFER) · 0 pico charged]",
        (true, _) => "[EXPLAIN · GEAR 1 (DETERMINISTIC) · 0 pico charged]",
        (false, 2) => "[GEAR 2 · OPT-IN INFER (PROVENANCE-BADGED)]",
        (false, _) => "[GEAR 1 · DETERMINISTIC (GROUNDED TRUTH)]",
    };

    let mut out = String::new();
    let _ = writeln!(&mut out, "{banner}");
    let _ = write!(
        &mut out,
        "Target: {target}  |  Mode: {query_mode}  |  Est. Cost: {est_pico} pico"
    );
    if !explain_only {
        let _ = write!(&mut out, "  |  Charged: {charged_pico} pico");
    }
    if let Some(ms) = elapsed_ms {
        let _ = write!(&mut out, "  |  Elapsed: {ms:.2} ms");
    }
    out.push('\n');

    if let Some(key) = idem {
        let _ = writeln!(&mut out, "Idempotency-Key: {key}");
    }

    if let Some(summary) = data.get("plan_summary").and_then(Value::as_str) {
        let _ = writeln!(&mut out, "Plan: {summary}");
    }

    if let Some(hops) = data
        .get("follow_hops")
        .or_else(|| data.get("follow_graph"))
        .and_then(Value::as_array)
        && !hops.is_empty()
    {
        let hop_strs: Vec<String> = hops
            .iter()
            .map(|h| {
                let rel = h.get("relation").and_then(Value::as_str).unwrap_or("?");
                let tgt = h
                    .get("target_schema")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let alias = h.get("alias").and_then(Value::as_str).unwrap_or(tgt);
                format!("{rel} -> {tgt} AS {alias}")
            })
            .collect();
        let _ = writeln!(&mut out, "Follow Hops: {}", hop_strs.join(" ; "));
    }

    if explain_only {
        if let Some(legs) = data.get("execution_legs").and_then(Value::as_array)
            && !legs.is_empty()
        {
            let leg_strs: Vec<String> = legs
                .iter()
                .map(|l| {
                    let leg = l.get("leg").and_then(Value::as_str).unwrap_or("?");
                    let tgt = l.get("target").and_then(Value::as_str).unwrap_or("?");
                    format!("{leg}({tgt})")
                })
                .collect();
            let _ = writeln!(&mut out, "Execution Legs: {}", leg_strs.join(" -> "));
        }
        if let Some(indexes) = data.get("indexes_used").and_then(Value::as_array)
            && !indexes.is_empty()
        {
            let idx_strs: Vec<String> = indexes.iter().map(value_scalar_string).collect();
            let _ = writeln!(&mut out, "Indexes Used: {}", idx_strs.join(", "));
        }
        if let Some(max_rows) = data.get("max_rows").and_then(Value::as_u64) {
            let _ = writeln!(&mut out, "Max Rows: {max_rows}");
        }
        if let Some(warnings) = data.get("warnings").and_then(Value::as_array)
            && !warnings.is_empty()
        {
            let _ = writeln!(&mut out, "Warnings:");
            for w in warnings {
                let _ = writeln!(&mut out, "  - {}", value_scalar_string(w));
            }
        }
        if gear >= 2 {
            let _ = writeln!(
                &mut out,
                "Hint: Pass `--allow-infer` to execute this Gear 2 query with an automatic SHA-256 Idempotency-Key."
            );
        }
        return out.trim_end().to_string();
    }

    // Columns & rows table
    let headers: Vec<String> = data
        .get("columns")
        .and_then(Value::as_array)
        .map(|cols| {
            cols.iter()
                .map(|c| {
                    if let Some(name) = c.get("name").and_then(Value::as_str) {
                        if c.get("is_inferred")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            format!("{name} [I]")
                        } else {
                            name.to_string()
                        }
                    } else {
                        value_scalar_string(c)
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let rows_arr = data
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let table_rows: Vec<Vec<String>> = rows_arr
        .iter()
        .map(|row| {
            let row_prov = row.get("provenance").and_then(Value::as_str);
            row.get("cells")
                .and_then(Value::as_array)
                .map(|cells| {
                    cells
                        .iter()
                        .map(|c| format_cell_with_provenance(c, row_prov))
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect();

    out.push('\n');
    if table_rows.is_empty() {
        let _ = writeln!(&mut out, "(0 rows matched)");
    } else if !headers.is_empty() {
        let _ = writeln!(&mut out, "{}", render_table(&headers, &table_rows, 56));
        let _ = writeln!(
            &mut out,
            "\nRows: {}  |  Provenance legend: [V] Verbatim  [A] Asserted  [I] Inferred",
            table_rows.len()
        );
    }

    out.trim_end().to_string()
}

/// Format `enscrive env list`.
pub fn render_env_list_human(data: &Value) -> String {
    let envs = data
        .get("environments")
        .and_then(Value::as_array)
        .or_else(|| data.as_array())
        .cloned()
        .unwrap_or_default();

    if envs.is_empty() {
        return "No environments found.".to_string();
    }

    let headers = vec![
        "SLUG".to_string(),
        "NAME".to_string(),
        "PROTECTED".to_string(),
        "APPROVAL".to_string(),
        "TARGET".to_string(),
        "MANIFEST SHA".to_string(),
    ];

    let rows: Vec<Vec<String>> = envs
        .iter()
        .map(|e| {
            let slug = e
                .get("slug")
                .or_else(|| e.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let name = e
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&slug)
                .to_string();
            let protected = e
                .get("protected")
                .or_else(|| e.get("is_protected"))
                .and_then(Value::as_bool)
                .map(|b| if b { "protected" } else { "open" })
                .unwrap_or("-")
                .to_string();
            let approval = e
                .get("requires_approval")
                .and_then(Value::as_bool)
                .map(|b| if b { "required" } else { "auto" })
                .unwrap_or("-")
                .to_string();
            let target = e
                .get("promotion_target")
                .or_else(|| e.get("next_env"))
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let sha = e
                .get("manifest_sha")
                .or_else(|| e.get("manifest_sha256"))
                .or_else(|| e.get("manifest_hash"))
                .and_then(Value::as_str)
                .map(|s| s.chars().take(12).collect::<String>())
                .unwrap_or_else(|| "-".to_string());
            vec![slug, name, protected, approval, target, sha]
        })
        .collect();

    format!(
        "Environments ({}):\n\n{}",
        rows.len(),
        render_table(&headers, &rows, 40)
    )
}

/// Format `enscrive env create`.
pub fn render_env_create_human(data: &Value) -> String {
    let env = data.get("environment").unwrap_or(data);
    let slug = env
        .get("slug")
        .or_else(|| env.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let name = env.get("name").and_then(Value::as_str).unwrap_or(slug);
    let protected = env
        .get("protected")
        .or_else(|| env.get("is_protected"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let approval = env
        .get("requires_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let target = env
        .get("promotion_target")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let sha = env
        .get("manifest_sha")
        .or_else(|| env.get("manifest_sha256"))
        .and_then(Value::as_str)
        .unwrap_or("-");

    format!(
        "Environment Created\n\
         Slug:              {slug}\n\
         Name:              {name}\n\
         Protected:         {protected}\n\
         Requires Approval: {approval}\n\
         Promotion Target:  {target}\n\
         Manifest SHA:      {sha}"
    )
}

/// Format `enscrive env diff <from> <to>`.
pub fn render_env_diff_human(from: &str, to: &str, data: &Value) -> String {
    let diff = data.get("diff").unwrap_or(data);
    let from_sha = diff
        .get("from_manifest_sha")
        .or_else(|| diff.get("source_manifest_sha"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let to_sha = diff
        .get("to_manifest_sha")
        .or_else(|| diff.get("target_manifest_sha"))
        .and_then(Value::as_str)
        .unwrap_or("-");

    let mut out = String::new();
    let _ = writeln!(&mut out, "Environment Diff: {from} -> {to}");
    let _ = writeln!(&mut out, "Source Manifest SHA: {from_sha}");
    let _ = writeln!(&mut out, "Target Manifest SHA: {to_sha}");

    if let Some(changes) = diff
        .get("changes")
        .or_else(|| diff.get("entries"))
        .or_else(|| diff.get("items"))
        .and_then(Value::as_array)
    {
        if changes.is_empty() {
            let _ = writeln!(&mut out, "\nNo structural differences.");
        } else {
            let headers = vec![
                "ACTION".to_string(),
                "KIND".to_string(),
                "ID".to_string(),
                "DETAIL".to_string(),
            ];
            let rows: Vec<Vec<String>> = changes
                .iter()
                .map(|c| {
                    let action = c
                        .get("action")
                        .or_else(|| c.get("op"))
                        .or_else(|| c.get("change_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("changed")
                        .to_string();
                    let kind = c
                        .get("kind")
                        .or_else(|| c.get("resource_type"))
                        .and_then(Value::as_str)
                        .unwrap_or("-")
                        .to_string();
                    let id = c
                        .get("id")
                        .or_else(|| c.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("-")
                        .to_string();
                    let detail = c
                        .get("summary")
                        .or_else(|| c.get("detail"))
                        .or_else(|| c.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    vec![action, kind, id, detail]
                })
                .collect();
            out.push('\n');
            let _ = writeln!(&mut out, "{}", render_table(&headers, &rows, 48));
        }
    } else {
        // Handle categorized added/modified/removed arrays if present
        let mut any_cat = false;
        for (label, key) in [
            ("Added", "added"),
            ("Modified", "modified"),
            ("Removed", "removed"),
        ] {
            if let Some(arr) = diff.get(key).and_then(Value::as_array) {
                any_cat = true;
                let _ = writeln!(&mut out, "\n{label} ({}):", arr.len());
                for item in arr {
                    let _ = writeln!(&mut out, "  - {}", value_scalar_string(item));
                }
            }
        }
        if !any_cat {
            let _ = writeln!(
                &mut out,
                "\n{}",
                serde_json::to_string_pretty(diff).unwrap_or_default()
            );
        }
    }

    out.trim_end().to_string()
}

/// Format `enscrive env promote` (including all 5 CI gate verdicts and approval hint).
pub fn render_env_promote_human(data: &Value, canvas_mode: bool) -> String {
    let promo = data.get("promotion").unwrap_or(data);
    let promo_id = promo
        .get("id")
        .or_else(|| promo.get("promotion_id"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let from = promo
        .get("from")
        .or_else(|| promo.get("source_env"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let to = promo
        .get("to")
        .or_else(|| promo.get("target_env"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let status = promo
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let sha = promo
        .get("manifest_sha")
        .or_else(|| promo.get("manifest_sha256"))
        .and_then(Value::as_str)
        .unwrap_or("-");

    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "Promotion {promo_id}: {from} -> {to}  [{}]",
        status.to_uppercase()
    );
    let _ = writeln!(&mut out, "Manifest SHA: {sha}");

    if let Some(gates) = promo
        .get("gates")
        .or_else(|| promo.get("ci_gates"))
        .or_else(|| promo.get("checks"))
        .and_then(Value::as_array)
        && !gates.is_empty()
    {
        let _ = writeln!(&mut out, "\nCI Gate Verdicts ({}):", gates.len());
        let headers = vec![
            "VERDICT".to_string(),
            "GATE".to_string(),
            "DETAIL".to_string(),
        ];
        let rows: Vec<Vec<String>> = gates
            .iter()
            .map(|g| {
                let verdict = if let Some(s) = g
                    .get("verdict")
                    .or_else(|| g.get("status"))
                    .and_then(Value::as_str)
                {
                    format!("[{}]", s.to_uppercase())
                } else if let Some(passed) = g.get("passed").and_then(Value::as_bool) {
                    if passed {
                        "[PASS]".to_string()
                    } else {
                        "[FAIL]".to_string()
                    }
                } else {
                    "[UNKNOWN]".to_string()
                };
                let name = g
                    .get("name")
                    .or_else(|| g.get("gate"))
                    .or_else(|| g.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let detail = g
                    .get("message")
                    .or_else(|| g.get("detail"))
                    .or_else(|| g.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                vec![verdict, name, detail]
            })
            .collect();
        let _ = writeln!(&mut out, "{}", render_table(&headers, &rows, 56));
    }

    if status.eq_ignore_ascii_case("awaiting_approval")
        || status.eq_ignore_ascii_case("pending_approval")
    {
        let canvas_flag = if canvas_mode { " --canvas" } else { "" };
        let _ = writeln!(&mut out, "\nAWAITING APPROVAL");
        let _ = writeln!(
            &mut out,
            "  Approve: enscrive env promote {from} {to} --approve {promo_id}{canvas_flag}"
        );
        let _ = writeln!(
            &mut out,
            "  Reject:  enscrive env promote {from} {to} --reject {promo_id}{canvas_flag}"
        );
    }

    out.trim_end().to_string()
}

/// Format `enscrive env rollback`.
pub fn render_env_rollback_human(env: &str, promotion_id: &str, data: &Value) -> String {
    let rb = data.get("rollback").unwrap_or(data);
    let status = rb
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("rolled_back");
    let restored_sha = rb
        .get("restored_manifest_sha")
        .or_else(|| rb.get("manifest_sha"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let prev_sha = rb
        .get("previous_manifest_sha")
        .and_then(Value::as_str)
        .unwrap_or("-");

    format!(
        "Atomic Environment Rollback [{}]\n\
         Environment:           {env}\n\
         Restored Promotion ID: {promotion_id}\n\
         Previous Manifest SHA: {prev_sha}\n\
         Restored Manifest SHA: {restored_sha}",
        status.to_uppercase()
    )
}

/// Format `enscrive env clone-twin` with signed DPO `SanitizationAttestation` receipt.
pub fn render_clone_twin_human(
    from: &str,
    to: &str,
    requested_gear: u8,
    data: &Value,
    idem_key: Option<&str>,
) -> String {
    let att = data
        .get("attestation")
        .or_else(|| data.get("sanitization_attestation"))
        .unwrap_or(data);

    let gear = data
        .get("gear")
        .or_else(|| att.get("gear"))
        .and_then(Value::as_u64)
        .unwrap_or(u64::from(requested_gear));
    let gear_label = if gear == 2 {
        "Gear 2 · Semantic Meaning Twin (Metered)"
    } else {
        "Gear 1 · Structural Twin (0 pico)"
    };

    let sha256 = att
        .get("sha256")
        .or_else(|| att.get("attestation_sha256"))
        .or_else(|| att.get("signature_sha256"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let pii_passed = att
        .get("pii_gate_passed")
        .and_then(Value::as_bool)
        .map(|b| if b { "PASSED" } else { "FAILED" })
        .unwrap_or("UNKNOWN");
    let min_nndr = att
        .get("min_nndr_distance")
        .and_then(Value::as_f64)
        .map(|v| format!("{v:.4}"))
        .unwrap_or_else(|| "-".to_string());
    let k_min = att
        .get("k_min")
        .or_else(|| data.get("k_min"))
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_string());
    let generated = data
        .get("generated_count")
        .or_else(|| data.get("synthesized_count"))
        .or_else(|| att.get("synthesized_count"))
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "-".to_string());
    let rejected = att
        .get("rejected_count")
        .or_else(|| data.get("rejected_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cost_pico = extract_pico_display(
        data.get("charged_cost_pico")
            .or_else(|| data.get("cost_pico"))
            .or_else(|| att.get("cost_pico")),
    );

    let mut out = String::new();
    let _ = writeln!(&mut out, "GDPR Semantic Twin Synthesis: {from} -> {to}");
    let _ = writeln!(&mut out, "Mode:            {gear_label}");
    let _ = writeln!(&mut out, "Cost:            {cost_pico} pico");
    if let Some(key) = idem_key {
        let _ = writeln!(&mut out, "Idempotency-Key: {key}");
    }
    let _ = writeln!(&mut out, "\nSigned DPO SanitizationAttestation Receipt");
    let _ = writeln!(&mut out, "------------------------------------------");
    let _ = writeln!(&mut out, "SHA-256:           {sha256}");
    let _ = writeln!(&mut out, "pii_gate_passed:   {pii_passed}");
    let _ = writeln!(&mut out, "k_min floor:       {k_min}");
    let _ = writeln!(&mut out, "min_nndr_distance: {min_nndr}");
    let _ = writeln!(&mut out, "Synthesized:       {generated}");
    let _ = writeln!(&mut out, "Rejected:          {rejected}");

    out.trim_end().to_string()
}

/// Format `enscrive pack list`.
pub fn render_pack_list_human(data: &Value) -> String {
    let packs = data
        .get("packs")
        .and_then(Value::as_array)
        .or_else(|| data.as_array())
        .cloned()
        .unwrap_or_default();

    if packs.is_empty() {
        return "No domain packs found.".to_string();
    }

    let headers = vec![
        "ID".to_string(),
        "NAME".to_string(),
        "ORIGIN TIER".to_string(),
        "VERSION".to_string(),
        "SCHEMAS".to_string(),
        "RECORDS".to_string(),
        "OWNER".to_string(),
    ];

    let rows: Vec<Vec<String>> = packs
        .iter()
        .map(|p| {
            let id = p
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let name = p
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let tier = p
                .get("origin_tier")
                .and_then(Value::as_str)
                .unwrap_or("tenant_custom")
                .to_string();
            let version = p
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let schemas = p
                .get("schema_count")
                .and_then(Value::as_u64)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".to_string());
            let records = p
                .get("record_count")
                .and_then(Value::as_u64)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".to_string());
            let owner = p
                .get("owner")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            vec![id, name, tier, version, schemas, records, owner]
        })
        .collect();

    format!(
        "Domain Packs ({}):\n\n{}",
        rows.len(),
        render_table(&headers, &rows, 36)
    )
}

/// Format `enscrive pack export --out <file>`.
pub fn render_pack_export_summary(
    pack_id: &str,
    out_path: &Path,
    bundle: &Value,
    sha256: &str,
) -> String {
    let format = bundle
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("enscrive-domain-pack-bundle/v1");
    let schemas = bundle
        .get("schemas")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let hooks = bundle
        .get("hooks")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let workflows = bundle
        .get("workflows")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    format!(
        "Domain Pack Exported\n\
         Pack ID:    {pack_id}\n\
         Format:     {format}\n\
         Contents:   {schemas} schema(s), {hooks} hook(s), {workflows} workflow(s)\n\
         Written To: {}\n\
         SHA-256:    {sha256}",
        out_path.display()
    )
}

/// Format `enscrive pack import`.
pub fn render_pack_import_human(data: &Value) -> String {
    let pack_id = data
        .get("pack_id")
        .or_else(|| data.get("pack").and_then(|p| p.get("id")))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let schemas = data
        .get("schemas_imported")
        .or_else(|| data.get("imported_schemas"))
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "-".to_string());
    let hooks = data
        .get("hooks_imported")
        .or_else(|| data.get("imported_hooks"))
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "-".to_string());
    let workflows = data
        .get("workflows_imported")
        .or_else(|| data.get("imported_workflows"))
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "-".to_string());
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("imported");

    format!(
        "Domain Pack Imported [{}]\n\
         Pack ID:   {pack_id}\n\
         Schemas:   {schemas}\n\
         Hooks:     {hooks}\n\
         Workflows: {workflows}",
        status.to_uppercase()
    )
}

/// Format `enscrive workflow list`.
pub fn render_workflow_list_human(data: &Value) -> String {
    let workflows = data
        .get("workflows")
        .and_then(Value::as_array)
        .or_else(|| data.as_array())
        .cloned()
        .unwrap_or_default();

    if workflows.is_empty() {
        return "No workflows found.".to_string();
    }

    let headers = vec![
        "ID".to_string(),
        "NAME".to_string(),
        "ORIGIN TIER".to_string(),
        "ENABLED".to_string(),
        "NODES".to_string(),
        "EDGES".to_string(),
    ];

    let rows: Vec<Vec<String>> = workflows
        .iter()
        .map(|w| {
            let id = w
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let name = w
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let tier = w
                .get("origin_tier")
                .or_else(|| w.get("base_tag"))
                .and_then(Value::as_str)
                .unwrap_or("tenant_custom")
                .to_string();
            let enabled = w
                .get("enabled")
                .and_then(Value::as_bool)
                .map(|b| if b { "yes" } else { "no" })
                .unwrap_or("-")
                .to_string();
            let nodes = w
                .get("nodes")
                .and_then(Value::as_array)
                .map(|a| a.len().to_string())
                .unwrap_or_else(|| "-".to_string());
            let edges = w
                .get("edges")
                .and_then(Value::as_array)
                .map(|a| a.len().to_string())
                .unwrap_or_else(|| "-".to_string());
            vec![id, name, tier, enabled, nodes, edges]
        })
        .collect();

    format!(
        "Workflows ({}):\n\n{}",
        rows.len(),
        render_table(&headers, &rows, 40)
    )
}

/// Format `enscrive workflow run`, `approve`, or `reject`.
pub fn render_workflow_run_human(data: &Value, canvas_mode: bool) -> String {
    let run = data.get("run").unwrap_or(data);
    let run_id = run.get("id").and_then(Value::as_str).unwrap_or("-");
    let wf_id = run
        .get("workflow_id")
        .or_else(|| run.get("workflow_name"))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let status = run
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let current_node = run
        .get("current_node_id")
        .and_then(Value::as_str)
        .unwrap_or("-");

    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "Workflow Run {run_id} ({wf_id})  [{}]",
        status.to_uppercase()
    );
    let _ = writeln!(&mut out, "Current Node: {current_node}");

    if let Some(traces) = run
        .get("step_traces")
        .or_else(|| run.get("steps"))
        .and_then(Value::as_array)
        && !traces.is_empty()
    {
        let headers = vec![
            "#".to_string(),
            "STATUS".to_string(),
            "KIND".to_string(),
            "NODE".to_string(),
            "ELAPSED".to_string(),
            "DETAIL".to_string(),
        ];
        let rows: Vec<Vec<String>> = traces
            .iter()
            .enumerate()
            .map(|(idx, s)| {
                let step = s
                    .get("step_index")
                    .and_then(Value::as_u64)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| (idx + 1).to_string());
                let st = s
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let kind = s
                    .get("node_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let node = s
                    .get("node_label")
                    .or_else(|| s.get("node_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let elapsed = s
                    .get("elapsed_us")
                    .and_then(Value::as_u64)
                    .map(|us| format!("{us}us"))
                    .unwrap_or_else(|| "-".to_string());
                let detail = s
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                vec![step, st, kind, node, elapsed, detail]
            })
            .collect();
        out.push('\n');
        let _ = writeln!(&mut out, "{}", render_table(&headers, &rows, 52));
    }

    if status.eq_ignore_ascii_case("awaiting_approval") {
        let role = run
            .get("approver_role")
            .and_then(Value::as_str)
            .unwrap_or("Approver");
        let prompt = run
            .get("approval_prompt")
            .and_then(Value::as_str)
            .unwrap_or("Manual approval required to resume workflow.");
        let canvas_flag = if canvas_mode { " --canvas" } else { "" };
        let _ = writeln!(&mut out, "\nAWAITING APPROVAL ({role})");
        let _ = writeln!(&mut out, "  Prompt:  {prompt}");
        let _ = writeln!(
            &mut out,
            "  Approve: enscrive workflow approve {run_id}{canvas_flag}"
        );
        let _ = writeln!(
            &mut out,
            "  Reject:  enscrive workflow reject {run_id}{canvas_flag}"
        );
    }

    out.trim_end().to_string()
}

/// Format `enscrive workflow runs`.
pub fn render_workflow_runs_human(data: &Value, canvas_mode: bool) -> String {
    let runs = data
        .get("runs")
        .and_then(Value::as_array)
        .or_else(|| data.as_array())
        .cloned()
        .unwrap_or_default();

    if runs.is_empty() {
        return "No workflow runs found.".to_string();
    }

    let headers = vec![
        "RUN ID".to_string(),
        "WORKFLOW".to_string(),
        "STATUS".to_string(),
        "STEPS".to_string(),
        "CURRENT NODE".to_string(),
        "STARTED AT".to_string(),
    ];

    let mut pending_ids = Vec::new();
    let rows: Vec<Vec<String>> = runs
        .iter()
        .map(|r| {
            let id = r
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let wf = r
                .get("workflow_id")
                .or_else(|| r.get("workflow_name"))
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let status = r
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            if status.eq_ignore_ascii_case("awaiting_approval") {
                pending_ids.push(id.clone());
            }
            let steps = r
                .get("step_traces")
                .or_else(|| r.get("steps"))
                .and_then(Value::as_array)
                .map(|a| a.len().to_string())
                .unwrap_or_else(|| "0".to_string());
            let node = r
                .get("current_node_id")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            let started = r
                .get("started_at")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_string();
            vec![id, wf, status, steps, node, started]
        })
        .collect();

    let mut out = format!(
        "Workflow Runs ({}):\n\n{}",
        rows.len(),
        render_table(&headers, &rows, 36)
    );

    if !pending_ids.is_empty() {
        let canvas_flag = if canvas_mode { " --canvas" } else { "" };
        out.push_str("\n\nPending Approval Gates:\n");
        for id in pending_ids {
            let _ = writeln!(&mut out, "  enscrive workflow approve {id}{canvas_flag}");
        }
    }

    out.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ql_idempotency_key_is_deterministic_and_env_sensitive() {
        let k1 = deterministic_ql_idempotency_key("SELECT id FROM incident", Some("prod"));
        let k2 = deterministic_ql_idempotency_key("  SELECT id FROM incident  ", Some("prod"));
        let k3 = deterministic_ql_idempotency_key("SELECT id FROM incident", Some("stage"));
        let k4 = deterministic_ql_idempotency_key("SELECT title FROM incident", Some("prod"));

        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
        assert!(k1.starts_with("eql-"));
        assert_eq!(k1.len(), 4 + 64);
    }

    #[test]
    fn clone_twin_idempotency_key_is_deterministic_and_param_sensitive() {
        let k1 = deterministic_clone_twin_idempotency_key("prod", "dev", 2, 10, 25);
        let k2 = deterministic_clone_twin_idempotency_key("prod", "dev", 2, 10, 25);
        let k3 = deterministic_clone_twin_idempotency_key("prod", "stage", 2, 10, 25);
        let k4 = deterministic_clone_twin_idempotency_key("prod", "dev", 2, 15, 25);

        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
        assert!(k1.starts_with("twin-"));
        assert_eq!(k1.len(), 5 + 64);
    }

    #[test]
    fn validate_path_segment_rejects_traversal_and_delimiters() {
        assert_eq!(validate_path_segment("id", "itsm").unwrap(), "itsm");
        assert!(validate_path_segment("id", "").is_err());
        assert!(validate_path_segment("id", "../admin").is_err());
        assert!(validate_path_segment("id", "a/b").is_err());
        assert!(validate_path_segment("id", "a?b=1").is_err());
        assert!(validate_path_segment("id", "a#frag").is_err());
        assert!(validate_path_segment("id", "a b").is_err());
    }

    #[test]
    fn render_ql_human_shows_gear1_banner_cost_plan_and_provenance_tags() {
        let resp = json!({
            "gear": 1,
            "query_mode": "bounded_graph_follow",
            "target_table": "incident",
            "estimated_cost_pico": 0,
            "charged_cost_pico": 0,
            "elapsed_ms": 12.5,
            "plan_summary": "Gear 1 (deterministic) on 'incident' | FOLLOW [affects_ci -> ci AS ci]",
            "columns": [
                {"name": "id", "is_inferred": false},
                {"name": "title", "is_inferred": false},
                {"name": "summary", "is_inferred": true}
            ],
            "rows": [
                {
                    "provenance": "asserted",
                    "cells": [
                        {"value": "inc-1", "origin": "verbatim"},
                        {"value": "Edge 503", "origin": "asserted"},
                        {"value": "Gateway overload", "origin": "inferred", "confidence": 0.91}
                    ]
                }
            ]
        });

        let rendered = render_ql_human(&resp, false, None);
        assert!(rendered.contains("GEAR 1"));
        assert!(rendered.contains("Est. Cost: 0 pico"));
        assert!(rendered.contains("[V] inc-1"));
        assert!(rendered.contains("[A] Edge 503"));
        assert!(rendered.contains("[I 91%] Gateway overload"));
    }

    #[test]
    fn render_env_promote_human_lists_all_five_ci_gates_and_approval_hint() {
        let resp = json!({
            "promotion": {
                "id": "promo-42",
                "from": "stage",
                "to": "prod",
                "status": "awaiting_approval",
                "manifest_sha": "abc123def456",
                "gates": [
                    {"name": "base_lock_integrity", "verdict": "pass", "message": "enscrive-base untouched"},
                    {"name": "relation_graph_integrity", "verdict": "pass", "message": "all RelationSpecs valid"},
                    {"name": "hook_dry_run", "verdict": "pass", "message": "12 hooks green"},
                    {"name": "workflow_dag_validation", "verdict": "pass", "message": "acyclic & typed"},
                    {"name": "cab_approval_gate", "verdict": "pending", "message": "awaiting CAB Chair"}
                ]
            }
        });
        let rendered = render_env_promote_human(&resp, true);
        assert!(rendered.contains("promo-42"));
        assert!(rendered.contains("base_lock_integrity"));
        assert!(rendered.contains("cab_approval_gate"));
        assert!(rendered.contains("[PASS]"));
        assert!(rendered.contains("[PENDING]"));
        assert!(rendered.contains("enscrive env promote stage prod --approve promo-42 --canvas"));
    }

    #[test]
    fn render_clone_twin_human_prints_sanitization_attestation_receipt() {
        let resp = json!({
            "gear": 2,
            "generated_count": 25,
            "charged_cost_pico": "420000000",
            "attestation": {
                "sha256": "deadbeef1234567890",
                "pii_gate_passed": true,
                "k_min": 10,
                "min_nndr_distance": 0.4125,
                "rejected_count": 2
            }
        });
        let rendered = render_clone_twin_human("prod", "dev", 2, &resp, Some("twin-abc"));
        assert!(rendered.contains("SanitizationAttestation"));
        assert!(rendered.contains("deadbeef1234567890"));
        assert!(rendered.contains("pii_gate_passed:   PASSED"));
        assert!(rendered.contains("min_nndr_distance: 0.4125"));
        assert!(rendered.contains("Rejected:          2"));
        assert!(rendered.contains("Idempotency-Key: twin-abc"));
    }

    #[test]
    fn render_workflow_run_human_prints_awaiting_approval_hint() {
        let resp = json!({
            "run": {
                "id": "wfr-99",
                "workflow_id": "wf-sev1-incident-response",
                "status": "awaiting_approval",
                "current_node_id": "n-approve",
                "approver_role": "Incident Commander",
                "approval_prompt": "Approve SEV-1 failover?",
                "step_traces": [
                    {
                        "step_index": 1,
                        "status": "completed",
                        "node_kind": "trigger",
                        "node_label": "Incident Write",
                        "elapsed_us": 5,
                        "message": "Triggered on incident"
                    }
                ]
            }
        });
        let rendered = render_workflow_run_human(&resp, false);
        assert!(rendered.contains("AWAITING APPROVAL"));
        assert!(rendered.contains("Incident Commander"));
        assert!(rendered.contains("enscrive workflow approve wfr-99"));
        assert!(rendered.contains("enscrive workflow reject wfr-99"));
    }
}
