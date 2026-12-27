use rand::{Rng, distributions::Alphanumeric};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::ValueEnum;

use crate::local_auth::{self, EnvDocument, Prepared, Recipient};
use crate::project;

const DEFAULT_LOCAL_PROFILE: &str = "local";
const DEFAULT_MANAGED_PROFILE: &str = "managed";
const DEFAULT_LEPTOS_OUTPUT_NAME: &str = "enscrive-developer";
const INSTALLED_DEVELOPER_SITE_SUBDIR: &str = "site/enscrive-developer";
const PROFILE_VERSION: u32 = 1;
/// ENS-3054 D1: actionable fix when no container runtime is found at all.
/// Fedora/RHEL and derivatives ship podman, not Docker — lead with the
/// zero-sudo, single-runtime path rather than telling a Fedora user to go
/// install a second engine.
const NO_CONTAINER_RUNTIME_HINT: &str = "Install a container runtime. On Fedora/RHEL: `sudo dnf install -y podman podman-compose` (self-managed mode runs rootless podman natively — no Docker required, no sudo beyond this package install). On Debian/Ubuntu: `sudo apt-get install -y podman podman-compose`, or install Docker Engine + the compose plugin.";
const LOCAL_POSTGRES_DATABASES: [&str; 4] = [
    "enscrive_developer",
    "enscrive_keycloak",
    "enscrive_observe",
    "enscrive_embed_backup",
];

#[derive(Debug, Clone, Copy, ValueEnum, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InitMode {
    Managed,
    SelfManaged,
}

#[derive(Debug, Clone)]
pub struct ManagedInitOptions {
    pub profile_name: Option<String>,
    pub endpoint: Option<String>,
    pub api_key: Option<String>,
    pub set_default: bool,
}

#[derive(Debug, Clone)]
pub struct SelfManagedInitOptions {
    pub profile_name: Option<String>,
    pub with_grafana: bool,
    pub developer_port: Option<u16>,
    pub developer_bin: Option<String>,
    pub observe_bin: Option<String>,
    pub embed_bin: Option<String>,
    /// ENS-153: explicit override for the `esm` binary path. When unset,
    /// `enscrive init` discovers `esm` via PATH lookup (the binary is
    /// expected to be globally installed today, built from ENSCRIVE-SECRETS).
    /// Future release-pipeline work will let init fetch it from the
    /// manifest like the other binaries.
    pub esm_bin: Option<String>,
    /// ENS-153 (4b): explicit override for the `enscrive-docs` binary path.
    /// When unset, `enscrive init` fetches it from the release manifest
    /// (kind: binary) at the "enscrive-docs" key. Override for local dev
    /// or CI with `--docs-bin /path/to/enscrive-docs`.
    pub docs_bin: Option<String>,
    pub openai_api_key: Option<String>,
    pub anthropic_api_key: Option<String>,
    pub voyage_api_key: Option<String>,
    pub nebius_api_key: Option<String>,
    pub set_default: bool,
    /// Override the release manifest URL. Defaults to the dev channel at
    /// `https://developer.enscrive.io/releases/dev/latest.json` (same
    /// CloudFront distribution as `install.sh`'s manifest host); will be
    /// re-pointed to a `https://enscrive.io/...` production URL once the
    /// prod CloudFront is provisioned (tracked alongside ENS-81). Supports
    /// `file://` for offline harnesses. Also readable from
    /// `ENSCRIVE_MANIFEST_URL`.
    pub manifest_url: Option<String>,
    pub expected_manifest_sha256: Option<String>,
    pub pinset_origin: Option<String>,
    /// Re-download service binaries even if they already exist and match the
    /// manifest SHA256. (ENS-95.)
    pub force_refetch: bool,
}

const BINARY_DEVELOPER: &str = "enscrive-developer";
const BINARY_OBSERVE: &str = "enscrive-observe";
const BINARY_EMBED: &str = "enscrive-embed";
const BINARY_ESM: &str = "esm";
const BINARY_DOCS: &str = "enscrive-docs";

pub const DEFAULT_RELEASE_MANIFEST_URL: &str =
    "https://developer.enscrive.io/releases/dev/latest.json";

#[derive(Debug, Clone)]
pub struct StartOptions {
    pub profile_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StopOptions {
    pub profile_name: Option<String>,
    pub remove_infra: bool,
}

#[derive(Debug, Clone)]
pub struct StatusOptions {
    pub profile_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedApiContext {
    pub endpoint: String,
    pub api_key: Option<String>,
    pub profile_name: Option<String>,
    pub profile_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct ProfilesFile {
    version: u32,
    default_profile: Option<String>,
    profiles: BTreeMap<String, StoredProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredProfile {
    mode: String,
    endpoint: String,
    api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local: Option<LocalProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalProfile {
    deployment_mode: String,
    runtime_dir: String,
    config_dir: String,
    compose_file: String,
    infra_env_file: String,
    developer_env_file: String,
    observe_env_file: String,
    embed_env_file: String,
    /// ENS-153 (4b): env file for the enscrive-docs sidecar.
    #[serde(default)]
    docs_env_file: String,
    log_dir: String,
    docker_project: String,
    binaries: LocalBinaries,
    ports: LocalPorts,
    features: LocalFeatures,
    keycloak: LocalKeycloak,
    #[serde(default)]
    bootstrap: LocalBootstrap,
    providers: LocalProviders,
}

#[derive(Debug, Clone, Copy)]
enum ComposeBinary {
    DockerPlugin,
    PodmanPlugin,
    PodmanCompose,
    DockerCompose,
}

/// ENS-3054 D1: which container runtime `enscrive start`/`enscrive stop`
/// selected. Determines whether the compose invocation needs rootless
/// podman socket wiring (`DOCKER_HOST`) and is surfaced back to the
/// operator so `enscrive start`/`enscrive status` state which runtime they
/// are actually running on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerRuntime {
    Docker,
    Podman,
}

impl ContainerRuntime {
    fn label(&self) -> &'static str {
        match self {
            ContainerRuntime::Docker => "docker",
            ContainerRuntime::Podman => "podman (rootless)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalBinaries {
    developer: String,
    observe: String,
    embed: String,
    /// ENS-153: esm binary used to synthesize and access per-service ESM
    /// vaults at init/start time. Globally installed today (built from
    /// ENSCRIVE-SECRETS); a future release-pipeline change will publish
    /// it in the manifest alongside the other binaries.
    esm: String,
    /// ENS-153 (4b): enscrive-docs sidecar binary. Fetched from the release
    /// manifest under the "enscrive-docs" key, or overridden via --docs-bin.
    /// Spawned after enscrive-developer is healthy so the /docs endpoint is
    /// served immediately after `enscrive start` completes.
    docs: String,
    #[serde(default)]
    provenance: std::collections::BTreeMap<String, crate::artifact_trust::Provenance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalPorts {
    developer: u16,
    observe_rest: u16,
    observe_grpc: u16,
    embed_rest: u16,
    embed_grpc: u16,
    embed_metrics: u16,
    postgres: u16,
    qdrant_http: u16,
    qdrant_grpc: u16,
    keycloak: u16,
    loki: u16,
    grafana: Option<u16>,
    /// ENS-153 (4b): port the enscrive-docs sidecar binds on loopback.
    /// 8088 is unused by any other local stack service.
    #[serde(default = "default_docs_port")]
    docs: u16,
}

/// ENS-448: `local_bge_management` was removed from this struct. Profiles
/// written by older CLI versions may still contain that key; serde ignores
/// unknown fields, so those profiles continue to load.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalFeatures {
    with_grafana: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalKeycloak {
    realm: String,
    client_id: String,
    client_secret: String,
    admin_username: String,
    admin_password: String,
    developer_username: String,
    developer_password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LocalBootstrap {
    secret: String,
    developer_email: String,
    developer_name: String,
    tenant_name: String,
    environment_name: String,
    api_key_label: String,
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    environment_id: Option<String>,
    #[serde(default)]
    api_key_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct LocalProviders {
    credentials: LocalProviderCredentials,
    embedding: LocalEmbeddingProviders,
    llm_inference: LocalLlmInferenceProviders,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LocalProviderCredentials {
    #[serde(skip_serializing_if = "Option::is_none")]
    openai_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    anthropic_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    voyage_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nebius_api_key: Option<String>,
}

/// ENS-448: self-hosted BGE support was removed. Older config files may
/// still carry `bge_endpoint` / `bge_api_key` / `bge_model_name` credentials
/// and an `embedding.bge` flag; serde ignores unknown fields, so those
/// configs load cleanly and the stale BGE entries are simply dropped.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LocalEmbeddingProviders {
    #[serde(default)]
    openai: bool,
    #[serde(default)]
    voyage: bool,
    #[serde(default)]
    nebius: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LocalLlmInferenceProviders {
    #[serde(default)]
    openai: bool,
    #[serde(default)]
    anthropic: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct LocalProvidersSerde {
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials: Option<LocalProviderCredentials>,
    #[serde(skip_serializing_if = "Option::is_none")]
    embedding: Option<LocalEmbeddingProviders>,
    #[serde(skip_serializing_if = "Option::is_none")]
    llm_inference: Option<LocalLlmInferenceProviders>,
    #[serde(skip_serializing_if = "Option::is_none")]
    openai_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    anthropic_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    voyage_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nebius_api_key: Option<String>,
}

impl<'de> Deserialize<'de> for LocalProviders {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = LocalProvidersSerde::deserialize(deserializer)?;
        Ok(raw.into())
    }
}

impl From<LocalProvidersSerde> for LocalProviders {
    fn from(raw: LocalProvidersSerde) -> Self {
        let legacy_openai = raw.openai_api_key.is_some();
        let legacy_anthropic = raw.anthropic_api_key.is_some();
        let legacy_voyage = raw.voyage_api_key.is_some();
        let legacy_nebius = raw.nebius_api_key.is_some();

        let mut credentials = raw.credentials.unwrap_or_default();
        credentials.openai_api_key = credentials
            .openai_api_key
            .or_else(|| normalize_optional(raw.openai_api_key));
        credentials.anthropic_api_key = credentials
            .anthropic_api_key
            .or_else(|| normalize_optional(raw.anthropic_api_key));
        credentials.voyage_api_key = credentials
            .voyage_api_key
            .or_else(|| normalize_optional(raw.voyage_api_key));
        credentials.nebius_api_key = credentials
            .nebius_api_key
            .or_else(|| normalize_optional(raw.nebius_api_key));

        let mut embedding = raw.embedding.unwrap_or_default();
        let mut llm_inference = raw.llm_inference.unwrap_or_default();

        if credentials.openai_api_key.is_some() {
            embedding.openai = embedding.openai || legacy_openai;
            llm_inference.openai = llm_inference.openai || legacy_openai;
        }
        if credentials.anthropic_api_key.is_some() {
            llm_inference.anthropic = llm_inference.anthropic || legacy_anthropic;
        }
        if credentials.voyage_api_key.is_some() {
            embedding.voyage = embedding.voyage || legacy_voyage;
        }
        if credentials.nebius_api_key.is_some() {
            embedding.nebius = embedding.nebius || legacy_nebius;
        }

        Self {
            credentials,
            embedding,
            llm_inference,
        }
    }
}

impl LocalEmbeddingProviders {
    fn any_enabled(&self) -> bool {
        self.openai || self.voyage || self.nebius
    }
}

impl LocalLlmInferenceProviders {
    fn any_enabled(&self) -> bool {
        self.openai || self.anthropic
    }
}

impl LocalProviders {
    fn embedding_openai_api_key(&self) -> Option<String> {
        if self.embedding.openai {
            self.credentials.openai_api_key.clone()
        } else {
            None
        }
    }

    fn embedding_voyage_api_key(&self) -> Option<String> {
        if self.embedding.voyage {
            self.credentials.voyage_api_key.clone()
        } else {
            None
        }
    }

    fn embedding_nebius_api_key(&self) -> Option<String> {
        if self.embedding.nebius {
            self.credentials.nebius_api_key.clone()
        } else {
            None
        }
    }

    fn llm_inference_openai_api_key(&self) -> Option<String> {
        if self.llm_inference.openai {
            self.credentials.openai_api_key.clone()
        } else {
            None
        }
    }

    fn llm_inference_anthropic_api_key(&self) -> Option<String> {
        if self.llm_inference.anthropic {
            self.credentials.anthropic_api_key.clone()
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
struct CliHome {
    config_root: PathBuf,
    data_root: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct LocalKeycloakUser {
    subject: String,
    email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalBootstrapRequest {
    secret: String,
    developer_subject: String,
    developer_email: String,
    developer_name: String,
    tenant_name: String,
    environment_name: String,
    api_key_label: String,
    issue_api_key: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalBootstrapResponse {
    user_id: String,
    tenant_id: String,
    tenant_name: String,
    environment_id: String,
    environment_name: String,
    api_key_id: Option<String>,
    api_key: Option<String>,
    created_tenant: bool,
    created_environment: bool,
    issued_api_key: bool,
}

/// Resolve the endpoint + API key every `/v1` command runs against.
///
/// app-memory epic (ADR §3.2): a `.enscrive/` project marker found by
/// walking up from the working directory selects *that project's* tenant,
/// so an agent working inside a project needs zero global config. The
/// precedence, highest first:
///
/// 1. `--api-key` / `ENSCRIVE_API_KEY`, `--endpoint` / `ENSCRIVE_BASE_URL`
///    — per-value overrides, always win.
/// 2. `--profile` / `ENSCRIVE_PROFILE` — an explicit profile outranks the
///    marker, so a developer standing in a project can still aim a command
///    at their managed tenant.
/// 3. The `.enscrive/` marker.
/// 4. The default profile.
///
/// With no marker present this is byte-for-byte the pre-app-memory
/// behavior: step 3 drops out and the function is steps 1, 2, 4.
pub fn resolve_api_context(
    profile_name: Option<&str>,
    endpoint_override: Option<String>,
    api_key_override: Option<String>,
) -> Result<ResolvedApiContext, String> {
    let profiles = load_profiles()?;
    let project = project::discover()?;
    resolve_api_context_with(
        &profiles,
        profile_name,
        endpoint_override,
        api_key_override,
        project.as_ref().map(|found| &found.marker),
    )
}

/// The precedence rules of [`resolve_api_context`], with the profile store
/// and the discovered marker passed in.
///
/// Split out so the precedence tests are pure: they neither mutate the
/// process-global working directory (racy under `cargo test`'s thread pool)
/// nor touch `$XDG_CONFIG_HOME`.
fn resolve_api_context_with(
    profiles: &ProfilesFile,
    profile_name: Option<&str>,
    endpoint_override: Option<String>,
    api_key_override: Option<String>,
    marker: Option<&project::ProjectMarker>,
) -> Result<ResolvedApiContext, String> {
    let explicit_profile = profile_name
        .map(ToOwned::to_owned)
        .or_else(|| env::var("ENSCRIVE_PROFILE").ok())
        .filter(|name| !name.trim().is_empty());

    // An explicit profile outranks the marker; the marker outranks the
    // default profile.
    let (selected_name, marker_in_effect) = match (explicit_profile, marker) {
        (Some(name), _) => (Some(name), None),
        (None, Some(marker)) => (Some(marker.project.profile.clone()), Some(marker)),
        (None, None) => (profiles.default_profile.clone(), None),
    };

    let selected_profile = selected_name
        .as_ref()
        .and_then(|name| profiles.profiles.get(name).cloned());

    // A marker naming a profile the key store does not have is a broken
    // project, not a reason to silently fall back to the default profile —
    // that would write this project's memories into another tenant.
    if let (Some(marker), None) = (marker_in_effect, selected_profile.as_ref()) {
        return Err(format!(
            "project '{}' references CLI profile '{}', which is not in {}. \
             Re-run `enscrive project init` in this project to re-issue its API key.",
            marker.project.name,
            marker.project.profile,
            profiles_path_for_display()
        ));
    }

    let endpoint = endpoint_override
        .or_else(|| marker_in_effect.map(|marker| marker.project.endpoint.clone()))
        .or_else(|| {
            selected_profile
                .as_ref()
                .map(|profile| profile.endpoint.clone())
        })
        .unwrap_or_else(|| "http://localhost:3000".to_string());
    let api_key =
        api_key_override.or_else(|| selected_profile.as_ref().and_then(|p| p.api_key.clone()));

    Ok(ResolvedApiContext {
        endpoint,
        api_key,
        profile_name: selected_name,
        profile_mode: selected_profile.map(|profile| profile.mode),
    })
}

/// `~/.config/enscrive/profiles.toml`, for error messages. Falls back to
/// the literal path when `$HOME` is unset — the message is advisory.
fn profiles_path_for_display() -> String {
    cli_home()
        .map(|home| home.config_root.join("profiles.toml").display().to_string())
        .unwrap_or_else(|_| "~/.config/enscrive/profiles.toml".to_string())
}

#[derive(Debug, Clone)]
pub struct BootstrapOptions {
    pub profile_name: Option<String>,
    /// Force a fresh API key even when the profile already has one.
    pub issue_key: bool,
}

/// `enscrive bootstrap` — re-run tenant/environment/API-key bootstrap
/// against an already-running local stack (ENS-3054 W3 D11).
///
/// Bootstrap normally happens as a step inside `enscrive start`. When that
/// step is the thing that failed — the stack came up but the tenant, rate
/// card, wallet, or key did not — the only recovery was `enscrive stop &&
/// enscrive start`, which tears down a working stack to redo one HTTP
/// call. This exposes that step on its own.
///
/// Idempotent: `/local/bootstrap` is a load-or-create, so re-running it
/// against a healthy stack changes nothing. Key issuance follows the same
/// rule `start` uses — issue only when the profile has none — unless
/// `issue_key` forces a fresh one for rotation.
pub async fn bootstrap(opts: BootstrapOptions) -> Result<Value, String> {
    let mut profiles = load_profiles()?;
    let (profile_name, mut profile) = load_local_profile(opts.profile_name.as_deref(), &profiles)?;
    let local = profile.local.clone().ok_or_else(|| {
        format!(
            "profile '{profile_name}' is a managed profile — bootstrap applies to a self-managed \
             local stack. Managed tenants are provisioned by Enscrive, not by this command."
        )
    })?;

    // The stack must already be up: this command deliberately does NOT
    // start anything, so that "bootstrap failed" never becomes "and then
    // it silently restarted your services".
    ensure_local_stack_running(&profile.endpoint, &local, &profile_name).await?;

    let keycloak_user = bootstrap_keycloak(&local).await.map_err(|e| {
        format!(
            "could not reach the local identity service to resolve your developer account: {e}. \
             Is the stack still starting? Check `enscrive status`."
        )
    })?;

    let issue_api_key = opts.issue_key || profile.api_key.is_none();
    let result =
        bootstrap_local_stack(&profile.endpoint, &local, &keycloak_user, issue_api_key).await?;

    if let Some(local_profile) = profile.local.as_mut() {
        local_profile.bootstrap.tenant_id = Some(result.tenant_id.clone());
        local_profile.bootstrap.environment_id = Some(result.environment_id.clone());
        local_profile.bootstrap.api_key_id = result.api_key_id.clone();
    }
    if let Some(api_key) = result.api_key.clone() {
        profile.api_key = Some(api_key);
    }
    profiles.profiles.insert(profile_name.clone(), profile);
    save_profiles(&profiles)?;

    Ok(json!({
        "profile": profile_name,
        "endpoint": result_endpoint(&profiles, &profile_name),
        "tenant_id": result.tenant_id,
        "tenant_name": result.tenant_name,
        "environment_id": result.environment_id,
        "environment_name": result.environment_name,
        "created_tenant": result.created_tenant,
        "created_environment": result.created_environment,
        // Whether a key was issued and stored — never the key itself.
        "issued_api_key": result.issued_api_key,
        "api_key_id": result.api_key_id,
        "api_key_stored": result.api_key.is_some(),
        "portal": format!("http://127.0.0.1:{}", local.ports.developer),
        "note": "bootstrap is idempotent; the tenant, environment, rate card, and wallet are \
                 load-or-create. Re-run it any time `enscrive start` reported a bootstrap failure.",
    }))
}

fn result_endpoint(profiles: &ProfilesFile, profile_name: &str) -> String {
    profiles
        .profiles
        .get(profile_name)
        .map(|profile| profile.endpoint.clone())
        .unwrap_or_default()
}

/// What `enscrive project init` needs back from the local stack after
/// creating (or loading) this project's tenant.
#[derive(Debug, Clone)]
pub struct ProjectTenant {
    pub tenant_id: String,
    pub tenant_name: String,
    pub environment_id: String,
    pub environment_name: String,
    /// Base URL of the enscrive-developer serving this tenant.
    pub endpoint: String,
    /// The `profiles.toml` entry the issued API key was stored under.
    pub profile_name: String,
    /// The self-managed profile whose stack this tenant lives on.
    pub stack_profile_name: String,
    /// Local portal URL for a human to browse this memory.
    pub portal_url: String,
    /// False when `/local/bootstrap` loaded a tenant that already existed
    /// under this name rather than creating a new one.
    pub created_tenant: bool,
}

/// Create (or load) a named tenant for a project on the running local
/// stack, issue it its own API key, and store that key in the per-user key
/// store under `project_profile_name`.
///
/// app-memory epic — ADR §3.1 (per-project tenancy on ONE shared local
/// stack) and §3.3 (the key lives in the per-user key store, never in the
/// project marker). Key custody stays in this module, which already owns
/// `profiles.toml`; the caller only ever sees the profile *name*.
///
/// `adopt_existing` decides what happens when the tenant name is already
/// taken. `/local/bootstrap` is a load-or-create keyed on
/// `(developer_subject, tenant_name)` (enscrive-developer #228), so a
/// second project that happens to share a directory name would silently
/// land in the first project's memory — ADR §5 FORBIDDEN. Default is to
/// refuse; the caller opts in explicitly.
pub async fn bootstrap_project_tenant(
    stack_profile_name: Option<&str>,
    tenant_name: &str,
    project_profile_name: &str,
    adopt_existing: bool,
) -> Result<ProjectTenant, String> {
    let mut profiles = load_profiles()?;
    // Each cause gets its own message and its own next command; do not
    // reuse `load_local_profile`'s generic phrasing here.
    let (stack_profile_name, stack_profile) =
        match selected_profile_name(stack_profile_name, &profiles) {
            None => {
                return Err(
                "no Enscrive stack is configured yet. Run `enscrive init --mode self-managed`, \
                 then `enscrive start`, then re-run `enscrive project init`."
                    .to_string(),
            );
            }
            Some(name) => match profiles.profiles.get(&name).cloned() {
                Some(profile) => (name, profile),
                None => {
                    return Err(format!(
                        "profile '{name}' is not in {}. Create it with \
                     `enscrive init --mode self-managed --profile-name {name}`, or select an \
                     existing profile with --profile.",
                        profiles_path_for_display()
                    ));
                }
            },
        };
    let local = stack_profile.local.clone().ok_or_else(|| {
        format!(
            "profile '{stack_profile_name}' is a managed profile — per-project tenants are a \
             self-managed local-stack feature. Run `enscrive init --mode self-managed` first, \
             or select the local profile with --profile <name>."
        )
    })?;

    // Preflight BEFORE any long-timeout call: a stopped stack must produce
    // "run `enscrive start`", not a 90s Keycloak wait followed by a raw
    // connection error.
    ensure_local_stack_running(&stack_profile.endpoint, &local, &stack_profile_name).await?;

    // The same Keycloak developer this stack's `enscrive start` bootstraps.
    // Reusing that path is what makes every project tenant owned by ONE
    // developer subject, so they all show up in the portal's tenant
    // switcher (ADR tenancy model B).
    let keycloak_user = bootstrap_keycloak(&local).await.map_err(|e| {
        format!(
            "could not reach the local identity service to resolve your developer account: {e}. \
             Is the stack still starting? Check `enscrive status`."
        )
    })?;

    let response = bootstrap_local_stack_named(
        &stack_profile.endpoint,
        &local,
        &keycloak_user,
        tenant_name,
        &format!("{project_profile_name}-cli"),
    )
    .await?;

    let api_key = validate_project_bootstrap(tenant_name, &response, adopt_existing)?;

    // Key custody: the issued key goes into the per-user key store only.
    profiles.version = PROFILE_VERSION;
    profiles.profiles.insert(
        project_profile_name.to_string(),
        StoredProfile {
            mode: "local".to_string(),
            endpoint: stack_profile.endpoint.clone(),
            api_key: Some(api_key),
            local: None,
        },
    );
    // Deliberately NOT touching `default_profile`: initializing a project
    // must not silently re-aim every command run outside it.
    save_profiles(&profiles)?;

    Ok(ProjectTenant {
        tenant_id: response.tenant_id,
        tenant_name: response.tenant_name,
        environment_id: response.environment_id,
        environment_name: response.environment_name,
        endpoint: stack_profile.endpoint.clone(),
        profile_name: project_profile_name.to_string(),
        stack_profile_name,
        portal_url: format!("http://127.0.0.1:{}", local.ports.developer),
        created_tenant: response.created_tenant,
    })
}

/// Decide whether a `/local/bootstrap` response is a usable project
/// tenant, returning the issued API key.
///
/// Three ways this legitimately fails, each with its own remedy:
///
/// - **The stack predates enscrive-developer #228.** Before that PR,
///   `/local/bootstrap` looked a tenant up by `user_id` alone and returned
///   the FIRST tenant the developer ever created, ignoring `tenant_name`.
///   Against such a stack every project would silently share one memory.
///   Detected by the name the response echoes, not by a version string.
/// - **The name is already taken.** `/local/bootstrap` is a load-or-create
///   on `(user_id, tenant_name)`, so two projects whose directories happen
///   to share a name would land in one tenant — ADR §5 FORBIDDEN ("a
///   project silently sharing another project's tenant"). Refused unless
///   the caller asked for it.
/// - **No key was issued**, leaving a tenant the CLI cannot authenticate to.
fn validate_project_bootstrap(
    tenant_name: &str,
    response: &LocalBootstrapResponse,
    adopt_existing: bool,
) -> Result<String, String> {
    if response.tenant_name != tenant_name {
        return Err(format!(
            "this local stack does not support per-project tenants: asked for tenant \
             '{tenant_name}' and it returned '{}'. Update the stack \
             (`enscrive stop`, then `enscrive init --mode self-managed --force-refetch`, then \
             `enscrive start`) to pick up a build with multi-tenant local bootstrap.",
            response.tenant_name
        ));
    }

    if !response.created_tenant && !adopt_existing {
        return Err(format!(
            "a tenant named '{tenant_name}' already exists on this stack, so this project would \
             share another project's memory. Give this project its own name with \
             `enscrive project init --name <name>`, or pass --adopt-existing to deliberately \
             share the '{tenant_name}' tenant."
        ));
    }

    response.api_key.clone().ok_or_else(|| {
        format!(
            "the local stack resolved tenant '{tenant_name}' but issued no API key for it. \
             Check the enscrive-developer log via `enscrive status`."
        )
    })
}

/// Fail with an actionable message when the local stack is not up.
///
/// ADR §6-P4 / dispatch requirement 4: `project init` against a stopped
/// stack must say "run `enscrive start` first", never surface a raw
/// connection error.
async fn ensure_local_stack_running(
    endpoint: &str,
    local: &LocalProfile,
    stack_profile_name: &str,
) -> Result<(), String> {
    let not_running = format!(
        "the local Enscrive stack for profile '{stack_profile_name}' is not running. \
         Run `enscrive start` first, then re-run `enscrive project init`."
    );

    if !tcp_is_open("127.0.0.1", local.ports.developer) {
        return Err(not_running);
    }
    if !tcp_is_open("127.0.0.1", local.ports.keycloak) {
        return Err(format!(
            "the local Enscrive stack for profile '{stack_profile_name}' is only partly up \
             (the identity service on port {} is not answering). Run `enscrive start`, \
             then check `enscrive status`.",
            local.ports.keycloak
        ));
    }

    let health_url = format!("{}/health", endpoint.trim_end_matches('/'));
    wait_for_http(&health_url, Duration::from_secs(15))
        .await
        .map_err(|_| not_running)
}

/// `/local/bootstrap` for a **named** project tenant.
///
/// Distinct from [`bootstrap_local_stack`], which bootstraps the profile's
/// own default tenant from `local.bootstrap`: this one overrides
/// `tenant_name` and `api_key_label` per project and always asks for a key,
/// since a new project has none.
async fn bootstrap_local_stack_named(
    endpoint: &str,
    local: &LocalProfile,
    keycloak_user: &LocalKeycloakUser,
    tenant_name: &str,
    api_key_label: &str,
) -> Result<LocalBootstrapResponse, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("build local bootstrap client: {e}"))?;

    let response = client
        .post(format!(
            "{}/local/bootstrap",
            endpoint.trim_end_matches('/')
        ))
        .json(&LocalBootstrapRequest {
            secret: local.bootstrap.secret.clone(),
            developer_subject: keycloak_user.subject.clone(),
            developer_email: keycloak_user.email.clone(),
            developer_name: local.bootstrap.developer_name.clone(),
            tenant_name: tenant_name.to_string(),
            environment_name: local.bootstrap.environment_name.clone(),
            api_key_label: api_key_label.to_string(),
            issue_api_key: true,
        })
        .send()
        .await
        .map_err(|e| {
            format!(
                "could not reach the local stack at {endpoint} to create the project tenant: {e}. \
                 Run `enscrive start` and check `enscrive status`."
            )
        })?;

    if response.status().is_redirection() {
        return Err(redirect_error(
            &response,
            "create project tenant",
            &[&local.bootstrap.secret],
        ));
    }

    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "unable to read error body".to_string());
        return Err(format!(
            "the local stack refused to create tenant '{tenant_name}' (HTTP {status}): {body}"
        ));
    }

    response
        .json::<LocalBootstrapResponse>()
        .await
        .map_err(|e| format!("parse local bootstrap response: {e}"))
}

pub async fn init_managed(opts: ManagedInitOptions) -> Result<Value, String> {
    let mut profiles = load_profiles()?;
    let profile_name = opts
        .profile_name
        .unwrap_or_else(|| DEFAULT_MANAGED_PROFILE.to_string());

    let endpoint = match opts.endpoint {
        Some(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ => prompt_line("Managed endpoint", Some("https://api.enscrive.io"))?,
    };
    let api_key = match opts.api_key {
        Some(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ => prompt_line("Managed API key", None)?,
    };

    if api_key.trim().is_empty() {
        return Err("managed init requires a non-empty API key".to_string());
    }

    profiles.version = PROFILE_VERSION;
    profiles.profiles.insert(
        profile_name.clone(),
        StoredProfile {
            mode: "managed".to_string(),
            endpoint: endpoint.clone(),
            api_key: Some(api_key),
            local: None,
        },
    );
    if opts.set_default || profiles.default_profile.is_none() {
        profiles.default_profile = Some(profile_name.clone());
    }
    save_profiles(&profiles)?;

    Ok(json!({
        "profile": profile_name,
        "mode": "managed",
        "endpoint": endpoint,
        "default_profile": profiles.default_profile,
    }))
}

pub async fn init_self_managed(opts: SelfManagedInitOptions) -> Result<Value, String> {
    let policy = crate::artifact_trust::Policy::new(
        opts.manifest_url.clone(),
        opts.expected_manifest_sha256.clone(),
        opts.pinset_origin.clone(),
    )?;

    let mut profiles = load_profiles_raw()?;
    let home = cli_home()?;
    let profile_name = opts
        .profile_name
        .clone()
        .unwrap_or_else(|| DEFAULT_LOCAL_PROFILE.to_string());
    let existing_local = profiles
        .profiles
        .get(&profile_name)
        .and_then(|p| p.local.as_ref())
        .cloned();
    let runtime_dir = existing_local
        .as_ref()
        .map(|l| PathBuf::from(&l.runtime_dir))
        .unwrap_or_else(|| home.data_root.join("runtime").join(&profile_name));
    let config_dir = existing_local
        .as_ref()
        .map(|l| PathBuf::from(&l.config_dir))
        .unwrap_or_else(|| home.config_root.join("profiles").join(&profile_name));
    let log_dir = existing_local
        .as_ref()
        .map(|l| PathBuf::from(&l.log_dir))
        .unwrap_or_else(|| runtime_dir.join("logs"));
    for p in [&runtime_dir, &config_dir, &log_dir] {
        local_auth::path_text(p)?;
    }
    local_auth::stopped(&log_dir)?;
    let mut executable =
        local_auth::Executable::resolve(opts.esm_bin.as_deref(), env::var_os("PATH"))?;
    let mut opts = opts;
    opts.esm_bin = executable.as_ref().map(|e| e.text().to_owned());
    // A profile that already ran here has an authority, or lost it: never make a second one.
    let first_run = existing_local.is_none() && local_auth::untouched(&runtime_dir)?;
    // What exists is checked before anything is written or fetched.
    let checked = match executable.take_if(|_| !first_run) {
        Some(esm) => Some(Prepared::load(esm, &runtime_dir, chrono::Utc::now())?),
        None => None,
    };
    let data_dir = runtime_dir.join("data");
    let infra_dir = runtime_dir.join("infra");
    let infra_env_path = config_dir.join("infra.env");
    let developer_env_path = existing_local
        .as_ref()
        .map(|l| PathBuf::from(&l.developer_env_file))
        .unwrap_or_else(|| config_dir.join("developer.env"));
    let observe_env_path = existing_local
        .as_ref()
        .map(|l| PathBuf::from(&l.observe_env_file))
        .unwrap_or_else(|| config_dir.join("observe.env"));
    let embed_env_path = existing_local
        .as_ref()
        .map(|l| PathBuf::from(&l.embed_env_file))
        .unwrap_or_else(|| config_dir.join("embed.env"));
    let docs_env_path = config_dir.join("docs.env");
    // Parse all affected files before any mutation or legacy generation.
    let mut developer_doc = EnvDocument::optional(&developer_env_path)?;
    let mut observe_doc = EnvDocument::optional(&observe_env_path)?;
    let mut embed_doc = EnvDocument::optional(&embed_env_path)?;
    normalize_profiles(&mut profiles);
    let existing_local = profiles
        .profiles
        .get(&profile_name)
        .and_then(|p| p.local.as_ref())
        .cloned();
    for p in [
        &home.config_root,
        &home.data_root,
        &runtime_dir,
        &config_dir,
        &log_dir,
        &data_dir,
        &infra_dir,
    ] {
        local_auth::protected_dir(p)?;
    }
    prepare_local_data_dirs(&data_dir)?;

    let ports = LocalPorts {
        developer: opts.developer_port.unwrap_or(3000),
        observe_rest: 8084,
        observe_grpc: 9090,
        embed_rest: 8081,
        embed_grpc: 50052,
        embed_metrics: 9000,
        postgres: 55432,
        qdrant_http: 6333,
        qdrant_grpc: 6334,
        keycloak: 8180,
        loki: 3100,
        grafana: opts.with_grafana.then_some(3003),
        docs: default_docs_port(),
    };

    let providers = resolve_local_provider_config(existing_local.as_ref(), &opts)?;

    let binaries = resolve_self_managed_binaries(&home, &opts, &policy).await?;
    let prepared = match checked {
        Some(prepared) => prepared,
        None => {
            // No `esm` on this machine: the one from the signed release set, verified above.
            let esm = match executable {
                Some(esm) => esm,
                None => local_auth::Executable::at(Path::new(&binaries.esm))?,
            };
            if first_run {
                Prepared::create(esm, &runtime_dir, chrono::Utc::now())?
            } else {
                Prepared::load(esm, &runtime_dir, chrono::Utc::now())?
            }
        }
    };
    prepared.executable().verify()?;

    let lab_secret = read_env_value(&observe_env_path, "LAB_SERVICE_SECRET")
        .or_else(|| read_env_value(&embed_env_path, "LAB_SERVICE_SECRET"))
        .unwrap_or_else(|| generate_secret(48));
    // ENS-3054 (D5): shared secret between observe and developer, same
    // pattern as lab_secret above — read back from either vault-adjacent env
    // file first so re-init is idempotent, otherwise generate once and write
    // the identical value into both developer.env and observe.env below.
    let observe_to_developer_metering_hmac =
        read_env_value(&developer_env_path, "OBSERVE_TO_DEVELOPER_METERING_HMAC")
            .or_else(|| read_env_value(&observe_env_path, "OBSERVE_TO_DEVELOPER_METERING_HMAC"))
            .unwrap_or_else(|| generate_hex_secret(32));
    let local_bootstrap_secret = existing_local
        .as_ref()
        .map(|local| local.bootstrap.secret.clone())
        .filter(|value| !value.trim().is_empty())
        .or_else(|| read_env_value(&developer_env_path, "LOCAL_BOOTSTRAP_SECRET"))
        .unwrap_or_else(|| generate_secret(48));
    let hmac_pepper =
        read_env_value(&developer_env_path, "HMAC_PEPPER").unwrap_or_else(|| generate_secret(48));
    let aes_key = read_env_value(&developer_env_path, "AES_KEY")
        .filter(|value| is_valid_aes_key(value))
        .unwrap_or_else(|| generate_hex_secret(32));
    let qdrant_api_key = read_env_value(&infra_env_path, "QDRANT_API_KEY")
        .or_else(|| read_env_value(&embed_env_path, "QDRANT_API_KEY"))
        .unwrap_or_else(|| generate_secret(48));
    let postgres_password = read_env_value(&infra_env_path, "POSTGRES_PASSWORD")
        .or_else(|| database_url_password(&developer_env_path))
        .or_else(|| database_url_password(&observe_env_path))
        .unwrap_or_else(|| generate_secret(24));
    // OPS-26: made once and kept, like the others; never "admin".
    let grafana_password = read_env_value(&infra_env_path, "GRAFANA_ADMIN_PASSWORD")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| generate_secret(24));
    // ENS-153 (4b): generate a stable docs API key. Persisted in docs.env so
    // the sidecar reads it as ENSCRIVE_API_KEY on every start. Reading back
    // from the existing env file makes re-init idempotent.
    let docs_api_key =
        read_env_value(&docs_env_path, "ENSCRIVE_API_KEY").unwrap_or_else(|| generate_secret(48));
    let docker_project = format!("enscrive-local-{}", sanitize_name(&profile_name));

    let keycloak = existing_local
        .as_ref()
        .map(|local| local.keycloak.clone())
        .unwrap_or_else(|| LocalKeycloak {
            realm: "enscrive".to_string(),
            client_id: "enscrive-developer".to_string(),
            client_secret: generate_secret(32),
            admin_username: "admin".to_string(),
            admin_password: generate_secret(24),
            developer_username: "developer".to_string(),
            // Default seeded end-user password is the literal "developer" so
            // a fresh `enscrive init && enscrive start` lands an evaluator
            // straight in the portal without first spelunking through
            // ~/.config/enscrive/profiles.toml. Override via env var for
            // anyone who wants a unique password on day one. The realm
            // admin password (`admin_password` above) stays randomized —
            // that one is privileged and gets written only to the profile
            // file with 600 perms.
            developer_password: std::env::var("ENSCRIVE_LOCAL_DEVELOPER_PASSWORD")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "developer".to_string()),
        });

    let local = LocalProfile {
        deployment_mode: "local".to_string(),
        runtime_dir: runtime_dir.display().to_string(),
        config_dir: config_dir.display().to_string(),
        compose_file: config_dir.join("docker-compose.yml").display().to_string(),
        infra_env_file: infra_env_path.display().to_string(),
        developer_env_file: developer_env_path.display().to_string(),
        observe_env_file: observe_env_path.display().to_string(),
        embed_env_file: embed_env_path.display().to_string(),
        docs_env_file: docs_env_path.display().to_string(),
        log_dir: log_dir.display().to_string(),
        docker_project,
        binaries,
        ports,
        features: LocalFeatures {
            with_grafana: opts.with_grafana,
        },
        keycloak,
        bootstrap: existing_local
            .as_ref()
            .map(|local| {
                let mut bootstrap = local.bootstrap.clone();
                bootstrap.secret = local_bootstrap_secret.clone();
                bootstrap
            })
            .unwrap_or(LocalBootstrap {
                secret: local_bootstrap_secret,
                developer_email: "developer@local.enscrive".to_string(),
                developer_name: "Local Developer".to_string(),
                tenant_name: "Local Developer".to_string(),
                environment_name: "development".to_string(),
                api_key_label: "local-cli".to_string(),
                tenant_id: None,
                environment_id: None,
                api_key_id: None,
            }),
        providers,
    };

    let developer_site_root = resolve_developer_site_root(&home, &local.binaries)?;
    let leptos_output_name = developer_site_root
        .as_deref()
        .and_then(infer_leptos_output_name)
        .unwrap_or_else(|| DEFAULT_LEPTOS_OUTPUT_NAME.to_string());

    write_text(
        &config_dir.join("docker-compose.yml"),
        &render_local_compose(
            &local,
            &data_dir,
            &config_dir,
            &postgres_password,
            &qdrant_api_key,
            &grafana_password,
        ),
    )?;
    write_text(&config_dir.join("initdb.sql"), &render_postgres_init())?;
    write_text(
        &config_dir.join("loki-config.yaml"),
        &render_local_loki_config(),
    )?;
    write_text(
        &config_dir.join("vector.toml"),
        &render_local_vector_config(),
    )?;
    write_text(
        &config_dir.join("infra.env"),
        &render_infra_env(
            &local,
            &postgres_password,
            &qdrant_api_key,
            &grafana_password,
        ),
    )?;
    developer_doc.merge_rendered(&render_developer_env(
        &local,
        &postgres_password,
        &lab_secret,
        &hmac_pepper,
        &aes_key,
        &observe_to_developer_metering_hmac,
        developer_site_root.as_deref(),
        &leptos_output_name,
    ))?;
    prepared.developer().refresh(&mut developer_doc);
    name_vector_store(&mut embed_doc, &mut developer_doc);
    developer_doc.write(&developer_env_path)?;
    observe_doc.merge_rendered(&render_observe_env(
        &local,
        &postgres_password,
        &lab_secret,
        &observe_to_developer_metering_hmac,
    ))?;
    prepared.observe().refresh(&mut observe_doc);
    observe_doc.write(&observe_env_path)?;
    embed_doc.merge_rendered(&render_embed_env(
        &local,
        &postgres_password,
        &qdrant_api_key,
        &lab_secret,
    ))?;
    prepared.embed().refresh(&mut embed_doc);
    embed_doc.write(&embed_env_path)?;
    // ENS-153 (4b): write the enscrive-docs sidecar env and config files.
    // docs.env holds ENSCRIVE_API_KEY (never appears in the toml).
    // enscrive-docs.toml is the sidecar's main config.
    write_text(
        &config_dir.join("docs.env"),
        &render_local_docs_env(&docs_api_key),
    )?;
    write_text(
        &config_dir.join("enscrive-docs.toml"),
        &render_local_docs_config(&local, &docs_api_key),
    )?;
    // Ensure the empty corpus directory exists. The sidecar serves its
    // built-in corpus via rust-embed; the on-disk dir satisfies the toml
    // path reference and is where v0.2 corpus extraction will land.
    let corpus_dir = Path::new(&local.runtime_dir)
        .join("data")
        .join("docs-corpus");
    std::fs::create_dir_all(&corpus_dir)
        .map_err(|e| format!("create docs-corpus dir '{}': {e}", corpus_dir.display()))?;

    // ENS-153: synthesize per-service ESM vaults from the just-written
    // env files. Keeps the env files as today (services still read them
    // via std::env::var); the vaults exist in parallel as the future
    // canonical config registry. Once each service migrates to
    // SecretsManager::get, the env-file copy can be pruned key-by-key.
    prepared.executable().verify()?;
    synthesize_local_esm_vaults(
        &prepared,
        &runtime_dir,
        [&developer_env_path, &observe_env_path, &embed_env_path],
    )
    .await?;
    prepared.executable().verify()?;

    profiles.version = PROFILE_VERSION;
    profiles.profiles.insert(
        profile_name.clone(),
        StoredProfile {
            mode: "self_managed".to_string(),
            endpoint: format!("http://127.0.0.1:{}", local.ports.developer),
            api_key: None,
            local: Some(local.clone()),
        },
    );
    if opts.set_default || profiles.default_profile.is_none() {
        profiles.default_profile = Some(profile_name.clone());
    }
    save_profiles(&profiles)?;

    let quickstart = local_quickstart_steps(quickstart_embedding_model(&local.providers));

    Ok(json!({
        "profile": profile_name,
        "mode": "self_managed",
        "endpoint": format!("http://127.0.0.1:{}", local.ports.developer),
        "runtime_dir": local.runtime_dir,
        "config_dir": local.config_dir,
        "docker_project": local.docker_project,
        "binaries": {
            "enscrive-developer": local.binaries.developer,
            "enscrive-observe": local.binaries.observe,
            "enscrive-embed": local.binaries.embed,
            "enscrive-docs": local.binaries.docs,
        },
        "artifact_provenance": local.binaries.provenance,
        "docs_endpoint": format!("http://127.0.0.1:{}/docs", local.ports.docs),
        "provider_configured": provider_configured_json(&local.providers),
        "local_credentials": if first_run { "created" } else { "existing" },
        "login": {
            "url": format!("http://127.0.0.1:{}/auth/login", local.ports.developer),
            "username": local.keycloak.developer_username,
            "password": local.keycloak.developer_password,
        },
        "next_steps": quickstart.to_json(),
        "note": "Local profile configured. Run `enscrive start` to launch your local stack, then follow next_steps.",
        "default_profile": profiles.default_profile,
    }))
}

pub async fn start(opts: StartOptions) -> Result<Value, String> {
    let home = cli_home()?;
    let mut profiles = load_profiles_raw()?;
    let (profile_name, mut profile) = load_local_profile(opts.profile_name.as_deref(), &profiles)?;
    let mut local = profile
        .local
        .clone()
        .ok_or_else(|| format!("profile '{}' is not self-managed", profile_name))?;

    local_auth::stopped(Path::new(&local.log_dir))?;
    let executable = local_auth::Executable::at(Path::new(&local.binaries.esm))?;
    let prepared = Prepared::load(
        executable,
        Path::new(&local.runtime_dir),
        chrono::Utc::now(),
    )?;
    EnvDocument::read(Path::new(&local.developer_env_file))?;
    let mut observe_doc = EnvDocument::read(Path::new(&local.observe_env_file))?;
    let mut embed_doc = EnvDocument::read(Path::new(&local.embed_env_file))?;
    normalize_profiles(&mut profiles);
    profile = profiles
        .profiles
        .get(&profile_name)
        .cloned()
        .ok_or("selected profile disappeared")?;
    local = profile
        .local
        .clone()
        .ok_or("selected local profile disappeared")?;
    if let Some(notice) = fs::read_to_string(&local.compose_file).ok().and_then(|compose| {
        let is_default = profiles.default_profile.as_deref() == Some(profile_name.as_str());
        open_ports_notice(&profile_name, is_default, &local, &compose)
    }) {
        // stderr: stdout is the JSON answer.
        eprintln!("{notice}");
    }
    let developer_site_root = resolve_developer_site_root(&home, &local.binaries)?;
    let leptos_output_name = developer_site_root
        .as_deref()
        .and_then(infer_leptos_output_name)
        .unwrap_or_else(|| DEFAULT_LEPTOS_OUTPUT_NAME.to_string());

    ensure_local_embedding_provider(&local)?;
    ensure_valid_developer_env(
        Path::new(&local.developer_env_file),
        developer_site_root.as_deref(),
        Some(&leptos_output_name),
    )?;
    let mut developer_doc = EnvDocument::read(Path::new(&local.developer_env_file))?;
    prepared.developer().refresh(&mut developer_doc);
    prepared.observe().refresh(&mut observe_doc);
    prepared.embed().refresh(&mut embed_doc);
    name_vector_store(&mut embed_doc, &mut developer_doc);
    developer_doc.write(Path::new(&local.developer_env_file))?;
    observe_doc.write(Path::new(&local.observe_env_file))?;
    embed_doc.write(Path::new(&local.embed_env_file))?;
    prepare_local_data_dirs(&Path::new(&local.runtime_dir).join("data"))?;
    let runtime = ensure_docker_available()?;
    let log_dir = Path::new(&local.log_dir);
    let mut started_services = Vec::new();
    compose_cmd(&local)?
        .arg("up")
        .arg("-d")
        .status()
        .map_err(|e| format!("start local infra: {e}"))
        .and_then(require_success("start local infra"))?;

    wait_for_tcp("127.0.0.1", local.ports.postgres, Duration::from_secs(60))?;
    wait_for_local_postgres(&local, Duration::from_secs(90))?;
    ensure_local_postgres_databases(&local)?;
    wait_for_tcp("127.0.0.1", local.ports.keycloak, Duration::from_secs(60))?;
    wait_for_tcp(
        "127.0.0.1",
        local.ports.qdrant_http,
        Duration::from_secs(60),
    )?;
    let loki_ready = wait_for_tcp("127.0.0.1", local.ports.loki, Duration::from_secs(60)).is_ok();

    let keycloak_user = bootstrap_keycloak(&local).await?;

    // ENS-153: per-service ESM env wiring. Each service binary gets
    // ESM_BINARY (so its embedded SecretsManager shells out to the right
    // executable), its own per-service ESM_VAULT_PATH, and ESM_KEY_FILE
    // pointing at the master-key file (file-based so the master key
    // never appears in process listings). When services migrate from
    // std::env::var to SecretsManager::get, these env vars are what
    // unlock the vault.
    //
    // ENS-3054 (D4): ESM_VAULT_PATH is applied by consumers (e.g.
    // enscrive-observe/src/secrets.rs) as `cmd.current_dir(..)` — it must be
    // the vault *directory*, not the vault *file*. Use esm_vault_dir here,
    // not esm_vault_file.
    let runtime_path = std::path::PathBuf::from(&local.runtime_dir);
    let master_key_path = esm_master_key_path(&runtime_path);
    let embed_vault_dir = esm_vault_dir(&runtime_path, "enscrive-embed");
    let observe_vault_dir = esm_vault_dir(&runtime_path, "enscrive-observe");
    let developer_vault_dir = esm_vault_dir(&runtime_path, "enscrive-developer");
    prepared.executable().verify()?;
    let esm_binary_path = prepared.executable().text().to_owned();
    let master_key_str = master_key_path.display().to_string();

    let embed_esm_env: Vec<(&str, String)> = vec![
        ("ESM_BINARY", esm_binary_path.clone()),
        ("ESM_VAULT_PATH", embed_vault_dir.display().to_string()),
        ("ESM_KEY_FILE", master_key_str.clone()),
    ];
    let started_embed = spawn_service_with_extra_env(
        "enscrive-embed",
        &local.binaries.embed,
        Path::new(&local.embed_env_file),
        log_dir,
        &embed_esm_env,
        prepared.embed(),
    )?;
    if service_was_newly_started(&started_embed) {
        started_services.push("enscrive-embed");
    }
    if let Err(error) = wait_for_http(
        &format!("http://127.0.0.1:{}/v1/health", local.ports.embed_rest),
        Duration::from_secs(60),
    )
    .await
    {
        cleanup_started_services(&started_services, log_dir);
        return Err(format_service_start_error(error, "enscrive-embed", log_dir));
    }

    let observe_esm_env: Vec<(&str, String)> = vec![
        ("ESM_BINARY", esm_binary_path.clone()),
        ("ESM_VAULT_PATH", observe_vault_dir.display().to_string()),
        ("ESM_KEY_FILE", master_key_str.clone()),
    ];
    let started_observe = spawn_service_with_extra_env(
        "enscrive-observe",
        &local.binaries.observe,
        Path::new(&local.observe_env_file),
        log_dir,
        &observe_esm_env,
        prepared.observe(),
    )?;
    if service_was_newly_started(&started_observe) {
        started_services.push("enscrive-observe");
    }
    if let Err(error) = wait_for_http(
        &format!("http://127.0.0.1:{}/health", local.ports.observe_rest),
        Duration::from_secs(60),
    )
    .await
    {
        cleanup_started_services(&started_services, log_dir);
        return Err(format_service_start_error(
            error,
            "enscrive-observe",
            log_dir,
        ));
    }

    // ENS-140: enscrive-developer ships as a tar.gz archive containing both
    // the server binary and a site/ directory of Leptos hydrate assets. The
    // archive extracts to <data>/services/enscrive-developer/, which puts
    // the binary at <...>/enscrive-developer and the assets at <...>/site/.
    // Set LEPTOS_SITE_ROOT to the archive's site/ so the runtime serves
    // /pkg/enscrive-developer.{js,wasm,css} from there. The other two
    // LEPTOS_* vars match what cargo-leptos baked at build time.
    let mut developer_extra_env: Vec<(&str, String)> = vec![
        ("ESM_BINARY", esm_binary_path.clone()),
        ("ESM_VAULT_PATH", developer_vault_dir.display().to_string()),
        ("ESM_KEY_FILE", master_key_str.clone()),
    ];
    if let Some(site_dir) = resolve_developer_site_root(&home, &local.binaries)? {
        let output_name =
            infer_leptos_output_name(&site_dir).unwrap_or_else(|| "enscrive-developer".to_owned());
        developer_extra_env.push(("LEPTOS_SITE_ROOT", site_dir.display().to_string()));
        developer_extra_env.push(("LEPTOS_OUTPUT_NAME", output_name));
        developer_extra_env.push(("LEPTOS_SITE_PKG_DIR", "pkg".to_string()));
    }
    let started_developer = spawn_service_with_extra_env(
        "enscrive-developer",
        &local.binaries.developer,
        Path::new(&local.developer_env_file),
        log_dir,
        &developer_extra_env,
        prepared.developer(),
    )?;
    if service_was_newly_started(&started_developer) {
        started_services.push("enscrive-developer");
    }
    if let Err(error) = wait_for_http(
        &format!("http://127.0.0.1:{}/health", local.ports.developer),
        Duration::from_secs(60),
    )
    .await
    {
        cleanup_started_services(&started_services, log_dir);
        return Err(format_service_start_error(
            error,
            "enscrive-developer",
            log_dir,
        ));
    }

    // ENS-153 (4b): spawn the enscrive-docs sidecar after enscrive-developer
    // is healthy. The sidecar authenticates against /v1 via ENSCRIVE_API_KEY
    // (in docs.env) and serves the bundled docs corpus at /docs.
    // docs_env_file may be empty on profiles created before this commit;
    // fall back gracefully to skipping the docs spawn in that case.
    let started_docs = if !local.docs_env_file.is_empty()
        && Path::new(&local.docs_env_file).exists()
        && !local.binaries.docs.is_empty()
    {
        let docs_extra_env: Vec<(&str, String)> = vec![];
        // enscrive-docs is a multi-subcommand CLI; the daemon mode is
        // `serve`. Pass --config so the sidecar reads the rendered toml
        // from the per-profile config dir rather than CWD.
        let docs_config_path = Path::new(&local.config_dir).join("enscrive-docs.toml");
        let docs_config_arg = docs_config_path.display().to_string();
        let docs_args = ["serve", "--config", docs_config_arg.as_str()];
        let docs_result = spawn_service_full(
            "enscrive-docs",
            &local.binaries.docs,
            &docs_args,
            Path::new(&local.docs_env_file),
            log_dir,
            &docs_extra_env,
        )?;
        if service_was_newly_started(&docs_result) {
            started_services.push("enscrive-docs");
        }
        if let Err(error) = wait_for_tcp("127.0.0.1", local.ports.docs, Duration::from_secs(30)) {
            cleanup_started_services(&started_services, log_dir);
            return Err(format_service_start_error(error, "enscrive-docs", log_dir));
        }
        docs_result
    } else {
        json!({
            "status": "skipped",
            "reason": "docs env file missing or binary path empty; re-run `enscrive init` to configure"
        })
    };

    let bootstrap = match bootstrap_local_stack(
        &profile.endpoint,
        &local,
        &keycloak_user,
        profile.api_key.is_none(),
    )
    .await
    {
        Ok(bootstrap) => bootstrap,
        Err(error) => {
            cleanup_started_services(&started_services, log_dir);
            return Err(error);
        }
    };

    if let Some(local_profile) = profile.local.as_mut() {
        local_profile.bootstrap.tenant_id = Some(bootstrap.tenant_id.clone());
        local_profile.bootstrap.environment_id = Some(bootstrap.environment_id.clone());
        local_profile.bootstrap.api_key_id = bootstrap.api_key_id.clone();
    }
    if let Some(api_key) = bootstrap.api_key.clone() {
        profile.api_key = Some(api_key);
    }
    profiles
        .profiles
        .insert(profile_name.clone(), profile.clone());
    save_profiles(&profiles)?;

    let quickstart = local_quickstart_steps(quickstart_embedding_model(&local.providers));

    Ok(json!({
        "profile": profile_name,
        "mode": profile.mode,
        "endpoint": profile.endpoint,
        // ENS-3054 D1 requirement 6: state which runtime was selected.
        "runtime": runtime.label(),
        "infra": {
            "docker_project": local.docker_project,
            "compose_file": local.compose_file,
            "runtime": runtime.label(),
            "loki_ready": loki_ready,
        },
        "services": {
            "enscrive-embed": started_embed,
            "enscrive-observe": started_observe,
            "enscrive-developer": started_developer,
            "enscrive-docs": started_docs,
        },
        "provider_configured": provider_configured_json(&local.providers),
        "login": {
            "portal": profile.endpoint,
            "username": local.keycloak.developer_username,
            "password": local.keycloak.developer_password,
        },
        "bootstrap": bootstrap,
        "next_steps": quickstart.to_json(),
        "note": "Local stack is running and your local API key is configured. Ready to ingest and search."
    }))
}

pub async fn stop(opts: StopOptions) -> Result<Value, String> {
    let profiles = load_profiles()?;
    let (profile_name, profile) = load_local_profile(opts.profile_name.as_deref(), &profiles)?;
    let local = profile
        .local
        .ok_or_else(|| format!("profile '{}' is not self-managed", profile_name))?;

    let stopped = vec![
        stop_service("enscrive-docs", Path::new(&local.log_dir))?,
        stop_service("enscrive-developer", Path::new(&local.log_dir))?,
        stop_service("enscrive-observe", Path::new(&local.log_dir))?,
        stop_service("enscrive-embed", Path::new(&local.log_dir))?,
    ];

    let runtime = ensure_docker_available()?;
    let compose_action = if opts.remove_infra { "down" } else { "stop" };
    compose_cmd(&local)?
        .arg(compose_action)
        .status()
        .map_err(|e| format!("{} local infra: {e}", compose_action))
        .and_then(require_success(if opts.remove_infra {
            "remove local infra"
        } else {
            "stop local infra"
        }))?;

    Ok(json!({
        "profile": profile_name,
        "services": stopped,
        "infra_action": compose_action,
        "runtime": runtime.label(),
    }))
}

pub async fn status(opts: StatusOptions) -> Result<Value, String> {
    let profiles = load_profiles()?;
    let selected_name = selected_profile_name(opts.profile_name.as_deref(), &profiles)
        .ok_or_else(|| "no profile configured; run `enscrive init` first".to_string())?;
    let profile = profiles
        .profiles
        .get(&selected_name)
        .cloned()
        .ok_or_else(|| format!("profile '{}' not found", selected_name))?;

    let local_status = profile.local.as_ref().map(|local| {
        json!({
            "deployment_mode": local.deployment_mode,
            "docker_project": local.docker_project,
            "runtime_dir": local.runtime_dir,
            "config_dir": local.config_dir,
            "infra": {
                "postgres": tcp_is_open("127.0.0.1", local.ports.postgres),
                "keycloak": tcp_is_open("127.0.0.1", local.ports.keycloak),
                "qdrant": tcp_is_open("127.0.0.1", local.ports.qdrant_http),
                "loki": tcp_is_open("127.0.0.1", local.ports.loki),
                "grafana": local.ports.grafana.map(|port| tcp_is_open("127.0.0.1", port)),
            },
            "services": {
                "enscrive-embed": service_status("enscrive-embed", Path::new(&local.log_dir)),
                "enscrive-observe": service_status("enscrive-observe", Path::new(&local.log_dir)),
                "enscrive-developer": service_status("enscrive-developer", Path::new(&local.log_dir)),
                "enscrive-docs": service_status("enscrive-docs", Path::new(&local.log_dir)),
            },
            "login": {
                "portal": format!("http://127.0.0.1:{}", local.ports.developer),
                "username": local.keycloak.developer_username,
            },
            "bootstrap": {
                "tenant_name": local.bootstrap.tenant_name,
                "tenant_id": local.bootstrap.tenant_id,
                "environment_name": local.bootstrap.environment_name,
                "environment_id": local.bootstrap.environment_id,
                "api_key_label": local.bootstrap.api_key_label,
                "api_key_id": local.bootstrap.api_key_id,
            },
            "provider_configured": provider_configured_json(&local.providers),
            "api_key_configured": profile.api_key.is_some(),
            // ENS-3054 D1 requirement 6: state which runtime `enscrive
            // status` would drive the stack with. Detection-only (no
            // socket-activation prompt) — never fatal to `status`.
            "runtime": match detect_container_runtime() {
                Ok(runtime) => json!({"selected": runtime.label()}),
                Err(error) => json!({"selected": null, "error": error}),
            },
        })
    });

    Ok(json!({
        "profile": selected_name,
        "mode": profile.mode,
        "endpoint": profile.endpoint,
        "api_key_configured": profile.api_key.is_some(),
        "local": local_status,
    }))
}

fn selected_profile_name(profile_name: Option<&str>, profiles: &ProfilesFile) -> Option<String> {
    profile_name
        .map(ToOwned::to_owned)
        .or_else(|| env::var("ENSCRIVE_PROFILE").ok())
        .or_else(|| profiles.default_profile.clone())
}

fn load_local_profile(
    profile_name: Option<&str>,
    profiles: &ProfilesFile,
) -> Result<(String, StoredProfile), String> {
    let selected_name = selected_profile_name(profile_name, profiles).ok_or_else(|| {
        "no self-managed profile configured; run `enscrive init --mode self-managed` first"
            .to_string()
    })?;
    let profile = profiles
        .profiles
        .get(&selected_name)
        .cloned()
        .ok_or_else(|| format!("profile '{}' not found", selected_name))?;
    Ok((selected_name, profile))
}

fn load_profiles_raw() -> Result<ProfilesFile, String> {
    let home = cli_home()?;
    let path = home.config_root.join("profiles.toml");
    if matches!(fs::symlink_metadata(&path), Err(e) if e.kind()==io::ErrorKind::NotFound) {
        return Ok(ProfilesFile {
            version: PROFILE_VERSION,
            default_profile: None,
            profiles: BTreeMap::new(),
        });
    }
    let content = fs::read_to_string(&path).map_err(|_| "profiles.toml unavailable".to_string())?;
    if content.trim().is_empty() {
        return Ok(ProfilesFile {
            version: PROFILE_VERSION,
            default_profile: None,
            profiles: BTreeMap::new(),
        });
    }
    let profiles: ProfilesFile =
        toml::from_str(&content).map_err(|_| "invalid profiles.toml".to_string())?;
    Ok(profiles)
}

fn normalize_profiles(profiles: &mut ProfilesFile) {
    for profile in profiles.profiles.values_mut() {
        if let Some(local) = profile.local.as_mut() {
            if local.bootstrap.secret.trim().is_empty() {
                local.bootstrap.secret = generate_secret(48);
            }
            if local.bootstrap.developer_email.trim().is_empty() {
                local.bootstrap.developer_email =
                    format!("{}@local.enscrive", local.keycloak.developer_username);
            }
            if local.bootstrap.developer_name.trim().is_empty() {
                local.bootstrap.developer_name = "Local Developer".to_string();
            }
            if local.bootstrap.tenant_name.trim().is_empty() {
                local.bootstrap.tenant_name = "Local Developer".to_string();
            }
            if local.bootstrap.environment_name.trim().is_empty() {
                local.bootstrap.environment_name = "development".to_string();
            }
            if local.bootstrap.api_key_label.trim().is_empty() {
                local.bootstrap.api_key_label = "local-cli".to_string();
            }
        }
    }
}

fn load_profiles() -> Result<ProfilesFile, String> {
    let mut profiles = load_profiles_raw()?;
    normalize_profiles(&mut profiles);
    Ok(profiles)
}

fn save_profiles(profiles: &ProfilesFile) -> Result<(), String> {
    let home = cli_home()?;
    fs::create_dir_all(&home.config_root).map_err(|e| format!("create config root: {e}"))?;
    let path = home.config_root.join("profiles.toml");
    let content =
        toml::to_string_pretty(profiles).map_err(|e| format!("serialize profiles.toml: {e}"))?;
    write_text(&path, &content)
}

fn cli_home() -> Result<CliHome, String> {
    let home_dir = local_auth::xdg(env::var_os("HOME"), PathBuf::new())?;
    let config_root =
        local_auth::xdg(env::var_os("XDG_CONFIG_HOME"), home_dir.join(".config"))?.join("enscrive");
    let data_root = local_auth::xdg(env::var_os("XDG_DATA_HOME"), home_dir.join(".local/share"))?
        .join("enscrive");
    Ok(CliHome {
        config_root,
        data_root,
    })
}

fn write_text(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create parent dir '{}': {e}", parent.display()))?;
    }
    fs::write(path, content).map_err(|e| format!("write '{}': {e}", path.display()))
}

fn render_postgres_init() -> String {
    r#"
CREATE DATABASE enscrive_developer;
CREATE DATABASE enscrive_keycloak;
CREATE DATABASE enscrive_observe;
CREATE DATABASE enscrive_embed_backup;
"#
    .trim()
    .to_string()
}

/// ENS-153: Vector config for the self-managed local stack. Tails the
/// three service log files at `/var/log/enscrive/*.log` (bind-mounted
/// from the host's per-profile log dir) and ships to the in-network
/// Loki container at `http://loki:3100`. Single tenant ("system") so
/// labels match what enscrive-deploy publishes.
fn render_local_vector_config() -> String {
    r#"
data_dir = "/var/lib/vector"

[sources.enscrive_logs]
type = "file"
include = ["/var/log/enscrive/*.log"]
read_from = "beginning"
ignore_older_secs = 86400

[transforms.parse_service]
type = "remap"
inputs = ["enscrive_logs"]
source = '''
. |= parse_regex!(.file, r'/var/log/enscrive/(?P<service>[^/]+)\.log$') ?? {}
.service = .service || "unknown"
'''

[sinks.loki]
type = "loki"
inputs = ["parse_service"]
endpoint = "http://loki:3100"
encoding.codec = "text"
labels.service = "{{ service }}"
labels.source = "self-managed"
tenant_id = "system"
out_of_order_action = "accept"
"#
    .trim_start()
    .to_string()
}

fn render_local_loki_config() -> String {
    r#"
auth_enabled: true
server:
  http_listen_port: 3100
  grpc_listen_port: 9095
common:
  path_prefix: /loki
  replication_factor: 1
  ring:
    kvstore:
      store: inmemory
schema_config:
  configs:
    - from: 2024-01-01
      store: tsdb
      object_store: filesystem
      schema: v13
      index:
        prefix: loki_index_
        period: 24h
storage_config:
  tsdb_shipper:
    active_index_directory: /loki/tsdb-index
    cache_location: /loki/tsdb-cache
  filesystem:
    directory: /loki/chunks
limits_config:
  retention_period: 168h
"#
    .trim()
    .to_string()
}

/// Every port is published on 127.0.0.1 only (OPS-26): without an address the
/// container runtime opens it on every network this machine is in, past most
/// firewalls. Nothing in the stack needs more: the services and the portal
/// listen on 127.0.0.1 and every rendered address says 127.0.0.1.
fn render_local_compose(
    local: &LocalProfile,
    data_dir: &Path,
    config_dir: &Path,
    postgres_password: &str,
    qdrant_api_key: &str,
    grafana_password: &str,
) -> String {
    let grafana_service = if let Some(port) = local.ports.grafana {
        format!(
            r#"
  grafana:
    image: grafana/grafana:10.4.3
    restart: unless-stopped
    ports:
      - "127.0.0.1:{port}:3000"
    environment:
      GF_SECURITY_ADMIN_USER: admin
      GF_SECURITY_ADMIN_PASSWORD: {grafana_password}
    depends_on:
      - loki
"#,
            // It may be one the user wrote into infra.env: `$` is a variable to
            // compose, and a JSON string is a valid YAML one.
            grafana_password = Value::from(grafana_password.replace('$', "$$")),
        )
    } else {
        String::new()
    };

    format!(
        r#"
services:
  postgres:
    image: postgres:16
    restart: unless-stopped
    ports:
      - "127.0.0.1:{postgres_port}:5432"
    environment:
      POSTGRES_USER: enscrive
      POSTGRES_PASSWORD: {postgres_password}
      POSTGRES_DB: postgres
    volumes:
      - "{postgres_data}:/var/lib/postgresql/data:Z"
      - "{initdb_sql}:/docker-entrypoint-initdb.d/01-init.sql:ro,Z"

  keycloak:
    image: quay.io/keycloak/keycloak:25.0.6
    restart: unless-stopped
    depends_on:
      - postgres
    command: start-dev
    ports:
      - "127.0.0.1:{keycloak_port}:8080"
    environment:
      KEYCLOAK_ADMIN: {keycloak_admin}
      KEYCLOAK_ADMIN_PASSWORD: {keycloak_password}
      KC_DB: postgres
      KC_DB_URL: jdbc:postgresql://postgres:5432/enscrive_keycloak
      KC_DB_USERNAME: enscrive
      KC_DB_PASSWORD: {postgres_password}
      KC_HTTP_ENABLED: "true"
      KC_HOSTNAME_STRICT: "false"

  qdrant:
    image: qdrant/qdrant:v1.14.0
    restart: unless-stopped
    ports:
      - "127.0.0.1:{qdrant_http}:6333"
      - "127.0.0.1:{qdrant_grpc}:6334"
    environment:
      QDRANT__SERVICE__API_KEY: {qdrant_api_key}
    volumes:
      - "{qdrant_data}:/qdrant/storage:Z"

  loki:
    image: grafana/loki:2.9.4
    restart: unless-stopped
    command: -config.file=/etc/loki/config.yaml
    ports:
      - "127.0.0.1:{loki_port}:3100"
    volumes:
      - "{loki_config}:/etc/loki/config.yaml:ro,Z"
      - "{loki_data}:/loki:Z"

  vector:
    image: timberio/vector:0.41.1-debian
    restart: unless-stopped
    depends_on:
      - loki
    volumes:
      - "{vector_config}:/etc/vector/vector.toml:ro,Z"
      - "{log_dir}:/var/log/enscrive:ro,Z"
{grafana_service}
"#,
        postgres_port = local.ports.postgres,
        postgres_password = postgres_password,
        postgres_data = data_dir.join("postgres").display(),
        initdb_sql = config_dir.join("initdb.sql").display(),
        keycloak_port = local.ports.keycloak,
        keycloak_admin = local.keycloak.admin_username,
        keycloak_password = local.keycloak.admin_password,
        qdrant_http = local.ports.qdrant_http,
        qdrant_grpc = local.ports.qdrant_grpc,
        qdrant_api_key = qdrant_api_key,
        qdrant_data = data_dir.join("qdrant").display(),
        loki_port = local.ports.loki,
        loki_config = config_dir.join("loki-config.yaml").display(),
        loki_data = data_dir.join("loki").display(),
        vector_config = config_dir.join("vector.toml").display(),
        log_dir = local.log_dir,
        grafana_service = grafana_service.trim_end(),
    )
    .trim()
    .to_string()
}

/// The services whose ports are open beyond this machine (OPS-26), in the
/// file's order. Stacks written before the ports were bound to 127.0.0.1 have
/// all of them open; only `init` rewrites the file.
///
/// It reads the file `render_local_compose` writes, of any version, and not
/// YAML in general: services indented by two spaces, a `ports:` line, and one
/// `- "[address:]port:port"` per line. A hand-made file in another form (a
/// flow list, `target:`/`published:`) is not judged, so it never warns wrongly.
fn services_open_to_the_network(compose: &str) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    let (mut service, mut in_ports) = (String::new(), false);
    for line in compose.lines() {
        let line = line.split(" #").next().unwrap_or_default();
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        if let Some(item) = text.strip_prefix("- ") {
            let mapping = item.trim().trim_matches(|c| c == '"' || c == '\'');
            if in_ports && published_to_the_network(mapping) && !open.contains(&service) {
                open.push(service.clone());
            }
            continue;
        }
        in_ports = text == "ports:";
        if line.starts_with("  ") && !line.starts_with("   ") && text.ends_with(':') {
            service = text.trim_end_matches(':').to_string();
        }
    }
    open
}

/// Whether a short port mapping (`[address:][port:]port[/tcp]`) is reachable
/// from other machines. `false` for anything that is no such mapping.
fn published_to_the_network(mapping: &str) -> bool {
    let is_port = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit() || c == '-');
    let mapping = mapping.split('/').next().unwrap_or_default();
    let mut parts = mapping.rsplitn(3, ':');
    let (container, host_port, address) = (parts.next(), parts.next(), parts.next());
    if !container.is_some_and(is_port) || !host_port.is_none_or(|p| p.is_empty() || is_port(p)) {
        return false;
    }
    match address {
        // No address is every address.
        None => true,
        Some("localhost") => false,
        Some(address) => !address
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
    }
}

/// What `start` says about a stack that is still open, and the command that
/// closes it. The command keeps what `init` would otherwise reset: Grafana and
/// the portal's port.
fn open_ports_notice(
    profile_name: &str,
    is_default: bool,
    local: &LocalProfile,
    compose: &str,
) -> Option<String> {
    let open = services_open_to_the_network(compose);
    if open.is_empty() {
        return None;
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    let profile_name = if !profile_name.starts_with('-') && profile_name.chars().all(plain) {
        profile_name.to_string()
    } else {
        format!("'{}'", profile_name.replace('\'', r"'\''"))
    };
    let enscrive = if is_default {
        "enscrive".to_string()
    } else {
        format!("enscrive --profile {profile_name}")
    };
    let mut init = format!("enscrive init --mode self-managed --profile-name {profile_name}");
    if local.ports.grafana.is_some() {
        init.push_str(" --with-grafana");
    }
    if local.ports.developer != 3000 {
        init.push_str(&format!(" --developer-port {}", local.ports.developer));
    }
    Some(format!(
        "Warning: other machines on your network can reach these parts of your local stack: {}.\n\
         To close them, run: {enscrive} stop && {init} && {enscrive} start\n\
         Your data and keys stay as they are{}.",
        open.join(", "),
        // Grafana keeps nothing outside its container.
        if local.ports.grafana.is_some() { "; Grafana starts empty" } else { "" }
    ))
}

fn render_infra_env(
    local: &LocalProfile,
    postgres_password: &str,
    qdrant_api_key: &str,
    grafana_password: &str,
) -> String {
    format!(
        "POSTGRES_PASSWORD={postgres_password}\nQDRANT_API_KEY={qdrant_api_key}\nKEYCLOAK_ADMIN_PASSWORD={keycloak_admin_password}\nGRAFANA_ADMIN_PASSWORD={grafana_password}\nLOCAL_DOCKER_PROJECT={docker_project}\n",
        postgres_password = postgres_password,
        qdrant_api_key = qdrant_api_key,
        keycloak_admin_password = local.keycloak.admin_password,
        docker_project = local.docker_project,
    )
}

// ENS-3054 (D5, D6): OBSERVE_TO_DEVELOPER_METERING_HMAC is required by
// developer at startup to validate observe's metering writes; it must be
// byte-identical to the copy observe gets (see render_observe_env — both
// are handed the same generated value by init_self_managed, mirroring how
// LAB_SERVICE_SECRET is shared across all three services). ESM_BINARY
// mirrors the D6 fix in render_embed_env.
//
// 8 scalar secret/config inputs is a lot, but they're independently sourced
// (some generated, some read back from disk for idempotence, some plain
// LocalProfile fields) and bundling them into a struct here would just move
// the same arity into a builder without adding clarity.
#[allow(clippy::too_many_arguments)]
fn render_developer_env(
    local: &LocalProfile,
    postgres_password: &str,
    lab_secret: &str,
    hmac_pepper: &str,
    aes_key: &str,
    observe_to_developer_metering_hmac: &str,
    leptos_site_root: Option<&Path>,
    leptos_output_name: &str,
) -> String {
    let leptos_site_root_line = leptos_site_root
        .map(|path| format!("LEPTOS_SITE_ROOT={}\n", path.display()))
        .unwrap_or_default();
    format!(
        "ENSCRIVE_ENVIRONMENT=development\nDEPLOYMENT_MODE=local\nDATABASE_URL=postgresql://enscrive:{postgres_password}@127.0.0.1:{postgres_port}/enscrive_developer\nDEVELOPER_PORT={developer_port}\nKEYCLOAK_ISSUER=http://127.0.0.1:{keycloak_port}/realms/{realm}\nKEYCLOAK_CLIENT_ID={client_id}\nKEYCLOAK_CLIENT_SECRET={client_secret}\nPORTAL_OIDC_REDIRECT_URI=http://127.0.0.1:{developer_port}/auth/callback\nHMAC_PEPPER={hmac_pepper}\nAES_KEY={aes_key}\nOBSERVE_GRPC_ADDR=http://127.0.0.1:{observe_grpc_port}\nLAB_SERVICE_SECRET={lab_secret}\nOBSERVE_TO_DEVELOPER_METERING_HMAC={observe_to_developer_metering_hmac}\nLOCAL_BOOTSTRAP_SECRET={local_bootstrap_secret}\nOPENAI_API_KEY={openai}\nANTHROPIC_API_KEY={anthropic}\nESM_BINARY={esm_binary}\nLEPTOS_OUTPUT_NAME={leptos_output_name}\nLEPTOS_SITE_PKG_DIR=pkg\n{leptos_site_root_line}ALLOW_MULTI_ENVIRONMENT=false\nALLOW_VOICE_PROMOTION=false\nALLOW_PROMOTION_GATES=false\nALLOW_MANAGED_BACKUPS=false\nALLOW_COMPLIANCE_EXPORTS=false\nALLOW_OPERATOR_OBSERVABILITY=false\nALLOW_BYOK_LLM_INFERENCE=true\nALLOW_LLM_CHUNKING_SETS=true\n",
        postgres_password = postgres_password,
        postgres_port = local.ports.postgres,
        developer_port = local.ports.developer,
        keycloak_port = local.ports.keycloak,
        realm = local.keycloak.realm,
        client_id = local.keycloak.client_id,
        client_secret = local.keycloak.client_secret,
        hmac_pepper = hmac_pepper,
        aes_key = aes_key,
        observe_grpc_port = local.ports.observe_grpc,
        lab_secret = lab_secret,
        observe_to_developer_metering_hmac = observe_to_developer_metering_hmac,
        local_bootstrap_secret = local.bootstrap.secret,
        openai = local
            .providers
            .llm_inference_openai_api_key()
            .unwrap_or_default(),
        anthropic = local
            .providers
            .llm_inference_anthropic_api_key()
            .clone()
            .unwrap_or_default(),
        esm_binary = local.binaries.esm,
        leptos_output_name = leptos_output_name,
        leptos_site_root_line = leptos_site_root_line,
    )
}

fn installed_developer_site_root(home: &CliHome) -> PathBuf {
    home.data_root.join(INSTALLED_DEVELOPER_SITE_SUBDIR)
}

fn resolve_developer_site_root(
    home: &CliHome,
    binaries: &LocalBinaries,
) -> Result<Option<PathBuf>, String> {
    let selected = discover_developer_site_root(home, binaries);
    if selected.is_none()
        && binaries
            .provenance
            .get(BINARY_DEVELOPER)
            .is_some_and(|p| p.authority == "signed-aggregate" && p.archive)
    {
        return Err("artifact trust: accepted Developer generation site is unavailable".into());
    }
    Ok(selected)
}

fn discover_developer_site_root(home: &CliHome, binaries: &LocalBinaries) -> Option<PathBuf> {
    if let Some(proof) = binaries
        .provenance
        .get(BINARY_DEVELOPER)
        .filter(|p| p.authority == "signed-aggregate" && p.archive)
    {
        let generation = Path::new(proof.generation.as_deref()?);
        if Path::new(&binaries.developer).parent() != Some(generation) {
            return None;
        }
        let site = generation.join("site");
        return site.join("pkg").is_dir().then_some(site);
    }

    let installed = installed_developer_site_root(home);
    if installed.join("pkg").is_dir() {
        return Some(installed);
    }

    let binary_path = Path::new(&binaries.developer);
    for ancestor in binary_path.ancestors() {
        if ancestor.join("Cargo.toml").is_file() {
            let site_root = ancestor.join("target").join("site");
            if site_root.join("pkg").is_dir() {
                return Some(site_root);
            }
        }
    }

    None
}

fn infer_leptos_output_name(site_root: &Path) -> Option<String> {
    let pkg_dir = site_root.join("pkg");
    if !pkg_dir.is_dir() {
        return None;
    }

    let mut css_candidates = Vec::new();
    let mut js_candidates = Vec::new();

    for entry in fs::read_dir(&pkg_dir).ok()? {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };

        if let Some(stem) = file_name.strip_suffix(".css") {
            css_candidates.push(stem.to_string());
            continue;
        }

        if let Some(stem) = file_name.strip_suffix(".js") {
            js_candidates.push(stem.to_string());
        }
    }

    css_candidates.sort();
    css_candidates.dedup();
    if let Some(candidate) = css_candidates.into_iter().next() {
        return Some(candidate);
    }

    js_candidates.sort();
    js_candidates.dedup();
    js_candidates.into_iter().next()
}

// ENS-3054 (D10, D5, D6): observe defaults DEVELOPER_BASE_URL to
// http://127.0.0.1:13000, but the local developer port is
// operator-selectable (--developer-port, default 3000) and was never set
// here — every /v1/search 500s because observe's metering write to
// developer fails ("developer unreachable: ... 13000 ..."). Set it from
// local.ports.developer, the same value render_developer_env binds to.
// observe also requires OBSERVE_TO_DEVELOPER_METERING_HMAC at startup; it
// is a shared secret and must be byte-identical to the copy in
// developer.env (see render_developer_env / init_self_managed). ESM_BINARY
// mirrors the D6 fix in render_embed_env.
fn render_observe_env(
    local: &LocalProfile,
    postgres_password: &str,
    lab_secret: &str,
    observe_to_developer_metering_hmac: &str,
) -> String {
    format!(
        "LOKI_URL=http://127.0.0.1:{loki_port}\nEMBED_URL=http://127.0.0.1:{embed_grpc_port}\nDATABASE_URL=postgresql://enscrive:{postgres_password}@127.0.0.1:{postgres_port}/enscrive_observe\nDEVELOPER_BASE_URL=http://127.0.0.1:{developer_port}\nLAB_SERVICE_SECRET={lab_secret}\nOBSERVE_TO_DEVELOPER_METERING_HMAC={hmac}\nESM_BINARY={esm_binary}\nRUST_LOG=info\n",
        loki_port = local.ports.loki,
        embed_grpc_port = local.ports.embed_grpc,
        postgres_password = postgres_password,
        postgres_port = local.ports.postgres,
        developer_port = local.ports.developer,
        lab_secret = lab_secret,
        hmac = observe_to_developer_metering_hmac,
        esm_binary = local.binaries.esm,
    )
}

/// DEV-59: both services are told by name which vector store holds the texts,
/// instead of each falling back to a default of its own. If such a default ever
/// changed, a customer's search would find nothing after an update.
///
/// An installation keeps the store it has. That is LanceDB only where embed's
/// own file says so; embed takes everything else, also nothing, for Qdrant,
/// the store this stack starts. Developer follows embed.
fn name_vector_store(embed: &mut EnvDocument, developer: &mut EnvDocument) {
    let named = embed.entries().into_iter().rev().find(|(name, _)| name == VECTOR_STORE);
    let store = match named {
        Some((_, value)) if value == "lancedb" => "lancedb",
        _ => "qdrant",
    };
    embed.replace(VECTOR_STORE, store);
    developer.replace(VECTOR_STORE, store);
}

const VECTOR_STORE: &str = "ENSCRIVE_SUBSTRATE_KIND";

// ENS-3054 (D2, D6): embed needs the *developer*-owned Postgres database to
// boot ("connecting governor PgPool to developer DB" / "PgDocumentStore
// (reading developer-owned chunks table)" in its own logs) — CATALOG_DB_URL
// was never emitted here, so a clean install fails at
// "SMC-001 Phase 01: voice store requires CATALOG_DB_URL". Mirrors how
// render_developer_env builds its own DATABASE_URL against the same
// database. ESM_BINARY is set explicitly (D6) so embed never falls back to
// the relative `./esm` default, which fails every secret lookup silently
// and only surfaces as a terse `unhealthy: esm` string.
//
// ENS-3054 (D3): embed's metering outbox (embed-svc/src/main.rs) defaults
// METERING_OUTBOX_PATH to "{BATCH_WORK_DIR}/metering-outbox.db", and
// BATCH_WORK_DIR itself defaults to the system path
// `/var/lib/enscrive/batches` (embed-svc/src/embedding/batch_state.rs
// BATCH_WORK_DIR_DEFAULT). Self-managed mode spawns embed as the invoking
// unprivileged user (see spawn_service_with_extra_env call sites below) —
// that path is root-owned and uncreatable, so embed dies at startup with
// "failed to create outbox parent dir /var/lib/enscrive/batches: Permission
// denied". BATCH_WORK_DIR is also what embed's batch-job-state persistence
// reads directly (embed-svc/src/api/grpc.rs, "Failed to persist batch state
// to disk (non-fatal)"), independent of METERING_OUTBOX_PATH — so setting
// only METERING_OUTBOX_PATH leaves that (non-fatal) write still targeting
// /var/lib/enscrive. Set both, rooted under the profile runtime dir (same
// root prepare_local_data_dirs uses for postgres/qdrant/loki), so embed
// never touches a system path. METERING_OUTBOX_PATH must be the outbox
// *file* itself (embed opens it as a SQLite file and derives the parent
// dir to create from it) — not a bare directory; do not repeat the D4
// dir/file trap in the other direction.
fn render_embed_env(
    local: &LocalProfile,
    postgres_password: &str,
    qdrant_api_key: &str,
    lab_secret: &str,
) -> String {
    let batch_work_dir = Path::new(&local.runtime_dir).join("data").join("batches");
    let metering_outbox_path = batch_work_dir.join("metering-outbox.db");
    format!(
        "QDRANT_URL=http://127.0.0.1:{qdrant_http}\nQDRANT_GRPC_URL=http://127.0.0.1:{qdrant_grpc}\nQDRANT_GRPC=127.0.0.1:{qdrant_grpc}\nQDRANT_API_KEY={qdrant_api_key}\nCOLLECTION_NAME=embeddings\nSERVER_ADDR=127.0.0.1:{embed_grpc_port}\nREST_ADDR=127.0.0.1:{embed_rest_port}\nMETRICS_PORT={embed_metrics_port}\nCATALOG_DB_URL=postgresql://enscrive:{postgres_password}@127.0.0.1:{postgres_port}/enscrive_developer\nOPENAI_API_KEY={openai}\nNEBIUS_API_KEY={nebius}\nVOYAGE_API_KEY={voyage}\nANTHROPIC_API_KEY={anthropic}\nLAB_SERVICE_SECRET={lab_secret}\nESM_BINARY={esm_binary}\nBATCH_WORK_DIR={batch_work_dir}\nMETERING_OUTBOX_PATH={metering_outbox_path}\nBACKUP_SCHEDULER_ENABLED=false\n",
        qdrant_http = local.ports.qdrant_http,
        qdrant_grpc = local.ports.qdrant_grpc,
        qdrant_api_key = qdrant_api_key,
        embed_grpc_port = local.ports.embed_grpc,
        embed_rest_port = local.ports.embed_rest,
        embed_metrics_port = local.ports.embed_metrics,
        postgres_password = postgres_password,
        postgres_port = local.ports.postgres,
        openai = local
            .providers
            .embedding_openai_api_key()
            .unwrap_or_default(),
        nebius = local
            .providers
            .embedding_nebius_api_key()
            .unwrap_or_default(),
        voyage = local
            .providers
            .embedding_voyage_api_key()
            .unwrap_or_default(),
        anthropic = String::new(),
        lab_secret = lab_secret,
        esm_binary = local.binaries.esm,
        batch_work_dir = batch_work_dir.display(),
        metering_outbox_path = metering_outbox_path.display(),
    )
}

fn default_docs_port() -> u16 {
    8088
}

/// Render `docs.env` — the env file for the `enscrive-docs` sidecar.
///
/// The sidecar reads `ENSCRIVE_API_KEY` from this file to authenticate
/// against `enscrive-developer /v1`. The key is generated at init time
/// and stored here; the developer service will also be configured to
/// accept it as a first-party docs tenant key via its bootstrap secret.
fn render_local_docs_env(docs_api_key: &str) -> String {
    format!("ENSCRIVE_API_KEY={docs_api_key}\n")
}

/// Render `enscrive-docs.toml` — the sidecar's config file.
///
/// Adapted from `enscrive-deploy/src/render.rs::docs_toml` for the local
/// self-managed stack. Key differences:
/// - endpoint is `http://127.0.0.1:{developer_port}` (loopback; no TLS)
/// - port is `local.ports.docs` (default 8088)
/// - corpus `path` points at the `corpus/` dir under `runtime_dir`; for
///   tonight's scope the directory is empty and the sidecar serves the
///   rust-embed corpus baked into the binary. TODO (v0.2): extend the
///   release manifest to include a corpus archive and extract it here.
fn render_local_docs_config(local: &LocalProfile, _docs_api_key: &str) -> String {
    let developer_port = local.ports.developer;
    let docs_port = local.ports.docs;
    let corpus_path = std::path::Path::new(&local.runtime_dir)
        .join("data")
        .join("docs-corpus");
    format!(
        "# Rendered by enscrive-cli. Re-generated on each `enscrive init`.\n\
\n\
[enscrive]\n\
endpoint = \"http://127.0.0.1:{developer_port}\"\n\
# ENSCRIVE_API_KEY is sourced from the docs.env EnvironmentFile\n\
\n\
[site]\n\
title = \"Enscrive Developer Docs\"\n\
description = \"Public API, CLI, and admin patterns for the Enscrive platform.\"\n\
base_path = \"/docs\"\n\
\n\
[theme]\n\
variant = \"enscrive\"\n\
\n\
[serve]\n\
port = {docs_port}\n\
\n\
[search]\n\
default_voice = \"docs-default\"\n\
results_per_page = 10\n\
include_snippets = true\n\
\n\
[[corpora]]\n\
name = \"enscrive-platform-docs-local\"\n\
voice = \"docs-default\"\n\
path = \"{corpus_path}\"\n\
glob = \"**/*.md\"\n\
embedding_model = \"text-embedding-3-small\"\n\
description = \"Local Enscrive platform documentation\"\n\
\n\
[[voices]]\n\
name = \"docs-default\"\n\
chunking_strategy = \"baseline\"\n\
score_threshold = 0.0\n\
default_limit = 10\n\
description = \"Default voice for the Enscrive developer documentation corpus\"\n",
        developer_port = developer_port,
        docs_port = docs_port,
        corpus_path = corpus_path.display(),
    )
}

fn local_has_embedding_provider(local: &LocalProfile) -> bool {
    local.providers.embedding.any_enabled()
}

fn provider_configured_json(providers: &LocalProviders) -> Value {
    json!({
        "embedding": {
            "openai": providers.embedding.openai,
            "voyage": providers.embedding.voyage,
            "nebius": providers.embedding.nebius,
        },
        "llm_inference": {
            "openai": providers.llm_inference.openai,
            "anthropic": providers.llm_inference.anthropic,
        }
    })
}

/// Copy-pasteable 60-second quickstart commands for a local self-managed stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalQuickstart {
    pub start: &'static str,
    pub create_corpus: String,
    pub ingest: &'static str,
    pub search: &'static str,
    pub switch_to_cloud: &'static str,
}

impl LocalQuickstart {
    pub fn to_json(&self) -> Value {
        json!({
            "start": self.start,
            "create_corpus": self.create_corpus,
            "ingest": self.ingest,
            "search": self.search,
            "switch_to_cloud": self.switch_to_cloud,
        })
    }
}

/// Pick a starter embedding model that matches the developer's configured
/// local embedding provider so copy-pasted quickstart commands work immediately.
fn quickstart_embedding_model(providers: &LocalProviders) -> &'static str {
    if providers.embedding.openai {
        "text-embedding-3-small"
    } else if providers.embedding.voyage {
        "voyage-3"
    } else if providers.embedding.nebius {
        "BAAI/bge-en-icl"
    } else {
        "text-embedding-3-small"
    }
}

fn quickstart_embedding_model_from_value(data: &Value) -> &'static str {
    let emb = data
        .get("provider_configured")
        .and_then(|v| v.get("embedding"));
    if emb
        .and_then(|e| e.get("openai"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        "text-embedding-3-small"
    } else if emb
        .and_then(|e| e.get("voyage"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        "voyage-3"
    } else if emb
        .and_then(|e| e.get("nebius"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        "BAAI/bge-en-icl"
    } else {
        "text-embedding-3-small"
    }
}

/// Build the canonical 3-step local-developer quickstart (local ingest -> local
/// search -> 1-line switch to managed `api.enscrive.io`).
pub fn local_quickstart_steps(embedding_model: &str) -> LocalQuickstart {
    LocalQuickstart {
        start: "enscrive start",
        create_corpus: format!(
            "enscrive corpus ensure --name notes --embedding-model {embedding_model}"
        ),
        ingest: "enscrive ingest documents --corpus-id notes --document-id hello --content \"Enscrive gives agents persistent semantic memory.\" --mode replace",
        search: "enscrive search --corpus notes --query \"persistent semantic memory\"",
        switch_to_cloud: "enscrive init --mode managed --endpoint https://api.enscrive.io --api-key <YOUR_API_KEY> --set-default",
    }
}

/// Human-readable summary printed after `enscrive init --mode self-managed`
/// succeeds (Human output mode only; `--output json` stays pure JSON).
pub fn format_local_init_summary(data: &Value) -> Option<String> {
    if data.get("mode").and_then(|v| v.as_str()) != Some("self_managed") {
        return None;
    }
    let profile = data
        .get("profile")
        .and_then(|v| v.as_str())
        .unwrap_or("local");
    let endpoint = data
        .get("endpoint")
        .and_then(|v| v.as_str())
        .unwrap_or("http://127.0.0.1:3000");
    let docs = data
        .get("docs_endpoint")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let qs = local_quickstart_steps(quickstart_embedding_model_from_value(data));

    let mut out = String::new();
    out.push('\n');
    out.push_str(&format!("✓ Local profile '{profile}' configured.\n\n"));
    out.push_str(&format!("  Endpoint: {endpoint}\n"));
    if !docs.is_empty() {
        out.push_str(&format!("  Docs:     {docs}\n"));
    }
    out.push_str("\nNext steps:\n");
    out.push_str("  1. Start your local stack:\n");
    out.push_str(&format!("     {}\n", qs.start));
    out.push_str("  2. Ingest locally:\n");
    out.push_str(&format!("     {}\n", qs.create_corpus));
    out.push_str(&format!("     {}\n", qs.ingest));
    out.push_str("  3. Search locally:\n");
    out.push_str(&format!("     {}\n", qs.search));
    out.push_str("\nReady for cloud? Switch to api.enscrive.io in 1 line:\n");
    out.push_str(&format!("  {}\n", qs.switch_to_cloud));
    Some(out)
}

/// Human-readable ready banner + portal login + 3-step copy-pasteable
/// quickstart printed after `enscrive start` succeeds (Human output mode only).
pub fn format_local_start_summary(data: &Value) -> Option<String> {
    let login = data.get("login")?;
    let portal = login.get("portal").and_then(|v| v.as_str()).unwrap_or("");
    let username = login.get("username").and_then(|v| v.as_str()).unwrap_or("");
    let password = login.get("password").and_then(|v| v.as_str()).unwrap_or("");
    if portal.is_empty() || username.is_empty() || password.is_empty() {
        return None;
    }
    let qs = local_quickstart_steps(quickstart_embedding_model_from_value(data));

    let mut out = String::new();
    out.push('\n');
    out.push_str("✓ Local stack ready.\n\n");
    out.push_str(&format!("Login at {portal}/auth/login\n"));
    out.push_str(&format!("    username: {username}\n"));
    out.push_str(&format!("    password: {password}\n\n"));
    out.push_str("Override the password by setting ENSCRIVE_LOCAL_DEVELOPER_PASSWORD\n");
    out.push_str("before running `enscrive init`, or by editing the local profile in\n");
    out.push_str("~/.config/enscrive/profiles.toml and re-running `enscrive start`.\n\n");
    out.push_str("Next steps (60-second quickstart):\n");
    out.push_str("  1. Ingest locally:\n");
    out.push_str(&format!("     {}\n", qs.create_corpus));
    out.push_str(&format!("     {}\n", qs.ingest));
    out.push_str("  2. Search locally:\n");
    out.push_str(&format!("     {}\n", qs.search));
    out.push_str("  3. Ready for cloud? Switch to api.enscrive.io in 1 line:\n");
    out.push_str(&format!("     {}\n", qs.switch_to_cloud));
    Some(out)
}

/// Human-readable header printed at the top of `enscrive status` (Human mode only).
pub fn format_status_header(
    data: &Value,
    plan: &str,
    license_summary: &str,
    project: Option<&Value>,
) -> String {
    let profile = data.get("profile").and_then(|v| v.as_str()).unwrap_or("");
    let mode = data.get("mode").and_then(|v| v.as_str()).unwrap_or("local");
    let endpoint = data.get("endpoint").and_then(|v| v.as_str()).unwrap_or("");

    let mut lines = Vec::new();
    if !profile.is_empty() || !endpoint.is_empty() {
        lines.push(format!(
            "Profile: {profile}  Endpoint: {endpoint}"
        ));
    }
    lines.push(format!("Plan: {plan}  License: {license_summary}"));
    lines.push(format!("Mode: {mode}"));

    if let Some(local) = data.get("local").filter(|v| v.is_object())
        && let Some(services) = local.get("services").and_then(|v| v.as_object())
    {
        let total = services.len();
        let running = services
            .values()
            .filter(|svc| svc.get("running").and_then(|v| v.as_bool()).unwrap_or(false))
            .count();
        let api_key_ready = data
            .get("api_key_configured")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let stack_line = if total > 0 && running == total {
            if api_key_ready {
                format!("Stack: running ({running}/{total} services, API key ready)")
            } else {
                format!(
                    "Stack: running ({running}/{total} services, API key missing — run `enscrive bootstrap`)"
                )
            }
        } else if running == 0 {
            format!("Stack: stopped (0/{total} services) — run `enscrive start` to launch")
        } else {
            format!(
                "Stack: degraded ({running}/{total} services running) — run `enscrive start` or `enscrive health`"
            )
        };
        lines.push(stack_line);
    }

    if let Some(project) = project {
        match project.get("error").and_then(|v| v.as_str()) {
            Some(error) => lines.push(format!("Project: unreadable — {error}")),
            None => {
                let get = |key: &str| project.get(key).and_then(|v| v.as_str()).unwrap_or("");
                lines.push(format!(
                    "Project: {}  Tenant: {} ({})",
                    get("name"),
                    get("tenant_name"),
                    get("tenant_id")
                ));
                lines.push(format!("Portal: {}", get("endpoint")));
            }
        }
    }

    lines.join("\n")
}

fn ensure_local_embedding_provider(local: &LocalProfile) -> Result<(), String> {
    if local_has_embedding_provider(local) {
        return Ok(());
    }

    Err(
        "self-managed local mode requires at least one embedding provider. Re-run `enscrive init --mode self-managed` with `--openai-api-key`, `--nebius-api-key`, or `--voyage-api-key`.".to_string(),
    )
}

fn prompt_line(label: &str, default: Option<&str>) -> Result<String, String> {
    print!(
        "{}{}: ",
        label,
        default
            .map(|value| format!(" [{}]", value))
            .unwrap_or_default()
    );
    io::stdout()
        .flush()
        .map_err(|e| format!("flush stdout: {e}"))?;
    let mut buf = String::new();
    io::stdin()
        .read_line(&mut buf)
        .map_err(|e| format!("read input: {e}"))?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        Ok(default.unwrap_or_default().to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn prompt_secret_line(label: &str) -> Result<String, String> {
    print!("{label}: ");
    io::stdout()
        .flush()
        .map_err(|e| format!("flush stdout: {e}"))?;
    rpassword::read_password()
        .map(|value| value.trim().to_string())
        .map_err(|e| format!("read secret input: {e}"))
}

fn interactive_prompts_available() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

fn resolve_local_provider_config(
    existing_local: Option<&LocalProfile>,
    opts: &SelfManagedInitOptions,
) -> Result<LocalProviders, String> {
    let mut providers = existing_local
        .map(|local| local.providers.clone())
        .unwrap_or_default();

    if let Some(openai_api_key) = normalize_optional(opts.openai_api_key.clone()) {
        providers.credentials.openai_api_key = Some(openai_api_key);
        providers.embedding.openai = true;
        providers.llm_inference.openai = true;
    }
    if let Some(anthropic_api_key) = normalize_optional(opts.anthropic_api_key.clone()) {
        providers.credentials.anthropic_api_key = Some(anthropic_api_key);
        providers.llm_inference.anthropic = true;
    }
    if let Some(voyage_api_key) = normalize_optional(opts.voyage_api_key.clone()) {
        providers.credentials.voyage_api_key = Some(voyage_api_key);
        providers.embedding.voyage = true;
    }
    if let Some(nebius_api_key) = normalize_optional(opts.nebius_api_key.clone()) {
        providers.credentials.nebius_api_key = Some(nebius_api_key);
        providers.embedding.nebius = true;
    }

    sync_local_provider_capabilities(&mut providers);

    let explicit_embedding_provider = opts.openai_api_key.is_some()
        || opts.voyage_api_key.is_some()
        || opts.nebius_api_key.is_some();
    let explicit_llm_provider = opts.openai_api_key.is_some() || opts.anthropic_api_key.is_some();

    if interactive_prompts_available() {
        if !providers.embedding.any_enabled() && !explicit_embedding_provider {
            prompt_for_embedding_providers(&mut providers)?;
        }
        if !providers.llm_inference.any_enabled() && !explicit_llm_provider {
            prompt_for_llm_inference_providers(&mut providers)?;
        }
    }

    sync_local_provider_capabilities(&mut providers);

    if !providers.embedding.any_enabled() {
        return Err(
            "self-managed local mode requires at least one embedding provider. Configure OpenAI, Voyage, or Nebius before starting the local stack."
                .to_string(),
        );
    }

    Ok(providers)
}

fn sync_local_provider_capabilities(providers: &mut LocalProviders) {
    if providers.credentials.openai_api_key.is_none() {
        providers.embedding.openai = false;
        providers.llm_inference.openai = false;
    }
    if providers.credentials.anthropic_api_key.is_none() {
        providers.llm_inference.anthropic = false;
    }
    if providers.credentials.voyage_api_key.is_none() {
        providers.embedding.voyage = false;
    }
    if providers.credentials.nebius_api_key.is_none() {
        providers.embedding.nebius = false;
    }
}

fn prompt_for_embedding_providers(providers: &mut LocalProviders) -> Result<(), String> {
    println!(
        "Configure embedding providers. At least one is required to run self-managed local mode."
    );

    let openai_api_key = prompt_secret_line("OpenAI API key for embeddings (optional)")?;
    if !openai_api_key.is_empty() {
        providers.credentials.openai_api_key = Some(openai_api_key);
        providers.embedding.openai = true;
    }

    let voyage_api_key = prompt_secret_line("Voyage API key for embeddings (optional)")?;
    if !voyage_api_key.is_empty() {
        providers.credentials.voyage_api_key = Some(voyage_api_key);
        providers.embedding.voyage = true;
    }

    let nebius_api_key =
        prompt_secret_line("Nebius API key for Token Factory embeddings (optional)")?;
    if !nebius_api_key.is_empty() {
        providers.credentials.nebius_api_key = Some(nebius_api_key);
        providers.embedding.nebius = true;
    }

    Ok(())
}

fn prompt_for_llm_inference_providers(providers: &mut LocalProviders) -> Result<(), String> {
    println!(
        "Configure optional LLM inference providers for crafted chunking sets. Leave values blank to disable LLM chunking."
    );

    if providers.credentials.openai_api_key.is_some() {
        providers.llm_inference.openai = prompt_yes_no(
            "Reuse the configured OpenAI API key for crafted chunking sets",
            false,
        )?;
    } else {
        let openai_api_key =
            prompt_secret_line("OpenAI API key for crafted chunking sets (optional)")?;
        if !openai_api_key.is_empty() {
            providers.credentials.openai_api_key = Some(openai_api_key);
            providers.llm_inference.openai = true;
        }
    }

    let anthropic_api_key =
        prompt_secret_line("Anthropic API key for crafted chunking sets (optional)")?;
    if !anthropic_api_key.is_empty() {
        providers.credentials.anthropic_api_key = Some(anthropic_api_key);
        providers.llm_inference.anthropic = true;
    }

    Ok(())
}

fn prompt_yes_no(label: &str, default: bool) -> Result<bool, String> {
    let default_value = if default { "yes" } else { "no" };
    let response = prompt_line(&format!("{label} (yes/no)"), Some(default_value))?;
    match response.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default),
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        other => Err(format!("invalid selection '{}': expected yes or no", other)),
    }
}

fn generate_secret(len: usize) -> String {
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

fn generate_hex_secret(num_bytes: usize) -> String {
    let mut bytes = vec![0u8; num_bytes];
    rand::thread_rng().fill(bytes.as_mut_slice());

    let mut secret = String::with_capacity(num_bytes * 2);
    for byte in bytes {
        secret.push(char::from_digit((byte >> 4) as u32, 16).expect("high nibble is valid hex"));
        secret.push(char::from_digit((byte & 0x0f) as u32, 16).expect("low nibble is valid hex"));
    }
    secret
}

fn is_valid_aes_key(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

// ---------------------------------------------------------------------------
// ENS-153: ESM vault synthesis at init time.
//
// Each service (developer / observe / embed) gets its own vault under
// <runtime_dir>/secrets/<service-name>/.esm/secrets.esm. esm scopes by
// directory name, so we run esm from inside each per-service workdir.
//
// A single master-key file at <runtime_dir>/.esm-master-key (mode 0600)
// is shared across the three vaults — that's how every service decrypts
// its own vault without a separate user-input step. The path is also
// recorded in profiles.toml so `enscrive start` can find it again.
//
// Today's services still read most config from env files (std::env::var).
// Vaults coexist with the existing env files until each std::env::var
// call site is migrated to SecretsManager::get (separate workstream).
// ---------------------------------------------------------------------------

fn esm_master_key_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(".esm-master-key")
}

// ENS-3054 (D4): renamed from esm_service_workdir/esm_service_vault. The old
// names read as near-synonyms and it cost a clean-room onboard the whole
// session: `ESM_VAULT_PATH` is applied by consumers as a `chdir` target (a
// *directory*), so passing the vault *file* path breaks `esm` outright with
// an opaque "Not a directory" error. `esm_vault_dir` / `esm_vault_file` name
// what each value actually is so the two are harder to swap by mistake.
fn esm_vault_dir(runtime_dir: &Path, service: &str) -> PathBuf {
    runtime_dir.join("secrets").join(service)
}

// Explicit inspection file, distinct from the directory-valued runtime ESM path.
fn esm_vault_file(runtime_dir: &Path, service: &str) -> PathBuf {
    esm_vault_dir(runtime_dir, service)
        .join(".esm")
        .join("secrets.esm")
}

/// Generate-or-read the ESM master key. The file is the only durable
/// record of the key; persist it with mode 0600 immediately on first
/// generation. On re-init we reuse the existing key so previously-written
/// vaults remain decryptable.
/// Initialize a per-service ESM vault if it doesn't already exist.
/// Idempotent: reruns cheaply when the vault is already there.
#[cfg(test)]
async fn ensure_esm_vault(
    esm_binary: &str,
    workdir: &Path,
    master_key_path: &Path,
) -> Result<(), String> {
    fs::create_dir_all(workdir)
        .map_err(|e| format!("create esm workdir '{}': {e}", workdir.display()))?;
    let vault_path = workdir.join(".esm").join("secrets.esm");
    if vault_path.exists() {
        return Ok(());
    }
    let output = Command::new(esm_binary)
        .arg("init")
        .arg("--key-file")
        .arg(master_key_path)
        .current_dir(workdir)
        .output()
        .map_err(|e| format!("spawn esm init in '{}': {e}", workdir.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "esm init failed in '{}': {}",
            workdir.display(),
            stderr.trim()
        ));
    }
    Ok(())
}

/// Set a single key=value in a service vault. Wraps `esm set`.
async fn esm_set(
    esm_binary: &str,
    workdir: &Path,
    master_key_path: &Path,
    key: &str,
    value: &str,
) -> Result<(), String> {
    if local_auth::recognized(key) {
        return Err("Observe credentials require explicit operator preparation".into());
    }
    let output = Command::new(esm_binary)
        .arg("set")
        .arg("--key-file")
        .arg(master_key_path)
        .arg(key)
        .arg(value)
        .current_dir(workdir)
        .output()
        .map_err(|e| format!("spawn esm set {key} in '{}': {e}", workdir.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "esm set {key} failed in '{}': {}",
            workdir.display(),
            stderr.trim()
        ));
    }
    Ok(())
}

/// Synthesize the three per-service ESM vaults from the values currently
/// rendered into the per-service env files. The vault contents mirror
/// the env-file contents 1:1 for now; once services migrate from
/// std::env::var to SecretsManager::get, the env-file copy can be
/// pruned key-by-key without disrupting the vault path.
async fn synthesize_local_esm_vaults(
    prepared: &Prepared,
    runtime_dir: &Path,
    env_files: [&Path; 3],
) -> Result<(), String> {
    prepared.executable().verify()?;
    let esm_binary = prepared.executable().text();
    let master_key_path = esm_master_key_path(runtime_dir);
    // Map each service to its rendered env file. Reading the env back
    // ensures the vault contents follow whatever the renderers wrote,
    // including any per-target overrides.
    let services: [(&str, &str); 3] = [
        ("enscrive-developer", "developer.env"),
        ("enscrive-observe", "observe.env"),
        ("enscrive-embed", "embed.env"),
    ];

    for ((service_name, _), env_path) in services.iter().zip(env_files) {
        let workdir = esm_vault_dir(runtime_dir, service_name);
        if !esm_vault_file(runtime_dir, service_name).is_file() {
            return Err("prepared ESM vault disappeared".into());
        }
        prepared.executable().verify()?;
        let envs = EnvDocument::read(env_path)?.entries();
        // Skip any keys already in bucket 1 (deployment topology) per
        // CONFIG-IN-ESM.md. RUST_LOG and bind addresses don't belong in
        // the vault. Do propagate everything else — services can pick
        // up vault values once they're migrated to SecretsManager::get.
        const SKIP_KEYS: &[&str] = &[
            "RUST_LOG",
            "REST_ADDR",
            "SERVER_ADDR",
            "OBSERVE_GRPC_ADDR_BIND", // hypothetical bind-only counterpart
            "METRICS_PORT",
            "LISTEN_ADDR",
            "BATCH_WORK_DIR",
            "ENSCRIVE_DATASET_CACHE_DIR",
            "ENSCRIVE_DATASETS_DIR",
            "DEVELOPER_PORT",
            "ENSCRIVE_DOCS_UPSTREAM_PORT",
            "STACK_ID",
            "DEPLOYMENT_MODE",
            VECTOR_STORE,
            "ENSCRIVE_ENVIRONMENT",
            "CLOUD_PROVIDER",
            "PROVIDER_REGION",
            "CUSTOMER_REGION",
            // Bootstrap trio — must NOT live inside the vault since they're
            // needed to FIND the vault.
            "ESM_BINARY",
            "ESM_VAULT_PATH",
            "ESM_MASTER_KEY",
            "ESM_KEY_FILE",
            "ESM_CACHE_TTL_SECS",
        ];
        for (key, value) in envs.iter() {
            if SKIP_KEYS.contains(&key.as_str()) || local_auth::recognized(key) {
                continue;
            }
            esm_set(esm_binary, &workdir, &master_key_path, key, value).await?;
        }
    }

    Ok(())
}

fn ensure_valid_developer_env(
    env_file: &Path,
    leptos_site_root: Option<&Path>,
    leptos_output_name: Option<&str>,
) -> Result<(), String> {
    let mut document = EnvDocument::read(env_file)?;
    let mut envs = document.entries();
    let mut found_aes_key = false;
    let mut changed = false;

    fn upsert_env(envs: &mut Vec<(String, String)>, key: &str, value: String) -> bool {
        for (candidate, current) in envs.iter_mut() {
            if candidate == key {
                if *current != value {
                    *current = value;
                    return true;
                }
                return false;
            }
        }
        envs.push((key.to_string(), value));
        true
    }

    for (key, value) in envs.iter_mut() {
        if key == "AES_KEY" {
            found_aes_key = true;
            if !is_valid_aes_key(value.trim()) {
                *value = generate_hex_secret(32);
                changed = true;
            }
        }
    }

    if !found_aes_key {
        return Err(format!(
            "developer env '{}' is missing AES_KEY",
            env_file.display()
        ));
    }

    if let Some(output_name) = leptos_output_name {
        changed |= upsert_env(&mut envs, "LEPTOS_OUTPUT_NAME", output_name.to_string());
    }

    if let Some(site_root) = leptos_site_root {
        changed |= upsert_env(
            &mut envs,
            "LEPTOS_SITE_ROOT",
            site_root.display().to_string(),
        );
        changed |= upsert_env(&mut envs, "LEPTOS_SITE_PKG_DIR", "pkg".to_string());
    }

    if changed {
        for (key, value) in envs {
            document.replace(&key, &value);
        }
        document.write(env_file)?;
    }

    Ok(())
}

fn normalize_optional(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn sanitize_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

/// Resolve operator overrides or authenticated immutable generations. No profile
/// references are changed until the complete set has resolved successfully.
async fn resolve_self_managed_binaries(
    home: &CliHome,
    opts: &SelfManagedInitOptions,
    policy: &crate::artifact_trust::Policy,
) -> Result<LocalBinaries, String> {
    let esm_override = opts
        .esm_bin
        .clone()
        .or_else(|| which_in_path(BINARY_ESM).map(|p| p.display().to_string()));
    let requested = [
        (BINARY_DEVELOPER, opts.developer_bin.as_ref()),
        (BINARY_OBSERVE, opts.observe_bin.as_ref()),
        (BINARY_EMBED, opts.embed_bin.as_ref()),
        (BINARY_DOCS, opts.docs_bin.as_ref()),
        (BINARY_ESM, esm_override.as_ref()),
    ];
    let all_local = requested.iter().all(|(_, p)| p.is_some());
    if all_local && policy.explicit() {
        return Err(
            "artifact trust: release-policy flags cannot verify all-override operation".into(),
        );
    }
    let aggregate = if all_local {
        None
    } else {
        Some(
            crate::artifact_trust::Aggregate::load(
                policy,
                &home.data_root.join("release-evidence"),
                DEFAULT_RELEASE_MANIFEST_URL,
            )
            .await?,
        )
    };
    let mut paths = std::collections::BTreeMap::new();
    let mut provenance = std::collections::BTreeMap::new();
    for (name, override_path) in requested {
        let (path, proof) = if let Some(path) = override_path {
            (path.clone(), crate::artifact_trust::Provenance::local())
        } else {
            aggregate
                .as_ref()
                .ok_or("artifact trust: verified selection missing")?
                .select(name, crate::release_channel::current_target())?
                .install(
                    &home.data_root.join("release-artifacts"),
                    opts.force_refetch,
                )
                .await?
        };
        paths.insert(name, path);
        provenance.insert(name.into(), proof);
    }
    Ok(LocalBinaries {
        developer: paths.remove(BINARY_DEVELOPER).unwrap(),
        observe: paths.remove(BINARY_OBSERVE).unwrap(),
        embed: paths.remove(BINARY_EMBED).unwrap(),
        docs: paths.remove(BINARY_DOCS).unwrap(),
        esm: paths.remove(BINARY_ESM).unwrap(),
        provenance,
    })
}

#[allow(dead_code)] // Preserved for local dev use via `--<name>-bin <bare-name>`.
fn discover_binary(binary_name: &str) -> Option<String> {
    if let Some(found) = which_in_path(binary_name) {
        return Some(found.display().to_string());
    }

    let cwd = env::current_dir().ok()?;
    let repo_candidate = cwd.join(binary_name);
    if repo_candidate.exists() {
        return Some(repo_candidate.display().to_string());
    }

    let workspace_root = cwd.parent().unwrap_or(&cwd).to_path_buf();
    let repo_dir = workspace_root.join(binary_name);
    let debug = repo_dir.join("target/debug").join(binary_name);
    if debug.exists() {
        return Some(debug.display().to_string());
    }
    let release = repo_dir.join("target/release").join(binary_name);
    if release.exists() {
        return Some(release.display().to_string());
    }

    None
}

fn which_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// ENS-3054 D1 requirement 1: runtime detection. Probe `docker` first
/// (existing installs keep working unmodified), then `podman` — accept
/// whichever is found on PATH. Only errors, with an actionable fix, when
/// neither is present.
fn detect_container_runtime() -> Result<ContainerRuntime, String> {
    detect_container_runtime_with(|bin| which_in_path(bin).is_some())
}

fn detect_container_runtime_with<F>(exists: F) -> Result<ContainerRuntime, String>
where
    F: Fn(&str) -> bool,
{
    if exists("docker") {
        Ok(ContainerRuntime::Docker)
    } else if exists("podman") {
        Ok(ContainerRuntime::Podman)
    } else {
        Err(format!(
            "self-managed local mode requires a container runtime and none was found on PATH (checked for `docker` and `podman`). {}",
            NO_CONTAINER_RUNTIME_HINT
        ))
    }
}

/// ENS-3054 D1: top-level gate called once before compose is driven (from
/// `start`/`stop`). Resolves which runtime is available and, when it is
/// podman, makes sure the rootless user socket compose will drive is
/// actually active — see `ensure_podman_socket_ready`. Userland only, never
/// touches system-level (`--system`) docker/podman services.
fn ensure_docker_available() -> Result<ContainerRuntime, String> {
    let runtime = detect_container_runtime()?;
    if runtime == ContainerRuntime::Podman {
        ensure_podman_socket_ready()?;
    }
    Ok(runtime)
}

const PODMAN_SOCKET_ENABLE_CMD: &str = "systemctl --user enable --now podman.socket";

/// ENS-3054 D1 requirement 4 (founder decision: PROMPT-TO-ENABLE). If the
/// rootless podman socket isn't active: interactive session -> ask, and on
/// `y` run the enable command (still no sudo — `--user` is a per-user
/// systemd unit, not the system instance); non-interactive (CI/scripts) ->
/// never touch systemd, just print the exact fix and fail cleanly.
fn ensure_podman_socket_ready() -> Result<(), String> {
    if podman_socket_active() {
        return Ok(());
    }

    if !interactive_prompts_available() {
        return Err(format!(
            "podman was selected as the container runtime, but its rootless user socket is not active. Run `{}` and re-run `enscrive start`.",
            PODMAN_SOCKET_ENABLE_CMD
        ));
    }

    println!(
        "podman was selected as the container runtime, but its rootless user socket is not active."
    );
    if !prompt_enable_podman_socket()? {
        return Err(format!(
            "the rootless podman socket is required to run self-managed local mode on podman. Run `{}` and re-run `enscrive start`.",
            PODMAN_SOCKET_ENABLE_CMD
        ));
    }

    let status = Command::new("systemctl")
        .args(["--user", "enable", "--now", "podman.socket"])
        .status()
        .map_err(|e| format!("run `{}`: {e}", PODMAN_SOCKET_ENABLE_CMD))?;
    if !status.success() {
        return Err(format!(
            "`{}` failed with status {}",
            PODMAN_SOCKET_ENABLE_CMD, status
        ));
    }

    if !podman_socket_active() {
        let hint_path = podman_socket_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "$XDG_RUNTIME_DIR/podman/podman.sock".to_string());
        return Err(format!(
            "ran `{}` but {} is not present yet; wait a moment and re-run `enscrive start`",
            PODMAN_SOCKET_ENABLE_CMD, hint_path
        ));
    }

    Ok(())
}

fn prompt_enable_podman_socket() -> Result<bool, String> {
    print!("Enable the rootless podman socket now? [y/N] ");
    io::stdout()
        .flush()
        .map_err(|e| format!("flush stdout: {e}"))?;
    let mut buf = String::new();
    io::stdin()
        .read_line(&mut buf)
        .map_err(|e| format!("read input: {e}"))?;
    let answer = buf.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// `$XDG_RUNTIME_DIR/podman/podman.sock` — where `systemctl --user enable
/// --now podman.socket` binds the rootless API socket.
fn podman_socket_path() -> Result<PathBuf, String> {
    let runtime_dir = env::var("XDG_RUNTIME_DIR").map_err(|_| {
        "XDG_RUNTIME_DIR is not set; rootless podman needs it to locate the user socket. Export it (e.g. `export XDG_RUNTIME_DIR=/run/user/$(id -u)`) and retry.".to_string()
    })?;
    Ok(PathBuf::from(runtime_dir)
        .join("podman")
        .join("podman.sock"))
}

fn podman_socket_active() -> bool {
    podman_socket_path()
        .map(|path| path.exists())
        .unwrap_or(false)
}

fn podman_docker_host() -> Result<String, String> {
    Ok(format!("unix://{}", podman_socket_path()?.display()))
}

fn compose_cmd(local: &LocalProfile) -> Result<Command, String> {
    let runtime = detect_container_runtime()?;
    let mut cmd = match resolve_compose_binary()? {
        ComposeBinary::DockerPlugin => {
            let mut cmd = Command::new("docker");
            cmd.arg("compose");
            cmd
        }
        ComposeBinary::PodmanPlugin => {
            let mut cmd = Command::new("podman");
            cmd.arg("compose");
            cmd
        }
        ComposeBinary::PodmanCompose => Command::new("podman-compose"),
        ComposeBinary::DockerCompose => Command::new("docker-compose"),
    };
    if runtime == ContainerRuntime::Podman {
        // ENS-3054 D1 requirement 3: rootless podman wiring. Whichever
        // compose flavor got resolved, point it at the user socket so it
        // drives podman instead of a (likely absent) docker daemon.
        cmd.env("DOCKER_HOST", podman_docker_host()?);
    }
    cmd.arg("-p")
        .arg(&local.docker_project)
        .arg("-f")
        .arg(&local.compose_file);
    Ok(cmd)
}

fn resolve_compose_binary() -> Result<ComposeBinary, String> {
    resolve_compose_binary_with(command_succeeds)
}

/// ENS-3054 D1 requirement 2: probe in order `docker compose` -> `podman
/// compose` -> `podman-compose` -> `docker-compose`; use the first that
/// actually works. Each candidate is verified by actually running it (not
/// just checking PATH) so a broken/misconfigured install falls through to
/// the next candidate instead of being selected and failing later.
fn resolve_compose_binary_with<F>(succeeds: F) -> Result<ComposeBinary, String>
where
    F: Fn(&str, &[&str]) -> bool,
{
    if succeeds("docker", &["compose", "version"]) {
        return Ok(ComposeBinary::DockerPlugin);
    }

    if succeeds("podman", &["compose", "version"]) {
        return Ok(ComposeBinary::PodmanPlugin);
    }

    if succeeds("podman-compose", &["--version"]) {
        return Ok(ComposeBinary::PodmanCompose);
    }

    if succeeds("docker-compose", &["version"]) {
        return Ok(ComposeBinary::DockerCompose);
    }

    Err(format!(
        "no working compose implementation found (tried `docker compose`, `podman compose`, `podman-compose`, `docker-compose`). {}",
        NO_CONTAINER_RUNTIME_HINT
    ))
}

fn command_succeeds(program: &str, args: &[&str]) -> bool {
    match Command::new(program).args(args).output() {
        Ok(output) => output.status.success(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => false,
    }
}

fn require_success<'a>(
    label: &'a str,
) -> impl FnOnce(std::process::ExitStatus) -> Result<(), String> + 'a {
    move |status| {
        if status.success() {
            Ok(())
        } else {
            Err(format!("{} failed with status {}", label, status))
        }
    }
}

fn ensure_local_postgres_databases(local: &LocalProfile) -> Result<(), String> {
    for database in LOCAL_POSTGRES_DATABASES {
        let exists = retry_local_postgres_admin(
            &format!("check postgres database '{}'", database),
            Duration::from_secs(90),
            || local_postgres_database_exists(local, database),
        )?;
        if !exists {
            retry_local_postgres_admin(
                &format!("create postgres database '{}'", database),
                Duration::from_secs(90),
                || create_local_postgres_database(local, database),
            )?;
        }
    }
    Ok(())
}

fn wait_for_local_postgres(local: &LocalProfile, timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    let mut last_error = "postgres readiness check did not run".to_string();

    while started.elapsed() < timeout {
        let output = compose_cmd(local)?
            .arg("exec")
            .arg("-T")
            .arg("postgres")
            .arg("pg_isready")
            .arg("-U")
            .arg("enscrive")
            .arg("-d")
            .arg("postgres")
            .output()
            .map_err(|e| format!("check postgres readiness: {e}"))?;

        if output.status.success() {
            return Ok(());
        }

        let stderr = stderr_string(&output);
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        last_error = if stderr == "unknown error" && !stdout.is_empty() {
            stdout
        } else {
            stderr
        };
        std::thread::sleep(Duration::from_millis(500));
    }

    Err(format!(
        "postgres did not become ready after {}s: {}",
        timeout.as_secs(),
        last_error
    ))
}

fn local_postgres_database_exists(local: &LocalProfile, database: &str) -> Result<bool, String> {
    let output = compose_cmd(local)?
        .arg("exec")
        .arg("-T")
        .arg("postgres")
        .arg("psql")
        .arg("-U")
        .arg("enscrive")
        .arg("-d")
        .arg("postgres")
        .arg("-tAc")
        .arg(format!(
            "SELECT 1 FROM pg_database WHERE datname = '{}'",
            database
        ))
        .output()
        .map_err(|e| format!("check postgres database '{}': {e}", database))?;
    if !output.status.success() {
        return Err(format!(
            "check postgres database '{}' failed: {}",
            database,
            stderr_string(&output)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "1")
}

fn create_local_postgres_database(local: &LocalProfile, database: &str) -> Result<(), String> {
    let output = compose_cmd(local)?
        .arg("exec")
        .arg("-T")
        .arg("postgres")
        .arg("psql")
        .arg("-U")
        .arg("enscrive")
        .arg("-d")
        .arg("postgres")
        .arg("-v")
        .arg("ON_ERROR_STOP=1")
        .arg("-c")
        .arg(format!("CREATE DATABASE {};", database))
        .output()
        .map_err(|e| format!("create postgres database '{}': {e}", database))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = stderr_string(&output);
    if stderr.to_lowercase().contains("already exists") {
        return Ok(());
    }
    Err(format!(
        "create postgres database '{}' failed: {}",
        database, stderr
    ))
}

fn retry_local_postgres_admin<T, F>(
    operation: &str,
    timeout: Duration,
    mut action: F,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    let started = Instant::now();
    let mut last_error = None;

    while started.elapsed() < timeout {
        match action() {
            Ok(value) => return Ok(value),
            Err(error) if is_transient_local_postgres_error(&error) => {
                last_error = Some(error);
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(error) => return Err(error),
        }
    }

    Err(format!(
        "{} did not become stable after {}s: {}",
        operation,
        timeout.as_secs(),
        last_error.unwrap_or_else(|| "unknown error".to_string())
    ))
}

fn is_transient_local_postgres_error(error: &str) -> bool {
    let lower = error.to_lowercase();
    lower.contains("the database system is shutting down")
        || lower.contains("the database system is starting up")
        || lower.contains("server closed the connection unexpectedly")
        || lower.contains("terminating connection due to administrator command")
        || lower.contains("connection refused")
        || lower.contains("could not connect to server")
        || lower.contains("no such file or directory")
}

fn stderr_string(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        "unknown error".to_string()
    } else {
        stderr
    }
}

/// Not called today (all call sites route through
/// `spawn_service_with_extra_env`/`spawn_service_full` directly); kept as
/// the documented zero-extra-env entry point for future callers.
#[allow(dead_code)]
fn spawn_service(
    service_name: &str,
    binary: &str,
    env_file: &Path,
    log_dir: &Path,
    recipient: &Recipient,
) -> Result<Value, String> {
    spawn_service_with_extra_env(service_name, binary, env_file, log_dir, &[], recipient)
}

fn spawn_service_with_extra_env(
    service_name: &str,
    binary: &str,
    env_file: &Path,
    log_dir: &Path,
    extra_env: &[(&str, String)],
    recipient: &Recipient,
) -> Result<Value, String> {
    recipient.require_service(service_name)?;
    local_auth::stopped_service(log_dir, service_name)?;
    spawn_service_inner(
        service_name,
        binary,
        &[],
        env_file,
        log_dir,
        extra_env,
        Some(recipient),
    )
}

/// Same as spawn_service_with_extra_env but accepts CLI args for the spawned
/// binary. The existing service binaries (developer/observe/embed) take no
/// args and run as a daemon by default; enscrive-docs is a multi-subcommand
/// CLI that needs `serve --config <path>` to start its HTTP listener.
fn spawn_service_full(
    service_name: &str,
    binary: &str,
    args: &[&str],
    env_file: &Path,
    log_dir: &Path,
    extra_env: &[(&str, String)],
) -> Result<Value, String> {
    if ["enscrive-developer", "enscrive-observe", "enscrive-embed"].contains(&service_name) {
        return Err("validated Observe recipient required".into());
    }
    spawn_service_inner(
        service_name,
        binary,
        args,
        env_file,
        log_dir,
        extra_env,
        None,
    )
}
fn spawn_service_inner(
    service_name: &str,
    binary: &str,
    args: &[&str],
    env_file: &Path,
    log_dir: &Path,
    extra_env: &[(&str, String)],
    recipient: Option<&Recipient>,
) -> Result<Value, String> {
    let pid_path = pid_file(log_dir, service_name);
    if let Some(pid) = read_pid(&pid_path)? {
        if pid_is_running(pid) {
            if recipient.is_some() {
                return Err("application running: stop and retry authenticated start".into());
            }
            return Ok(json!({
                "status": "already_running",
                "pid": pid,
                "binary": binary,
            }));
        }
        let _ = fs::remove_file(&pid_path);
    }

    let envs = if recipient.is_some() {
        EnvDocument::read(env_file)?.entries()
    } else {
        parse_env_file(env_file)?
    };
    let log_path = log_dir.join(format!("{}.log", service_name));
    let stdout = File::create(&log_path)
        .map_err(|e| format!("create log file '{}': {e}", log_path.display()))?;
    let stderr = stdout
        .try_clone()
        .map_err(|e| format!("clone log file '{}': {e}", log_path.display()))?;

    let mut cmd = Command::new(binary);
    if !args.is_empty() {
        cmd.args(args);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));

    if recipient.is_some() {
        for key in local_auth::NAMES {
            cmd.env_remove(key);
        }
    }
    for (key, value) in envs {
        cmd.env(key, value);
    }
    // Caller-supplied envs take precedence (last write wins) — used for the
    // LEPTOS_* family on enscrive-developer so the binary finds the
    // sibling-extracted site/ tree at runtime.
    for (key, value) in extra_env {
        cmd.env(key, value);
    }

    if let Some(recipient) = recipient {
        recipient.apply(&mut cmd);
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {} via '{}': {e}", service_name, binary))?;
    fs::write(&pid_path, child.id().to_string())
        .map_err(|e| format!("write pid file '{}': {e}", pid_path.display()))?;

    Ok(json!({
        "status": "started",
        "pid": child.id(),
        "binary": binary,
        "log_file": log_path.display().to_string(),
    }))
}

fn stop_service(service_name: &str, log_dir: &Path) -> Result<Value, String> {
    let pid_path = pid_file(log_dir, service_name);
    let Some(pid) = read_pid(&pid_path)? else {
        return Ok(json!({"service": service_name, "status": "not_running"}));
    };

    if !pid_is_running(pid) {
        let _ = fs::remove_file(&pid_path);
        return Ok(json!({"service": service_name, "status": "stale_pid_removed", "pid": pid}));
    }

    if !send_pid_signal(pid, "-TERM").map_err(|e| format!("stop {}: {e}", service_name))? {
        let _ = fs::remove_file(&pid_path);
        return Ok(json!({"service": service_name, "status": "stale_pid_removed", "pid": pid}));
    }

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        if !pid_is_running(pid) {
            let _ = fs::remove_file(&pid_path);
            return Ok(json!({"service": service_name, "status": "stopped", "pid": pid}));
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    if !send_pid_signal(pid, "-KILL").map_err(|e| format!("force stop {}: {e}", service_name))? {
        let _ = fs::remove_file(&pid_path);
        return Ok(json!({"service": service_name, "status": "stale_pid_removed", "pid": pid}));
    }
    let _ = fs::remove_file(&pid_path);
    Ok(json!({"service": service_name, "status": "killed", "pid": pid}))
}

fn service_status(service_name: &str, log_dir: &Path) -> Value {
    let pid_path = pid_file(log_dir, service_name);
    match read_pid(&pid_path) {
        Ok(Some(pid)) if pid_is_running(pid) => json!({"status": "running", "pid": pid}),
        Ok(Some(pid)) => json!({"status": "stale_pid", "pid": pid}),
        Ok(None) => json!({"status": "stopped"}),
        Err(error) => json!({"status": "error", "error": error}),
    }
}

fn pid_file(log_dir: &Path, service_name: &str) -> PathBuf {
    log_dir.join(format!("{}.pid", service_name))
}

fn read_pid(pid_path: &Path) -> Result<Option<u32>, String> {
    if !pid_path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(pid_path)
        .map_err(|e| format!("read pid file '{}': {e}", pid_path.display()))?;
    raw.trim()
        .parse::<u32>()
        .map(Some)
        .map_err(|e| format!("parse pid file '{}': {e}", pid_path.display()))
}

fn pid_is_running(pid: u32) -> bool {
    send_pid_signal(pid, "-0").unwrap_or(false)
}

fn send_pid_signal(pid: u32, signal: &str) -> Result<bool, String> {
    Command::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .map_err(|e| format!("send signal {} to pid {}: {e}", signal, pid))
}

fn service_was_newly_started(status: &Value) -> bool {
    status.get("status").and_then(Value::as_str) == Some("started")
}

fn cleanup_started_services(services: &[&str], log_dir: &Path) {
    for service_name in services.iter().rev() {
        let _ = stop_service(service_name, log_dir);
    }
}

fn format_service_start_error(error: String, service_name: &str, log_dir: &Path) -> String {
    match recent_service_log_excerpt(log_dir, service_name, 20) {
        Some(log_tail) if !log_tail.is_empty() => {
            format!("{error}\nLast {service_name} log lines:\n{log_tail}")
        }
        _ => error,
    }
}

fn recent_service_log_excerpt(
    log_dir: &Path,
    service_name: &str,
    max_lines: usize,
) -> Option<String> {
    let log_path = log_dir.join(format!("{}.log", service_name));
    let raw = fs::read_to_string(log_path).ok()?;
    let lines = raw.lines().collect::<Vec<_>>();
    let start = lines.len().saturating_sub(max_lines);
    let excerpt = lines[start..].join("\n").trim().to_string();
    if excerpt.is_empty() {
        None
    } else {
        Some(excerpt)
    }
}

fn parse_env_file(path: &Path) -> Result<Vec<(String, String)>, String> {
    let content =
        fs::read_to_string(path).map_err(|e| format!("read env file '{}': {e}", path.display()))?;
    let mut envs = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            return Err(format!(
                "invalid env line in '{}': {}",
                path.display(),
                trimmed
            ));
        };
        envs.push((key.to_string(), value.to_string()));
    }
    Ok(envs)
}

fn read_env_value(path: &Path, key: &str) -> Option<String> {
    parse_env_file(path)
        .ok()?
        .into_iter()
        .find_map(
            |(candidate, value)| {
                if candidate == key { Some(value) } else { None }
            },
        )
}

fn database_url_password(path: &Path) -> Option<String> {
    let database_url = read_env_value(path, "DATABASE_URL")?;
    let (_, rest) = database_url.split_once("://")?;
    let credentials = rest.split('@').next()?;
    let (_, password) = credentials.split_once(':')?;
    Some(password.to_string())
}

fn prepare_local_data_dirs(data_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(data_dir.join("postgres"))
        .map_err(|e| format!("create postgres data dir '{}': {e}", data_dir.display()))?;
    fs::create_dir_all(data_dir.join("qdrant"))
        .map_err(|e| format!("create qdrant data dir '{}': {e}", data_dir.display()))?;
    // ENS-3054 (D3): pre-create the writable BATCH_WORK_DIR / metering
    // outbox parent that render_embed_env now points embed at, so it never
    // falls back to (and fails to create) the root-owned
    // /var/lib/enscrive/batches default. embed also creates this lazily on
    // first write, but pre-creating it here matches the postgres/qdrant/
    // loki pattern and guarantees it exists before embed's first boot.
    fs::create_dir_all(data_dir.join("batches"))
        .map_err(|e| format!("create batches data dir '{}': {e}", data_dir.display()))?;
    let loki_dir = data_dir.join("loki");
    fs::create_dir_all(&loki_dir)
        .map_err(|e| format!("create loki data dir '{}': {e}", loki_dir.display()))?;
    set_dir_mode(&loki_dir, 0o777)?;
    Ok(())
}

#[cfg(unix)]
fn set_dir_mode(path: &Path, mode: u32) -> Result<(), String> {
    let metadata =
        fs::metadata(path).map_err(|e| format!("stat directory '{}': {e}", path.display()))?;
    let mut permissions = metadata.permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions)
        .map_err(|e| format!("set permissions on '{}': {e}", path.display()))
}

#[cfg(not(unix))]
fn set_dir_mode(_path: &Path, _mode: u32) -> Result<(), String> {
    Ok(())
}

fn wait_for_tcp(host: &str, port: u16, timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if TcpStream::connect((host, port)).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "timed out waiting for {}:{} after {}s",
        host,
        port,
        timeout.as_secs()
    ))
}

fn tcp_is_open(host: &str, port: u16) -> bool {
    TcpStream::connect((host, port)).is_ok()
}

async fn wait_for_http(url: &str, timeout: Duration) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| format!("build http client: {e}"))?;
    let started = Instant::now();
    while started.elapsed() < timeout {
        match client.get(url).send().await {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(_) | Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
    Err(format!(
        "timed out waiting for HTTP readiness at {} after {}s",
        url,
        timeout.as_secs()
    ))
}

async fn bootstrap_local_stack(
    endpoint: &str,
    local: &LocalProfile,
    keycloak_user: &LocalKeycloakUser,
    issue_api_key: bool,
) -> Result<LocalBootstrapResponse, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("build local bootstrap client: {e}"))?;

    let response = client
        .post(format!(
            "{}/local/bootstrap",
            endpoint.trim_end_matches('/')
        ))
        .json(&LocalBootstrapRequest {
            secret: local.bootstrap.secret.clone(),
            developer_subject: keycloak_user.subject.clone(),
            developer_email: keycloak_user.email.clone(),
            developer_name: local.bootstrap.developer_name.clone(),
            tenant_name: local.bootstrap.tenant_name.clone(),
            environment_name: local.bootstrap.environment_name.clone(),
            api_key_label: local.bootstrap.api_key_label.clone(),
            issue_api_key,
        })
        .send()
        .await
        .map_err(|e| format!("call local bootstrap endpoint: {e}"))?;

    if response.status().is_redirection() {
        return Err(redirect_error(
            &response,
            "local bootstrap",
            &[&local.bootstrap.secret],
        ));
    }

    if !response.status().is_success() {
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "unable to read error body".to_string());
        return Err(format!("local bootstrap failed: {}", body));
    }

    response
        .json::<LocalBootstrapResponse>()
        .await
        .map_err(|e| format!("parse local bootstrap response: {e}"))
}

/// Fail closed on a 3xx from `response`, naming only the status and the
/// (redaction-aware) `Location` host — never the full URL, its query
/// string, or any credential. Every call in this function and
/// `request_keycloak_admin_token` below carries a credential — the local
/// bootstrap secret, an admin/developer password, a Keycloak client
/// secret, or a bearer token obtained from one of these — and must check
/// this immediately after `.send()`, before the response body is read.
/// `credentials` is every secret THIS request sent, so a `Location` host
/// that echoes one back gets redacted (see
/// `crate::client::redact_if_secret_like`).
fn redirect_error(response: &reqwest::Response, what: &str, credentials: &[&str]) -> String {
    let host = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            reqwest::Url::parse(raw)
                .or_else(|_| response.url().join(raw))
                .ok()
        })
        .and_then(|u| u.host_str().map(str::to_string))
        .map(|h| crate::client::redact_if_secret_like(&h, credentials))
        .unwrap_or_else(|| "an unspecified host".to_string());
    format!(
        "{what}: HTTP {} redirected to {host} — refusing to resend credentials to a \
         different host (redirects are disabled)",
        response.status().as_u16()
    )
}

async fn bootstrap_keycloak(local: &LocalProfile) -> Result<LocalKeycloakUser, String> {
    let base = format!("http://127.0.0.1:{}", local.ports.keycloak);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("build keycloak client: {e}"))?;

    let access_token =
        wait_for_keycloak_admin_login(&client, &base, local, Duration::from_secs(90)).await?;

    let auth = format!("Bearer {}", access_token);

    let realm_url = format!("{}/admin/realms/{}", base, local.keycloak.realm);
    let realm_resp = client
        .get(&realm_url)
        .header("Authorization", &auth)
        .send()
        .await
        .map_err(|e| format!("check keycloak realm: {e}"))?;
    if realm_resp.status().is_redirection() {
        return Err(redirect_error(
            &realm_resp,
            "check keycloak realm",
            &[&access_token],
        ));
    }
    if realm_resp.status() == reqwest::StatusCode::NOT_FOUND {
        // ENS-153: verifyEmail=false on local realm. The seeded
        // developer/developer end-user (ENS-145) needs to log in
        // immediately; there is no SMTP wired in self-managed local
        // mode, so an email-verification interstitial would dead-end
        // the user. loginWithEmailAllowed stays true so users can
        // self-register additional accounts using their email as the
        // login identifier.
        let create = client
            .post(format!("{}/admin/realms", base))
            .header("Authorization", &auth)
            .json(&json!({
                "realm": local.keycloak.realm,
                "enabled": true,
                "verifyEmail": false,
                "loginWithEmailAllowed": true,
                "registrationEmailAsUsername": false,
            }))
            .send()
            .await
            .map_err(|e| format!("create keycloak realm: {e}"))?;
        if create.status().is_redirection() {
            return Err(redirect_error(
                &create,
                "create keycloak realm",
                &[&access_token],
            ));
        }
        if !create.status().is_success() {
            let body = create.text().await.unwrap_or_default();
            return Err(format!("create keycloak realm failed: {}", body));
        }
    } else if !realm_resp.status().is_success() {
        let body = realm_resp.text().await.unwrap_or_default();
        return Err(format!("check keycloak realm failed: {}", body));
    }

    // ENS-153: unconditional PUT to apply verifyEmail=false on
    // already-existing realms (so re-init from a pre-ENS-153 install
    // flips the flag without requiring --clean). Idempotent on fresh
    // realms — same body the create POST used.
    let realm_put = client
        .put(format!("{}/admin/realms/{}", base, local.keycloak.realm))
        .header("Authorization", &auth)
        .json(&json!({
            "realm": local.keycloak.realm,
            "enabled": true,
            "verifyEmail": false,
            "loginWithEmailAllowed": true,
            "registrationEmailAsUsername": false,
        }))
        .send()
        .await
        .map_err(|e| format!("update keycloak realm: {e}"))?;
    if realm_put.status().is_redirection() {
        return Err(redirect_error(
            &realm_put,
            "update keycloak realm",
            &[&access_token],
        ));
    }
    if !realm_put.status().is_success() {
        let body = realm_put.text().await.unwrap_or_default();
        return Err(format!("update keycloak realm failed: {}", body));
    }

    let clients_resp = client
        .get(format!(
            "{}/admin/realms/{}/clients?clientId={}",
            base, local.keycloak.realm, local.keycloak.client_id
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .map_err(|e| format!("query keycloak client: {e}"))?;
    if clients_resp.status().is_redirection() {
        return Err(redirect_error(
            &clients_resp,
            "query keycloak client",
            &[&access_token],
        ));
    }
    let clients_json: Value = clients_resp
        .json()
        .await
        .map_err(|e| format!("parse keycloak clients response: {e}"))?;
    if clients_json.as_array().is_none_or(|items| items.is_empty()) {
        let create = client
            .post(format!(
                "{}/admin/realms/{}/clients",
                base, local.keycloak.realm
            ))
            .header("Authorization", &auth)
            .json(&json!({
                "clientId": local.keycloak.client_id,
                "enabled": true,
                "protocol": "openid-connect",
                "publicClient": false,
                "secret": local.keycloak.client_secret,
                "standardFlowEnabled": true,
                "directAccessGrantsEnabled": false,
                "redirectUris": [format!("http://127.0.0.1:{}/auth/callback", local.ports.developer)],
                "webOrigins": [format!("http://127.0.0.1:{}", local.ports.developer)],
            }))
            .send()
            .await
            .map_err(|e| format!("create keycloak client: {e}"))?;
        if create.status().is_redirection() {
            return Err(redirect_error(
                &create,
                "create keycloak client",
                &[&access_token, &local.keycloak.client_secret],
            ));
        }
        if !create.status().is_success() {
            let body = create.text().await.unwrap_or_default();
            return Err(format!("create keycloak client failed: {}", body));
        }
    }

    let users_resp = client
        .get(format!(
            "{}/admin/realms/{}/users?username={}",
            base, local.keycloak.realm, local.keycloak.developer_username
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .map_err(|e| format!("query keycloak users: {e}"))?;
    if users_resp.status().is_redirection() {
        return Err(redirect_error(
            &users_resp,
            "query keycloak users",
            &[&access_token],
        ));
    }
    let users_json: Value = users_resp
        .json()
        .await
        .map_err(|e| format!("parse keycloak users response: {e}"))?;
    let user_id = if let Some(user) = users_json.as_array().and_then(|items| items.first()) {
        user.get("id")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "existing keycloak user missing id".to_string())?
            .to_string()
    } else {
        let create = client
            .post(format!(
                "{}/admin/realms/{}/users",
                base, local.keycloak.realm
            ))
            .header("Authorization", &auth)
            .json(&json!({
                "username": local.keycloak.developer_username,
                "email": local.bootstrap.developer_email,
                "enabled": true,
                "emailVerified": true,
            }))
            .send()
            .await
            .map_err(|e| format!("create keycloak user: {e}"))?;
        if create.status().is_redirection() {
            return Err(redirect_error(
                &create,
                "create keycloak user",
                &[&access_token],
            ));
        }
        if !create.status().is_success() {
            let body = create.text().await.unwrap_or_default();
            return Err(format!("create keycloak user failed: {}", body));
        }
        let users_resp = client
            .get(format!(
                "{}/admin/realms/{}/users?username={}",
                base, local.keycloak.realm, local.keycloak.developer_username
            ))
            .header("Authorization", &auth)
            .send()
            .await
            .map_err(|e| format!("reload keycloak user: {e}"))?;
        if users_resp.status().is_redirection() {
            return Err(redirect_error(
                &users_resp,
                "reload keycloak user",
                &[&access_token],
            ));
        }
        let users_json: Value = users_resp
            .json()
            .await
            .map_err(|e| format!("parse reloaded keycloak users response: {e}"))?;
        users_json
            .as_array()
            .and_then(|items| items.first())
            .and_then(|user| user.get("id"))
            .and_then(|value| value.as_str())
            .ok_or_else(|| "created keycloak user missing id".to_string())?
            .to_string()
    };

    let reset = client
        .put(format!(
            "{}/admin/realms/{}/users/{}/reset-password",
            base, local.keycloak.realm, user_id
        ))
        .header("Authorization", &auth)
        .json(&json!({
            "type": "password",
            "value": local.keycloak.developer_password,
            "temporary": false
        }))
        .send()
        .await
        .map_err(|e| format!("reset local developer password: {e}"))?;
    if reset.status().is_redirection() {
        return Err(redirect_error(
            &reset,
            "reset local developer password",
            &[&access_token, &local.keycloak.developer_password],
        ));
    }
    if !reset.status().is_success() {
        let body = reset.text().await.unwrap_or_default();
        return Err(format!("reset local developer password failed: {}", body));
    }

    Ok(LocalKeycloakUser {
        subject: user_id,
        email: local.bootstrap.developer_email.clone(),
    })
}

async fn wait_for_keycloak_admin_login(
    client: &reqwest::Client,
    base: &str,
    local: &LocalProfile,
    timeout: Duration,
) -> Result<String, String> {
    let started = Instant::now();
    let mut last_error = "keycloak admin login did not start".to_string();

    while started.elapsed() < timeout {
        match request_keycloak_admin_token(client, base, local).await {
            Ok(token) => return Ok(token),
            Err(error) => {
                last_error = error;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }

    Err(format!(
        "keycloak admin login did not become ready after {}s: {}",
        timeout.as_secs(),
        last_error
    ))
}

async fn request_keycloak_admin_token(
    client: &reqwest::Client,
    base: &str,
    local: &LocalProfile,
) -> Result<String, String> {
    let token_resp = client
        .post(format!(
            "{}/realms/master/protocol/openid-connect/token",
            base
        ))
        .form(&[
            ("grant_type", "password"),
            ("client_id", "admin-cli"),
            ("username", local.keycloak.admin_username.as_str()),
            ("password", local.keycloak.admin_password.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("keycloak admin login failed: {e}"))?;
    if token_resp.status().is_redirection() {
        return Err(redirect_error(
            &token_resp,
            "keycloak admin login",
            &[&local.keycloak.admin_password],
        ));
    }
    if !token_resp.status().is_success() {
        let body = token_resp
            .text()
            .await
            .unwrap_or_else(|_| "unable to read body".to_string());
        return Err(format!("keycloak admin login failed: {}", body));
    }
    let token_json: Value = token_resp
        .json()
        .await
        .map_err(|e| format!("parse keycloak token response: {e}"))?;
    token_json
        .get("access_token")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| "keycloak token response missing access_token".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    include!("local_artifact_regression_tests.rs");

    fn set_xdg(temp: &TempDir) {
        unsafe {
            env::set_var("XDG_CONFIG_HOME", temp.path().join("config"));
            env::set_var("XDG_DATA_HOME", temp.path().join("data"));
        }
    }

    async fn init_prepared_fixture(mut opts: SelfManagedInitOptions) -> Result<Value, String> {
        let home = cli_home()?;
        let profiles = load_profiles_raw()?;
        let name = opts
            .profile_name
            .as_deref()
            .unwrap_or(DEFAULT_LOCAL_PROFILE);
        let runtime = profiles
            .profiles
            .get(name)
            .and_then(|p| p.local.as_ref())
            .map(|l| PathBuf::from(&l.runtime_dir))
            .unwrap_or_else(|| home.data_root.join("runtime").join(name));
        opts.esm_bin = Some(
            local_auth::fixtures::prepare(&runtime)
                .to_str()
                .unwrap()
                .to_owned(),
        );
        super::init_self_managed(opts).await
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn ens5903_reinit_preserves_stored_paths_and_start_refuses_live_or_invalid_pid() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);
        let mut options = SelfManagedInitOptions {
            profile_name: Some("local".into()),
            with_grafana: false,
            developer_port: None,
            developer_bin: Some("/synthetic/developer".into()),
            observe_bin: Some("/synthetic/observe".into()),
            embed_bin: Some("/synthetic/embed".into()),
            esm_bin: None,
            docs_bin: Some("/synthetic/docs".into()),
            openai_api_key: Some("synthetic-provider".into()),
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: None,
            set_default: true,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        };
        init_prepared_fixture(options.clone()).await.unwrap();
        let mut profiles = load_profiles_raw().unwrap();
        let local = profiles
            .profiles
            .get_mut("local")
            .unwrap()
            .local
            .as_mut()
            .unwrap();
        let old = PathBuf::from(&local.runtime_dir);
        let stored = temp.path().join("stored-runtime");
        fs::rename(&old, &stored).unwrap();
        local.runtime_dir = stored.to_str().unwrap().into();
        local.log_dir = stored.join("custom-logs").to_str().unwrap().into();
        local.binaries.esm = stored.join("fixture-esm").to_str().unwrap().into();
        local.bootstrap.secret = String::new();
        options.esm_bin = Some(local.binaries.esm.clone());
        let log = PathBuf::from(&local.log_dir);
        let cfg = PathBuf::from(&local.developer_env_file);
        save_profiles(&profiles).unwrap();
        fs::create_dir_all(&log).unwrap();
        let pid = log.join("enscrive-developer.pid");
        fs::write(&pid, "0").unwrap();
        let before = fs::read(&cfg).unwrap();
        let err = super::init_self_managed(options.clone()).await.unwrap_err();
        assert!(err.contains("PID"));
        assert_eq!(fs::read(&cfg).unwrap(), before);
        assert!(!old.exists());
        assert!(
            super::start(StartOptions {
                profile_name: Some("local".into())
            })
            .await
            .unwrap_err()
            .contains("PID")
        );
        fs::write(&pid, std::process::id().to_string()).unwrap();
        assert!(
            super::start(StartOptions {
                profile_name: Some("local".into())
            })
            .await
            .unwrap_err()
            .contains("stop")
        );
        assert_eq!(fs::read(&cfg).unwrap(), before);
        fs::remove_file(pid).unwrap();
        super::init_self_managed(options).await.unwrap();
        let profiles = load_profiles_raw().unwrap();
        let local = profiles.profiles["local"].local.as_ref().unwrap();
        assert_eq!(Path::new(&local.runtime_dir), stored);
        assert_eq!(Path::new(&local.log_dir), log);
        assert!(!local.bootstrap.secret.is_empty());
        assert!(!old.exists());
    }

    // ENS-3054: shared LocalProfile fixture for render_*_env contract tests
    // below. `esm` is deliberately an absolute path (`/tmp/esm`) — the whole
    // point of D6 is that render_*_env must propagate whatever absolute path
    // the cli resolved, never default/drop to a relative `./esm`.
    fn sample_local_profile() -> LocalProfile {
        LocalProfile {
            deployment_mode: "local".to_string(),
            runtime_dir: "/tmp/runtime".to_string(),
            config_dir: "/tmp/config".to_string(),
            compose_file: "/tmp/docker-compose.yml".to_string(),
            infra_env_file: "/tmp/infra.env".to_string(),
            developer_env_file: "/tmp/developer.env".to_string(),
            observe_env_file: "/tmp/observe.env".to_string(),
            embed_env_file: "/tmp/embed.env".to_string(),
            docs_env_file: "/tmp/docs.env".to_string(),
            log_dir: "/tmp/logs".to_string(),
            docker_project: "enscrive-local-local".to_string(),
            binaries: LocalBinaries {
                provenance: Default::default(),
                developer: "/tmp/enscrive-developer".to_string(),
                observe: "/tmp/enscrive-observe".to_string(),
                embed: "/tmp/enscrive-embed".to_string(),
                esm: "/tmp/esm".to_string(),
                docs: "/tmp/enscrive-docs".to_string(),
            },
            ports: LocalPorts {
                developer: 3000,
                observe_rest: 8084,
                observe_grpc: 9090,
                embed_rest: 8081,
                embed_grpc: 50052,
                embed_metrics: 9000,
                postgres: 55432,
                qdrant_http: 6333,
                qdrant_grpc: 6334,
                keycloak: 8180,
                loki: 3100,
                grafana: None,
                docs: 8088,
            },
            features: LocalFeatures {
                with_grafana: false,
            },
            keycloak: LocalKeycloak {
                realm: "enscrive".to_string(),
                client_id: "enscrive-developer".to_string(),
                client_secret: "secret".to_string(),
                admin_username: "admin".to_string(),
                admin_password: "admin-pass".to_string(),
                developer_username: "developer".to_string(),
                developer_password: "developer-pass".to_string(),
            },
            bootstrap: LocalBootstrap {
                secret: "bootstrap-secret".to_string(),
                developer_email: "developer@local.enscrive".to_string(),
                developer_name: "Local Developer".to_string(),
                tenant_name: "Local Developer".to_string(),
                environment_name: "development".to_string(),
                api_key_label: "local-cli".to_string(),
                tenant_id: None,
                environment_id: None,
                api_key_id: None,
            },
            providers: LocalProviders::default(),
        }
    }

    #[test]
    fn save_and_load_profiles_round_trip() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);

        let mut profiles = ProfilesFile {
            version: PROFILE_VERSION,
            default_profile: Some("managed".to_string()),
            profiles: BTreeMap::new(),
        };
        profiles.profiles.insert(
            "managed".to_string(),
            StoredProfile {
                mode: "managed".to_string(),
                endpoint: "https://api.enscrive.io".to_string(),
                api_key: Some("key".to_string()),
                local: None,
            },
        );

        save_profiles(&profiles).unwrap();
        let loaded = load_profiles().unwrap();
        assert_eq!(loaded.default_profile.as_deref(), Some("managed"));
        assert_eq!(
            loaded.profiles.get("managed").unwrap().endpoint,
            "https://api.enscrive.io"
        );
    }

    #[test]
    fn resolve_api_context_prefers_profile() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);

        let mut profiles = ProfilesFile {
            version: PROFILE_VERSION,
            default_profile: Some("managed".to_string()),
            profiles: BTreeMap::new(),
        };
        profiles.profiles.insert(
            "managed".to_string(),
            StoredProfile {
                mode: "managed".to_string(),
                endpoint: "https://api.enscrive.io".to_string(),
                api_key: Some("secret".to_string()),
                local: None,
            },
        );
        save_profiles(&profiles).unwrap();

        let resolved = resolve_api_context(None, None, None).unwrap();
        assert_eq!(resolved.endpoint, "https://api.enscrive.io");
        assert_eq!(resolved.api_key.as_deref(), Some("secret"));
        assert_eq!(resolved.profile_name.as_deref(), Some("managed"));
    }

    // ── app-memory: `.enscrive/` marker precedence (ADR §3.2) ───────────
    //
    // These drive `resolve_api_context_with` rather than the cwd-reading
    // `resolve_api_context`, so they never mutate the process-global
    // working directory. Walk-up discovery itself is covered by
    // `project::tests::discover_walks_up_parent_directories`.

    fn precedence_profiles() -> ProfilesFile {
        let mut profiles = ProfilesFile {
            version: PROFILE_VERSION,
            default_profile: Some("local".to_string()),
            profiles: BTreeMap::new(),
        };
        profiles.profiles.insert(
            "local".to_string(),
            StoredProfile {
                mode: "local".to_string(),
                endpoint: "http://127.0.0.1:3000".to_string(),
                api_key: Some("default-profile-key".to_string()),
                local: None,
            },
        );
        profiles.profiles.insert(
            "managed".to_string(),
            StoredProfile {
                mode: "managed".to_string(),
                endpoint: "https://api.enscrive.io".to_string(),
                api_key: Some("managed-key".to_string()),
                local: None,
            },
        );
        profiles.profiles.insert(
            "project-my-app".to_string(),
            StoredProfile {
                mode: "local".to_string(),
                endpoint: "http://127.0.0.1:3000".to_string(),
                api_key: Some("project-key".to_string()),
                local: None,
            },
        );
        profiles
    }

    fn precedence_marker() -> project::ProjectMarker {
        project::ProjectMarker {
            version: project::MARKER_VERSION,
            project: project::ProjectSection {
                name: "my-app".to_string(),
                tenant_id: "11111111-2222-3333-4444-555555555555".to_string(),
                tenant_name: "my-app".to_string(),
                endpoint: "http://127.0.0.1:3000".to_string(),
                profile: "project-my-app".to_string(),
            },
        }
    }

    /// No marker → unchanged behavior: the default profile.
    #[test]
    fn resolver_without_marker_uses_default_profile() {
        let _guard = crate::test_support::lock_env();
        unsafe { env::remove_var("ENSCRIVE_PROFILE") };

        let resolved =
            resolve_api_context_with(&precedence_profiles(), None, None, None, None).unwrap();
        assert_eq!(resolved.profile_name.as_deref(), Some("local"));
        assert_eq!(resolved.api_key.as_deref(), Some("default-profile-key"));
    }

    /// Marker beats the default profile — the whole point of the epic.
    #[test]
    fn resolver_marker_beats_default_profile() {
        let _guard = crate::test_support::lock_env();
        unsafe { env::remove_var("ENSCRIVE_PROFILE") };

        let marker = precedence_marker();
        let resolved =
            resolve_api_context_with(&precedence_profiles(), None, None, None, Some(&marker))
                .unwrap();
        assert_eq!(resolved.profile_name.as_deref(), Some("project-my-app"));
        assert_eq!(resolved.api_key.as_deref(), Some("project-key"));
        assert_eq!(resolved.endpoint, "http://127.0.0.1:3000");
    }

    /// An explicit `--profile` outranks the marker.
    #[test]
    fn resolver_explicit_profile_beats_marker() {
        let _guard = crate::test_support::lock_env();
        unsafe { env::remove_var("ENSCRIVE_PROFILE") };

        let marker = precedence_marker();
        let resolved = resolve_api_context_with(
            &precedence_profiles(),
            Some("managed"),
            None,
            None,
            Some(&marker),
        )
        .unwrap();
        assert_eq!(resolved.profile_name.as_deref(), Some("managed"));
        assert_eq!(resolved.api_key.as_deref(), Some("managed-key"));
        assert_eq!(resolved.endpoint, "https://api.enscrive.io");
    }

    /// `ENSCRIVE_PROFILE` outranks the marker the same way `--profile`
    /// does. (In the binary clap already folds the env var into
    /// `profile_name`; this covers the bare-env path.)
    #[test]
    fn resolver_env_profile_beats_marker() {
        let _guard = crate::test_support::lock_env();
        unsafe { env::set_var("ENSCRIVE_PROFILE", "managed") };

        let marker = precedence_marker();
        let resolved =
            resolve_api_context_with(&precedence_profiles(), None, None, None, Some(&marker));

        unsafe { env::remove_var("ENSCRIVE_PROFILE") };
        let resolved = resolved.unwrap();
        assert_eq!(resolved.profile_name.as_deref(), Some("managed"));
        assert_eq!(resolved.api_key.as_deref(), Some("managed-key"));
    }

    /// `--api-key` / `ENSCRIVE_API_KEY` is the top of the precedence
    /// ladder: it wins even inside a project.
    #[test]
    fn resolver_explicit_key_beats_marker() {
        let _guard = crate::test_support::lock_env();
        unsafe { env::remove_var("ENSCRIVE_PROFILE") };

        let marker = precedence_marker();
        let resolved = resolve_api_context_with(
            &precedence_profiles(),
            None,
            Some("https://elsewhere.example".to_string()),
            Some("flag-key".to_string()),
            Some(&marker),
        )
        .unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some("flag-key"));
        assert_eq!(resolved.endpoint, "https://elsewhere.example");
        // The marker still selected which profile is "active" — only the
        // overridden values changed.
        assert_eq!(resolved.profile_name.as_deref(), Some("project-my-app"));
    }

    // ── app-memory: project tenant bootstrap (ADR §3.1, §5) ─────────────

    fn bootstrap_response(tenant_name: &str, created: bool) -> LocalBootstrapResponse {
        LocalBootstrapResponse {
            user_id: "user-1".to_string(),
            tenant_id: "tenant-1".to_string(),
            tenant_name: tenant_name.to_string(),
            environment_id: "env-1".to_string(),
            environment_name: "development".to_string(),
            api_key_id: Some("key-1".to_string()),
            api_key: Some("issued-project-key".to_string()),
            created_tenant: created,
            created_environment: true,
            issued_api_key: true,
        }
    }

    #[test]
    fn project_bootstrap_accepts_a_freshly_created_tenant() {
        let response = bootstrap_response("my-app", true);
        assert_eq!(
            validate_project_bootstrap("my-app", &response, false).unwrap(),
            "issued-project-key"
        );
    }

    /// A stack predating enscrive-developer #228 keys the lookup on
    /// `user_id` alone and hands back whatever tenant already existed. Left
    /// undetected, every project on that stack shares one memory.
    #[test]
    fn project_bootstrap_detects_a_pre_multitenant_stack() {
        let response = bootstrap_response("Local Developer", false);
        let err = validate_project_bootstrap("my-app", &response, false).unwrap_err();
        assert!(
            err.contains("does not support per-project tenants")
                && err.contains("Local Developer")
                && err.contains("enscrive start"),
            "error must name the mismatch and the upgrade path: {err}"
        );
    }

    /// ADR §5 FORBIDDEN: "a project silently sharing another project's
    /// tenant". Two directories named `api` must not collide into one
    /// memory without the developer saying so.
    #[test]
    fn project_bootstrap_refuses_a_name_collision_by_default() {
        let response = bootstrap_response("api", false);
        let err = validate_project_bootstrap("api", &response, false).unwrap_err();
        assert!(
            err.contains("already exists") && err.contains("--adopt-existing"),
            "error must offer both remedies: {err}"
        );
    }

    #[test]
    fn project_bootstrap_allows_an_adopted_tenant() {
        let response = bootstrap_response("api", false);
        assert_eq!(
            validate_project_bootstrap("api", &response, true).unwrap(),
            "issued-project-key"
        );
    }

    #[test]
    fn project_bootstrap_rejects_a_tenant_with_no_key() {
        let mut response = bootstrap_response("my-app", true);
        response.api_key = None;
        let err = validate_project_bootstrap("my-app", &response, false).unwrap_err();
        assert!(err.contains("issued no API key"), "unexpected: {err}");
    }

    /// Requirement 4 of the dispatch brief: a stopped stack produces an
    /// actionable message naming `enscrive start`, never a raw connection
    /// error. Port 1 is reserved and never listening.
    #[tokio::test]
    async fn stopped_stack_names_enscrive_start() {
        let mut local = sample_local_profile();
        local.ports.developer = 1;
        local.ports.keycloak = 1;

        let err = ensure_local_stack_running("http://127.0.0.1:1", &local, "local")
            .await
            .unwrap_err();
        assert!(
            err.contains("is not running") && err.contains("enscrive start"),
            "error must tell the developer to start the stack: {err}"
        );
        assert!(
            !err.contains("Connection refused") && !err.contains("os error"),
            "error must not leak a raw transport error: {err}"
        );
    }

    /// The request body `/local/bootstrap` receives is the cross-repo
    /// contract with enscrive-developer #228 — `tenant_name` is what keys
    /// the per-project tenant, and a new project must always be issued its
    /// own key. Asserted against a real socket rather than by inspection.
    #[tokio::test]
    async fn bootstrap_request_carries_the_project_tenant_name() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];

            // Headers first. The request may arrive across several reads,
            // so keep going until the blank line shows up — breaking early
            // would hand the assertions a truncated body.
            let (head_end, content_length) = loop {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break (raw.len(), 0);
                }
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some(idx) = text.find("\r\n\r\n") {
                    let declared = text[..idx]
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.trim().eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    break (idx + 4, declared);
                }
            };

            // Then exactly Content-Length bytes of body.
            while raw.len() - head_end < content_length {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }

            let text = String::from_utf8_lossy(&raw).to_string();
            let path = text.lines().next().unwrap_or("").to_string();
            let body = text[head_end..].to_string();

            let response = serde_json::to_string(&json!({
                "user_id": "u", "tenant_id": "t", "tenant_name": "my-app",
                "environment_id": "e", "environment_name": "development",
                "api_key_id": "k", "api_key": "issued-project-key",
                "created_tenant": true, "created_environment": true, "issued_api_key": true,
            }))
            .unwrap();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        response.len(),
                        response
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.flush().await.unwrap();
            (path, body)
        });

        let local = sample_local_profile();
        let keycloak_user = LocalKeycloakUser {
            subject: "kc-subject-1".to_string(),
            email: "developer@local.enscrive".to_string(),
        };
        let response = bootstrap_local_stack_named(
            &format!("http://127.0.0.1:{port}"),
            &local,
            &keycloak_user,
            "my-app",
            "project-my-app-cli",
        )
        .await
        .expect("bootstrap should succeed against the mock stack");

        let (path, body) = server.await.unwrap();
        assert!(path.starts_with("POST /local/bootstrap "), "got: {path}");

        let sent: Value = serde_json::from_str(&body).expect("request body is JSON");
        assert_eq!(sent["tenant_name"], "my-app", "the per-project tenant key");
        assert_eq!(sent["developer_subject"], "kc-subject-1");
        assert_eq!(
            sent["issue_api_key"], true,
            "a new project has no key yet, so bootstrap must always issue one"
        );
        assert_eq!(sent["api_key_label"], "project-my-app-cli");
        assert_eq!(sent["environment_name"], "development");

        assert_eq!(response.tenant_name, "my-app");
        assert_eq!(response.api_key.as_deref(), Some("issued-project-key"));
    }

    /// ENS-6483 KEYREDIRECT: `bootstrap_local_stack_named` POSTs
    /// `local.bootstrap.secret` in its JSON body. A 307 (preserves the
    /// POST method AND body — the actual resend risk, unlike a 302/303)
    /// from the local stack must never be followed — that would resend
    /// the secret to whatever host `Location` names. The redirect target
    /// ACCEPTS, RECORDS and REPLIES 200 rather than hanging, so an
    /// unprotected implementation shows up as a real hit, not a test
    /// timeout.
    #[tokio::test]
    async fn bootstrap_named_refuses_a_redirect_and_never_contacts_the_target() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let target_calls = Arc::new(AtomicUsize::new(0));
        let calls = target_calls.clone();
        let attacker = TcpListener::bind("127.0.0.1:0").unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = attacker.accept() {
                calls.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = origin.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{attacker_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let local = sample_local_profile();
        let keycloak_user = LocalKeycloakUser {
            subject: "kc-subject-1".to_string(),
            email: "developer@local.enscrive".to_string(),
        };

        let err = bootstrap_local_stack_named(
            &format!("http://127.0.0.1:{origin_port}"),
            &local,
            &keycloak_user,
            "my-app",
            "project-my-app-cli",
        )
        .await
        .expect_err("a 3xx must never be treated as success");
        assert!(
            err.contains("redirected") && err.contains("307"),
            "must name the redirect: {err}"
        );
        assert!(
            !err.contains("bootstrap-secret"),
            "must never print the bootstrap secret: {err}"
        );

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            target_calls.load(Ordering::SeqCst),
            0,
            "the redirect target received a connection — the secret was resent"
        );
    }

    /// Positive control for the redirect-refusal tests in this module: a
    /// client with the library DEFAULT (following) redirect policy, given
    /// a 307 POST-with-body redirect, DOES reach the second listener WITH
    /// the same body. Proves the origin+attacker fixture used below is
    /// capable of detecting a followed redirect — so "never contacted" in
    /// those tests is a real refusal, not a fixture that can't tell either
    /// way. Bound to 127.0.0.1 explicitly (not `localhost`).
    #[tokio::test]
    async fn redirect_fixture_sanity_a_following_client_does_reach_the_attacker() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let attacker = TcpListener::bind("127.0.0.1:0").unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        let attacker_request = std::thread::spawn(move || {
            let (mut stream, _) = attacker.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            String::from_utf8_lossy(&buf[..n]).to_string()
        });

        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = origin.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{attacker_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        // The library DEFAULT builder — no Policy::none() — deliberately,
        // since this test's whole point is to prove a follow IS detectable.
        let following = reqwest::Client::builder().build().unwrap();
        let _ = following
            .post(format!("http://127.0.0.1:{origin_port}/local/bootstrap"))
            .body("{\"secret\":\"fixture-only-secret\"}")
            .send()
            .await;

        let request = tokio::task::spawn_blocking(move || attacker_request.join().unwrap())
            .await
            .unwrap();
        assert!(
            request.starts_with("POST /steal"),
            "the fixture must be ABLE to detect a followed redirect: {request}"
        );
        assert!(
            request.contains("fixture-only-secret"),
            "a followed 307 POST must resend its body verbatim — this is exactly \
             the body-resend risk the production code refuses: {request}"
        );
    }

    /// ENS-6483 KEYREDIRECT fix round 3 item 2: production-constructor
    /// test for `bootstrap_local_stack` (not `_named`). A 307 (not 302)
    /// preserves the POST method and body, so this exercises the
    /// body-resend path specifically. The attacker listener answers
    /// normally rather than hanging, so an unprotected implementation
    /// would show up as a real hit, not a test timeout.
    #[tokio::test]
    async fn bootstrap_stack_refuses_a_307_and_never_contacts_the_target() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let attacker_hit = Arc::new(AtomicBool::new(false));
        let hit = attacker_hit.clone();
        let attacker = TcpListener::bind("127.0.0.1:0").unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = attacker.accept() {
                hit.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = origin.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{attacker_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let local = sample_local_profile();
        let keycloak_user = LocalKeycloakUser {
            subject: "kc-subject-1".to_string(),
            email: "developer@local.enscrive".to_string(),
        };
        let err = bootstrap_local_stack(
            &format!("http://127.0.0.1:{origin_port}"),
            &local,
            &keycloak_user,
            true,
        )
        .await
        .expect_err("a 3xx must never be treated as success");
        assert!(
            err.contains("307") || err.contains("redirected"),
            "must name the redirect: {err}"
        );
        assert!(
            !err.contains("bootstrap-secret"),
            "must never print the bootstrap secret: {err}"
        );

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !attacker_hit.load(Ordering::SeqCst),
            "the redirect target received a connection — the secret was resent"
        );
    }

    /// Production-constructor test for `request_keycloak_admin_token`
    /// directly (not through `bootstrap_keycloak`'s 90s retry wrapper,
    /// `wait_for_keycloak_admin_login`, which treats every error —
    /// including this one — as retryable). Uses the real
    /// `Policy::none()`-configured client shape a caller would build.
    #[tokio::test]
    async fn request_keycloak_admin_token_refuses_a_307_and_never_contacts_the_target() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let attacker_hit = Arc::new(AtomicBool::new(false));
        let hit = attacker_hit.clone();
        let attacker = TcpListener::bind("127.0.0.1:0").unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = attacker.accept() {
                hit.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_port = origin.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = origin.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{attacker_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let local = sample_local_profile();
        let base = format!("http://127.0.0.1:{origin_port}");
        let err = request_keycloak_admin_token(&client, &base, &local)
            .await
            .expect_err("a 3xx must never be treated as success");
        assert!(
            err.contains("307") || err.contains("redirected"),
            "must name the redirect: {err}"
        );
        assert!(
            !err.contains(&local.keycloak.admin_password),
            "must never print the admin password: {err}"
        );

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !attacker_hit.load(Ordering::SeqCst),
            "the redirect target received a connection — the admin password was resent"
        );
    }

    /// Production-constructor test for `bootstrap_keycloak` end to end:
    /// the mock Keycloak answers the admin token exchange successfully
    /// (so `wait_for_keycloak_admin_login` returns on its first attempt,
    /// no 90s retry), then 307s the very next call (the realm check),
    /// which carries the bearer token this function just obtained.
    #[tokio::test]
    async fn bootstrap_keycloak_refuses_a_redirect_after_admin_login_and_never_contacts_the_target()
    {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let attacker_hit = Arc::new(AtomicBool::new(false));
        let hit = attacker_hit.clone();
        let attacker = TcpListener::bind("127.0.0.1:0").unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = attacker.accept() {
                hit.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let keycloak = TcpListener::bind("127.0.0.1:0").unwrap();
        let keycloak_port = keycloak.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // 1st connection: the admin token POST. Answer with a valid token.
            if let Ok((mut stream, _)) = keycloak.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"access_token":"fixture-admin-token"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            // 2nd connection: the realm-check GET, carrying that token —
            // 307 it to the attacker.
            if let Ok((mut stream, _)) = keycloak.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{attacker_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let mut local = sample_local_profile();
        local.ports.keycloak = keycloak_port;

        let err = bootstrap_keycloak(&local)
            .await
            .expect_err("a 3xx must never be treated as success");
        assert!(
            err.contains("307") || err.contains("redirected"),
            "must name the redirect: {err}"
        );
        assert!(
            !err.contains("fixture-admin-token"),
            "must never print the bearer token: {err}"
        );

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !attacker_hit.load(Ordering::SeqCst),
            "the redirect target received a connection — a credential was resent"
        );
    }

    /// A marker pointing at a profile the key store lost must fail loudly:
    /// falling through to the default profile would write this project's
    /// memories into another tenant.
    #[test]
    fn resolver_marker_with_missing_profile_is_an_error() {
        let _guard = crate::test_support::lock_env();
        unsafe { env::remove_var("ENSCRIVE_PROFILE") };

        let mut profiles = precedence_profiles();
        profiles.profiles.remove("project-my-app");
        let marker = precedence_marker();

        let err = resolve_api_context_with(&profiles, None, None, None, Some(&marker)).unwrap_err();
        assert!(
            err.contains("project-my-app") && err.contains("enscrive project init"),
            "error must name the missing profile and the fix: {err}"
        );
    }

    // Intentionally holds `_guard` across the `.await` below: it serializes
    // this test's env-var mutation (`set_xdg`, provider keys) against other
    // tests running concurrently. Dropping it early would reintroduce the
    // env-var race this lock exists to prevent.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn init_self_managed_with_openai_flag_enables_embeddings_and_llm_inference() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);

        init_prepared_fixture(SelfManagedInitOptions {
            profile_name: Some("local".to_string()),
            with_grafana: false,
            developer_port: None,
            developer_bin: Some("/tmp/enscrive-developer".to_string()),
            observe_bin: Some("/tmp/enscrive-observe".to_string()),
            embed_bin: Some("/tmp/enscrive-embed".to_string()),
            esm_bin: None,
            docs_bin: Some("/tmp/enscrive-docs-test-stub-not-real".to_string()),
            openai_api_key: Some("sk-test".to_string()),
            anthropic_api_key: Some("anth-test".to_string()),
            voyage_api_key: None,
            nebius_api_key: None,
            set_default: true,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        })
        .await
        .unwrap();

        let profiles = load_profiles().unwrap();
        let local = profiles
            .profiles
            .get("local")
            .and_then(|profile| profile.local.as_ref())
            .unwrap();

        assert_eq!(
            local.providers.credentials.openai_api_key.as_deref(),
            Some("sk-test")
        );
        assert!(local.providers.embedding.openai);
        assert!(local.providers.llm_inference.openai);
        assert!(local.providers.llm_inference.anthropic);
    }

    // See allow rationale above: serializes env-var mutation across tests.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn init_self_managed_writes_runtime_files() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);

        let result = init_prepared_fixture(SelfManagedInitOptions {
            profile_name: Some("local".to_string()),
            with_grafana: false,
            developer_port: None,
            developer_bin: Some("/tmp/enscrive-developer".to_string()),
            observe_bin: Some("/tmp/enscrive-observe".to_string()),
            embed_bin: Some("/tmp/enscrive-embed".to_string()),
            esm_bin: None,
            docs_bin: Some("/tmp/enscrive-docs-test-stub-not-real".to_string()),
            openai_api_key: Some("sk-test".to_string()),
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: Some("neb-test".to_string()),
            set_default: true,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        })
        .await
        .unwrap();

        let config_dir = result["config_dir"].as_str().unwrap();
        assert!(Path::new(config_dir).join("docker-compose.yml").exists());
        assert!(Path::new(config_dir).join("developer.env").exists());
        assert!(Path::new(config_dir).join("observe.env").exists());
        assert!(Path::new(config_dir).join("embed.env").exists());

        let developer_env =
            std::fs::read_to_string(Path::new(config_dir).join("developer.env")).unwrap();
        assert!(
            developer_env.contains("LOCAL_BOOTSTRAP_SECRET="),
            "developer.env should include LOCAL_BOOTSTRAP_SECRET"
        );
        let aes_key = developer_env
            .lines()
            .find_map(|line| line.strip_prefix("AES_KEY="))
            .expect("developer.env should include AES_KEY");
        assert!(
            is_valid_aes_key(aes_key),
            "AES_KEY should be a 64-character hex string"
        );

        let profiles = load_profiles().unwrap();
        let local = profiles
            .profiles
            .get("local")
            .and_then(|profile| profile.local.as_ref())
            .expect("local profile should exist");
        assert!(!local.bootstrap.secret.is_empty());
        assert_eq!(local.bootstrap.environment_name, "development");
        assert_eq!(local.bootstrap.api_key_label, "local-cli");
    }

    // ENS-3054 (Wave 0): end-to-end contract test over the real
    // `init_self_managed` flow — not just the render_*_env unit tests above.
    // Asserts every env-file fix from Wave 1 (D2/D5/D6/D10) is actually
    // wired together on disk, the way `enscrive start` will read it.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn init_self_managed_wires_cross_service_onboard_contract() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);

        let result = init_prepared_fixture(SelfManagedInitOptions {
            profile_name: Some("local".to_string()),
            with_grafana: false,
            developer_port: Some(4321),
            developer_bin: Some("/tmp/enscrive-developer".to_string()),
            observe_bin: Some("/tmp/enscrive-observe".to_string()),
            embed_bin: Some("/tmp/enscrive-embed".to_string()),
            esm_bin: None,
            docs_bin: Some("/tmp/enscrive-docs-test-stub-not-real".to_string()),
            openai_api_key: Some("sk-test".to_string()),
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: None,
            set_default: true,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        })
        .await
        .unwrap();

        let config_dir = Path::new(result["config_dir"].as_str().unwrap());
        let developer_env = std::fs::read_to_string(config_dir.join("developer.env")).unwrap();
        let observe_env = std::fs::read_to_string(config_dir.join("observe.env")).unwrap();
        let embed_env = std::fs::read_to_string(config_dir.join("embed.env")).unwrap();

        // D2: embed can find the developer database.
        assert!(
            embed_env.contains("CATALOG_DB_URL=postgresql://"),
            "embed.env must contain CATALOG_DB_URL:\n{embed_env}"
        );
        assert!(embed_env.contains("/enscrive_developer"));

        // D10: observe points at the operator-selected developer port, not
        // the :13000 built-in default.
        assert!(
            observe_env.contains("DEVELOPER_BASE_URL=http://127.0.0.1:4321"),
            "observe.env must contain DEVELOPER_BASE_URL at the configured developer port:\n{observe_env}"
        );

        // D6: every service env carries an explicit, absolute ESM_BINARY.
        for (name, env) in [
            ("developer.env", &developer_env),
            ("observe.env", &observe_env),
            ("embed.env", &embed_env),
        ] {
            let value = env
                .lines()
                .find_map(|line| line.strip_prefix("ESM_BINARY="))
                .unwrap_or_else(|| panic!("{name} must set ESM_BINARY"));
            assert!(
                Path::new(value).is_absolute(),
                "{name} ESM_BINARY must be absolute, got '{value}'"
            );
        }

        // D5: the shared metering HMAC is present and byte-identical in
        // both vault-adjacent env files.
        let developer_hmac = developer_env
            .lines()
            .find(|line| line.starts_with("OBSERVE_TO_DEVELOPER_METERING_HMAC="))
            .expect("developer.env must set OBSERVE_TO_DEVELOPER_METERING_HMAC");
        let observe_hmac = observe_env
            .lines()
            .find(|line| line.starts_with("OBSERVE_TO_DEVELOPER_METERING_HMAC="))
            .expect("observe.env must set OBSERVE_TO_DEVELOPER_METERING_HMAC");
        assert_eq!(
            developer_hmac, observe_hmac,
            "OBSERVE_TO_DEVELOPER_METERING_HMAC must be byte-identical across developer.env and observe.env"
        );
        assert!(!developer_hmac.trim_end_matches(|c| c != '=').is_empty());
    }

    // See allow rationale above: serializes env-var mutation across tests.
    /// OPS-26, through the real `init`: what the file on disk opens, where the
    /// Grafana password goes, and that a second `init` keeps it.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn ops26_init_opens_no_port_beyond_this_machine_and_makes_a_grafana_password() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);
        let options = || SelfManagedInitOptions {
            profile_name: Some("local".to_string()),
            with_grafana: true,
            developer_port: Some(4000),
            developer_bin: Some("/tmp/enscrive-developer".to_string()),
            observe_bin: Some("/tmp/enscrive-observe".to_string()),
            embed_bin: Some("/tmp/enscrive-embed".to_string()),
            esm_bin: None,
            docs_bin: Some("/tmp/enscrive-docs-test-stub-not-real".to_string()),
            openai_api_key: None,
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: Some("neb-first".to_string()),
            set_default: true,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        };
        let answer = init_prepared_fixture(options()).await.unwrap();
        let config_dir = cli_home().unwrap().config_root.join("profiles").join("local");
        let compose = std::fs::read_to_string(config_dir.join("docker-compose.yml")).unwrap();
        let published: Vec<&str> = compose
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("- \"") && l.trim_end_matches('"').ends_with(|c: char| c.is_ascii_digit()))
            .collect();
        assert_eq!(published.len(), 6, "{published:?}");
        assert!(published.iter().all(|p| p.starts_with("- \"127.0.0.1:")), "{published:?}");
        assert_eq!(services_open_to_the_network(&compose), Vec::<String>::new());

        let password = read_env_value(&config_dir.join("infra.env"), "GRAFANA_ADMIN_PASSWORD").unwrap();
        assert_eq!(password.len(), 24);
        assert!(compose.contains(&format!("GF_SECURITY_ADMIN_PASSWORD: \"{password}\"")));
        assert!(!compose.contains("PASSWORD: admin"));
        assert!(!answer.to_string().contains(&password), "init must not print it");

        init_prepared_fixture(options()).await.unwrap();
        assert_eq!(
            read_env_value(&config_dir.join("infra.env"), "GRAFANA_ADMIN_PASSWORD").unwrap(),
            password
        );

        // The same stack as an older CLI wrote it.
        let old = compose.replace("127.0.0.1:", "");
        assert_eq!(
            services_open_to_the_network(&old),
            ["postgres", "keycloak", "qdrant", "loki", "grafana"]
        );
        let local = load_profiles().unwrap().profiles["local"].local.clone().unwrap();
        assert_eq!(open_ports_notice("local", true, &local, &compose), None);
        assert_eq!(
            open_ports_notice("local", true, &local, &old).unwrap(),
            "Warning: other machines on your network can reach these parts of your local stack: \
             postgres, keycloak, qdrant, loki, grafana.\n\
             To close them, run: enscrive stop && enscrive init --mode self-managed --profile-name local \
             --with-grafana --developer-port 4000 && enscrive start\n\
             Your data and keys stay as they are; Grafana starts empty."
        );
        let other = open_ports_notice("work", false, &local, &old).unwrap();
        assert!(other.contains("run: enscrive --profile work stop && "), "{other}");
        assert!(other.contains(" && enscrive --profile work start\n"), "{other}");
        let odd = open_ports_notice("it's mine", false, &local, &old).unwrap();
        assert!(odd.contains(r"--profile 'it'\''s mine' stop"), "{odd}");
        // A port somebody opened by hand in one service only.
        let one = compose.replace("127.0.0.1:3100:", "0.0.0.0:3100:");
        assert_eq!(services_open_to_the_network(&one), ["loki"]);

        // An emptied entry is no password; one the user chose is kept, and written safely.
        let infra_path = config_dir.join("infra.env");
        let infra = std::fs::read_to_string(&infra_path).unwrap();
        for (entry, wanted) in [("", None), ("a\"b\\c$d", Some(r#"PASSWORD: "a\"b\\c$$d""#))] {
            let line = |value: &str| format!("GRAFANA_ADMIN_PASSWORD={value}\n");
            std::fs::write(&infra_path, infra.replace(&line(&password), &line(entry))).unwrap();
            init_prepared_fixture(options()).await.unwrap();
            let now = read_env_value(&infra_path, "GRAFANA_ADMIN_PASSWORD").unwrap();
            let compose = std::fs::read_to_string(config_dir.join("docker-compose.yml")).unwrap();
            match wanted {
                None => assert!(now.len() == 24 && now != password),
                Some(wanted) => {
                    assert_eq!(now, entry);
                    assert!(compose.contains(wanted), "{wanted}");
                }
            }
        }
    }

    #[test]
    fn ops26_which_mappings_are_open() {
        for open in [
            "5432", "5432:5432", "5432:5432/tcp", ":5432:5432", "0.0.0.0:5432:5432", "[::]:5432:5432",
            "192.168.1.4:5432:5432", "127.foo:5432:5432", "127.0.0.1.example.com:5432:5432",
        ] {
            assert!(published_to_the_network(open), "{open}");
        }
        for closed in [
            "127.0.0.1:5432:5432", "127.0.0.2:5432:5432/tcp", "127.0.0.1::5432", "[::1]:5432:5432",
            "localhost:5432:5432", "target: 5432", "/data:/var/lib:Z", "loki",
        ] {
            assert!(!published_to_the_network(closed), "{closed}");
        }
        let file = "services:\n  one:\n    ports: # the database\n      -   '5432:5432'  # open\n    \
                    expose:\n      - \"1\"\n  two:\n    volumes:\n      - \"1:2\"\n    ports:\n      \
                    - target: 5432\n        host_ip: 127.0.0.1\n";
        assert_eq!(services_open_to_the_network(file), ["one"]);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn init_self_managed_preserves_existing_local_secrets() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);

        init_prepared_fixture(SelfManagedInitOptions {
            profile_name: Some("local".to_string()),
            with_grafana: false,
            developer_port: None,
            developer_bin: Some("/tmp/enscrive-developer".to_string()),
            observe_bin: Some("/tmp/enscrive-observe".to_string()),
            embed_bin: Some("/tmp/enscrive-embed".to_string()),
            esm_bin: None,
            docs_bin: Some("/tmp/enscrive-docs-test-stub-not-real".to_string()),
            openai_api_key: None,
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: Some("neb-first".to_string()),
            set_default: true,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        })
        .await
        .unwrap();

        let config_dir = cli_home()
            .unwrap()
            .config_root
            .join("profiles")
            .join("local");
        let infra_env = config_dir.join("infra.env");
        let developer_env = config_dir.join("developer.env");
        let observe_env = config_dir.join("observe.env");

        // DEV-59: the vector store is named, and a choice made by hand stays.
        let embed_env = config_dir.join("embed.env");
        for file in [&embed_env, &developer_env] {
            assert_eq!(read_env_value(file, VECTOR_STORE).as_deref(), Some("qdrant"));
        }
        let text = std::fs::read_to_string(&embed_env).unwrap();
        std::fs::write(&embed_env, text.replace("ENSCRIVE_SUBSTRATE_KIND=qdrant", "ENSCRIVE_SUBSTRATE_KIND=lancedb")).unwrap();

        let original_postgres_password = read_env_value(&infra_env, "POSTGRES_PASSWORD").unwrap();
        let original_hmac_pepper = read_env_value(&developer_env, "HMAC_PEPPER").unwrap();
        let original_aes_key = read_env_value(&developer_env, "AES_KEY").unwrap();
        let original_lab_secret = read_env_value(&observe_env, "LAB_SERVICE_SECRET").unwrap();
        // ENS-3054 (D5): the shared metering HMAC must survive re-init just
        // like the other secrets above — regenerating it on every
        // `enscrive init` would desync developer and observe until the next
        // full re-init of both.
        let original_metering_hmac =
            read_env_value(&developer_env, "OBSERVE_TO_DEVELOPER_METERING_HMAC").unwrap();
        assert_eq!(
            read_env_value(&observe_env, "OBSERVE_TO_DEVELOPER_METERING_HMAC").unwrap(),
            original_metering_hmac,
            "HMAC must already be byte-identical across developer.env and observe.env on first init"
        );
        let original_client_secret = load_profiles()
            .unwrap()
            .profiles
            .get("local")
            .and_then(|profile| profile.local.as_ref())
            .map(|local| local.keycloak.client_secret.clone())
            .unwrap();

        init_prepared_fixture(SelfManagedInitOptions {
            profile_name: Some("local".to_string()),
            with_grafana: false,
            developer_port: None,
            developer_bin: Some("/tmp/enscrive-developer-v2".to_string()),
            observe_bin: Some("/tmp/enscrive-observe-v2".to_string()),
            embed_bin: Some("/tmp/enscrive-embed-v2".to_string()),
            esm_bin: None,
            docs_bin: Some("/tmp/enscrive-docs-test-stub-not-real".to_string()),
            openai_api_key: Some("sk-second".to_string()),
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: None,
            set_default: true,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        })
        .await
        .unwrap();

        for file in [&embed_env, &developer_env] {
            assert_eq!(read_env_value(file, VECTOR_STORE).as_deref(), Some("lancedb"), "init again keeps the store");
        }
        assert_eq!(
            read_env_value(&infra_env, "POSTGRES_PASSWORD").unwrap(),
            original_postgres_password
        );
        assert_eq!(
            read_env_value(&developer_env, "HMAC_PEPPER").unwrap(),
            original_hmac_pepper
        );
        assert_eq!(
            read_env_value(&developer_env, "AES_KEY").unwrap(),
            original_aes_key
        );
        assert_eq!(
            read_env_value(&observe_env, "LAB_SERVICE_SECRET").unwrap(),
            original_lab_secret
        );
        assert_eq!(
            read_env_value(&developer_env, "OBSERVE_TO_DEVELOPER_METERING_HMAC").unwrap(),
            original_metering_hmac,
            "OBSERVE_TO_DEVELOPER_METERING_HMAC must be preserved across re-init"
        );
        assert_eq!(
            read_env_value(&observe_env, "OBSERVE_TO_DEVELOPER_METERING_HMAC").unwrap(),
            original_metering_hmac,
            "OBSERVE_TO_DEVELOPER_METERING_HMAC must remain byte-identical across both env files after re-init"
        );

        let profiles = load_profiles().unwrap();
        let local = profiles
            .profiles
            .get("local")
            .and_then(|profile| profile.local.as_ref())
            .unwrap();
        assert_eq!(local.keycloak.client_secret, original_client_secret);
        assert_eq!(local.binaries.developer, "/tmp/enscrive-developer-v2");
        assert_eq!(
            local.providers.credentials.openai_api_key.as_deref(),
            Some("sk-second")
        );
        assert!(local.providers.embedding.openai);
        assert!(local.providers.embedding.nebius);
        assert!(local.providers.llm_inference.openai);
    }

    // See allow rationale above: serializes env-var mutation across tests.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn init_self_managed_accepts_custom_developer_port() {
        let _guard = crate::test_support::lock_env();
        let temp = TempDir::new().unwrap();
        set_xdg(&temp);

        let result = init_prepared_fixture(SelfManagedInitOptions {
            profile_name: Some("custom".to_string()),
            with_grafana: false,
            developer_port: Some(36300),
            developer_bin: Some("/tmp/enscrive-developer".to_string()),
            observe_bin: Some("/tmp/enscrive-observe".to_string()),
            embed_bin: Some("/tmp/enscrive-embed".to_string()),
            esm_bin: None,
            docs_bin: Some("/tmp/enscrive-docs-test-stub-not-real".to_string()),
            openai_api_key: Some("sk-test".to_string()),
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: None,
            set_default: false,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        })
        .await
        .unwrap();

        assert_eq!(result["endpoint"].as_str(), Some("http://127.0.0.1:36300"));

        let profiles = load_profiles().unwrap();
        let local = profiles
            .profiles
            .get("custom")
            .and_then(|profile| profile.local.as_ref())
            .unwrap();
        assert_eq!(local.ports.developer, 36300);

        let config_dir = cli_home()
            .unwrap()
            .config_root
            .join("profiles")
            .join("custom");
        let developer_env = fs::read_to_string(config_dir.join("developer.env")).unwrap();
        assert!(developer_env.contains("DEVELOPER_PORT=36300"));
        assert!(
            developer_env.contains("PORTAL_OIDC_REDIRECT_URI=http://127.0.0.1:36300/auth/callback")
        );
    }

    // ENS5913 replaces the two unsigned file-manifest acceptance tests with
    // artifact_trust::tests generation/cache/target controls. Unsigned manifests
    // are no longer a valid integration fixture for init.

    #[test]
    fn ensure_valid_developer_env_rewrites_invalid_aes_key() {
        let temp = TempDir::new().unwrap();
        let env_path = temp.path().join("developer.env");
        std::fs::write(
            &env_path,
            "HMAC_PEPPER=test-pepper\nAES_KEY=not-a-valid-key\nLOCAL_BOOTSTRAP_SECRET=test-secret\n",
        )
        .unwrap();

        ensure_valid_developer_env(&env_path, None, None).unwrap();

        let updated = std::fs::read_to_string(&env_path).unwrap();
        let aes_key = updated
            .lines()
            .find_map(|line| line.strip_prefix("AES_KEY="))
            .expect("rewritten developer.env should include AES_KEY");
        assert!(
            is_valid_aes_key(aes_key),
            "rewritten AES_KEY should be a 64-character hex string"
        );
    }

    #[test]
    fn infer_leptos_output_name_prefers_css_bundle_name() {
        let temp = TempDir::new().unwrap();
        let pkg_dir = temp.path().join("pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("enscrive-developer.css"), "body{}").unwrap();
        std::fs::write(pkg_dir.join("enscrive-developer.js"), "console.log('ok');").unwrap();

        assert_eq!(
            infer_leptos_output_name(temp.path()).as_deref(),
            Some("enscrive-developer")
        );
    }

    #[test]
    fn render_developer_env_writes_leptos_site_configuration() {
        let local = sample_local_profile();

        let rendered = render_developer_env(
            &local,
            "postgres-pass",
            "lab-secret",
            "pepper",
            &generate_hex_secret(32),
            "shared-hmac",
            Some(Path::new("/tmp/site")),
            "enscrive-developer",
        );

        assert!(rendered.contains("LEPTOS_OUTPUT_NAME=enscrive-developer"));
        assert!(rendered.contains("LEPTOS_SITE_ROOT=/tmp/site"));
        assert!(rendered.contains("LEPTOS_SITE_PKG_DIR=pkg"));
    }

    // --------------------------------------------------------------------
    // ENS-3054 D1: native podman support. Dependency-injected variants of
    // `detect_container_runtime`/`resolve_compose_binary` let these tests
    // exercise the probing order without shelling out to real binaries.
    // --------------------------------------------------------------------

    #[test]
    fn detect_container_runtime_selects_docker_when_present() {
        let result = detect_container_runtime_with(|bin| bin == "docker");
        assert!(
            matches!(result, Ok(ContainerRuntime::Docker)),
            "expected Docker, got {result:?}"
        );
    }

    #[test]
    fn detect_container_runtime_prefers_docker_when_both_present() {
        let result = detect_container_runtime_with(|bin| bin == "docker" || bin == "podman");
        assert!(
            matches!(result, Ok(ContainerRuntime::Docker)),
            "docker is probed first; expected Docker even with podman also present, got {result:?}"
        );
    }

    #[test]
    fn detect_container_runtime_falls_back_to_podman_when_docker_absent() {
        let result = detect_container_runtime_with(|bin| bin == "podman");
        assert!(
            matches!(result, Ok(ContainerRuntime::Podman)),
            "expected Podman when only podman is on PATH, got {result:?}"
        );
    }

    #[test]
    fn detect_container_runtime_errors_and_names_the_podman_fix_when_neither_present() {
        let result = detect_container_runtime_with(|_| false);
        let err = result.expect_err("expected an error when neither runtime is present");
        let lower = err.to_lowercase();
        assert!(
            lower.contains("podman"),
            "error must name podman as the fix (Fedora ships podman, not Docker); got: {err}"
        );
        assert!(
            lower.contains("dnf install") || lower.contains("apt-get install"),
            "error must include an actionable install command, not a generic failure; got: {err}"
        );
    }

    #[test]
    fn resolve_compose_binary_prefers_docker_plugin_when_available() {
        let result = resolve_compose_binary_with(|program, args| {
            program == "docker" && args == ["compose", "version"]
        });
        assert!(matches!(result, Ok(ComposeBinary::DockerPlugin)));
    }

    #[test]
    fn resolve_compose_binary_falls_back_to_podman_plugin() {
        let result = resolve_compose_binary_with(|program, args| {
            program == "podman" && args == ["compose", "version"]
        });
        assert!(matches!(result, Ok(ComposeBinary::PodmanPlugin)));
    }

    #[test]
    fn resolve_compose_binary_falls_back_to_podman_compose_standalone() {
        let result = resolve_compose_binary_with(|program, args| {
            program == "podman-compose" && args == ["--version"]
        });
        assert!(matches!(result, Ok(ComposeBinary::PodmanCompose)));
    }

    #[test]
    fn resolve_compose_binary_falls_back_to_docker_compose_standalone() {
        // Exercises the D1-workaround-shim case too: a standalone
        // `docker-compose` binary is the last resort, and `compose_cmd`
        // points it at the rootless podman socket via DOCKER_HOST when
        // podman is the selected runtime.
        let result = resolve_compose_binary_with(|program, args| {
            program == "docker-compose" && args == ["version"]
        });
        assert!(matches!(result, Ok(ComposeBinary::DockerCompose)));
    }

    #[test]
    fn resolve_compose_binary_respects_probing_order_over_availability_order() {
        // Both `podman compose` and `podman-compose` "work" here; the
        // earlier-in-order plugin form must win, not whichever was
        // constructed first in the closure.
        let result = resolve_compose_binary_with(|program, args| {
            (program == "podman" && args == ["compose", "version"])
                || (program == "podman-compose" && args == ["--version"])
        });
        assert!(matches!(result, Ok(ComposeBinary::PodmanPlugin)));
    }

    #[test]
    fn resolve_compose_binary_errors_with_actionable_message_when_nothing_works() {
        let result = resolve_compose_binary_with(|_, _| false);
        let err = result.expect_err("expected an error when no compose implementation works");
        assert!(
            err.to_lowercase().contains("podman"),
            "error must name podman as part of the fix; got: {err}"
        );
    }

    // --------------------------------------------------------------------
    // ENS-3054 Wave 0: contract tests for render_*_env. These encode what
    // each downstream service actually requires to boot, per the
    // clean-seat-onboard debrief (SOLO-DEV-ONBOARD-REMEDIATION-2026-07-31).
    // A test here failing means a real clean install will fail the same
    // way — these are what should have existed before D2/D5/D6/D10 shipped.
    // --------------------------------------------------------------------

    /// DEV-59: an installation keeps the vector store it has, and both services
    /// are told the same one.
    #[test]
    fn dev59_an_installation_keeps_its_vector_store() {
        let named = |embed: &str, developer: &str| {
            let mut embed = EnvDocument::parse(embed).unwrap();
            let mut developer = EnvDocument::parse(developer).unwrap();
            name_vector_store(&mut embed, &mut developer);
            let of = |document: &EnvDocument| {
                let mut values = document.entries();
                values.retain(|(name, _)| name == VECTOR_STORE);
                assert_eq!(values.len(), 1, "named once");
                values.remove(0).1
            };
            let (embed, developer) = (of(&embed), of(&developer));
            assert_eq!(embed, developer, "both services are told the same");
            embed
        };
        // As every installation before this change: nothing named, so Qdrant.
        assert_eq!(named("QDRANT_API_KEY=x", "HMAC_PEPPER=y"), "qdrant");
        assert_eq!(named("ENSCRIVE_SUBSTRATE_KIND=qdrant", ""), "qdrant");
        // Somebody chose LanceDB by hand: the texts are there.
        assert_eq!(named("ENSCRIVE_SUBSTRATE_KIND=lancedb", ""), "lancedb");
        assert_eq!(named("ENSCRIVE_SUBSTRATE_KIND=lancedb", "ENSCRIVE_SUBSTRATE_KIND=qdrant"), "lancedb");
        // Embed takes a word it does not know for Qdrant; say what is true.
        assert_eq!(named("ENSCRIVE_SUBSTRATE_KIND=lance", "ENSCRIVE_SUBSTRATE_KIND=lancedb"), "qdrant");
    }

    #[test]
    fn render_embed_env_contains_catalog_db_url_for_developer_database() {
        // D2: embed boots against the *developer*-owned Postgres database
        // (its own logs: "connecting governor PgPool to developer DB").
        // Without CATALOG_DB_URL, embed fails at
        // "SMC-001 Phase 01: voice store requires CATALOG_DB_URL".
        let local = sample_local_profile();
        let rendered = render_embed_env(&local, "postgres-pass", "qdrant-key", "lab-secret");

        assert!(
            rendered.contains(&format!(
                "CATALOG_DB_URL=postgresql://enscrive:postgres-pass@127.0.0.1:{}/enscrive_developer",
                local.ports.postgres
            )),
            "embed env must contain CATALOG_DB_URL pointed at the developer database; got:\n{rendered}"
        );
    }

    #[test]
    fn render_embed_env_contains_metering_outbox_path_under_runtime_dir() {
        // D3: embed's metering outbox defaults METERING_OUTBOX_PATH to
        // "{BATCH_WORK_DIR}/metering-outbox.db", and BATCH_WORK_DIR itself
        // defaults to the root-owned system path
        // "/var/lib/enscrive/batches" — uncreatable by the unprivileged
        // user self-managed mode spawns embed as. Without an explicit
        // override, a clean install fails at "failed to create outbox
        // parent dir /var/lib/enscrive/batches: Permission denied (os
        // error 13)". Both BATCH_WORK_DIR and METERING_OUTBOX_PATH must be
        // set explicitly, rooted under the profile runtime dir, and must
        // never point at /var/lib.
        let local = sample_local_profile();
        let rendered = render_embed_env(&local, "postgres-pass", "qdrant-key", "lab-secret");

        let outbox_line = rendered
            .lines()
            .find(|line| line.starts_with("METERING_OUTBOX_PATH="))
            .expect("embed env must set METERING_OUTBOX_PATH");
        let outbox_value = outbox_line.strip_prefix("METERING_OUTBOX_PATH=").unwrap();
        assert!(
            outbox_value.starts_with(&local.runtime_dir),
            "METERING_OUTBOX_PATH must live under the profile runtime dir '{}'; got '{outbox_value}'",
            local.runtime_dir
        );
        assert!(
            !outbox_value.starts_with("/var/lib"),
            "METERING_OUTBOX_PATH must not point at the root-owned system default; got '{outbox_value}'"
        );
        // Must be the outbox *file* (embed opens it as a SQLite file and
        // derives its parent dir to create) — a bare directory here would
        // repeat the D4 dir/file trap in the other direction.
        assert!(
            outbox_value.ends_with(".db"),
            "METERING_OUTBOX_PATH must be a file path (embed opens it directly as SQLite), not a bare directory; got '{outbox_value}'"
        );

        let batch_work_dir_line = rendered
            .lines()
            .find(|line| line.starts_with("BATCH_WORK_DIR="))
            .expect("embed env must set BATCH_WORK_DIR");
        let batch_work_dir_value = batch_work_dir_line.strip_prefix("BATCH_WORK_DIR=").unwrap();
        assert!(
            batch_work_dir_value.starts_with(&local.runtime_dir),
            "BATCH_WORK_DIR must live under the profile runtime dir '{}'; got '{batch_work_dir_value}'",
            local.runtime_dir
        );
        assert!(
            !batch_work_dir_value.starts_with("/var/lib"),
            "BATCH_WORK_DIR must not point at the root-owned system default; got '{batch_work_dir_value}'"
        );
        // METERING_OUTBOX_PATH must live under BATCH_WORK_DIR so both
        // settings agree on a single writable root.
        assert!(
            outbox_value.starts_with(batch_work_dir_value),
            "METERING_OUTBOX_PATH ('{outbox_value}') must be rooted under BATCH_WORK_DIR ('{batch_work_dir_value}')"
        );
    }

    #[test]
    fn render_embed_env_contains_absolute_esm_binary() {
        // D6: services default ESM_BINARY to a relative `./esm` when unset,
        // which fails every secret lookup silently (the service keeps
        // running and only reports `unhealthy: esm` through a *different*
        // service's health payload). The cli knows the resolved, absolute
        // esm path — it must be set explicitly so the relative default is
        // never reached.
        let local = sample_local_profile();
        let rendered = render_embed_env(&local, "postgres-pass", "qdrant-key", "lab-secret");

        let esm_binary_line = rendered
            .lines()
            .find(|line| line.starts_with("ESM_BINARY="))
            .expect("embed env must set ESM_BINARY");
        let value = esm_binary_line.strip_prefix("ESM_BINARY=").unwrap();
        assert!(
            Path::new(value).is_absolute(),
            "ESM_BINARY must be an absolute path, got '{value}'"
        );
        assert_eq!(value, local.binaries.esm);
    }

    #[test]
    fn render_observe_env_contains_developer_base_url_from_configured_port() {
        // D10: observe defaults DEVELOPER_BASE_URL to :13000; the local
        // developer port is operator-selectable (--developer-port, default
        // 3000). Every /v1/search performs a metering write to developer —
        // when the URL is wrong, the write fails and the read 500s. Assert
        // against a non-default developer port so this test cannot pass by
        // coincidentally matching :13000 or the struct-literal default.
        let mut local = sample_local_profile();
        local.ports.developer = 4321;
        let rendered = render_observe_env(&local, "postgres-pass", "lab-secret", "shared-hmac");

        assert!(
            rendered.contains("DEVELOPER_BASE_URL=http://127.0.0.1:4321"),
            "observe env must set DEVELOPER_BASE_URL from local.ports.developer; got:\n{rendered}"
        );
        assert!(
            !rendered.contains(":13000"),
            "observe env must not fall back to the :13000 default"
        );
    }

    #[test]
    fn render_observe_env_contains_absolute_esm_binary() {
        let local = sample_local_profile();
        let rendered = render_observe_env(&local, "postgres-pass", "lab-secret", "shared-hmac");

        let esm_binary_line = rendered
            .lines()
            .find(|line| line.starts_with("ESM_BINARY="))
            .expect("observe env must set ESM_BINARY");
        let value = esm_binary_line.strip_prefix("ESM_BINARY=").unwrap();
        assert!(Path::new(value).is_absolute());
        assert_eq!(value, local.binaries.esm);
    }

    #[test]
    fn render_developer_env_contains_absolute_esm_binary() {
        let local = sample_local_profile();
        let rendered = render_developer_env(
            &local,
            "postgres-pass",
            "lab-secret",
            "pepper",
            &generate_hex_secret(32),
            "shared-hmac",
            None,
            "enscrive-developer",
        );

        let esm_binary_line = rendered
            .lines()
            .find(|line| line.starts_with("ESM_BINARY="))
            .expect("developer env must set ESM_BINARY");
        let value = esm_binary_line.strip_prefix("ESM_BINARY=").unwrap();
        assert!(Path::new(value).is_absolute());
        assert_eq!(value, local.binaries.esm);
    }

    #[test]
    fn observe_and_developer_env_share_byte_identical_metering_hmac() {
        // D5: OBSERVE_TO_DEVELOPER_METERING_HMAC is a shared secret — observe
        // signs with it, developer verifies with it. If the two vaults ever
        // diverge (even by whitespace), every metering write developer
        // receives from observe fails signature verification. Assert the
        // rendered lines are byte-identical, not just "both present".
        let local = sample_local_profile();
        let hmac = generate_hex_secret(32);

        let observe_rendered = render_observe_env(&local, "postgres-pass", "lab-secret", &hmac);
        let developer_rendered = render_developer_env(
            &local,
            "postgres-pass",
            "lab-secret",
            "pepper",
            &generate_hex_secret(32),
            &hmac,
            None,
            "enscrive-developer",
        );

        let observe_line = observe_rendered
            .lines()
            .find(|line| line.starts_with("OBSERVE_TO_DEVELOPER_METERING_HMAC="))
            .expect("observe env must set OBSERVE_TO_DEVELOPER_METERING_HMAC");
        let developer_line = developer_rendered
            .lines()
            .find(|line| line.starts_with("OBSERVE_TO_DEVELOPER_METERING_HMAC="))
            .expect("developer env must set OBSERVE_TO_DEVELOPER_METERING_HMAC");

        assert_eq!(
            observe_line, developer_line,
            "OBSERVE_TO_DEVELOPER_METERING_HMAC must be byte-identical across observe and developer envs"
        );
        assert_eq!(
            observe_line,
            format!("OBSERVE_TO_DEVELOPER_METERING_HMAC={hmac}")
        );
    }

    #[test]
    fn esm_vault_path_resolves_to_a_directory_distinct_from_the_vault_file() {
        // D4: ESM_VAULT_PATH is applied by consumers as `cmd.current_dir(..)`
        // — it must name a directory. esm_vault_file lives *inside*
        // esm_vault_dir, never equal to it, and the value wired into
        // ESM_VAULT_PATH (see the `enscrive start` call sites) must come
        // from esm_vault_dir, not esm_vault_file.
        let runtime_dir = Path::new("/tmp/runtime");
        let dir = esm_vault_dir(runtime_dir, "enscrive-observe");
        let file = esm_vault_file(runtime_dir, "enscrive-observe");

        assert_ne!(
            dir, file,
            "esm_vault_dir and esm_vault_file must never resolve to the same path"
        );
        assert_eq!(file, dir.join(".esm").join("secrets.esm"));
        assert_eq!(
            file.extension(),
            Some(std::ffi::OsStr::new("esm")),
            "vault file should carry the .esm extension"
        );
        assert_eq!(
            dir.extension(),
            None,
            "vault dir must not look like a file (no extension)"
        );
    }

    // Verifies the directory ensure_esm_vault hands to `esm init` (i.e. what
    // ESM_VAULT_PATH is ultimately set to) exists as a real directory after
    // synthesis — using a stub `esm` script so the test has no dependency on
    // the real esm binary. This is the literal "ESM_VAULT_PATH resolves to
    // an existing directory" contract from the D4 fix.
    #[tokio::test]
    async fn ensure_esm_vault_creates_workdir_as_a_real_directory() {
        let temp = TempDir::new().unwrap();
        let stub_esm = temp.path().join("esm");
        std::fs::write(
            &stub_esm,
            "#!/bin/sh\nmkdir -p .esm\ntouch .esm/secrets.esm\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&stub_esm).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&stub_esm, perms).unwrap();
        }

        let runtime_dir = temp.path().join("runtime");
        let master_key_path = runtime_dir.join(".esm-master-key");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::write(&master_key_path, "test-key\n").unwrap();

        let workdir = esm_vault_dir(&runtime_dir, "enscrive-observe");
        ensure_esm_vault(&stub_esm.display().to_string(), &workdir, &master_key_path)
            .await
            .unwrap();

        assert!(
            workdir.is_dir(),
            "ESM_VAULT_PATH target must exist as a directory after synthesis"
        );
        assert!(esm_vault_file(&runtime_dir, "enscrive-observe").is_file());
    }

    #[tokio::test]
    async fn ens5913_all_overrides_are_explicitly_operator_trusted() {
        let t = TempDir::new().unwrap();
        let home = CliHome {
            config_root: t.path().join("config"),
            data_root: t.path().join("data"),
        };
        let opts = SelfManagedInitOptions {
            profile_name: None,
            with_grafana: false,
            developer_port: None,
            developer_bin: Some("/operator/developer".into()),
            observe_bin: Some("/operator/observe".into()),
            embed_bin: Some("/operator/embed".into()),
            docs_bin: Some("/operator/docs".into()),
            esm_bin: Some("/operator/esm".into()),
            openai_api_key: None,
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: None,
            set_default: false,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        };
        let policy = crate::artifact_trust::Policy {
            manifest: None,
            expected: None,
            origin: None,
        };
        let binaries = resolve_self_managed_binaries(&home, &opts, &policy)
            .await
            .unwrap();
        assert_eq!(binaries.developer, "/operator/developer");
        assert_eq!(binaries.provenance.len(), 5);
        assert!(
            binaries
                .provenance
                .values()
                .all(|p| p.authority == "operator-trusted" && p.aggregate_sha256.is_none())
        );
        let policy = crate::artifact_trust::Policy {
            manifest: None,
            expected: Some("a".repeat(64)),
            origin: None,
        };
        assert!(
            resolve_self_managed_binaries(&home, &opts, &policy)
                .await
                .is_err()
        );
        assert!(!home.data_root.exists());
    }

    #[cfg(target_os = "linux")]
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn ens5913_mixed_later_component_failure_preserves_profile() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::test_support::lock_env();
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (k, v) in &self.0 {
                    unsafe {
                        match v {
                            Some(v) => env::set_var(k, v),
                            None => env::remove_var(k),
                        }
                    }
                }
            }
        }
        let names = [
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "ENSCRIVE_MANIFEST_URL",
            "ENSCRIVE_EXPECTED_MANIFEST_SHA256",
            "ENSCRIVE_PINSET_ORIGIN",
            "ENSCRIVE_COSIGN_BIN",
            "PATH",
            "HOME",
        ];
        let _restore = Restore(names.iter().map(|k| (*k, env::var_os(k))).collect());
        let t = TempDir::new().unwrap();
        set_xdg(&t);
        for k in [&names[2], &names[3], &names[4]] {
            unsafe {
                env::remove_var(k);
            }
        }
        let old_observe = t.path().join("old-observe");
        let old_embed = t.path().join("old-embed");
        fs::write(&old_observe, b"old observe").unwrap();
        fs::write(&old_embed, b"old embed").unwrap();
        let mut opts = SelfManagedInitOptions {
            profile_name: Some("local".into()),
            with_grafana: false,
            developer_port: None,
            developer_bin: Some("/operator/developer".into()),
            observe_bin: Some(old_observe.display().to_string()),
            embed_bin: Some(old_embed.display().to_string()),
            docs_bin: Some("/operator/docs".into()),
            esm_bin: None,
            openai_api_key: Some("synthetic-provider".into()),
            anthropic_api_key: None,
            voyage_api_key: None,
            nebius_api_key: None,
            set_default: true,
            manifest_url: None,
            expected_manifest_sha256: None,
            pinset_origin: None,
            force_refetch: false,
        };
        init_prepared_fixture(opts.clone()).await.unwrap();
        let home = cli_home().unwrap();
        let profile = home.config_root.join("profiles.toml");
        let original = fs::read(&profile).unwrap();
        let parsed: ProfilesFile = toml::from_str(std::str::from_utf8(&original).unwrap()).unwrap();
        let prior = &parsed.profiles["local"].local.as_ref().unwrap().binaries;
        opts.esm_bin = Some(prior.esm.clone());
        opts.observe_bin = None;
        opts.embed_bin = None;
        let verifier = t.path().join("synthetic-verifier");
        fs::write(&verifier, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&verifier, fs::Permissions::from_mode(0o700)).unwrap();
        unsafe {
            env::set_var("ENSCRIVE_COSIGN_BIN", &verifier);
            env::set_var("PATH", "/usr/bin:/bin");
            env::set_var("HOME", t.path());
        }
        let observed = t.path().join("new-observe");
        fs::write(&observed, b"new observe").unwrap();
        let target = crate::release_channel::current_target();
        let mut binaries = serde_json::Map::new();
        for (name, path, bytes) in [
            (BINARY_OBSERVE, observed, &b"new observe"[..]),
            (
                BINARY_EMBED,
                t.path().join("missing-embed"),
                &b"new embed"[..],
            ),
        ] {
            let mut platforms = serde_json::Map::new();
            platforms.insert(target.into(),json!({"url":format!("file://{}",path.display()),"sha256":format!("{:x}",Sha256::digest(bytes)),"size_bytes":bytes.len()}));
            binaries.insert(
                name.into(),
                json!({"source_version":"synthetic","kind":"binary","platforms":platforms}),
            );
        }
        let raw = serde_json::to_vec(
            &json!({"schema_version":3,"version":"synthetic","binaries":binaries}),
        )
        .unwrap();
        let sha = format!("{:x}", Sha256::digest(&raw));
        let pin = t.path().join("pinsets/sha256").join(&sha);
        fs::create_dir_all(&pin).unwrap();
        fs::write(pin.join("manifest.json"), raw).unwrap();
        fs::write(pin.join("manifest.bundle"), b"synthetic").unwrap();
        let policy = crate::artifact_trust::Policy::new(
            None,
            Some(sha),
            Some(format!("file://{}", t.path().display())),
        )
        .unwrap();
        assert_eq!(
            resolve_self_managed_binaries(&home, &opts, &policy)
                .await
                .unwrap_err(),
            "artifact trust: artifact file unavailable"
        );
        assert_eq!(fs::read(&profile).unwrap(), original);
        assert_eq!(fs::read(&old_observe).unwrap(), b"old observe");
        assert_eq!(fs::read(&old_embed).unwrap(), b"old embed");
        let generations = home.data_root.join("release-artifacts/generations");
        let accepted = fs::read_dir(generations)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.join("completion.json").is_file())
            .collect::<Vec<_>>();
        assert_eq!(accepted.len(), 1);
        assert_eq!(
            fs::read(accepted[0].join("tree/enscrive-observe")).unwrap(),
            b"new observe"
        );
        assert_eq!(prior.observe, old_observe.display().to_string());
        assert_eq!(prior.embed, old_embed.display().to_string());
    }

    #[test]
    fn ens5913_signed_generation_wins_over_stale_global_site() {
        let t = TempDir::new().unwrap();
        let home = CliHome {
            config_root: t.path().join("config"),
            data_root: t.path().join("data"),
        };
        let old = installed_developer_site_root(&home);
        fs::create_dir_all(old.join("pkg")).unwrap();
        fs::write(old.join("pkg/stale.js"), "stale").unwrap();
        let generation = t.path().join("accepted/tree");
        fs::create_dir_all(generation.join("site/pkg")).unwrap();
        fs::write(generation.join("site/pkg/current.js"), "current").unwrap();
        let mut proof = crate::artifact_trust::Provenance::local();
        proof.authority = "signed-aggregate".into();
        proof.archive = true;
        proof.generation = Some(generation.display().to_string());
        let binaries = LocalBinaries {
            developer: generation.join("enscrive-developer").display().to_string(),
            observe: String::new(),
            embed: String::new(),
            docs: String::new(),
            esm: String::new(),
            provenance: std::collections::BTreeMap::from([(BINARY_DEVELOPER.into(), proof)]),
        };
        let chosen = discover_developer_site_root(&home, &binaries).unwrap();
        assert_eq!(chosen, generation.join("site"));
        assert_eq!(
            infer_leptos_output_name(&chosen).as_deref(),
            Some("current")
        );
        fs::remove_dir_all(generation.join("site")).unwrap();
        assert!(discover_developer_site_root(&home, &binaries).is_none());
        assert!(resolve_developer_site_root(&home, &binaries).is_err());
        let mut operator = binaries.clone();
        operator.provenance.clear();
        assert_eq!(discover_developer_site_root(&home, &operator), Some(old));
    }

    #[test]
    fn ensure_valid_developer_env_rewrites_stale_leptos_bundle_name() {
        let temp = TempDir::new().unwrap();
        let env_path = temp.path().join("developer.env");
        let site_root = temp.path().join("site");
        std::fs::create_dir_all(site_root.join("pkg")).unwrap();
        std::fs::write(
            &env_path,
            "HMAC_PEPPER=test-pepper\nAES_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\nLOCAL_BOOTSTRAP_SECRET=test-secret\nLEPTOS_OUTPUT_NAME=stale-developer\nLEPTOS_SITE_ROOT=/stale/site\nLEPTOS_SITE_PKG_DIR=assets\n",
        )
        .unwrap();

        ensure_valid_developer_env(
            &env_path,
            Some(site_root.as_path()),
            Some("enscrive-developer"),
        )
        .unwrap();

        let updated = std::fs::read_to_string(&env_path).unwrap();
        assert!(updated.contains("LEPTOS_OUTPUT_NAME=enscrive-developer"));
        assert!(updated.contains(&format!("LEPTOS_SITE_ROOT={}", site_root.display())));
        assert!(updated.contains("LEPTOS_SITE_PKG_DIR=pkg"));
    }

    #[test]
    fn recent_service_log_excerpt_returns_tail_lines() {
        let temp = TempDir::new().unwrap();
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(
            log_dir.join("enscrive-embed.log"),
            "line-1\nline-2\nline-3\nline-4\n",
        )
        .unwrap();

        let excerpt = recent_service_log_excerpt(&log_dir, "enscrive-embed", 2).unwrap();
        assert_eq!(excerpt, "line-3\nline-4");
    }

    #[test]
    fn format_service_start_error_includes_recent_log_excerpt() {
        let temp = TempDir::new().unwrap();
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(
            log_dir.join("enscrive-observe.log"),
            "observe booting\nobserve waiting\nobserve failed\n",
        )
        .unwrap();

        let error = format_service_start_error(
            "timed out waiting for HTTP readiness".to_string(),
            "enscrive-observe",
            &log_dir,
        );

        assert!(error.contains("timed out waiting for HTTP readiness"));
        assert!(error.contains("Last enscrive-observe log lines:"));
        assert!(error.contains("observe failed"));
    }

    #[test]
    fn local_embedding_provider_requires_real_embedding_backend() {
        let local = LocalProfile {
            deployment_mode: "local".to_string(),
            runtime_dir: "/tmp/runtime".to_string(),
            config_dir: "/tmp/config".to_string(),
            compose_file: "/tmp/docker-compose.yml".to_string(),
            infra_env_file: "/tmp/infra.env".to_string(),
            developer_env_file: "/tmp/developer.env".to_string(),
            observe_env_file: "/tmp/observe.env".to_string(),
            embed_env_file: "/tmp/embed.env".to_string(),
            docs_env_file: "/tmp/docs.env".to_string(),
            log_dir: "/tmp/logs".to_string(),
            docker_project: "enscrive-local-local".to_string(),
            binaries: LocalBinaries {
                provenance: Default::default(),
                developer: "/tmp/enscrive-developer".to_string(),
                observe: "/tmp/enscrive-observe".to_string(),
                embed: "/tmp/enscrive-embed".to_string(),
                esm: "/tmp/esm".to_string(),
                docs: "/tmp/enscrive-docs".to_string(),
            },
            ports: LocalPorts {
                developer: 3000,
                observe_rest: 8084,
                observe_grpc: 9090,
                embed_rest: 8081,
                embed_grpc: 50052,
                embed_metrics: 9000,
                postgres: 55432,
                qdrant_http: 6333,
                qdrant_grpc: 6334,
                keycloak: 8180,
                loki: 3100,
                grafana: None,
                docs: 8088,
            },
            features: LocalFeatures {
                with_grafana: false,
            },
            keycloak: LocalKeycloak {
                realm: "enscrive-local".to_string(),
                client_id: "client".to_string(),
                client_secret: "secret".to_string(),
                admin_username: "admin".to_string(),
                admin_password: "password".to_string(),
                developer_username: "developer".to_string(),
                developer_password: "password".to_string(),
            },
            bootstrap: LocalBootstrap::default(),
            providers: LocalProviders {
                credentials: LocalProviderCredentials {
                    anthropic_api_key: Some("anthropic-only".to_string()),
                    ..LocalProviderCredentials::default()
                },
                embedding: LocalEmbeddingProviders::default(),
                llm_inference: LocalLlmInferenceProviders {
                    anthropic: true,
                    ..LocalLlmInferenceProviders::default()
                },
            },
        };

        let error = ensure_local_embedding_provider(&local).unwrap_err();
        assert!(error.contains("requires at least one embedding provider"));

        let mut with_nebius = local.clone();
        with_nebius.providers.credentials.nebius_api_key = Some("neb-test".to_string());
        with_nebius.providers.embedding.nebius = true;
        ensure_local_embedding_provider(&with_nebius).unwrap();
    }

    #[test]
    fn local_providers_deserialize_legacy_flat_shape() {
        let providers: LocalProviders = serde_json::from_str(
            r#"{
                "openai_api_key":"sk-legacy",
                "anthropic_api_key":"anth-legacy",
                "voyage_api_key":"voy-legacy",
                "nebius_api_key":"neb-legacy",
                "bge_endpoint":"http://127.0.0.1:8088",
                "bge_api_key":"bge-secret",
                "bge_model_name":"bge-large-en-v1.5"
            }"#,
        )
        .unwrap();

        assert_eq!(
            providers.credentials.openai_api_key.as_deref(),
            Some("sk-legacy")
        );
        assert!(providers.embedding.openai);
        assert!(providers.embedding.voyage);
        assert!(providers.embedding.nebius);
        assert!(providers.llm_inference.openai);
        assert!(providers.llm_inference.anthropic);
    }

    /// ENS-448: configs written before self-hosted BGE removal may still
    /// contain BGE fields in both the nested and legacy-flat shapes. They
    /// must deserialize cleanly with the stale BGE entries ignored — never
    /// a fatal parse error.
    #[test]
    fn local_providers_ignore_removed_bge_fields() {
        let providers: LocalProviders = serde_json::from_str(
            r#"{
                "credentials": {
                    "nebius_api_key": "neb-test",
                    "bge_endpoint": "http://127.0.0.1:8088",
                    "bge_api_key": "bge-secret",
                    "bge_model_name": "bge-large-en-v1.5"
                },
                "embedding": {
                    "nebius": true,
                    "bge": true
                }
            }"#,
        )
        .unwrap();

        assert!(providers.embedding.nebius);
        assert_eq!(
            providers.credentials.nebius_api_key.as_deref(),
            Some("neb-test")
        );
    }

    #[test]
    fn detects_transient_local_postgres_errors() {
        assert!(is_transient_local_postgres_error(
            "check postgres database 'enscrive_developer' failed: psql: error: connection to server on socket \"/var/run/postgresql/.s.PGSQL.5432\" failed: FATAL:  the database system is shutting down"
        ));
        assert!(is_transient_local_postgres_error(
            "create postgres database 'enscrive_observe' failed: could not connect to server: Connection refused"
        ));
        assert!(!is_transient_local_postgres_error(
            "check postgres database 'enscrive_keycloak' failed: password authentication failed for user \"enscrive\""
        ));
    }

    #[test]
    fn local_quickstart_selects_provider_model_and_has_three_clean_steps() {
        let openai_data = json!({
            "profile": "local",
            "mode": "self_managed",
            "endpoint": "http://127.0.0.1:3000",
            "docs_endpoint": "http://127.0.0.1:4100/docs",
            "provider_configured": { "embedding": { "openai": true, "voyage": false, "nebius": false } },
            "login": {
                "portal": "http://127.0.0.1:3000",
                "username": "developer",
                "password": "developer"
            }
        });
        let init_summary = format_local_init_summary(&openai_data).expect("init summary");
        let start_summary = format_local_start_summary(&openai_data).expect("start summary");

        for summary in [&init_summary, &start_summary] {
            assert!(summary.contains("enscrive corpus ensure --name notes --embedding-model text-embedding-3-small"));
            assert!(summary.contains("enscrive ingest documents --corpus-id notes --document-id hello"));
            assert!(summary.contains("--mode replace"));
            assert!(summary.contains("enscrive search --corpus notes --query"));
            assert!(summary.contains(
                "enscrive init --mode managed --endpoint https://api.enscrive.io --api-key <YOUR_API_KEY> --set-default"
            ));
            for jargon in ["ENS-", "Wave ", "Unit ", "Pillar ", "seed the local tenant"] {
                assert!(
                    !summary.contains(jargon),
                    "developer-facing summary must not contain internal jargon '{jargon}':\n{summary}"
                );
            }
        }
        assert!(init_summary.contains("enscrive start"));
        assert!(start_summary.contains("Login at http://127.0.0.1:3000/auth/login"));

        let voyage_data = json!({
            "mode": "self_managed",
            "provider_configured": { "embedding": { "openai": false, "voyage": true, "nebius": false } }
        });
        assert!(
            format_local_init_summary(&voyage_data)
                .unwrap()
                .contains("--embedding-model voyage-3")
        );

        let nebius_data = json!({
            "mode": "self_managed",
            "provider_configured": { "embedding": { "openai": false, "voyage": false, "nebius": true } }
        });
        assert!(
            format_local_init_summary(&nebius_data)
                .unwrap()
                .contains("--embedding-model BAAI/bge-en-icl")
        );

        // Managed profiles do not get the self-managed init summary.
        let managed = json!({ "mode": "managed", "profile": "prod" });
        assert!(format_local_init_summary(&managed).is_none());
    }

    #[test]
    fn status_header_summarizes_running_stopped_and_degraded_local_stack() {
        let stopped = json!({
            "profile": "local",
            "mode": "self_managed",
            "endpoint": "http://127.0.0.1:3000",
            "api_key_configured": false,
            "local": {
                "services": {
                    "enscrive-embed": { "running": false },
                    "enscrive-observe": { "running": false },
                    "enscrive-developer": { "running": false },
                    "enscrive-docs": { "running": false }
                }
            }
        });
        let h_stopped = format_status_header(&stopped, "free", "absent", None);
        assert!(h_stopped.contains("Profile: local  Endpoint: http://127.0.0.1:3000"));
        assert!(h_stopped.contains("Stack: stopped (0/4 services) — run `enscrive start` to launch"));

        let running = json!({
            "profile": "local",
            "mode": "self_managed",
            "endpoint": "http://127.0.0.1:3000",
            "api_key_configured": true,
            "local": {
                "services": {
                    "enscrive-embed": { "running": true },
                    "enscrive-observe": { "running": true },
                    "enscrive-developer": { "running": true },
                    "enscrive-docs": { "running": true }
                }
            }
        });
        let h_running = format_status_header(&running, "free", "absent", None);
        assert!(h_running.contains("Stack: running (4/4 services, API key ready)"));

        let degraded = json!({
            "profile": "local",
            "mode": "self_managed",
            "endpoint": "http://127.0.0.1:3000",
            "api_key_configured": true,
            "local": {
                "services": {
                    "enscrive-embed": { "running": true },
                    "enscrive-observe": { "running": false },
                    "enscrive-developer": { "running": true },
                    "enscrive-docs": { "running": false }
                }
            }
        });
        let h_degraded = format_status_header(&degraded, "free", "absent", None);
        assert!(h_degraded.contains("Stack: degraded (2/4 services running)"));
    }
}

#[cfg(test)]
#[path = "local_auth_integration_tests.rs"]
mod auth_tests;
