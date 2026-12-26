//! Platform parity commands targeting Enscrive Canvas Studio (`/api/canvas/*`).
//!
//! Surfaces:
//! - `enscrive derive`        (`POST /api/canvas/derive`)
//! - `enscrive solidify`      (`POST /api/canvas/records/{id}/solidify`)
//! - `enscrive tag-assertion` (`POST /api/canvas/records/{id}/tag-assertion`)
//! - `enscrive analog verify` (`POST /api/canvas/ledger/python-analog`)
//! - `enscrive isolation drill` (`POST /api/canvas/tenants/isolation-drill`, fallback `/api/canvas/isolation/drill`)
//! - `enscrive north-star assemble|show` (`POST /api/canvas/north-star/assemble`, `GET /api/canvas/records`)
//!
//! All monetary values are parsed and rendered with exact `i128` picodollar
//! integer math (zero `f64` drift), path segments are validated fail-closed,
//! and `--json` / `--output json` stdout purity matches `unified_cli` and
//! `commands::migrate`.

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use clap::{ArgAction, Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::client::{ApiError, EnscriveClient};
use crate::commands::migrate::{format_pico_usd, parse_pico_value};
use crate::output::{
    CliResponse, EXIT_CONFIG, EXIT_FAILURE, EXIT_SUCCESS, FailureClass, OutputFormat,
};
use crate::unified_cli::{
    DEFAULT_CANVAS_URL, GlobalCliContext, UnifiedEmitMode, render_table, validate_path_segment,
};
use crate::wallet_verify::EXIT_LEDGER_DRIFT;

// ---------------------------------------------------------------------------
// Shared Canvas target arguments & source agent enum
// ---------------------------------------------------------------------------

/// Shared Canvas Studio connection and output flags for platform parity commands.
#[derive(Args, Debug, Clone)]
pub struct CanvasTargetArgs {
    /// Enscrive Canvas Studio server URL
    #[arg(
        long = "canvas",
        alias = "canvas-url",
        value_name = "URL",
        env = "ENSCRIVE_CANVAS_URL", hide_env_values = true,
        default_value = DEFAULT_CANVAS_URL,
        global = true
    )]
    pub canvas: String,

    /// Optional target environment slug (forwarded via X-Enscrive-Environment)
    #[arg(long = "env", value_name = "ENV", global = true)]
    pub env: Option<String>,

    /// Optional RBAC role header (X-Enscrive-Role) for local role testing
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

impl CanvasTargetArgs {
    pub fn resolved_canvas_url(&self) -> String {
        let trimmed = self.canvas.trim();
        if trimmed.is_empty() {
            DEFAULT_CANVAS_URL.to_string()
        } else {
            trimmed.to_string()
        }
    }
}

/// Originating agent or surface identifier for assertion provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SourceAgent {
    #[value(name = "canvas-tile")]
    CanvasTile,
    #[value(name = "agy")]
    Agy,
    #[value(name = "claude-code")]
    ClaudeCode,
    #[value(name = "codex")]
    Codex,
    #[value(name = "cursor")]
    Cursor,
    #[value(name = "grok-build")]
    GrokBuild,
}

impl SourceAgent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CanvasTile => "canvas-tile",
            Self::Agy => "agy",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::GrokBuild => "grok-build",
        }
    }
}

// ---------------------------------------------------------------------------
// Command argument structures
// ---------------------------------------------------------------------------

/// Arguments for `enscrive derive`.
#[derive(Args, Debug, Clone)]
pub struct DeriveArgs {
    /// Freeform prose text to scan for atomic assertions and UTF-8 byte spans
    #[arg(long = "text", value_name = "PROSE", conflicts_with = "file")]
    pub text: Option<String>,

    /// Path to a UTF-8 text or Markdown file containing prose to derive from
    #[arg(long = "file", value_name = "PATH", conflicts_with = "text")]
    pub file: Option<PathBuf>,

    /// Pin derivation to a specific Data Definition schema ID (omit to auto-match all built-in and custom schemas)
    #[arg(long = "schema", value_name = "SCHEMA_ID")]
    pub schema: Option<String>,

    /// Existing workspace record ID to coalesce assertions with (repeatable)
    #[arg(long = "related", value_name = "RECORD_ID", action = ArgAction::Append)]
    pub related: Vec<String>,

    /// Originating surface or agent provenance tag
    #[arg(long = "agent", value_enum)]
    pub agent: Option<SourceAgent>,

    /// Preview extracted assertions and candidate matches without persisting draft records
    #[arg(long = "dry-run", default_value_t = false)]
    pub dry_run: bool,

    #[command(flatten)]
    pub target: CanvasTargetArgs,
}

/// Arguments for `enscrive solidify <RECORD_ID>`.
#[derive(Args, Debug, Clone)]
pub struct SolidifyArgs {
    /// Draft or proposed record identifier to promote to active
    #[arg(value_name = "RECORD_ID")]
    pub record_id: String,

    #[command(flatten)]
    pub target: CanvasTargetArgs,
}

/// Arguments for `enscrive tag-assertion <RECORD_ID> --quote <TEXT>`.
#[derive(Args, Debug, Clone)]
pub struct TagAssertionArgs {
    /// Existing mutable record identifier to attach the assertion onto
    #[arg(value_name = "RECORD_ID")]
    pub record_id: String,

    /// Verbatim quote to tag onto the record
    #[arg(long = "quote", value_name = "TEXT")]
    pub quote: String,

    /// Optional starting UTF-8 byte offset of the quote
    #[arg(long = "byte-start", value_name = "OFFSET")]
    pub byte_start: Option<usize>,

    /// Optional ending UTF-8 byte offset of the quote
    #[arg(long = "byte-end", value_name = "OFFSET")]
    pub byte_end: Option<usize>,

    /// Optional originating surface or agent provenance tag
    #[arg(long = "agent", value_enum)]
    pub agent: Option<SourceAgent>,

    /// Optional target schema field hint for this assertion
    #[arg(long = "field-hint", value_name = "FIELD")]
    pub field_hint: Option<String>,

    /// Optional operator or reviewer note attached alongside the quote
    #[arg(long = "note", value_name = "NOTE")]
    pub note: Option<String>,

    #[command(flatten)]
    pub target: CanvasTargetArgs,
}

/// Arguments for `enscrive analog`.
#[derive(Args, Debug, Clone)]
pub struct AnalogArgs {
    #[command(flatten)]
    pub target: CanvasTargetArgs,

    #[command(subcommand)]
    pub sub: AnalogSubcommand,
}

/// Subcommands under `enscrive analog`.
#[derive(Subcommand, Debug, Clone)]
pub enum AnalogSubcommand {
    /// Verify the live ledger and disk rent against the frozen Python analog oracle
    Verify,
}

/// Arguments for `enscrive isolation`.
#[derive(Args, Debug, Clone)]
pub struct IsolationArgs {
    #[command(flatten)]
    pub target: CanvasTargetArgs,

    #[command(subcommand)]
    pub sub: IsolationSubcommand,
}

/// Subcommands under `enscrive isolation`.
#[derive(Subcommand, Debug, Clone)]
pub enum IsolationSubcommand {
    /// Execute a live physical cross-tenant LanceDB fail-closed isolation drill
    Drill(IsolationDrillArgs),
}

/// Arguments for `enscrive isolation drill`.
#[derive(Args, Debug, Clone)]
pub struct IsolationDrillArgs {
    /// Optional first tenant identifier for the isolation drill
    #[arg(long = "tenant-a", value_name = "TENANT_ID")]
    pub tenant_a: Option<String>,

    /// Optional second tenant identifier for the isolation drill
    #[arg(long = "tenant-b", value_name = "TENANT_ID")]
    pub tenant_b: Option<String>,
}

/// Arguments for `enscrive north-star`.
#[derive(Args, Debug, Clone)]
pub struct NorthStarArgs {
    #[command(flatten)]
    pub target: CanvasTargetArgs,

    #[command(subcommand)]
    pub sub: NorthStarSubcommand,
}

/// Subcommands under `enscrive north-star`.
#[derive(Subcommand, Debug, Clone)]
pub enum NorthStarSubcommand {
    /// Assemble a North Star charter and pillar lenses from a plain-English vision statement
    Assemble(NorthStarAssembleArgs),

    /// Display the active code-north-star charter record
    Show(NorthStarShowArgs),
}

/// Arguments for `enscrive north-star assemble`.
#[derive(Args, Debug, Clone)]
pub struct NorthStarAssembleArgs {
    /// Plain-English North Star vision statement
    #[arg(long = "vision", value_name = "TEXT", conflicts_with = "vision_file")]
    pub vision: Option<String>,

    /// Path to a UTF-8 text or Markdown file containing the North Star vision statement
    #[arg(long = "vision-file", value_name = "PATH", conflicts_with = "vision")]
    pub vision_file: Option<PathBuf>,

    /// Optional codebase identifier to scope absorbed repository biographies
    #[arg(long = "codebase-id", value_name = "ID")]
    pub codebase_id: Option<String>,

    /// Optional charter title override
    #[arg(long = "title", value_name = "TITLE")]
    pub title: Option<String>,

    /// Refine decomposed vision clauses using the configured frontier LLM provider
    #[arg(long = "refine-llm", default_value_t = false)]
    pub refine_llm: bool,
}

/// Arguments for `enscrive north-star show`.
#[derive(Args, Debug, Clone)]
pub struct NorthStarShowArgs {
    /// Optional codebase identifier filter when multiple charters exist
    #[arg(long = "codebase-id", value_name = "ID")]
    pub codebase_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Shared client, header, emission & error helpers
// ---------------------------------------------------------------------------

fn build_canvas_client(global: &GlobalCliContext, target: &CanvasTargetArgs) -> EnscriveClient {
    let base_url = target.resolved_canvas_url();
    let api_key = global.api_key.clone().unwrap_or_default();
    EnscriveClient::new(base_url, api_key, global.embedding_provider_key.clone())
}

fn build_canvas_headers(
    env: Option<&str>,
    role: Option<&str>,
) -> Result<Vec<(&'static str, String)>, String> {
    let mut headers = Vec::new();
    if let Some(raw_env) = env.map(str::trim).filter(|s| !s.is_empty()) {
        let valid_env = validate_path_segment("environment", raw_env)?;
        headers.push(("X-Enscrive-Environment", valid_env));
    }
    if let Some(raw_role) = role.map(str::trim).filter(|s| !s.is_empty()) {
        if raw_role.chars().any(char::is_control) {
            return Err("invalid --role: control characters are forbidden".to_string());
        }
        headers.push(("X-Enscrive-Role", raw_role.to_string()));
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

fn emit_verification_failure(
    mode: UnifiedEmitMode,
    cmd: &str,
    data: Value,
    human: String,
    summary: String,
    exit_code: i32,
) -> ! {
    match mode {
        UnifiedEmitMode::Human => {
            println!("{human}");
            std::process::exit(exit_code);
        }
        UnifiedEmitMode::RawJson => {
            println!(
                "{}",
                serde_json::to_string_pretty(&data).expect("serialize JSON")
            );
            std::process::exit(exit_code);
        }
        UnifiedEmitMode::EnvelopeJson => {
            CliResponse::fail(cmd, summary, FailureClass::ApiError, exit_code)
                .emit(OutputFormat::Json)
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

fn format_canvas_api_error(err: &ApiError) -> Option<(String, FailureClass, i32)> {
    let ApiError::Http4xx {
        status,
        message,
        body,
        ..
    } = err
    else {
        return None;
    };

    let err_code = body
        .get("error")
        .or_else(|| body.get("code"))
        .and_then(Value::as_str)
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
                 Pass --role <role> with '{required_cap}' in local Canvas Studio or authenticate with an authorized role."
            ),
            FailureClass::ApiError,
            EXIT_FAILURE,
        ));
    }

    if *status == 403
        && (err_code == "CrossTenantDenied"
            || err_code == "cross_tenant_denied"
            || message.contains("CrossTenantDenied"))
    {
        let detail = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(message.as_str());
        return Some((
            format!("HTTP 403 [CrossTenantDenied]: {detail}"),
            FailureClass::ApiError,
            EXIT_FAILURE,
        ));
    }

    if *status == 403 && !err_code.is_empty() {
        let detail = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(message.as_str());
        return Some((
            format!("HTTP 403 [{err_code}]: {detail}"),
            FailureClass::ApiError,
            EXIT_FAILURE,
        ));
    }

    None
}

fn emit_canvas_api_error(mode: UnifiedEmitMode, cmd: &str, err: ApiError) -> ! {
    if let Some((msg, class, code)) = format_canvas_api_error(&err) {
        emit_failure(mode, cmd, msg, class, code);
    }
    let resp = crate::request_failure(cmd, err);
    resp.emit(mode.as_output_format())
}

// ---------------------------------------------------------------------------
// 1. `enscrive derive`
// ---------------------------------------------------------------------------

pub async fn run_derive(global: &GlobalCliContext, args: &DeriveArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    let cmd = "derive";

    let prose = match (&args.text, &args.file) {
        (Some(t), None) => t.clone(),
        (None, Some(path)) => match fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) => emit_failure(
                mode,
                cmd,
                format!("failed to read --file '{}': {e}", path.display()),
                FailureClass::Config,
                EXIT_CONFIG,
            ),
        },
        (None, None) => String::new(),
        (Some(_), Some(_)) => emit_failure(
            mode,
            cmd,
            "pass either --text <PROSE> or --file <PATH>, not both".to_string(),
            FailureClass::Config,
            EXIT_CONFIG,
        ),
    };

    let related: Vec<String> = args
        .related
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .map(String::from)
        .collect();

    if prose.trim().is_empty() && related.is_empty() {
        emit_failure(
            mode,
            cmd,
            "provide prose via --text <PROSE> or --file <PATH>, or pass at least one --related <RECORD_ID>"
                .to_string(),
            FailureClass::Config,
            EXIT_CONFIG,
        );
    }

    let headers =
        match build_canvas_headers(args.target.env.as_deref(), args.target.role.as_deref()) {
            Ok(h) => h,
            Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
        };

    let mut body = Map::new();
    body.insert("text".to_string(), json!(prose));
    body.insert("source_record_ids".to_string(), json!(related));
    body.insert("auto_persist_drafts".to_string(), json!(!args.dry_run));

    if let Some(ref schema_raw) = args.schema {
        let schema_id = match validate_path_segment("schema id", schema_raw) {
            Ok(s) => s,
            Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
        };
        body.insert("target_schema_id".to_string(), json!(schema_id));
        body.insert("auto_match_schemas".to_string(), json!(false));
    } else {
        body.insert("auto_match_schemas".to_string(), json!(true));
    }

    if let Some(agent) = args.agent {
        body.insert("source_agent".to_string(), json!(agent.as_str()));
    }

    let client = build_canvas_client(global, &args.target);
    match client
        .send_json_with_headers(
            Method::POST,
            "/api/canvas/derive",
            Some(Value::Object(body)),
            &headers,
        )
        .await
    {
        Ok(data) => {
            let human = render_derive_human(&data);
            emit_success(mode, cmd, data, human);
        }
        Err(err) => emit_canvas_api_error(mode, cmd, err),
    }
}

// ---------------------------------------------------------------------------
// 2. `enscrive solidify <RECORD_ID>`
// ---------------------------------------------------------------------------

pub async fn run_solidify(global: &GlobalCliContext, args: &SolidifyArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    let cmd = "solidify";

    let record_id = match validate_path_segment("record id", &args.record_id) {
        Ok(id) => id,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let headers =
        match build_canvas_headers(args.target.env.as_deref(), args.target.role.as_deref()) {
            Ok(h) => h,
            Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
        };

    let client = build_canvas_client(global, &args.target);
    let path = format!("/api/canvas/records/{record_id}/solidify");
    match client
        .send_json_with_headers(Method::POST, &path, Some(json!({})), &headers)
        .await
    {
        Ok(data) => {
            let human = render_solidify_human(&record_id, &data);
            emit_success(mode, cmd, data, human);
        }
        Err(err) => emit_canvas_api_error(mode, cmd, err),
    }
}

// ---------------------------------------------------------------------------
// 3. `enscrive tag-assertion <RECORD_ID> --quote <TEXT>`
// ---------------------------------------------------------------------------

pub async fn run_tag_assertion(global: &GlobalCliContext, args: &TagAssertionArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    let cmd = "tag-assertion";

    let record_id = match validate_path_segment("record id", &args.record_id) {
        Ok(id) => id,
        Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
    };

    let quote = args.quote.trim();
    if quote.is_empty() {
        emit_failure(
            mode,
            cmd,
            "--quote must not be empty".to_string(),
            FailureClass::Config,
            EXIT_CONFIG,
        );
    }

    if let (Some(start), Some(end)) = (args.byte_start, args.byte_end)
        && end < start
    {
        emit_failure(
            mode,
            cmd,
            format!("invalid byte span [{start}..{end}]: --byte-end must be >= --byte-start"),
            FailureClass::Config,
            EXIT_CONFIG,
        );
    }

    let headers =
        match build_canvas_headers(args.target.env.as_deref(), args.target.role.as_deref()) {
            Ok(h) => h,
            Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
        };

    let mut body = Map::new();
    body.insert("quote".to_string(), json!(quote));
    if let Some(start) = args.byte_start {
        body.insert("byte_start".to_string(), json!(start));
    }
    if let Some(end) = args.byte_end {
        body.insert("byte_end".to_string(), json!(end));
    }
    if let Some(agent) = args.agent {
        body.insert("source_agent".to_string(), json!(agent.as_str()));
    }
    if let Some(ref field_hint) = args.field_hint {
        let trimmed = field_hint.trim();
        if !trimmed.is_empty() {
            body.insert("field_hint".to_string(), json!(trimmed));
        }
    }
    if let Some(ref note) = args.note {
        let trimmed = note.trim();
        if !trimmed.is_empty() {
            body.insert("note".to_string(), json!(trimmed));
        }
    }

    let client = build_canvas_client(global, &args.target);
    let path = format!("/api/canvas/records/{record_id}/tag-assertion");
    match client
        .send_json_with_headers(Method::POST, &path, Some(Value::Object(body)), &headers)
        .await
    {
        Ok(data) => {
            let human = render_tag_assertion_human(&record_id, quote, &data);
            emit_success(mode, cmd, data, human);
        }
        Err(err) => emit_canvas_api_error(mode, cmd, err),
    }
}

// ---------------------------------------------------------------------------
// 4. `enscrive analog verify`
// ---------------------------------------------------------------------------

pub async fn run_analog(global: &GlobalCliContext, args: &AnalogArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    match &args.sub {
        AnalogSubcommand::Verify => {
            let cmd = "analog verify";
            let headers =
                match build_canvas_headers(args.target.env.as_deref(), args.target.role.as_deref())
                {
                    Ok(h) => h,
                    Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
                };
            let client = build_canvas_client(global, &args.target);
            match client
                .send_json_with_headers(
                    Method::POST,
                    "/api/canvas/ledger/python-analog",
                    Some(json!({})),
                    &headers,
                )
                .await
            {
                Ok(data) => {
                    let human = render_analog_verify_human(&data);
                    let passed = analog_verification_passed(&data);
                    if passed {
                        emit_success(mode, cmd, data, human);
                    } else {
                        let summary = analog_failure_summary(&data);
                        emit_verification_failure(
                            mode,
                            cmd,
                            data,
                            human,
                            summary,
                            EXIT_LEDGER_DRIFT,
                        );
                    }
                }
                Err(err) => emit_canvas_api_error(mode, cmd, err),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 5. `enscrive isolation drill`
// ---------------------------------------------------------------------------

pub async fn run_isolation(global: &GlobalCliContext, args: &IsolationArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    match &args.sub {
        IsolationSubcommand::Drill(drill_args) => {
            let cmd = "isolation drill";
            let headers =
                match build_canvas_headers(args.target.env.as_deref(), args.target.role.as_deref())
                {
                    Ok(h) => h,
                    Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
                };

            let mut body = Map::new();
            if let Some(ref ta) = drill_args.tenant_a {
                let valid = match validate_path_segment("tenant-a", ta) {
                    Ok(v) => v,
                    Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
                };
                body.insert("tenant_a".to_string(), json!(valid));
            }
            if let Some(ref tb) = drill_args.tenant_b {
                let valid = match validate_path_segment("tenant-b", tb) {
                    Ok(v) => v,
                    Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
                };
                body.insert("tenant_b".to_string(), json!(valid));
            }

            let payload = Value::Object(body);
            let client = build_canvas_client(global, &args.target);

            // Live enscrive-canvas mounts `POST /api/canvas/tenants/isolation-drill`.
            // Fall back cleanly on HTTP 404 to `POST /api/canvas/isolation/drill`
            // so proxies or gateways exposing the shorter alias work seamlessly too.
            let resp = match client
                .send_json_with_headers(
                    Method::POST,
                    "/api/canvas/tenants/isolation-drill",
                    Some(payload.clone()),
                    &headers,
                )
                .await
            {
                Ok(data) => Ok(data),
                Err(ApiError::Http4xx { status: 404, .. }) => {
                    client
                        .send_json_with_headers(
                            Method::POST,
                            "/api/canvas/isolation/drill",
                            Some(payload),
                            &headers,
                        )
                        .await
                }
                Err(err) => Err(err),
            };

            match resp {
                Ok(data) => {
                    let human = render_isolation_drill_human(&data);
                    if isolation_drill_passed(&data) {
                        emit_success(mode, cmd, data, human);
                    } else {
                        let summary = isolation_failure_summary(&data);
                        emit_verification_failure(mode, cmd, data, human, summary, EXIT_FAILURE);
                    }
                }
                Err(err) => emit_canvas_api_error(mode, cmd, err),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 6. `enscrive north-star` (`assemble` / `show`)
// ---------------------------------------------------------------------------

pub async fn run_north_star(global: &GlobalCliContext, args: &NorthStarArgs) -> ! {
    let mode = UnifiedEmitMode::resolve(global.output_format, args.target.json);
    match &args.sub {
        NorthStarSubcommand::Assemble(assemble) => {
            let cmd = "north-star assemble";

            let statement = match (&assemble.vision, &assemble.vision_file) {
                (Some(v), None) => v.clone(),
                (None, Some(path)) => match fs::read_to_string(path) {
                    Ok(content) => content,
                    Err(e) => emit_failure(
                        mode,
                        cmd,
                        format!("failed to read --vision-file '{}': {e}", path.display()),
                        FailureClass::Config,
                        EXIT_CONFIG,
                    ),
                },
                (None, None) => emit_failure(
                    mode,
                    cmd,
                    "provide a North Star vision via --vision <TEXT> or --vision-file <PATH>"
                        .to_string(),
                    FailureClass::Config,
                    EXIT_CONFIG,
                ),
                (Some(_), Some(_)) => emit_failure(
                    mode,
                    cmd,
                    "pass either --vision <TEXT> or --vision-file <PATH>, not both".to_string(),
                    FailureClass::Config,
                    EXIT_CONFIG,
                ),
            };

            if statement.trim().is_empty() {
                emit_failure(
                    mode,
                    cmd,
                    "North Star vision statement must not be empty".to_string(),
                    FailureClass::Config,
                    EXIT_CONFIG,
                );
            }

            let headers =
                match build_canvas_headers(args.target.env.as_deref(), args.target.role.as_deref())
                {
                    Ok(h) => h,
                    Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
                };

            let mut body = Map::new();
            body.insert("statement".to_string(), json!(statement.trim()));
            body.insert("use_frontier_llm".to_string(), json!(assemble.refine_llm));
            if let Some(ref codebase_id) = assemble.codebase_id {
                let trimmed = codebase_id.trim();
                if !trimmed.is_empty() {
                    body.insert("codebase_id".to_string(), json!(trimmed));
                }
            }
            if let Some(ref title) = assemble.title {
                let trimmed = title.trim();
                if !trimmed.is_empty() {
                    body.insert("title".to_string(), json!(trimmed));
                }
            }

            let client = build_canvas_client(global, &args.target);
            match client
                .send_json_with_headers(
                    Method::POST,
                    "/api/canvas/north-star/assemble",
                    Some(Value::Object(body)),
                    &headers,
                )
                .await
            {
                Ok(data) => {
                    let human = render_north_star_assemble_human(&data);
                    emit_success(mode, cmd, data, human);
                }
                Err(err) => emit_canvas_api_error(mode, cmd, err),
            }
        }
        NorthStarSubcommand::Show(show) => {
            let cmd = "north-star show";
            let headers =
                match build_canvas_headers(args.target.env.as_deref(), args.target.role.as_deref())
                {
                    Ok(h) => h,
                    Err(msg) => emit_failure(mode, cmd, msg, FailureClass::Config, EXIT_CONFIG),
                };

            let query = vec![
                ("schema_id", "code-north-star".to_string()),
                ("status", "active".to_string()),
            ];
            let client = build_canvas_client(global, &args.target);
            match client
                .get_json_with_query_and_headers("/api/canvas/records", &query, &headers)
                .await
            {
                Ok(data) => {
                    let matched =
                        select_active_north_star_records(&data, show.codebase_id.as_deref());
                    let active = matched.first().cloned();
                    let payload = json!({
                        "found": active.is_some(),
                        "charter": active,
                        "count": matched.len(),
                        "records": matched,
                    });
                    let human = render_north_star_show_human(&payload);
                    emit_success(mode, cmd, payload, human);
                }
                Err(err) => emit_canvas_api_error(mode, cmd, err),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Exact i128 picodollar & verification helpers
// ---------------------------------------------------------------------------

fn format_pico_with_usd(raw: Option<&Value>, fallback_usd: Option<&str>) -> String {
    match parse_pico_value(raw) {
        Ok(Some(pico)) => {
            let usd = fallback_usd
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format_pico_usd(pico));
            format!("{pico} p$ ({usd})")
        }
        Ok(None) => {
            if let Some(usd) = fallback_usd.map(str::trim).filter(|s| !s.is_empty()) {
                format!("0 p$ ({usd})")
            } else {
                "0 p$ ($0.000000)".to_string()
            }
        }
        Err(_) => "INVALID_PICO".to_string(),
    }
}

fn value_scalar_inline(v: &Value) -> String {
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
                    .map(value_scalar_inline)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        Value::Object(_) => serde_json::to_string(v).unwrap_or_else(|_| "{...}".to_string()),
    }
}

fn short_digest(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= 16 {
        trimmed.to_string()
    } else {
        format!("{}…", &trimmed[..16])
    }
}

/// Evaluate whether a `POST /api/canvas/ledger/python-analog` verification report
/// satisfies exact `0 p$` drift and all cryptographic/conservation invariants.
pub fn analog_verification_passed(data: &Value) -> bool {
    let drift_pico = parse_pico_value(
        data.get("drift_pico_str")
            .or_else(|| data.get("drift_pico")),
    )
    .ok()
    .flatten()
    .unwrap_or(1);

    let exact_conservation_ok = data
        .get("exact_conservation_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sha256_chain_ok = data
        .get("sha256_chain_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let disk_rent_fraction_ok = data
        .get("disk_rent_fraction_ok")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let room_core_laws_ok = data
        .get("room_core_laws_ok")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mode = data.get("mode").and_then(Value::as_str).unwrap_or("");
    let freeze_ok = if mode == "python_oracle_verified" {
        data.get("freeze_sha256_valid")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    } else {
        true
    };

    drift_pico == 0
        && exact_conservation_ok
        && sha256_chain_ok
        && disk_rent_fraction_ok
        && room_core_laws_ok
        && freeze_ok
}

fn analog_failure_summary(data: &Value) -> String {
    let drift = parse_pico_value(
        data.get("drift_pico_str")
            .or_else(|| data.get("drift_pico")),
    )
    .ok()
    .flatten()
    .map(|p| format!("{p} p$"))
    .unwrap_or_else(|| "unknown".to_string());
    let details = data
        .get("details")
        .and_then(Value::as_str)
        .unwrap_or("analog oracle verification failed");
    format!("Python analog ledger verification FAILED (drift={drift}): {details}")
}

/// Evaluate whether a Cross-Tenant LanceDB isolation drill passed every probe.
pub fn isolation_drill_passed(data: &Value) -> bool {
    let drill = data.get("drill").unwrap_or(data);
    let top_passed = drill
        .get("passed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let probes = drill
        .get("probes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let probes_ok = !probes.is_empty()
        && probes
            .iter()
            .all(|p| p.get("passed").and_then(Value::as_bool).unwrap_or(false));
    top_passed && probes_ok
}

fn isolation_failure_summary(data: &Value) -> String {
    let drill = data.get("drill").unwrap_or(data);
    let probes = drill
        .get("probes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let passed_count = probes
        .iter()
        .filter(|p| p.get("passed").and_then(Value::as_bool).unwrap_or(false))
        .count();
    format!(
        "Cross-tenant LanceDB isolation drill FAILED ({passed_count}/{} probes passed)",
        probes.len()
    )
}

/// Filter `GET /api/canvas/records` results down to active `code-north-star` records,
/// ordered newest `updated_at` first.
pub fn select_active_north_star_records(data: &Value, codebase_id: Option<&str>) -> Vec<Value> {
    let records = data
        .get("records")
        .and_then(Value::as_array)
        .or_else(|| data.as_array())
        .cloned()
        .unwrap_or_default();

    let mut matched: Vec<Value> = records
        .into_iter()
        .filter(|r| {
            let schema_ok = r
                .get("schema_id")
                .and_then(Value::as_str)
                .is_some_and(|s| s == "code-north-star");
            let status_ok = r
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("active"));
            let cb_ok = match codebase_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(want) => r
                    .get("data")
                    .and_then(|d| d.get("codebase_id"))
                    .and_then(Value::as_str)
                    .is_some_and(|got| got.eq_ignore_ascii_case(want)),
                None => true,
            };
            schema_ok && status_ok && cb_ok
        })
        .collect();

    matched.sort_by(|a, b| {
        let ta = a
            .get("updated_at")
            .or_else(|| a.get("data").and_then(|d| d.get("updated_at")))
            .and_then(Value::as_str)
            .unwrap_or("");
        let tb = b
            .get("updated_at")
            .or_else(|| b.get("data").and_then(|d| d.get("updated_at")))
            .and_then(Value::as_str)
            .unwrap_or("");
        tb.cmp(ta)
    });

    matched
}

// ---------------------------------------------------------------------------
// Human-readable terminal renderers
// ---------------------------------------------------------------------------

/// Format `enscrive derive` output: UTF-8 byte spans, matching prior records,
/// coalesced `DRAFT` records with field provenance, and exact `i128` billing receipt.
pub fn render_derive_human(data: &Value) -> String {
    let assertions = data
        .get("assertions_gathered")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let prose_spans = data
        .get("prose_span_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let record_fields = data
        .get("record_field_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let matched_records = data
        .get("matched_records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let draft_records = data
        .get("draft_records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let candidates = data
        .get("candidates_evaluated")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let provenance_map = data
        .get("field_provenance_by_record")
        .and_then(Value::as_object);
    let source_agent = data.get("source_agent").and_then(Value::as_str);

    let mut out = String::new();
    let _ = writeln!(&mut out, "Assertion-Driven Derivation");
    let _ = write!(
        &mut out,
        "Assertions: {} ({prose_spans} UTF-8 spans, {record_fields} record fields)  |  Prior Matches: {}  |  Coalesced Drafts: {}",
        assertions.len(),
        matched_records.len(),
        draft_records.len()
    );
    if let Some(agent) = source_agent {
        let _ = write!(&mut out, "  |  Agent: {agent}");
    }
    out.push('\n');

    // 1. Extracted UTF-8 byte spans & record assertions
    if !assertions.is_empty() {
        let _ = writeln!(&mut out, "\nExtracted Assertions ({}):", assertions.len());
        let headers = vec![
            "ID".to_string(),
            "SOURCE".to_string(),
            "UTF-8 SPAN".to_string(),
            "QUOTE".to_string(),
        ];
        let rows: Vec<Vec<String>> = assertions
            .iter()
            .map(|a| {
                let id = a
                    .get("assertion_id")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let kind = a
                    .get("source_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("text_span");
                let source = if kind == "record_field" {
                    let rec = a
                        .get("source_record_id")
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    let field = a.get("source_field").and_then(Value::as_str).unwrap_or("?");
                    format!("rec:{rec}.{field}")
                } else {
                    a.get("source_id")
                        .and_then(Value::as_str)
                        .unwrap_or("note")
                        .to_string()
                };
                let span = match (
                    a.get("byte_start").and_then(Value::as_u64),
                    a.get("byte_end").and_then(Value::as_u64),
                ) {
                    (Some(s), Some(e)) => format!("[{s}..{e}B]"),
                    _ => "-".to_string(),
                };
                let quote = a
                    .get("quote")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                vec![id, source, span, quote]
            })
            .collect();
        let _ = writeln!(&mut out, "{}", render_table(&headers, &rows, 56));
    }

    // 2. Matching prior records
    if !matched_records.is_empty() {
        let _ = writeln!(
            &mut out,
            "\nMatching Prior Records ({}):",
            matched_records.len()
        );
        let headers = vec![
            "RECORD ID".to_string(),
            "SCHEMA".to_string(),
            "STATUS".to_string(),
            "SCORE".to_string(),
            "TITLE".to_string(),
            "MATCHED QUOTE".to_string(),
        ];
        let rows: Vec<Vec<String>> = matched_records
            .iter()
            .map(|m| {
                let rid = m
                    .get("record_id")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let schema = m
                    .get("schema_id")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let status = m
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let score = m
                    .get("similarity_score")
                    .and_then(Value::as_f64)
                    .map(|s| format!("{:.2}", s))
                    .unwrap_or_else(|| "-".to_string());
                let title = m
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let quote = m
                    .get("matched_assertion_quote")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                vec![rid, schema, status, score, title, quote]
            })
            .collect();
        let _ = writeln!(&mut out, "{}", render_table(&headers, &rows, 42));
    }

    // 3. Organically coalesced DRAFT records with field provenance
    if draft_records.is_empty() {
        let _ = writeln!(&mut out, "\nNo DRAFT records coalesced.");
    } else {
        let _ = writeln!(
            &mut out,
            "\nCoalesced DRAFT Records ({}):",
            draft_records.len()
        );
        for rec in &draft_records {
            let rid = rec.get("id").and_then(Value::as_str).unwrap_or("-");
            let schema_id = rec.get("schema_id").and_then(Value::as_str).unwrap_or("-");
            let status = rec
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("draft")
                .to_uppercase();

            let cov_str = candidates
                .iter()
                .find(|c| {
                    c.get("draft_record_id").and_then(Value::as_str) == Some(rid)
                        || c.get("schema_id").and_then(Value::as_str) == Some(schema_id)
                })
                .map(|c| {
                    let coalesced = c
                        .get("fields_coalesced")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let total = c.get("total_fields").and_then(Value::as_u64).unwrap_or(0);
                    let pct = c.get("coverage_pct").and_then(Value::as_f64).unwrap_or(0.0);
                    format!(" ({coalesced}/{total} fields · {pct:.0}%)")
                })
                .unwrap_or_default();

            let _ = writeln!(
                &mut out,
                "\n  [{status}] {rid}  schema={schema_id}{cov_str}"
            );

            let prov_entries = provenance_map
                .and_then(|m| m.get(rid))
                .and_then(Value::as_array)
                .or_else(|| {
                    rec.get("data")
                        .and_then(|d| d.get("_derivation_provenance"))
                        .and_then(|p| p.get("field_provenance"))
                        .and_then(Value::as_array)
                });

            if let Some(entries) = prov_entries
                && !entries.is_empty()
            {
                let headers = vec![
                    "FIELD".to_string(),
                    "VALUE".to_string(),
                    "PROVENANCE".to_string(),
                ];
                let rows: Vec<Vec<String>> = entries
                    .iter()
                    .map(|p| {
                        let field = p
                            .get("field")
                            .and_then(Value::as_str)
                            .unwrap_or("-")
                            .to_string();
                        let val = value_scalar_inline(p.get("value").unwrap_or(&Value::Null));
                        let source_kind = p
                            .get("source_kind")
                            .and_then(Value::as_str)
                            .unwrap_or("text_span");
                        let source_id =
                            p.get("source_id").and_then(Value::as_str).unwrap_or("note");
                        let prov = match (
                            p.get("byte_start").and_then(Value::as_u64),
                            p.get("byte_end").and_then(Value::as_u64),
                        ) {
                            (Some(s), Some(e)) => format!("<- note [{s}..{e}B]"),
                            _ if source_kind == "record_field" => format!("<- rec:{source_id}"),
                            _ => format!("<- {source_id}"),
                        };
                        vec![field, val, prov]
                    })
                    .collect();
                let _ = writeln!(&mut out, "{}", render_table(&headers, &rows, 48));
            }
            let _ = writeln!(&mut out, "  Solidify: enscrive solidify {rid}");
        }
    }

    // 4. Exact i128 picodollar billing receipt
    let billed_display = format_pico_with_usd(
        data.get("billed_pico"),
        data.get("billed_usd").and_then(Value::as_str),
    );
    let ledger_tx = data
        .get("ledger_tx_id")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let _ = writeln!(&mut out, "\nBilling Receipt (Exact i128 Picodollars)");
    let _ = writeln!(&mut out, "  Billed:       {billed_display}");
    let _ = writeln!(&mut out, "  Ledger Tx ID: {ledger_tx}");
    if let Some(cost) = data.get("cost").and_then(Value::as_object)
        && let Some(chain_ok) = cost.get("chain_verified").and_then(Value::as_bool)
    {
        let drift = parse_pico_value(
            cost.get("drift_pico_str")
                .or_else(|| cost.get("drift_pico")),
        )
        .ok()
        .flatten()
        .unwrap_or(0);
        let _ = writeln!(
            &mut out,
            "  Ledger Chain: {} (drift: {drift} p$)",
            if chain_ok { "VERIFIED" } else { "FAILED" }
        );
    }

    out.trim_end().to_string()
}

/// Format `enscrive solidify <RECORD_ID>`.
pub fn render_solidify_human(requested_id: &str, data: &Value) -> String {
    let solidified = data
        .get("solidified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let already_active = data
        .get("already_active")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let rec = data.get("record").unwrap_or(&Value::Null);
    let record_id = rec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(requested_id);
    let schema_id = rec.get("schema_id").and_then(Value::as_str).unwrap_or("-");
    let status = rec
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    let updated_at = rec.get("updated_at").and_then(Value::as_str).unwrap_or("-");
    let ledger_tx = data
        .get("ledger_tx_id")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let upstream_synced = data
        .get("upstream_synced")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let transition = if solidified {
        "draft -> active [SOLIDIFIED]"
    } else if already_active {
        "active (already active)"
    } else {
        status
    };

    let mut out = String::new();
    let _ = writeln!(&mut out, "Record Solidified: {record_id}  ({transition})");
    let _ = writeln!(&mut out, "  Schema:          {schema_id}");
    let _ = writeln!(&mut out, "  Status:          {status}");
    let _ = writeln!(&mut out, "  Updated At:      {updated_at}");
    let _ = writeln!(&mut out, "  Upstream Synced: {upstream_synced}");

    let workflows = data
        .get("workflows_triggered")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let events = data
        .get("workflow_events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let _ = writeln!(
        &mut out,
        "\nWorkflows Triggered: {} (events: {})",
        workflows.len(),
        events.len()
    );
    if !workflows.is_empty() {
        let headers = vec![
            "RUN ID".to_string(),
            "WORKFLOW".to_string(),
            "STATUS".to_string(),
        ];
        let rows: Vec<Vec<String>> = workflows
            .iter()
            .map(|w| {
                let run_id = w
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let wf_id = w
                    .get("workflow_id")
                    .or_else(|| w.get("workflow_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let st = w
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                vec![run_id, wf_id, st]
            })
            .collect();
        let _ = writeln!(&mut out, "{}", render_table(&headers, &rows, 44));
    }

    let ledger_status = if let Some(verified) = data
        .get("ledger_verified")
        .or_else(|| data.get("cost").and_then(|c| c.get("chain_verified")))
        .and_then(Value::as_bool)
    {
        if verified { "VERIFIED" } else { "UNVERIFIED" }
    } else if ledger_tx != "-" {
        "RECORDED (SHA-256 chain sealed)"
    } else {
        "NO DEBIT"
    };

    let _ = writeln!(&mut out, "\nLedger Verification");
    let _ = writeln!(&mut out, "  Status:       {ledger_status}");
    let _ = writeln!(&mut out, "  Ledger Tx ID: {ledger_tx}");

    out.trim_end().to_string()
}

/// Format `enscrive tag-assertion <RECORD_ID> --quote <TEXT>`.
pub fn render_tag_assertion_human(requested_id: &str, quote: &str, data: &Value) -> String {
    let tagged = data.get("tagged").and_then(Value::as_bool).unwrap_or(true);
    let assertion_id = data
        .get("assertion_id")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let rec = data.get("record").unwrap_or(&Value::Null);
    let record_id = rec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(requested_id);
    let schema_id = rec.get("schema_id").and_then(Value::as_str).unwrap_or("-");
    let status = rec.get("status").and_then(Value::as_str).unwrap_or("-");
    let total_tagged = rec
        .get("assertion_ids")
        .and_then(Value::as_array)
        .map(Vec::len)
        .or_else(|| {
            rec.get("data")
                .and_then(|d| d.get("_tagged_assertions"))
                .and_then(Value::as_array)
                .map(Vec::len)
        })
        .unwrap_or(1);

    let badge = if tagged { "TAGGED" } else { "UNCHANGED" };
    format!(
        "Assertion {badge}\n\
         Record ID:         {record_id} (schema={schema_id}, status={status})\n\
         Assertion ID:      {assertion_id}\n\
         Quote:             \"{quote}\"\n\
         Tagged Assertions: {total_tagged}"
    )
}

/// Format `enscrive analog verify`.
pub fn render_analog_verify_human(data: &Value) -> String {
    let mode = data
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("rust_resum_fallback");
    let mode_label = if mode == "python_oracle_verified" {
        "PYTHON ORACLE VERIFIED"
    } else {
        "RUST RE-SUM FALLBACK"
    };
    let freeze_valid = data
        .get("freeze_sha256_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let files_verified = data
        .get("files_verified")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let files_total = data.get("files_total").and_then(Value::as_u64).unwrap_or(0);
    let machine_count = data
        .get("machine_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let machines: Vec<String> = data
        .get("machines_loaded")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let tx_count = data.get("tx_count").and_then(Value::as_u64).unwrap_or(0);
    let drift_pico = parse_pico_value(
        data.get("drift_pico_str")
            .or_else(|| data.get("drift_pico")),
    )
    .ok()
    .flatten();
    let drift_display = match drift_pico {
        Some(0) => "0 p$ (EXACT ZERO DRIFT)".to_string(),
        Some(p) => format!("{p} p$ ({}) [DRIFT DETECTED]", format_pico_usd(p)),
        None => "UNKNOWN".to_string(),
    };
    let conservation_ok = data
        .get("exact_conservation_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chain_ok = data
        .get("sha256_chain_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let rent_ok = data
        .get("disk_rent_fraction_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let laws_ok = data
        .get("room_core_laws_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let python_ver = data
        .get("python_version")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let model_dir = data.get("model_dir").and_then(Value::as_str).unwrap_or("-");
    let verified_at = data
        .get("verified_at")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let details = data.get("details").and_then(Value::as_str).unwrap_or("");

    let verdict = if analog_verification_passed(data) {
        "PASS"
    } else {
        "FAIL"
    };

    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "Python Analog Oracle Verification [{verdict}] · {mode_label}"
    );
    let _ = writeln!(&mut out, "  Oracle Mode:         {mode}");
    let _ = writeln!(&mut out, "  Python Runtime:      {python_ver}");
    let _ = writeln!(&mut out, "  Model Directory:     {model_dir}");
    let _ = writeln!(
        &mut out,
        "  FREEZE.sha256:       {files_verified}/{files_total} digests verified ({})",
        if freeze_valid {
            "VALID"
        } else {
            "NOT VERIFIED"
        }
    );
    let _ = writeln!(
        &mut out,
        "  State Machines:      {machine_count}{}",
        if machines.is_empty() {
            String::new()
        } else {
            format!(" ({})", machines.join(", "))
        }
    );
    let _ = writeln!(&mut out, "  Ledger Transactions: {tx_count}");
    let _ = writeln!(&mut out, "  Drift Proof:         {drift_display}");
    let _ = writeln!(
        &mut out,
        "  Invariants:          conservation={}  sha256_chain={}  c5_disk_rent={}  room_core_laws={}",
        if conservation_ok { "PASS" } else { "FAIL" },
        if chain_ok { "PASS" } else { "FAIL" },
        if rent_ok { "PASS" } else { "FAIL" },
        if laws_ok { "PASS" } else { "FAIL" },
    );
    let _ = writeln!(&mut out, "  Verified At:         {verified_at}");
    if !details.is_empty() {
        let _ = writeln!(&mut out, "  Details:             {details}");
    }

    out.trim_end().to_string()
}

/// Format `enscrive isolation drill`.
pub fn render_isolation_drill_human(data: &Value) -> String {
    let drill = data.get("drill").unwrap_or(data);
    let drill_id = drill.get("drill_id").and_then(Value::as_str).unwrap_or("-");
    let executed_at = drill
        .get("executed_at")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let tenant_a = drill.get("tenant_a").and_then(Value::as_str).unwrap_or("-");
    let tenant_b = drill.get("tenant_b").and_then(Value::as_str).unwrap_or("-");
    let dir_a = drill
        .get("tenant_a_lancedb_dir")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let dir_b = drill
        .get("tenant_b_lancedb_dir")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let bytes_a = drill
        .get("tenant_a_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let bytes_b = drill
        .get("tenant_b_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let rent_a = format_pico_with_usd(drill.get("tenant_a_hourly_pico"), None);
    let rent_b = format_pico_with_usd(drill.get("tenant_b_hourly_pico"), None);
    let canary_file = drill
        .get("canary_file")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let canary_sha = drill
        .get("canary_sha256")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let receipt_sha = drill
        .get("receipt_sha256")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let probes = drill
        .get("probes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let passed_probes = probes
        .iter()
        .filter(|p| p.get("passed").and_then(Value::as_bool).unwrap_or(false))
        .count();
    let overall = if isolation_drill_passed(data) {
        "PASS"
    } else {
        "FAIL"
    };

    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "Cross-Tenant LanceDB Isolation Drill [{overall}] ({passed_probes}/{} probes passed)",
        probes.len()
    );
    let _ = writeln!(&mut out, "  Drill ID:    {drill_id}");
    let _ = writeln!(&mut out, "  Executed At: {executed_at}");
    let _ = writeln!(
        &mut out,
        "  Tenant A:    {tenant_a}  |  {bytes_a} bytes  |  {rent_a}/hr  |  {dir_a}"
    );
    let _ = writeln!(
        &mut out,
        "  Tenant B:    {tenant_b}  |  {bytes_b} bytes  |  {rent_b}/hr  |  {dir_b}"
    );
    let _ = writeln!(
        &mut out,
        "  Canary:      {canary_file} (sha256={})",
        short_digest(canary_sha)
    );
    let _ = writeln!(&mut out, "  Receipt SHA: {receipt_sha}");

    if !probes.is_empty() {
        let headers = vec![
            "VERDICT".to_string(),
            "PROBE".to_string(),
            "EXPECTED".to_string(),
            "ACTUAL".to_string(),
            "DETAIL".to_string(),
        ];
        let rows: Vec<Vec<String>> = probes
            .iter()
            .map(|p| {
                let verdict = if p.get("passed").and_then(Value::as_bool).unwrap_or(false) {
                    "[PASS]".to_string()
                } else {
                    "[FAIL]".to_string()
                };
                let name = p
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let expected = p
                    .get("expected_status")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let actual = p
                    .get("actual_status")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let detail = p
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                vec![verdict, name, expected, actual, detail]
            })
            .collect();
        out.push('\n');
        let _ = writeln!(&mut out, "{}", render_table(&headers, &rows, 48));
    }

    out.trim_end().to_string()
}

fn render_north_star_charter_body(out: &mut String, charter: &Value) {
    let id = charter.get("id").and_then(Value::as_str).unwrap_or("-");
    let status = charter
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    let updated_at = charter
        .get("updated_at")
        .or_else(|| charter.get("data").and_then(|d| d.get("updated_at")))
        .and_then(Value::as_str)
        .unwrap_or("-");
    let data = charter.get("data").unwrap_or(charter);
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("North Star Charter");
    let codebase_id = data
        .get("codebase_id")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let statement = data.get("statement").and_then(Value::as_str).unwrap_or("");
    let coverage_pct = data
        .get("coverage_pct")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let _ = writeln!(out, "North Star Charter: {title}  [{status}]");
    let _ = writeln!(out, "  Record ID:  {id}");
    let _ = writeln!(out, "  Codebase:   {codebase_id}");
    let _ = writeln!(out, "  Coverage:   {coverage_pct:.1}%");
    let _ = writeln!(out, "  Updated At: {updated_at}");
    if !statement.is_empty() {
        let _ = writeln!(out, "  Vision:     {statement}");
    }

    let pillars = data
        .get("pillars_json")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !pillars.is_empty() {
        let _ = writeln!(out, "\nPillars ({}):", pillars.len());
        let headers = vec![
            "#".to_string(),
            "PILLAR".to_string(),
            "CLAIMED".to_string(),
            "MEAN COSINE".to_string(),
            "COVERAGE".to_string(),
        ];
        let rows: Vec<Vec<String>> = pillars
            .iter()
            .enumerate()
            .map(|(idx, p)| {
                let order = p
                    .get("order")
                    .and_then(Value::as_u64)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| (idx + 1).to_string());
                let ptitle = p
                    .get("title")
                    .or_else(|| p.get("short_chip"))
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                let claimed = p
                    .get("claimed_nodes")
                    .and_then(Value::as_array)
                    .map(|a| a.len().to_string())
                    .unwrap_or_else(|| "0".to_string());
                let cosine = p
                    .get("mean_cosine")
                    .and_then(Value::as_f64)
                    .map(|c| format!("{c:.4}"))
                    .unwrap_or_else(|| "-".to_string());
                let cov = p
                    .get("coverage_pct")
                    .and_then(Value::as_f64)
                    .map(|c| format!("{c:.1}%"))
                    .unwrap_or_else(|| "-".to_string());
                vec![order, ptitle, claimed, cosine, cov]
            })
            .collect();
        let _ = writeln!(out, "{}", render_table(&headers, &rows, 48));
    }

    let gaps = data
        .get("gaps_json")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let unclaimed = data
        .get("unclaimed_proposals_json")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let _ = writeln!(
        out,
        "\nGaps: {gaps}  |  Unclaimed Nebula Pockets: {unclaimed}"
    );
}

/// Format `enscrive north-star assemble`.
pub fn render_north_star_assemble_human(data: &Value) -> String {
    let mut out = String::new();
    let charter = data.get("charter").unwrap_or(data);
    render_north_star_charter_body(&mut out, charter);

    if let Some(metrics) = data.get("alignment_metrics").and_then(Value::as_object) {
        let backend = metrics
            .get("vector_backend")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let refinement = metrics
            .get("clause_refinement_backend")
            .and_then(Value::as_str)
            .unwrap_or("deterministic");
        let bios = metrics
            .get("biographies_embedded")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mean_align = metrics
            .get("mean_alignment")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let _ = writeln!(
            &mut out,
            "Alignment: backend={backend}  refinement={refinement}  biographies={bios}  mean_alignment={mean_align:.4}"
        );
    }

    if let Some(lenses) = data.get("lenses").and_then(Value::as_array) {
        let _ = writeln!(&mut out, "Compiled Pillar Lenses: {}", lenses.len());
    }

    if let Some(metering) = data.get("metering").and_then(Value::as_object) {
        let billed = format_pico_with_usd(
            metering.get("billed_pico"),
            metering.get("billed_usd").and_then(Value::as_str),
        );
        let billing_mode = metering
            .get("billing_mode")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let _ = writeln!(&mut out, "Metering: {billed} (mode={billing_mode})");
    }

    out.trim_end().to_string()
}

/// Format `enscrive north-star show`.
pub fn render_north_star_show_human(payload: &Value) -> String {
    let found = payload
        .get("found")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !found {
        return "No active code-north-star charter found.\nAssemble one with: enscrive north-star assemble --vision \"<your vision>\"".to_string();
    }

    let mut out = String::new();
    let charter = payload.get("charter").unwrap_or(payload);
    render_north_star_charter_body(&mut out, charter);
    out.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_agent_strings_match_canvas_contract() {
        assert_eq!(SourceAgent::CanvasTile.as_str(), "canvas-tile");
        assert_eq!(SourceAgent::Agy.as_str(), "agy");
        assert_eq!(SourceAgent::ClaudeCode.as_str(), "claude-code");
        assert_eq!(SourceAgent::Codex.as_str(), "codex");
        assert_eq!(SourceAgent::Cursor.as_str(), "cursor");
        assert_eq!(SourceAgent::GrokBuild.as_str(), "grok-build");
    }

    #[test]
    fn analog_verification_requires_zero_drift_and_invariants() {
        let ok_py = json!({
            "mode": "python_oracle_verified",
            "freeze_sha256_valid": true,
            "files_verified": 14,
            "files_total": 14,
            "drift_pico": 0,
            "drift_pico_str": "0",
            "exact_conservation_ok": true,
            "sha256_chain_ok": true,
            "disk_rent_fraction_ok": true,
            "room_core_laws_ok": true
        });
        assert!(analog_verification_passed(&ok_py));

        let bad_drift = json!({
            "mode": "python_oracle_verified",
            "freeze_sha256_valid": true,
            "drift_pico": 1,
            "drift_pico_str": "1",
            "exact_conservation_ok": false,
            "sha256_chain_ok": true,
            "disk_rent_fraction_ok": true,
            "room_core_laws_ok": true
        });
        assert!(!analog_verification_passed(&bad_drift));

        let bad_freeze = json!({
            "mode": "python_oracle_verified",
            "freeze_sha256_valid": false,
            "drift_pico": 0,
            "drift_pico_str": "0",
            "exact_conservation_ok": true,
            "sha256_chain_ok": true,
            "disk_rent_fraction_ok": true,
            "room_core_laws_ok": true
        });
        assert!(!analog_verification_passed(&bad_freeze));
    }

    #[test]
    fn isolation_drill_requires_all_probes_passing() {
        let ok = json!({
            "drill": {
                "passed": true,
                "probes": [
                    {"name": "p1", "passed": true},
                    {"name": "p2", "passed": true}
                ]
            }
        });
        assert!(isolation_drill_passed(&ok));

        let one_fail = json!({
            "drill": {
                "passed": true,
                "probes": [
                    {"name": "p1", "passed": true},
                    {"name": "p2", "passed": false}
                ]
            }
        });
        assert!(!isolation_drill_passed(&one_fail));
    }

    #[test]
    fn select_active_north_star_filters_and_sorts_newest_first() {
        let raw = json!({
            "records": [
                {"id": "ns-old", "schema_id": "code-north-star", "status": "active", "updated_at": "2026-12-01T00:00:00Z", "data": {"codebase_id": "cb-1"}},
                {"id": "ns-draft", "schema_id": "code-north-star", "status": "draft", "updated_at": "2026-12-11T00:00:00Z", "data": {"codebase_id": "cb-1"}},
                {"id": "inc-1", "schema_id": "incident", "status": "active", "updated_at": "2026-12-11T00:00:00Z", "data": {}},
                {"id": "ns-new", "schema_id": "code-north-star", "status": "active", "updated_at": "2026-12-10T00:00:00Z", "data": {"codebase_id": "cb-1"}},
                {"id": "ns-other", "schema_id": "code-north-star", "status": "active", "updated_at": "2026-12-11T00:00:00Z", "data": {"codebase_id": "cb-2"}}
            ]
        });

        let all_active = select_active_north_star_records(&raw, None);
        assert_eq!(all_active.len(), 3);
        assert_eq!(all_active[0]["id"], "ns-other");
        assert_eq!(all_active[1]["id"], "ns-new");
        assert_eq!(all_active[2]["id"], "ns-old");

        let cb1 = select_active_north_star_records(&raw, Some("cb-1"));
        assert_eq!(cb1.len(), 2);
        assert_eq!(cb1[0]["id"], "ns-new");
    }

    #[test]
    fn render_derive_human_prints_spans_matches_drafts_and_exact_pico() {
        let resp = json!({
            "assertions_gathered": [
                {
                    "assertion_id": "asrt-1",
                    "source_kind": "text_span",
                    "source_id": "note",
                    "byte_start": 0,
                    "byte_end": 34,
                    "quote": "SEV-1 checkout outage on edge-gw-1"
                }
            ],
            "prose_span_count": 1,
            "record_field_count": 0,
            "matched_records": [
                {
                    "record_id": "inc-001",
                    "schema_id": "incident",
                    "title": "Checkout 503",
                    "status": "active",
                    "similarity_score": 0.89,
                    "matched_assertion_quote": "SEV-1 checkout outage on edge-gw-1",
                    "reason": "cosine"
                }
            ],
            "candidates_evaluated": [
                {
                    "schema_id": "incident",
                    "schema_title": "Incident",
                    "pack": "itsm",
                    "fields_coalesced": 2,
                    "total_fields": 4,
                    "coverage_pct": 50.0,
                    "materialized": true,
                    "draft_record_id": "draft-inc-42"
                }
            ],
            "draft_records": [
                {
                    "id": "draft-inc-42",
                    "schema_id": "incident",
                    "status": "draft",
                    "data": {"title": "Checkout outage", "severity": "sev1"}
                }
            ],
            "field_provenance_by_record": {
                "draft-inc-42": [
                    {
                        "field": "severity",
                        "value": "sev1",
                        "source_kind": "text_span",
                        "source_id": "note",
                        "byte_start": 0,
                        "byte_end": 5,
                        "quote": "SEV-1"
                    }
                ]
            },
            "source_agent": "claude-code",
            "billed_pico": "1250000000",
            "billed_usd": "$0.001250",
            "ledger_tx_id": "tx-99",
            "cost": {"chain_verified": true, "drift_pico": 0}
        });

        let rendered = render_derive_human(&resp);
        assert!(rendered.contains("[0..34B]"));
        assert!(rendered.contains("inc-001"));
        assert!(rendered.contains("[DRAFT] draft-inc-42"));
        assert!(rendered.contains("<- note [0..5B]"));
        assert!(rendered.contains("1250000000 p$ ($0.001250)"));
        assert!(rendered.contains("enscrive solidify draft-inc-42"));
    }
}
