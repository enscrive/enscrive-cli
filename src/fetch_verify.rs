//! Release manifest schema and fail-closed fetch + integrity verification.
//!
//! Remote release manifests and binaries are verified fail-closed using:
//! 1. Strict URL validation (`https://` only in production; `file://` and bare
//!    filesystem paths are unconditionally refused outside `#[cfg(test)]`).
//! 2. SHA-256 digest verification against the manifest.
//! 3. Cosign keyless bundle verification (`cosign verify-blob`) pinned to the
//!    same Fulcio/OIDC GitHub Actions release identity contract enforced by
//!    `installer/install.sh`.
//!
//! An explicit opt-in `--local` mode (`FetchPolicy::local_dev()`) permits
//! unsigned local-dev manifests and binaries ONLY from strict localhost URLs
//! (`localhost`, `127.0.0.1`, or `[::1]`) with HTTP redirects disabled and
//! SHA-256 verification still strictly enforced.
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::release_channel;

/// Highest manifest schema version this CLI understands.
///
/// schema_version=1 — original (DESIGN.md §2.3).
/// schema_version=2 — adds per-binary `kind` field ("binary" | "archive").
///   "archive" entries are tar.gz packages containing a server binary plus
///   a `site/` directory of static assets (Leptos SSR + hydrate apps).
/// schema_version=3 — `source_version` is now populated for every binary,
///   enabling mixed distribution patterns in a single manifest: Pattern A
///   binaries (enscrive-cli, enscrive-developer, enscrive-observe,
///   enscrive-embed, esm) ride the unified platform tag; Pattern B binaries
///   (enscrive-docs) pin their own independent semver tag.
pub const SUPPORTED_SCHEMA_VERSION: u32 = 3;

/// Fulcio certificate SAN identity regexp for enscrive-cli release workflows.
///
/// Matches `installer/install.sh`'s `COSIGN_IDENTITY_REGEXP`: anchored at `^`,
/// dots escaped, pinned to `release.yml` and `@refs/tags/`.
#[allow(dead_code)]
pub const COSIGN_IDENTITY_REGEXP: &str =
    r"^https://github\.com/enscrive/enscrive-cli/\.github/workflows/release\.yml@refs/tags/";

/// Fulcio OIDC issuer for GitHub Actions keyless signing.
///
/// Matches `installer/install.sh`'s `COSIGN_OIDC_ISSUER`.
#[allow(dead_code)]
pub const COSIGN_OIDC_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// A parsed release manifest.
///
/// See DESIGN.md §2.3 for the authoritative schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub version: String,
    #[serde(default)]
    pub released_at: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    pub binaries: HashMap<String, BinaryEntry>,
    #[serde(default)]
    pub compatibility: Option<Compat>,
    /// Optional Fulcio/Rekor cosign signature metadata carried alongside the
    /// detached `.bundle` artifact.
    #[serde(default)]
    pub signature: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactKind {
    /// Plain executable. Place at the destination path; chmod 0755.
    #[default]
    Binary,
    /// tar.gz containing a server binary at the archive root plus a
    /// `site/` directory. Extract; place binary at the destination
    /// path; place site/ at a sibling location managed by the caller.
    Archive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryEntry {
    pub source_version: String,
    /// schema_version >= 2 carries this; absent on schema_version=1
    /// manifests where it defaults to `Binary` (back-compat).
    #[serde(default)]
    pub kind: ArtifactKind,
    pub platforms: HashMap<String, PlatformEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformEntry {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Compat {
    pub min_cli_version: String,
}

/// Verification and transport policy for [`fetch_manifest_with_policy`] and
/// [`fetch_and_verify_with_policy`].
///
/// Production callers should use [`FetchPolicy::default()`] (fail-closed
/// HTTPS + cosign Fulcio/OIDC verification) or [`FetchPolicy::local_dev()`]
/// when the user explicitly opts into `--local` for a localhost manifest
/// server (strict localhost only, redirects refused, SHA-256 still enforced).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct FetchPolicy {
    /// Explicit `--local` opt-in: skips cosign bundle verification ONLY when
    /// the manifest and binary URLs resolve strictly to `localhost`,
    /// `127.0.0.1`, or `[::1]` over `http://` or `https://` with redirects
    /// disabled. SHA-256 verification is still mandatory.
    pub local: bool,
    /// Cosign `--certificate-identity-regexp` pattern.
    pub cosign_identity_regexp: String,
    /// Cosign `--certificate-oidc-issuer` URL.
    pub cosign_oidc_issuer: String,
    /// Explicit override for the `cosign` executable path (otherwise resolved
    /// from `ENSCRIVE_COSIGN_BIN` or `PATH`).
    pub cosign_bin: Option<PathBuf>,
    /// Test-only escape hatch enabling `file://` URLs for offline unit-test
    /// fixtures. Absent from production builds.
    #[cfg(test)]
    pub(crate) allow_file_urls_for_test: bool,
    /// Test-only escape hatch allowing plain `http://` to strict localhost
    /// while keeping `local == false` so in-process mock HTTP servers can
    /// exercise the full fail-closed cosign verification path without TLS.
    #[cfg(test)]
    pub(crate) allow_http_loopback_for_test: bool,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            local: false,
            cosign_identity_regexp: COSIGN_IDENTITY_REGEXP.to_string(),
            cosign_oidc_issuer: COSIGN_OIDC_ISSUER.to_string(),
            cosign_bin: None,
            #[cfg(test)]
            allow_file_urls_for_test: false,
            #[cfg(test)]
            allow_http_loopback_for_test: false,
        }
    }
}

#[allow(dead_code)]
impl FetchPolicy {
    /// Explicit opt-in `--local` mode for unmerged local-dev manifests served
    /// strictly from `localhost`, `127.0.0.1`, or `[::1]`.
    pub fn local_dev() -> Self {
        Self {
            local: true,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn test_file_fixture() -> Self {
        Self {
            allow_file_urls_for_test: true,
            ..Self::default()
        }
    }

    fn requires_cosign(&self, url: &str) -> bool {
        if self.local {
            return false;
        }
        #[cfg(test)]
        if self.allow_file_urls_for_test && url.starts_with("file://") {
            return false;
        }
        let _ = url;
        true
    }
}

#[allow(dead_code)]
#[derive(Debug)]
pub enum FetchError {
    ManifestRead(String),
    ManifestParse(String),
    SchemaVersionUnsupported {
        found: u32,
        max_supported: u32,
    },
    BinaryNotInManifest(String),
    PlatformMissing(String),
    Download(String),
    ChecksumMismatch {
        artifact: String,
        expected: String,
        got: String,
    },
    FileUrlRefused(String),
    LocalModeHostRefused(String),
    CosignUnavailable(String),
    BundleDownload(String),
    SignatureVerificationFailed(String),
    Io(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::ManifestRead(m) => write!(f, "read manifest: {m}"),
            FetchError::ManifestParse(m) => write!(f, "parse manifest: {m}"),
            FetchError::SchemaVersionUnsupported {
                found,
                max_supported,
            } => write!(
                f,
                "unsupported manifest schema_version {found}; this CLI understands up to {max_supported}. Upgrade the CLI."
            ),
            FetchError::BinaryNotInManifest(n) => {
                write!(f, "manifest has no entry for binary '{n}'")
            }
            FetchError::PlatformMissing(m) => write!(f, "{m}"),
            FetchError::Download(m) => write!(f, "download: {m}"),
            FetchError::ChecksumMismatch {
                artifact,
                expected,
                got,
            } => write!(
                f,
                "sha256 mismatch for '{artifact}': expected {expected}, got {got}"
            ),
            FetchError::FileUrlRefused(m) => write!(f, "file URL refused: {m}"),
            FetchError::LocalModeHostRefused(m) => write!(f, "--local host refused: {m}"),
            FetchError::CosignUnavailable(m) => write!(f, "cosign unavailable: {m}"),
            FetchError::BundleDownload(m) => write!(f, "cosign bundle download failed: {m}"),
            FetchError::SignatureVerificationFailed(m) => {
                write!(f, "cosign signature verification failed: {m}")
            }
            FetchError::Io(m) => write!(f, "io: {m}"),
        }
    }
}

impl std::error::Error for FetchError {}

impl From<FetchError> for String {
    fn from(e: FetchError) -> Self {
        e.to_string()
    }
}

/// Strict localhost URL validation matching `installer/install.sh::is_localhost_url`.
///
/// Accepts ONLY `http://` or `https://` URLs whose authority has:
/// - no empty string, no ASCII control characters, no spaces, no backslashes
/// - no userinfo (`@`) and no percent-encoding (`%`) in the authority
/// - host strictly `localhost` (ASCII case-insensitive), `127.0.0.1`, or `[::1]`
/// - optional numeric port in `1..=65535` (no empty port, no leading zero)
#[allow(dead_code)]
pub fn is_localhost_url(url: &str) -> bool {
    if url.is_empty()
        || url
            .bytes()
            .any(|b| b <= 0x1f || b == 0x7f || b == b' ' || b == b'\\')
    {
        return false;
    }

    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains(['@', '%']) {
        return false;
    }

    let (host, port_opt) = if let Some(after_open) = authority.strip_prefix('[') {
        if let Some((inside, tail)) = after_open.split_once(']') {
            let bracketed = format!("[{inside}]");
            if tail.is_empty() {
                (bracketed, None)
            } else if let Some(port) = tail.strip_prefix(':') {
                (bracketed, Some(port))
            } else {
                return false;
            }
        } else {
            return false;
        }
    } else if let Some((h, p)) = authority.split_once(':') {
        (h.to_string(), Some(p))
    } else {
        (authority.to_string(), None)
    };

    let host_ok = host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]";
    if !host_ok {
        return false;
    }

    if let Some(port) = port_opt {
        if port.is_empty()
            || port.starts_with('0')
            || port.len() > 5
            || !port.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        let Ok(parsed) = port.parse::<u32>() else {
            return false;
        };
        if !(1..=65535).contains(&parsed) {
            return false;
        }
    }

    true
}

/// Fetch and verify the JSON manifest at `manifest_url` using the default
/// fail-closed production policy (HTTPS + cosign bundle verification; `file://`
/// refused).
#[allow(dead_code)]
pub async fn fetch_manifest(manifest_url: &str) -> Result<Manifest, FetchError> {
    fetch_manifest_with_policy(manifest_url, &FetchPolicy::default()).await
}

/// Fetch and deserialize the JSON manifest at `manifest_url` under `policy`.
///
/// - Production builds unconditionally refuse `file://` and bare filesystem paths.
/// - Remote fetches (`policy.local == false`) require `https://`, fetch
///   `<manifest_url>.bundle`, and fail closed on missing/invalid cosign
///   signatures matching `installer/install.sh`'s Fulcio/OIDC identity contract.
/// - Explicit `--local` mode (`policy.local == true`) skips cosign ONLY for
///   strict localhost URLs (`localhost`, `127.0.0.1`, `[::1]`) with redirects
///   disabled.
#[allow(dead_code)]
pub async fn fetch_manifest_with_policy(
    manifest_url: &str,
    policy: &FetchPolicy,
) -> Result<Manifest, FetchError> {
    validate_fetch_url(manifest_url, policy)?;
    let body = read_url_bytes(manifest_url, policy).await?;

    if policy.requires_cosign(manifest_url) {
        let bundle_url = format!("{manifest_url}.bundle");
        verify_remote_cosign(&body, &bundle_url, policy).await?;
    }

    let manifest: Manifest = serde_json::from_slice(&body).map_err(|e| {
        FetchError::ManifestParse(format!(
            "{e}; url='{manifest_url}' body_snippet='{}'",
            snippet(&body)
        ))
    })?;

    if manifest.schema_version > SUPPORTED_SCHEMA_VERSION {
        return Err(FetchError::SchemaVersionUnsupported {
            found: manifest.schema_version,
            max_supported: SUPPORTED_SCHEMA_VERSION,
        });
    }

    Ok(manifest)
}

/// Download `binary.platforms[target]` to `dest` under the default fail-closed
/// production policy (HTTPS + SHA-256 + cosign bundle verification).
#[allow(dead_code)]
pub async fn fetch_and_verify(
    binary: &BinaryEntry,
    target: &str,
    dest: &Path,
) -> Result<(), FetchError> {
    fetch_and_verify_with_policy(binary, target, dest, &FetchPolicy::default()).await
}

/// Download `binary.platforms[target]` to `dest` under `policy`, verifying
/// SHA-256 (always mandatory) and cosign signature bundle (mandatory unless
/// `policy.local == true` with a strict localhost URL).
///
/// If `dest` already exists and its SHA-256 matches the manifest (and cosign
/// verification passes when required), no binary download happens and the
/// existing file is left in place (idempotent).
///
/// On SHA-256 or cosign failure no destination or `.partial` file is left
/// behind.
#[allow(dead_code)]
pub async fn fetch_and_verify_with_policy(
    binary: &BinaryEntry,
    target: &str,
    dest: &Path,
    policy: &FetchPolicy,
) -> Result<(), FetchError> {
    let platform = binary.platforms.get(target).ok_or_else(|| {
        let available: Vec<String> = binary.platforms.keys().cloned().collect();
        FetchError::PlatformMissing(release_channel::format_platform_missing(
            "<manifest>",
            target,
            &available,
        ))
    })?;

    validate_fetch_url(&platform.url, policy)?;

    if dest.exists()
        && sha256_file(dest)
            .map(|h| h.eq_ignore_ascii_case(&platform.sha256))
            .unwrap_or(false)
    {
        if policy.requires_cosign(&platform.url) {
            let existing_bytes = fs::read(dest)
                .map_err(|e| FetchError::Io(format!("read '{}': {e}", dest.display())))?;
            let bundle_url = format!("{}.bundle", platform.url);
            verify_remote_cosign(&existing_bytes, &bundle_url, policy).await?;
        }
        set_executable(dest)?;
        return Ok(());
    }

    let bytes = read_url_bytes(&platform.url, policy)
        .await
        .map_err(|e| match e {
            FetchError::ManifestRead(m) => FetchError::Download(m),
            other => other,
        })?;

    let got = format!("{:x}", Sha256::digest(&bytes));
    if !got.eq_ignore_ascii_case(&platform.sha256) {
        return Err(FetchError::ChecksumMismatch {
            artifact: platform.url.clone(),
            expected: platform.sha256.clone(),
            got,
        });
    }

    if policy.requires_cosign(&platform.url) {
        let bundle_url = format!("{}.bundle", platform.url);
        verify_remote_cosign(&bytes, &bundle_url, policy).await?;
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            FetchError::Io(format!("create dest parent '{}': {e}", parent.display()))
        })?;
    }

    // Write to a sibling temp file, then atomic rename. Drop partials on
    // failure so we never leave half-written binaries behind.
    let tmp = temp_sibling(dest);
    {
        let mut file = fs::File::create(&tmp)
            .map_err(|e| FetchError::Io(format!("create temp '{}': {e}", tmp.display())))?;
        file.write_all(&bytes)
            .map_err(|e| FetchError::Io(format!("write temp '{}': {e}", tmp.display())))?;
        file.sync_all()
            .map_err(|e| FetchError::Io(format!("sync temp '{}': {e}", tmp.display())))?;
    }

    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(FetchError::Io(format!(
            "rename '{}' -> '{}': {e}",
            tmp.display(),
            dest.display()
        )));
    }

    set_executable(dest)?;
    Ok(())
}

/// Formatted error for "binary entry exists but has no row for our target".
///
/// Lists the platforms the manifest DOES ship for that binary so operators can
/// eyeball whether they're on a supported host.
#[allow(dead_code)]
pub fn platform_missing_error(binary_name: &str, target: &str, entry: &BinaryEntry) -> String {
    let available: Vec<String> = entry.platforms.keys().cloned().collect();
    format!(
        "binary '{binary_name}' in release manifest has no platform entry for '{target}'.\n{}",
        release_channel::format_platform_missing("<manifest>", target, &available)
    )
}

// --- helpers --------------------------------------------------------------

fn validate_fetch_url(url: &str, policy: &FetchPolicy) -> Result<(), FetchError> {
    if url.starts_with("file://") || url.starts_with('/') || url.starts_with("./") {
        #[cfg(test)]
        if policy.allow_file_urls_for_test && url.starts_with("file://") && !policy.local {
            return Ok(());
        }
        return Err(FetchError::FileUrlRefused(format!(
            "'{url}' — file:// and local filesystem paths are refused in production; use https:// (or --local with http://127.0.0.1 / http://localhost)"
        )));
    }

    if policy.local {
        if !is_localhost_url(url) {
            return Err(FetchError::LocalModeHostRefused(format!(
                "'{url}' — --local is ONLY permitted for strict localhost URLs (localhost, 127.0.0.1, or [::1] over http:// or https://)"
            )));
        }
        return Ok(());
    }

    if url.starts_with("https://") {
        return Ok(());
    }

    #[cfg(test)]
    if policy.allow_http_loopback_for_test && is_localhost_url(url) {
        return Ok(());
    }

    if url.starts_with("http://") {
        return Err(FetchError::ManifestRead(format!(
            "insecure http:// URL '{url}' refused; use https:// (or pass --local for a localhost manifest server)"
        )));
    }

    Err(FetchError::ManifestRead(format!(
        "unsupported URL scheme for '{url}' (expected https://)"
    )))
}

async fn read_url_bytes(url: &str, policy: &FetchPolicy) -> Result<Vec<u8>, FetchError> {
    validate_fetch_url(url, policy)?;

    #[cfg(test)]
    if policy.allow_file_urls_for_test
        && !policy.local
        && let Some(path) = url.strip_prefix("file://")
    {
        return fs::read(path)
            .map_err(|e| FetchError::ManifestRead(format!("read file '{path}': {e}")));
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| FetchError::ManifestRead(format!("build http client: {e}")))?;

    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| FetchError::ManifestRead(format!("GET {url}: {e}")))?;

    if resp.status().is_redirection() {
        return Err(FetchError::ManifestRead(format!(
            "GET {url} returned HTTP {} redirect (redirects are refused for release verification)",
            resp.status()
        )));
    }

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "<no body>".to_string());
        return Err(FetchError::ManifestRead(format!(
            "GET {url} returned HTTP {status}: {}",
            truncate(&body, 240)
        )));
    }

    let bytes = resp
        .bytes()
        .await
        .map_err(|e| FetchError::ManifestRead(format!("read body from {url}: {e}")))?;
    Ok(bytes.to_vec())
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, FetchError> {
        let base = env::temp_dir();
        for _ in 0..16 {
            let candidate = base.join(format!("{prefix}-{:032x}", rand::random::<u128>()));
            match fs::create_dir(&candidate) {
                Ok(()) => {
                    #[cfg(unix)]
                    let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700));
                    return Ok(Self(candidate));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(FetchError::Io(format!(
                        "create temp verification dir '{}': {e}",
                        candidate.display()
                    )));
                }
            }
        }
        Err(FetchError::Io(
            "could not allocate unique temp verification directory".to_string(),
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn resolve_cosign_binary(policy: &FetchPolicy) -> Result<PathBuf, FetchError> {
    if let Some(explicit) = &policy.cosign_bin {
        return validate_executable_path(explicit);
    }

    if let Some(env_bin) = env::var_os("ENSCRIVE_COSIGN_BIN") {
        let s = env_bin.to_string_lossy();
        if s.trim().is_empty() {
            return Err(FetchError::CosignUnavailable(
                "ENSCRIVE_COSIGN_BIN is set but empty".to_string(),
            ));
        }
        return validate_executable_path(Path::new(&env_bin));
    }

    let path_env = env::var_os("PATH").ok_or_else(|| {
        FetchError::CosignUnavailable(
            "PATH is not set; install cosign (https://docs.sigstore.dev/cosign/system_config/installation/) or set ENSCRIVE_COSIGN_BIN".to_string(),
        )
    })?;

    for dir in env::split_paths(&path_env) {
        let candidate = dir.join("cosign");
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }

    Err(FetchError::CosignUnavailable(
        "cosign is required to verify release signatures but was not found on PATH; install cosign (https://docs.sigstore.dev/cosign/system_config/installation/) or pass --local for a localhost dev manifest".to_string(),
    ))
}

fn validate_executable_path(path: &Path) -> Result<PathBuf, FetchError> {
    if is_executable_file(path) {
        Ok(path.to_path_buf())
    } else {
        Err(FetchError::CosignUnavailable(format!(
            "cosign binary '{}' does not exist or is not executable",
            path.display()
        )))
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

async fn verify_remote_cosign(
    artifact_bytes: &[u8],
    bundle_url: &str,
    policy: &FetchPolicy,
) -> Result<(), FetchError> {
    // Fail closed immediately if cosign is unavailable before downloading the bundle.
    let cosign_path = resolve_cosign_binary(policy)?;

    let bundle_bytes = read_url_bytes(bundle_url, policy)
        .await
        .map_err(|e| FetchError::BundleDownload(format!("{bundle_url}: {e}")))?;

    let stage = TempDirGuard::create("enscrive-cosign-verify")?;
    let artifact_path = stage.path().join("artifact");
    let bundle_path = stage.path().join("artifact.bundle");

    fs::write(&artifact_path, artifact_bytes).map_err(|e| {
        FetchError::Io(format!(
            "write staged artifact '{}': {e}",
            artifact_path.display()
        ))
    })?;
    fs::write(&bundle_path, &bundle_bytes).map_err(|e| {
        FetchError::Io(format!(
            "write staged bundle '{}': {e}",
            bundle_path.display()
        ))
    })?;

    verify_cosign_bundle_files(
        &cosign_path,
        &artifact_path,
        &bundle_path,
        stage.path(),
        policy,
    )
}

fn verify_cosign_bundle_files(
    cosign_path: &Path,
    artifact_path: &Path,
    bundle_path: &Path,
    tmp_dir: &Path,
    policy: &FetchPolicy,
) -> Result<(), FetchError> {
    let mut cmd = Command::new(cosign_path);
    cmd.args(["verify-blob", "--bundle"])
        .arg(bundle_path)
        .args([
            "--certificate-identity-regexp",
            &policy.cosign_identity_regexp,
            "--certificate-oidc-issuer",
            &policy.cosign_oidc_issuer,
        ])
        .arg(artifact_path)
        .env_clear()
        .env("TMPDIR", tmp_dir)
        .env("LANG", "C.UTF-8")
        .current_dir(tmp_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(path_env) = env::var_os("PATH") {
        cmd.env("PATH", path_env);
    }
    if let Some(home) = env::var_os("HOME") {
        cmd.env("HOME", home);
    }

    let output = cmd.output().map_err(|e| {
        FetchError::SignatureVerificationFailed(format!(
            "spawn cosign '{}': {e}",
            cosign_path.display()
        ))
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = truncate(stderr.trim(), 240);
        return Err(FetchError::SignatureVerificationFailed(format!(
            "cosign verify-blob exited with {} (expected identity regexp '{}', issuer '{}'){}",
            output.status,
            policy.cosign_identity_regexp,
            policy.cosign_oidc_issuer,
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )));
    }

    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, FetchError> {
    let mut file = fs::File::open(path)
        .map_err(|e| FetchError::Io(format!("open '{}': {e}", path.display())))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)
        .map_err(|e| FetchError::Io(format!("read '{}': {e}", path.display())))?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn temp_sibling(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("download"));
    name.push(".partial");
    dest.with_file_name(name)
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), FetchError> {
    let mut perms = fs::metadata(path)
        .map_err(|e| FetchError::Io(format!("stat '{}': {e}", path.display())))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)
        .map_err(|e| FetchError::Io(format!("chmod '{}': {e}", path.display())))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), FetchError> {
    Ok(())
}

fn snippet(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    truncate(&s, 160).replace(char::is_control, " ")
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max])
    }
}

// --- tests ----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use tempfile::TempDir;

    fn fixture_manifest_json() -> String {
        // Mirrors DESIGN.md §2.3 verbatim enough to exercise parse paths.
        // schema_version=3 exercises the current supported maximum.
        r#"{
            "schema_version": 3,
            "version": "v0.1.0-beta.1",
            "released_at": "2026-05-10T14:00:00Z",
            "channel": "beta",
            "binaries": {
                "enscrive-developer": {
                    "source_version": "v0.1.0-beta.1",
                    "platforms": {
                        "x86_64-unknown-linux-gnu": {
                            "url": "https://enscrive.io/releases/v0.1.0-beta.1/x86_64-unknown-linux-gnu/enscrive-developer",
                            "sha256": "abc123",
                            "size_bytes": 14852196
                        }
                    }
                },
                "enscrive-observe": {
                    "source_version": "v0.1.0-beta.1",
                    "platforms": {}
                },
                "enscrive-embed": {
                    "source_version": "v0.1.0-beta.1",
                    "platforms": {}
                }
            },
            "compatibility": {
                "min_cli_version": "v0.1.0-beta.1"
            },
            "signature": null
        }"#
        .to_string()
    }

    /// Spawn a tiny deterministic HTTP server on 127.0.0.1:0 serving exact
    /// `(status_line, extra_headers, body)` responses keyed by request path.
    fn spawn_fixture_http(routes: Vec<(String, String, Vec<String>, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(16) {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let matched = routes.iter().find(|(p, _, _, _)| p == path);
                let (status, headers, body) = match matched {
                    Some((_, s, h, b)) => (s.as_str(), h.as_slice(), b.as_slice()),
                    None => ("404 Not Found", &[][..], b"not found".as_slice()),
                };

                let mut resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for header in headers {
                    resp.push_str(header);
                    resp.push_str("\r\n");
                }
                resp.push_str("\r\n");
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[cfg(unix)]
    fn write_stub_cosign(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn is_localhost_url_matches_installer_contract() {
        for ok in [
            "http://localhost/latest.json",
            "http://LOCALHOST:8080/releases/latest.json",
            "https://localhost:443/manifest.json",
            "http://127.0.0.1/latest.json",
            "http://127.0.0.1:9000/releases/dev/latest.json",
            "http://[::1]/latest.json",
            "https://[::1]:65535/latest.json",
        ] {
            assert!(is_localhost_url(ok), "expected localhost URL to pass: {ok}");
        }

        for bad in [
            "",
            "file:///etc/passwd",
            "/etc/passwd",
            "ftp://127.0.0.1/latest.json",
            "https://install.enscrive.io/releases/dev/latest.json",
            "http://localhost.evil.com/latest.json",
            "http://evil.localhost/latest.json",
            "http://127.0.0.2/latest.json",
            "http://user@127.0.0.1/latest.json",
            "http://127.0.0.1%2e/latest.json",
            "http://127.0.0.1:0/latest.json",
            "http://127.0.0.1:080/latest.json",
            "http://127.0.0.1:65536/latest.json",
            "http://127.0.0.1:/latest.json",
            "http://[::1/latest.json",
            "http://127.0.0.1\\@evil.com/latest.json",
            "http://127.0.0.1/latest.json ",
            "http://127.0.0.1/latest\n.json",
        ] {
            assert!(
                !is_localhost_url(bad),
                "expected non-localhost / sneaky URL to be rejected: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_manifest_default_policy_refuses_file_and_bare_paths() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("manifest.json");
        fs::write(&path, fixture_manifest_json()).unwrap();

        for rejected in [
            format!("file://{}", path.display()),
            path.display().to_string(),
            "./manifest.json".to_string(),
        ] {
            let err = fetch_manifest(&rejected)
                .await
                .expect_err(&format!("default policy must refuse '{rejected}'"));
            assert!(
                matches!(err, FetchError::FileUrlRefused(_)),
                "expected FileUrlRefused for '{rejected}', got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_manifest_default_policy_refuses_plaintext_http() {
        let err = fetch_manifest("http://127.0.0.1:1/latest.json")
            .await
            .expect_err("default policy must refuse plaintext http://");
        assert!(
            matches!(err, FetchError::ManifestRead(ref msg) if msg.contains("insecure http://")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn local_mode_refuses_remote_and_file_urls() {
        let policy = FetchPolicy::local_dev();
        for url in [
            "https://install.enscrive.io/releases/dev/latest.json",
            "http://localhost.evil.com/latest.json",
            "http://user@127.0.0.1:8080/latest.json",
        ] {
            let err = fetch_manifest_with_policy(url, &policy)
                .await
                .expect_err(&format!("--local must refuse '{url}'"));
            assert!(
                matches!(err, FetchError::LocalModeHostRefused(_)),
                "expected LocalModeHostRefused for '{url}', got {err:?}"
            );
        }

        let err = fetch_manifest_with_policy("file:///etc/passwd", &policy)
            .await
            .expect_err("--local must also refuse file://");
        assert!(matches!(err, FetchError::FileUrlRefused(_)));
    }

    #[tokio::test]
    async fn local_mode_refuses_http_redirect_and_enforces_sha256() {
        let payload = b"local-dev-binary-bytes\n";
        let real_sha = format!("{:x}", Sha256::digest(payload));
        let base = spawn_fixture_http(vec![
            (
                "/redirect.json".into(),
                "302 Found".into(),
                vec!["Location: https://evil.example/manifest.json".into()],
                Vec::new(),
            ),
            ("/bin".into(), "200 OK".into(), vec![], payload.to_vec()),
        ]);

        let policy = FetchPolicy::local_dev();

        // Redirect from localhost to remote host MUST be refused.
        let redirect_err = fetch_manifest_with_policy(&format!("{base}/redirect.json"), &policy)
            .await
            .expect_err("--local must refuse HTTP redirects");
        assert!(
            matches!(redirect_err, FetchError::ManifestRead(ref msg) if msg.contains("redirect")),
            "unexpected redirect error: {redirect_err:?}"
        );

        // Local binary with matching SHA-256 succeeds without cosign.
        let temp = TempDir::new().unwrap();
        let mut platforms = HashMap::new();
        platforms.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            PlatformEntry {
                url: format!("{base}/bin"),
                sha256: real_sha,
                size_bytes: Some(payload.len() as u64),
            },
        );
        let entry = BinaryEntry {
            kind: ArtifactKind::Binary,
            source_version: "v-local".to_string(),
            platforms,
        };
        let dest = temp.path().join("enscrive");
        fetch_and_verify_with_policy(&entry, "x86_64-unknown-linux-gnu", &dest, &policy)
            .await
            .expect("--local should succeed on valid localhost binary + SHA256");
        assert_eq!(fs::read(&dest).unwrap(), payload);

        // Tampered SHA-256 MUST still fail in --local mode.
        let mut bad_entry = entry.clone();
        bad_entry
            .platforms
            .get_mut("x86_64-unknown-linux-gnu")
            .unwrap()
            .sha256 = "0".repeat(64);
        let dest2 = temp.path().join("enscrive-bad");
        let sha_err =
            fetch_and_verify_with_policy(&bad_entry, "x86_64-unknown-linux-gnu", &dest2, &policy)
                .await
                .expect_err("--local must still enforce SHA-256");
        assert!(matches!(sha_err, FetchError::ChecksumMismatch { .. }));
        assert!(!dest2.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_mode_enforces_fail_closed_cosign_contract() {
        let manifest_bytes = fixture_manifest_json().into_bytes();
        let binary_bytes = b"signed-release-binary\n".to_vec();
        let binary_sha = format!("{:x}", Sha256::digest(&binary_bytes));

        let base = spawn_fixture_http(vec![
            (
                "/latest.json".into(),
                "200 OK".into(),
                vec![],
                manifest_bytes.clone(),
            ),
            (
                "/latest.json.bundle".into(),
                "200 OK".into(),
                vec![],
                b"valid-manifest-bundle".to_vec(),
            ),
            (
                "/unsigned.json".into(),
                "200 OK".into(),
                vec![],
                manifest_bytes.clone(),
            ),
            (
                "/enscrive".into(),
                "200 OK".into(),
                vec![],
                binary_bytes.clone(),
            ),
            (
                "/enscrive.bundle".into(),
                "200 OK".into(),
                vec![],
                b"valid-binary-bundle".to_vec(),
            ),
        ]);

        let temp = TempDir::new().unwrap();

        // 1. Missing cosign binary fails closed with CosignUnavailable.
        let missing_policy = FetchPolicy {
            cosign_bin: Some(temp.path().join("no-such-cosign")),
            allow_http_loopback_for_test: true,
            ..FetchPolicy::default()
        };
        let err = fetch_manifest_with_policy(&format!("{base}/latest.json"), &missing_policy)
            .await
            .expect_err("missing cosign must fail closed");
        assert!(
            matches!(err, FetchError::CosignUnavailable(_)),
            "expected CosignUnavailable, got {err:?}"
        );

        // Stub cosign verifier that asserts exact install.sh Fulcio/OIDC flags.
        let strict_cosign = write_stub_cosign(
            temp.path(),
            "cosign-ok",
            &format!(
                concat!(
                    "test \"$1\" = verify-blob || exit 2\n",
                    "test \"$2\" = --bundle || exit 3\n",
                    "test -s \"$3\" || exit 4\n",
                    "test \"$4\" = --certificate-identity-regexp || exit 5\n",
                    "test \"$5\" = '{}' || exit 6\n",
                    "test \"$6\" = --certificate-oidc-issuer || exit 7\n",
                    "test \"$7\" = '{}' || exit 8\n",
                    "test -s \"$8\" || exit 9\n",
                    "test $# -eq 8 || exit 10\n",
                    "exit 0"
                ),
                COSIGN_IDENTITY_REGEXP, COSIGN_OIDC_ISSUER
            ),
        );
        let ok_policy = FetchPolicy {
            cosign_bin: Some(strict_cosign),
            allow_http_loopback_for_test: true,
            ..FetchPolicy::default()
        };

        // 2. Valid bundle + matching identity/issuer succeeds.
        let manifest = fetch_manifest_with_policy(&format!("{base}/latest.json"), &ok_policy)
            .await
            .expect("valid signed manifest should pass");
        assert_eq!(manifest.version, "v0.1.0-beta.1");

        // 3. Missing .bundle (404) fails closed with BundleDownload.
        let err = fetch_manifest_with_policy(&format!("{base}/unsigned.json"), &ok_policy)
            .await
            .expect_err("missing .bundle must fail closed");
        assert!(
            matches!(err, FetchError::BundleDownload(_)),
            "expected BundleDownload, got {err:?}"
        );

        // 4. Cosign exit non-zero fails closed with SignatureVerificationFailed
        //    and leaves no binary installed on disk.
        let rejecting_cosign = write_stub_cosign(
            temp.path(),
            "cosign-fail",
            "echo 'bad signature' >&2; exit 1",
        );
        let fail_policy = FetchPolicy {
            cosign_bin: Some(rejecting_cosign),
            allow_http_loopback_for_test: true,
            ..FetchPolicy::default()
        };
        let err = fetch_manifest_with_policy(&format!("{base}/latest.json"), &fail_policy)
            .await
            .expect_err("cosign non-zero must fail closed");
        assert!(
            matches!(err, FetchError::SignatureVerificationFailed(ref m) if m.contains("bad signature")),
            "expected SignatureVerificationFailed, got {err:?}"
        );

        // 5. Binary fetch verifies both SHA-256 and cosign bundle before installing.
        let mut platforms = HashMap::new();
        platforms.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            PlatformEntry {
                url: format!("{base}/enscrive"),
                sha256: binary_sha,
                size_bytes: Some(binary_bytes.len() as u64),
            },
        );
        let entry = BinaryEntry {
            kind: ArtifactKind::Binary,
            source_version: "v0.1.0-beta.1".to_string(),
            platforms,
        };

        let rejected_dest = temp.path().join("bin/rejected-enscrive");
        let bin_err = fetch_and_verify_with_policy(
            &entry,
            "x86_64-unknown-linux-gnu",
            &rejected_dest,
            &fail_policy,
        )
        .await
        .expect_err("tampered/unverified binary must not be installed");
        assert!(matches!(
            bin_err,
            FetchError::SignatureVerificationFailed(_)
        ));
        assert!(!rejected_dest.exists());

        let verified_dest = temp.path().join("bin/enscrive");
        fetch_and_verify_with_policy(
            &entry,
            "x86_64-unknown-linux-gnu",
            &verified_dest,
            &ok_policy,
        )
        .await
        .expect("verified binary should install");
        assert_eq!(fs::read(&verified_dest).unwrap(), binary_bytes);
    }

    #[tokio::test]
    async fn fetch_manifest_parses_design_schema_from_file_url() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("manifest.json");
        fs::write(&path, fixture_manifest_json()).unwrap();

        let url = format!("file://{}", path.display());
        let manifest = fetch_manifest_with_policy(&url, &FetchPolicy::test_file_fixture())
            .await
            .unwrap();

        assert_eq!(manifest.schema_version, 3);
        assert_eq!(manifest.version, "v0.1.0-beta.1");
        assert_eq!(manifest.channel.as_deref(), Some("beta"));
        assert_eq!(manifest.binaries.len(), 3);
        let dev = manifest.binaries.get("enscrive-developer").unwrap();
        assert_eq!(dev.source_version, "v0.1.0-beta.1");
        let gnu = dev.platforms.get("x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(gnu.sha256, "abc123");
        assert_eq!(gnu.size_bytes, Some(14852196));
        assert_eq!(
            manifest.compatibility.as_ref().unwrap().min_cli_version,
            "v0.1.0-beta.1"
        );
    }

    #[tokio::test]
    async fn fetch_manifest_rejects_future_schema_version() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("manifest.json");
        fs::write(
            &path,
            r#"{
                "schema_version": 9999,
                "version": "v9.9.9",
                "binaries": {}
            }"#,
        )
        .unwrap();
        let url = format!("file://{}", path.display());

        match fetch_manifest_with_policy(&url, &FetchPolicy::test_file_fixture()).await {
            Err(FetchError::SchemaVersionUnsupported {
                found,
                max_supported,
            }) => {
                assert_eq!(found, 9999);
                assert_eq!(max_supported, SUPPORTED_SCHEMA_VERSION);
            }
            other => panic!("expected SchemaVersionUnsupported, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn fetch_and_verify_accepts_matching_sha() {
        let temp = TempDir::new().unwrap();

        // Create a fake "binary" and compute its real SHA256.
        let src_path = temp.path().join("src-binary");
        let payload = b"fake binary content\n";
        fs::write(&src_path, payload).unwrap();
        let real_sha = format!("{:x}", Sha256::digest(payload));

        let mut platforms = HashMap::new();
        platforms.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            PlatformEntry {
                url: format!("file://{}", src_path.display()),
                sha256: real_sha.clone(),
                size_bytes: Some(payload.len() as u64),
            },
        );
        let entry = BinaryEntry {
            kind: ArtifactKind::Binary,
            source_version: "v-test".to_string(),
            platforms,
        };

        let dest = temp.path().join("bin").join("enscrive-developer");
        fetch_and_verify_with_policy(
            &entry,
            "x86_64-unknown-linux-gnu",
            &dest,
            &FetchPolicy::test_file_fixture(),
        )
        .await
        .expect("fetch should succeed");

        assert!(dest.exists());
        assert_eq!(fs::read(&dest).unwrap(), payload);

        #[cfg(unix)]
        {
            let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "binary should be chmod 0755");
        }
    }

    #[tokio::test]
    async fn fetch_and_verify_rejects_mismatched_sha() {
        let temp = TempDir::new().unwrap();
        let src_path = temp.path().join("src-binary");
        fs::write(&src_path, b"actual content").unwrap();

        let mut platforms = HashMap::new();
        platforms.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            PlatformEntry {
                url: format!("file://{}", src_path.display()),
                // Deliberately wrong.
                sha256: "00000000000000000000000000000000000000000000000000000000deadbeef"
                    .to_string(),
                size_bytes: None,
            },
        );
        let entry = BinaryEntry {
            kind: ArtifactKind::Binary,
            source_version: "v-test".to_string(),
            platforms,
        };

        let dest = temp.path().join("bin").join("enscrive-developer");
        let err = fetch_and_verify_with_policy(
            &entry,
            "x86_64-unknown-linux-gnu",
            &dest,
            &FetchPolicy::test_file_fixture(),
        )
        .await
        .expect_err("should reject sha mismatch");

        match err {
            FetchError::ChecksumMismatch { expected, got, .. } => {
                assert!(expected.contains("deadbeef"));
                assert_ne!(got, expected);
            }
            other => panic!("expected ChecksumMismatch, got {other}"),
        }
        // Destination must not exist on mismatch — we never renamed in.
        assert!(!dest.exists(), "dest should not be created on mismatch");
        // And no stray .partial left over.
        let partial = temp.path().join("bin").join("enscrive-developer.partial");
        assert!(!partial.exists(), "partial should be cleaned up");
    }

    #[tokio::test]
    async fn fetch_and_verify_is_idempotent_when_sha_matches() {
        let temp = TempDir::new().unwrap();
        let payload = b"already-installed binary";
        let real_sha = format!("{:x}", Sha256::digest(payload));

        // Pre-seed the destination.
        let dest = temp.path().join("bin").join("enscrive-developer");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, payload).unwrap();

        // Point the "download" URL at a nonexistent file — if the idempotent
        // fast-path is broken, the test fails via an IO error.
        let mut platforms = HashMap::new();
        platforms.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            PlatformEntry {
                url: "file:///nonexistent/should/not/be/read".to_string(),
                sha256: real_sha,
                size_bytes: None,
            },
        );
        let entry = BinaryEntry {
            kind: ArtifactKind::Binary,
            source_version: "v-test".to_string(),
            platforms,
        };

        fetch_and_verify_with_policy(
            &entry,
            "x86_64-unknown-linux-gnu",
            &dest,
            &FetchPolicy::test_file_fixture(),
        )
        .await
        .expect("idempotent path should not attempt download");

        assert_eq!(fs::read(&dest).unwrap(), payload);
    }

    #[tokio::test]
    async fn fetch_and_verify_missing_platform_surfaces_error() {
        let entry = BinaryEntry {
            kind: ArtifactKind::Binary,
            source_version: "v-test".to_string(),
            platforms: HashMap::new(),
        };
        let err = fetch_and_verify(&entry, "x86_64-unknown-linux-gnu", Path::new("/tmp/unused"))
            .await
            .expect_err("should error when platform missing");
        match err {
            FetchError::PlatformMissing(msg) => {
                assert!(msg.contains("x86_64-unknown-linux-gnu"));
            }
            other => panic!("expected PlatformMissing, got {other}"),
        }
    }

    #[test]
    fn platform_missing_error_lists_available_platforms() {
        let mut platforms = HashMap::new();
        platforms.insert(
            "aarch64-apple-darwin".to_string(),
            PlatformEntry {
                url: "https://example/a".to_string(),
                sha256: "aa".to_string(),
                size_bytes: None,
            },
        );
        platforms.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            PlatformEntry {
                url: "https://example/b".to_string(),
                sha256: "bb".to_string(),
                size_bytes: None,
            },
        );
        let entry = BinaryEntry {
            kind: ArtifactKind::Binary,
            source_version: "v".to_string(),
            platforms,
        };
        let msg = platform_missing_error("enscrive-observe", "riscv64-unknown-linux-gnu", &entry);
        assert!(msg.contains("enscrive-observe"));
        assert!(msg.contains("riscv64-unknown-linux-gnu"));
        assert!(msg.contains("aarch64-apple-darwin"));
        assert!(msg.contains("x86_64-unknown-linux-gnu"));
    }
}
