//! End-to-end binary & mock-HTTP integration tests for `enscrive migrate`.
//!
//! Verifies all 7 subcommands (`init`, `status`, `new`, `diff`, `plan`, `up`, `rollback`),
//! dual targets (`--canvas <URL>` -> `/api/canvas/migrations*` and Cloud `/v1/migrations*`),
//! `--role` RBAC header forwarding (`X-Enscrive-Role`), deterministic SHA-256 tamper/drift
//! detection (`APPLIED | PENDING | CHECKSUM_DRIFT`), exact `i128` picodollar formatting,
//! `--json` / `--output json` output purity, and fail-closed `403 capability_denied` /
//! `403 base_model_immutable` / `409 checksum_mismatch` error rendering.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_enscrive"))
}

fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: String,
}

struct MockServer {
    base_url: String,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<CapturedRequest> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }

    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.lines();
    let req_line = lines.next()?.to_string();
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut body_bytes = raw[header_end..].to_vec();
    while body_bytes.len() < content_length {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&buf[..n]);
    }
    body_bytes.truncate(content_length);

    Some(CapturedRequest {
        method,
        target,
        headers,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    })
}

fn spawn_mock<F>(handler: F) -> MockServer
where
    F: Fn(&CapturedRequest) -> (u16, Value) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);
    let handler = Arc::new(handler);

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let Some(req) = read_http_request(&mut stream) else {
                continue;
            };
            let (status, resp_json) = handler(&req);
            captured_clone.lock().unwrap().push(req);
            let body = serde_json::to_string(&resp_json).unwrap();
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                403 => "Forbidden",
                404 => "Not Found",
                409 => "Conflict",
                _ => "Error",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });

    MockServer {
        base_url: format!("http://127.0.0.1:{port}"),
        captured,
    }
}

#[test]
fn migrate_help_lists_all_seven_subcommands() {
    let out = Command::new(binary())
        .args(["migrate", "--help"])
        .output()
        .expect("run migrate --help");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for sub in ["init", "status", "new", "diff", "plan", "up", "rollback"] {
        assert!(
            stdout.contains(sub),
            "expected '{sub}' in `enscrive migrate --help`:\n{stdout}"
        );
    }
    assert!(stdout.contains("--canvas"), "stdout:\n{stdout}");
    assert!(stdout.contains("--env"), "stdout:\n{stdout}");
    assert!(stdout.contains("--role"), "stdout:\n{stdout}");
    assert!(stdout.contains("--json"), "stdout:\n{stdout}");
}

#[test]
fn migrate_init_and_new_scaffold_toml_and_ddl_and_guard_overwrite() {
    let tmp = tempfile::tempdir().unwrap();
    let mig_dir = tmp.path().join("enscrive/migrations");
    let mig_dir_str = mig_dir.to_str().unwrap();

    // 1) init creates starter 0001_init_domain.ems.toml
    let init_out = Command::new(binary())
        .args(["migrate", "init", "--dir", mig_dir_str])
        .output()
        .expect("run migrate init");
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let starter_path = mig_dir.join("0001_init_domain.ems.toml");
    assert!(starter_path.exists());
    let starter = fs::read_to_string(&starter_path).unwrap();
    assert!(starter.contains("version = 1"));
    assert!(starter.contains(".ems.sql"));

    // 2) re-running init without --force refuses overwrite
    let init_dup = Command::new(binary())
        .args(["migrate", "init", "--dir", mig_dir_str])
        .output()
        .expect("run migrate init duplicate");
    assert!(!init_dup.status.success());
    assert!(
        String::from_utf8_lossy(&init_dup.stderr).contains("already exists"),
        "stderr: {}",
        String::from_utf8_lossy(&init_dup.stderr)
    );

    // 3) re-running init with --force succeeds and emits valid JSON under --json
    let init_force = Command::new(binary())
        .args(["migrate", "init", "--dir", mig_dir_str, "--force", "--json"])
        .output()
        .expect("run migrate init --force");
    assert!(init_force.status.success());
    let parsed: Value = serde_json::from_slice(&init_force.stdout).expect("valid JSON");
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["filename"], "0001_init_domain.ems.toml");

    // 4) new --format toml creates 0002
    let new_toml = Command::new(binary())
        .args([
            "migrate",
            "new",
            "add-support-sla",
            "--dir",
            mig_dir_str,
            "--format",
            "toml",
        ])
        .output()
        .expect("run migrate new toml");
    assert!(new_toml.status.success());
    assert!(mig_dir.join("0002_add_support_sla.ems.toml").exists());

    // 5) new --format ddl creates 0003
    let new_ddl = Command::new(binary())
        .args([
            "migrate",
            "new",
            "support_knowledge_and_voice_v2",
            "--dir",
            mig_dir_str,
            "--format",
            "ddl",
        ])
        .output()
        .expect("run migrate new ddl");
    assert!(new_ddl.status.success());
    let ddl_path = mig_dir.join("0003_support_knowledge_and_voice_v2.ems.sql");
    assert!(ddl_path.exists());
    let ddl_content = fs::read_to_string(&ddl_path).unwrap();
    assert!(ddl_content.contains("-- 0003_support_knowledge_and_voice_v2.ems.sql"));
}

#[test]
fn migrate_status_reconciles_applied_pending_and_checksum_drift_in_canvas_and_cloud_modes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let m1 = "version = 1\nslug = \"init_domain\"\n";
    let m2_orig = "-- original voice v2\nCREATE VOICE v2;\n";
    let m2_tampered = "-- edited after apply!\nCREATE VOICE v2;\n";
    let m3 = "version = 3\nslug = \"add_eval_gate\"\n";

    fs::write(dir.join("0001_init_domain.ems.toml"), m1).unwrap();
    fs::write(dir.join("0002_voice_v2.ems.sql"), m2_tampered).unwrap();
    fs::write(dir.join("0003_add_eval_gate.ems.toml"), m3).unwrap();

    let m1_sha = sha256_hex(m1);
    let m2_orig_sha = sha256_hex(m2_orig);

    let server = spawn_mock(move |req| match req.target.as_str() {
        "/api/canvas/migrations?env=dev" | "/v1/migrations?env=stage" => (
            200,
            json!({
                "environment": if req.target.contains("stage") { "stage" } else { "dev" },
                "manifest_sha256": "deadbeef00112233445566778899aabbccddeeff00112233445566778899aabb",
                "migrations": [
                    {
                        "version": 1,
                        "slug": "init_domain",
                        "format": "toml",
                        "status": "applied",
                        "checksum_sha256": m1_sha,
                        "estimated_reembed_pico": "0",
                        "applied_at": "2026-12-08T18:00:00Z"
                    },
                    {
                        "version": 2,
                        "slug": "voice_v2",
                        "format": "ddl",
                        "status": "applied",
                        "checksum_sha256": m2_orig_sha,
                        "estimated_reembed_pico": "6942500000000",
                        "applied_at": "2026-12-08T18:10:00Z"
                    }
                ]
            }),
        ),
        other => (404, json!({"error": format!("unexpected path {other}")})),
    });

    // 1) Local Canvas via `--canvas <URL>` + `--role auditor`
    let out = Command::new(binary())
        .args([
            "migrate",
            "status",
            "--dir",
            dir.to_str().unwrap(),
            "--env",
            "dev",
            "--canvas",
            &server.base_url,
            "--role",
            "auditor",
        ])
        .env_remove("ENSCRIVE_API_KEY")
        .output()
        .expect("run migrate status canvas");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Version | Slug"), "stdout:\n{stdout}");
    assert!(stdout.contains("Re-Embed Cost"), "stdout:\n{stdout}");
    assert!(stdout.contains("APPLIED"), "stdout:\n{stdout}");
    assert!(stdout.contains("CHECKSUM_DRIFT"), "stdout:\n{stdout}");
    assert!(stdout.contains("PENDING"), "stdout:\n{stdout}");
    assert!(stdout.contains("$0.000000"), "stdout:\n{stdout}");
    assert!(stdout.contains("$6.942500"), "stdout:\n{stdout}");

    // 2) Cloud `/v1/migrations?env=stage` with `--json`
    let out_cloud = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "local-test-token-value",
            "migrate",
            "status",
            "--dir",
            dir.to_str().unwrap(),
            "--env",
            "stage",
            "--json",
        ])
        .output()
        .expect("run migrate status cloud");
    assert!(
        out_cloud.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_cloud.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out_cloud.stdout).expect("raw JSON");
    assert_eq!(parsed["has_checksum_drift"], true);
    assert_eq!(parsed["counts"]["applied"], 1);
    assert_eq!(parsed["counts"]["checksum_drift"], 1);
    assert_eq!(parsed["counts"]["pending"], 1);

    // Verify captured wire requests
    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].target, "/api/canvas/migrations?env=dev");
    assert_eq!(
        reqs[0].headers.get("x-enscrive-role").map(String::as_str),
        Some("auditor")
    );
    assert_eq!(
        reqs[0]
            .headers
            .get("x-enscrive-environment")
            .map(String::as_str),
        Some("dev")
    );
    assert_eq!(reqs[1].target, "/v1/migrations?env=stage");
    assert_eq!(
        reqs[1].headers.get("x-api-key").map(String::as_str),
        Some("local-test-token-value")
    );
}

#[test]
fn migrate_diff_prints_and_writes_explicit_or_auto_named_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("0001_init_domain.ems.toml"), "version = 1\n").unwrap();

    let server = spawn_mock(|req| {
        if req.target.starts_with("/api/canvas/migrations/diff") {
            let content = if req.target.contains("format=ddl") {
                "-- Exported from Studio\nEXTEND SCHEMA backlog_issue ADD FIELD owner_team STRING;\n"
            } else {
                "version = 2\nslug = \"studio_schema_edits\"\n\n[[up]]\nop = \"extend_schema\"\ntarget_schema = \"backlog-issue\"\n"
            };
            (
                200,
                json!({
                    "has_changes": true,
                    "slug": "studio_schema_edits",
                    "ops_count": 1,
                    "content": content
                }),
            )
        } else {
            (404, json!({"error": "unexpected route"}))
        }
    });

    // 1) Print DDL diff to stdout with --from-studio
    let out_stdout = Command::new(binary())
        .args([
            "migrate",
            "diff",
            "--from-studio",
            "--env",
            "dev",
            "--format",
            "ddl",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate diff stdout");
    assert!(out_stdout.status.success());
    let stdout = String::from_utf8_lossy(&out_stdout.stdout);
    assert!(stdout.contains("EXTEND SCHEMA backlog_issue"));

    // 2) Write diff to explicit --out path
    let out_file = tmp.path().join("exported.ems.toml");
    let out_write = Command::new(binary())
        .args([
            "migrate",
            "diff",
            "--from-studio",
            "--env",
            "dev",
            "--format",
            "toml",
            "--out",
            out_file.to_str().unwrap(),
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate diff --out");
    assert!(out_write.status.success());
    assert!(out_file.exists());
    assert!(
        fs::read_to_string(&out_file)
            .unwrap()
            .contains("extend_schema")
    );

    // 3) Write diff to auto-named next file in --dir (`--out auto`)
    let out_auto = Command::new(binary())
        .args([
            "migrate",
            "diff",
            "--dir",
            dir.to_str().unwrap(),
            "--format",
            "toml",
            "--out",
            "auto",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate diff --out auto");
    assert!(out_auto.status.success());
    let auto_path = dir.join("0002_studio_schema_edits.ems.toml");
    assert!(auto_path.exists(), "expected {}", auto_path.display());

    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert!(reqs[0].target.contains("env=dev"));
    assert!(reqs[0].target.contains("format=ddl"));
    assert!(reqs[0].target.contains("from_studio=true"));
}

#[test]
fn migrate_plan_up_and_rollback_verify_wire_contracts_and_idempotency() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let m1 = "version = 1\nslug = \"init_domain\"\n\n[[up]]\nop = \"create_schema\"\nid = \"support-ticket\"\n";
    let m2 =
        "-- 0002_voice_v2.ems.sql\nBIND CORPUS support_kb TO VOICE support_evidence_voice@2;\n";
    fs::write(dir.join("0001_init_domain.ems.toml"), m1).unwrap();
    fs::write(dir.join("0002_voice_v2.ems.sql"), m2).unwrap();

    let m1_sha = sha256_hex(m1);
    let m2_sha = sha256_hex(m2);
    let m1_sha_resp = m1_sha.clone();
    let m2_sha_resp = m2_sha.clone();

    let server = spawn_mock(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/api/canvas/migrations/plan") => (
                200,
                json!({
                    "ok": true,
                    "can_apply": true,
                    "base_seal_ok": true,
                    "base_seal_violations": [],
                    "secret_hygiene_errors": [],
                    "pii_warnings": [
                        "field 'customer_email' on 'support-ticket' should specify mask policy"
                    ],
                    "manifest_sha256_before": "0000000000000000",
                    "manifest_sha256_after": "aaaa1111bbbb2222",
                    "estimated_reembed_tokens": 42000,
                    "estimated_reembed_pico": "6942500000000",
                    "ops": [
                        {
                            "migration": "0001_init_domain",
                            "op": "create_schema",
                            "target": "support-ticket",
                            "summary": "Create schema support-ticket (3 fields)",
                            "reversible": true
                        },
                        {
                            "migration": "0002_voice_v2",
                            "op": "bind_corpus_voice",
                            "target": "support-kb",
                            "summary": "Shadow revision to support-evidence-voice@2",
                            "reversible": true
                        }
                    ]
                }),
            ),
            ("POST", "/api/canvas/migrations/apply") => (
                200,
                json!({
                    "applied": [
                        {
                            "version": 1,
                            "slug": "init_domain",
                            "format": "toml",
                            "checksum_sha256": m1_sha_resp,
                            "estimated_reembed_pico": "0"
                        },
                        {
                            "version": 2,
                            "slug": "voice_v2",
                            "format": "ddl",
                            "checksum_sha256": m2_sha_resp,
                            "estimated_reembed_pico": "6942500000000"
                        }
                    ],
                    "manifest_sha256_before": "0000000000000000",
                    "manifest_sha256_after": "aaaa1111bbbb2222",
                    "estimated_reembed_tokens": 42000,
                    "estimated_reembed_pico": "6942500000000"
                }),
            ),
            ("POST", "/api/canvas/migrations/rollback") => (
                200,
                json!({
                    "current_version": 1,
                    "manifest_sha256_before": "aaaa1111bbbb2222",
                    "restored_manifest_sha256": "1111000022223333",
                    "rolled_back": [
                        {
                            "version": 2,
                            "slug": "voice_v2",
                            "status": "rolled_back",
                            "rolled_back_at": "2026-12-08T19:00:00Z"
                        }
                    ]
                }),
            ),
            (m, p) => (404, json!({"error": format!("unexpected {m} {p}")})),
        },
    );

    // 1) plan
    let plan_out = Command::new(binary())
        .args([
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--env",
            "dev",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate plan");
    assert!(
        plan_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan_stdout = String::from_utf8_lossy(&plan_out.stdout);
    assert!(plan_stdout.contains("READY"), "stdout:\n{plan_stdout}");
    assert!(
        plan_stdout.contains("create_schema"),
        "stdout:\n{plan_stdout}"
    );
    assert!(
        plan_stdout.contains("bind_corpus_voice"),
        "stdout:\n{plan_stdout}"
    );
    assert!(plan_stdout.contains("PASSED"), "stdout:\n{plan_stdout}");
    assert!(plan_stdout.contains("[WARN PII]"), "stdout:\n{plan_stdout}");
    assert!(plan_stdout.contains("$6.942500"), "stdout:\n{plan_stdout}");
    assert!(
        plan_stdout.contains("6942500000000 pico"),
        "stdout:\n{plan_stdout}"
    );

    // 2) up with explicit reusable UUIDv4 Idempotency-Key + --role power_user
    let explicit_uuid = "550e8400-e29b-41d4-a716-446655440000";
    let up_out = Command::new(binary())
        .args([
            "migrate",
            "up",
            "--dir",
            dir.to_str().unwrap(),
            "--env",
            "dev",
            "--idempotency-key",
            explicit_uuid,
            "--role",
            "power_user",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate up");
    assert!(
        up_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&up_out.stderr)
    );
    let up_stdout = String::from_utf8_lossy(&up_out.stdout);
    assert!(up_stdout.contains("APPLIED"), "stdout:\n{up_stdout}");
    assert!(up_stdout.contains(explicit_uuid), "stdout:\n{up_stdout}");
    assert!(
        up_stdout.contains("000000000000 -> aaaa1111bbbb"),
        "stdout:\n{up_stdout}"
    );
    assert!(up_stdout.contains("$6.942500"), "stdout:\n{up_stdout}");

    // 3) up with auto-generated UUIDv4 Idempotency-Key
    let up_auto = Command::new(binary())
        .args([
            "migrate",
            "up",
            "--dir",
            dir.to_str().unwrap(),
            "--env",
            "dev",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate up auto uuid");
    assert!(up_auto.status.success());

    // 4) rollback --to 1
    let rb_out = Command::new(binary())
        .args([
            "migrate",
            "rollback",
            "--to",
            "1",
            "--env",
            "dev",
            "--role",
            "power_user",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate rollback");
    assert!(
        rb_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rb_out.stderr)
    );
    let rb_stdout = String::from_utf8_lossy(&rb_out.stdout);
    assert!(rb_stdout.contains("target: 0001"), "stdout:\n{rb_stdout}");
    assert!(rb_stdout.contains("111100002222"), "stdout:\n{rb_stdout}");
    assert!(rb_stdout.contains("ROLLED_BACK"), "stdout:\n{rb_stdout}");

    // Inspect captured payloads & headers
    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs.len(), 4);

    // Plan sent deterministic SHA-256 checksums for both local files
    let plan_body: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(plan_body["env"], "dev");
    assert_eq!(plan_body["migrations"][0]["checksum_sha256"], m1_sha);
    assert_eq!(plan_body["migrations"][1]["checksum_sha256"], m2_sha);
    assert_eq!(plan_body["migrations"][1]["format"], "ddl");

    // Up #1 sent explicit Idempotency-Key & X-Enscrive-Role
    assert_eq!(
        reqs[1].headers.get("idempotency-key").map(String::as_str),
        Some(explicit_uuid)
    );
    assert_eq!(
        reqs[1].headers.get("x-enscrive-role").map(String::as_str),
        Some("power_user")
    );

    // Up #2 auto-generated a valid UUIDv4 header
    let auto_key = reqs[2]
        .headers
        .get("idempotency-key")
        .expect("auto idempotency key");
    let parsed_uuid = uuid::Uuid::parse_str(auto_key).expect("auto key must be UUID");
    assert_eq!(parsed_uuid.get_version_num(), 4);

    // Rollback sent to_version=1
    let rb_body: Value = serde_json::from_str(&reqs[3].body).unwrap();
    assert_eq!(rb_body["to_version"], 1);
    assert_eq!(rb_body["env"], "dev");
}

#[test]
fn migrate_fail_closed_on_403_capability_denied_409_checksum_mismatch_and_zero_secret_leak() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(
        dir.join("0001_init_domain.ems.toml"),
        "version = 1\nslug = \"init_domain\"\n",
    )
    .unwrap();

    let server = spawn_mock(|req| match req.target.as_str() {
        "/api/canvas/migrations/apply" => (
            403,
            json!({
                "error": "capability_denied",
                "required_capability": "env.prod.promote",
                "message": "missing required capability: env.prod.promote",
                "upstream": null
            }),
        ),
        "/v1/migrations/plan" => (
            409,
            json!({
                "error": "checksum_mismatch",
                "version": 1,
                "expected_checksum_sha256": "111111111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "observed_checksum_sha256": "222222222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "message": "applied migration 0001_init_domain was modified on disk"
            }),
        ),
        other => (404, json!({"error": format!("unexpected {other}")})),
    });

    // 1) 403 capability_denied on prod with --role power_user
    let cap_out = Command::new(binary())
        .args([
            "migrate",
            "up",
            "--dir",
            dir.to_str().unwrap(),
            "--env",
            "prod",
            "--role",
            "power_user",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate up 403");
    assert!(!cap_out.status.success());
    let cap_stderr = String::from_utf8_lossy(&cap_out.stderr);
    assert!(
        cap_stderr.contains("capability_denied"),
        "stderr:\n{cap_stderr}"
    );
    assert!(
        cap_stderr.contains("env.prod.promote"),
        "stderr:\n{cap_stderr}"
    );
    assert!(!cap_stderr.contains("--issue-key"), "stderr:\n{cap_stderr}");

    // 2) 409 checksum_mismatch via cloud /v1 with --output json, ensuring zero raw secret echo
    let secret_canary = "canary-never-log-secret-99887766";
    let drift_out = Command::new(binary())
        .args([
            "--output",
            "json",
            "--api-url",
            &server.base_url,
            "--api-key",
            secret_canary,
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--env",
            "prod",
        ])
        .output()
        .expect("run migrate plan 409");
    assert!(!drift_out.status.success());
    let drift_stdout = String::from_utf8_lossy(&drift_out.stdout);
    let drift_stderr = String::from_utf8_lossy(&drift_out.stderr);
    assert!(
        !drift_stdout.contains(secret_canary) && !drift_stderr.contains(secret_canary),
        "raw API key leaked!"
    );
    let env_json: Value = serde_json::from_str(&drift_stdout).expect("valid CliResponse JSON");
    assert_eq!(env_json["ok"], false);
    assert!(
        env_json["error"]
            .as_str()
            .unwrap()
            .contains("checksum_mismatch"),
        "json:\n{drift_stdout}"
    );

    // 3) Invalid non-UUID --idempotency-key fails closed before hitting network
    let bad_idem = Command::new(binary())
        .args([
            "migrate",
            "up",
            "--dir",
            dir.to_str().unwrap(),
            "--idempotency-key",
            "not-a-valid-uuid",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate up invalid uuid");
    assert!(!bad_idem.status.success());
    assert!(String::from_utf8_lossy(&bad_idem.stderr).contains("invalid --idempotency-key"));
}

#[test]
fn migrate_plan_blocks_fail_closed_on_base_seal_and_secret_hygiene_and_handles_base_immutable_403()
{
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(
        dir.join("0001_attempt_base_drop.ems.toml"),
        "version = 1\nslug = \"attempt_base_drop\"\n",
    )
    .unwrap();

    let server = spawn_mock(|req| match req.target.as_str() {
        "/api/canvas/migrations/plan" => (
            200,
            json!({
                "ok": false,
                "can_apply": false,
                "base_seal_ok": false,
                "base_seal_violations": [
                    "cannot drop immutable enscrive-base schema 'backlog-issue'"
                ],
                "secret_hygiene_errors": [
                    "seed_record payload contains prohibited secret material"
                ],
                "pii_warnings": [],
                "estimated_reembed_tokens": 0,
                "estimated_reembed_pico": "0",
                "ops": []
            }),
        ),
        "/api/canvas/migrations/apply" => (
            403,
            json!({
                "error": "base_model_immutable",
                "message": "cannot drop immutable enscrive-base schema 'backlog-issue'"
            }),
        ),
        "/api/canvas/migrations?env=dev" => (
            200,
            json!({
                "environment": "dev",
                "manifest_sha256": "fedcba9876543210",
                "migrations": [
                    {
                        "version": 1,
                        "slug": "remote_only_baseline",
                        "format": "ems_toml",
                        "status": "applied",
                        "checksum_sha256": "abcdef0123456789",
                        "estimated_reembed_pico": "-6942500000000",
                        "applied_at": "2026-12-08T12:00:00Z"
                    }
                ]
            }),
        ),
        other => (404, json!({"error": format!("unexpected {other}")})),
    });

    // 1) Plan with base seal violation fails closed (non-zero) and renders FAILED + BLOCK #750
    let plan_human = Command::new(binary())
        .args([
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run blocked migrate plan");
    assert!(!plan_human.status.success());
    let stderr = String::from_utf8_lossy(&plan_human.stderr);
    assert!(stderr.contains("BLOCKED"), "stderr:\n{stderr}");
    assert!(stderr.contains("base_model_immutable"), "stderr:\n{stderr}");
    assert!(stderr.contains("[BLOCK #750]"), "stderr:\n{stderr}");

    // 2) Plan blocked under --output json emits a single valid CliResponse JSON envelope
    let plan_json = Command::new(binary())
        .args([
            "--output",
            "json",
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run blocked migrate plan json");
    assert!(!plan_json.status.success());
    let parsed: Value = serde_json::from_slice(&plan_json.stdout).expect("CliResponse JSON");
    assert_eq!(parsed["ok"], false);
    assert!(
        parsed["error"]
            .as_str()
            .unwrap()
            .contains("migration plan blocked")
    );

    // 3) 403 base_model_immutable renders clear EXTEND / OVERRIDE guidance
    let apply_403 = Command::new(binary())
        .args([
            "migrate",
            "up",
            "--dir",
            dir.to_str().unwrap(),
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate up 403 base_model_immutable");
    assert!(!apply_403.status.success());
    let apply_stderr = String::from_utf8_lossy(&apply_403.stderr);
    assert!(
        apply_stderr.contains("base_model_immutable") && apply_stderr.contains("EXTEND"),
        "stderr:\n{apply_stderr}"
    );

    // 4) Status against a non-existent --dir gracefully shows remote MISSING_LOCAL + exact negative picodollar
    let missing_dir = tmp.path().join("does-not-exist-yet");
    let status_out = Command::new(binary())
        .args([
            "migrate",
            "status",
            "--dir",
            missing_dir.to_str().unwrap(),
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run migrate status missing dir");
    assert!(status_out.status.success());
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_stdout.contains("MISSING_LOCAL"),
        "stdout:\n{status_stdout}"
    );
    assert!(
        status_stdout.contains("-$6.942500"),
        "stdout:\n{status_stdout}"
    );
    assert!(status_stdout.contains("| toml"), "stdout:\n{status_stdout}");
}

#[test]
fn migrate_canvas_enveloped_wire_parity_for_status_plan_apply_rollback_and_diff() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let m1 = "version = 1\nslug = \"init_domain\"\n\n[[up]]\nop = \"create_schema\"\nid = \"support-ticket\"\n";
    fs::write(dir.join("0001_init_domain.ems.toml"), m1).unwrap();

    let m1_clone = m1.to_string();
    let server = spawn_mock(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/api/canvas/migrations?env=dev") => (
                200,
                json!({
                    "environment": "dev",
                    "manifest_sha256": "sha256:aaaabbbbccccdddd",
                    "migrations": [
                        {
                            "record_id": "mig-1",
                            "version": 1,
                            "slug": "init_domain",
                            "description": "Init domain",
                            "environment": "dev",
                            "format": "ems_toml",
                            "checksum_sha256": "sha256:9999888877776666555544443333222211110000aaaabbbbccccddddeeeeffff",
                            "status": "applied",
                            "applied_at": "2026-12-08T19:00:00Z",
                            "estimated_reembed_tokens": 0,
                            "estimated_reembed_pico": "0",
                            "estimated_reembed_usd": "$0.000000",
                            "source_script": m1_clone
                        }
                    ]
                }),
            ),
            ("POST", "/api/canvas/migrations/plan") => (
                200,
                json!({
                    "plan": {
                        "environment": "dev",
                        "can_apply": true,
                        "manifest_sha256_current": "sha256:aaaabbbbccccdddd",
                        "base_seal_ok": true,
                        "checksum_ok": true,
                        "secret_hygiene_ok": true,
                        "total_pending": 1,
                        "total_already_applied": 0,
                        "total_ops": 1,
                        "estimated_reembed_tokens": 1000,
                        "estimated_reembed_pico": "20000000",
                        "estimated_reembed_usd": "$0.000020",
                        "items": [
                            {
                                "version": 1,
                                "slug": "init_domain",
                                "description": "Init domain",
                                "format": "ems_toml",
                                "checksum_sha256": "sha256:99998888",
                                "disposition": "pending",
                                "ops_count": 1,
                                "reversible": true,
                                "structural_diff": ["CREATE SCHEMA support-ticket"],
                                "warnings": [],
                                "backfills": [],
                                "estimated_reembed_tokens": 1000,
                                "estimated_reembed_pico": "20000000",
                                "estimated_reembed_usd": "$0.000020"
                            }
                        ],
                        "warnings": [],
                        "errors": []
                    }
                }),
            ),
            ("POST", "/api/canvas/migrations/apply") => (
                200,
                json!({
                    "result": {
                        "environment": "dev",
                        "idempotency_key": "550e8400-e29b-41d4-a716-446655440000",
                        "replayed": true,
                        "applied_count": 1,
                        "skipped_count": 0,
                        "manifest_sha256_before": "1111222233334444",
                        "manifest_sha256_after": "5555666677778888",
                        "estimated_reembed_tokens": 1000,
                        "estimated_reembed_pico": "20000000",
                        "estimated_reembed_usd": "$0.000020",
                        "applied_entries": [
                            {
                                "version": 1,
                                "slug": "init_domain",
                                "format": "ems_toml",
                                "checksum_sha256": "sha256:99998888",
                                "estimated_reembed_pico": "20000000"
                            }
                        ],
                        "warnings": []
                    }
                }),
            ),
            ("POST", "/api/canvas/migrations/rollback") => (
                200,
                json!({
                    "result": {
                        "environment": "dev",
                        "target_version": 0,
                        "rolled_back_count": 1,
                        "manifest_sha256_before": "5555666677778888",
                        "manifest_sha256_after": "1111222233334444",
                        "rolled_back_entries": [
                            {
                                "version": 1,
                                "slug": "init_domain",
                                "status": "rolled_back",
                                "rolled_back_at": "2026-12-08T19:15:00Z"
                            }
                        ]
                    }
                }),
            ),
            ("GET", p) if p.starts_with("/api/canvas/migrations/diff") => (
                200,
                json!({
                    "diff": {
                        "environment": "dev",
                        "next_version": 2,
                        "slug": "studio_export",
                        "format": "ems_toml",
                        "filename": "0002_studio_export.ems.toml",
                        "ops_count": 1,
                        "checksum_sha256": "sha256:1234",
                        "content": "version = 2\nslug = \"studio_export\"\n",
                        "ops": [{"op": "create_schema", "id": "custom-ticket"}],
                        "summary_lines": ["CREATE SCHEMA custom-ticket"]
                    }
                }),
            ),
            (m, p) => (404, json!({"error": format!("unexpected {m} {p}")})),
        },
    );

    // Status matches source_script SHA when remote checksum_sha256 uses canonical sha256: IR digest
    let st = Command::new(binary())
        .args([
            "migrate",
            "status",
            "--dir",
            dir.to_str().unwrap(),
            "--canvas",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(st.status.success());
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("APPLIED"), "stdout:\n{st_out}");
    assert!(!st_out.contains("CHECKSUM_DRIFT"), "stdout:\n{st_out}");

    // Plan unwraps {"plan": ...} and sends `scripts` array
    let pl = Command::new(binary())
        .args([
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--canvas",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(pl.status.success());
    let pl_out = String::from_utf8_lossy(&pl.stdout);
    assert!(
        pl_out.contains("CREATE SCHEMA support-ticket"),
        "stdout:\n{pl_out}"
    );
    assert!(pl_out.contains("$0.000020"), "stdout:\n{pl_out}");

    // Apply unwraps {"result": ...} including replayed=true and applied_entries
    let up = Command::new(binary())
        .args([
            "migrate",
            "up",
            "--dir",
            dir.to_str().unwrap(),
            "--idempotency-key",
            "550e8400-e29b-41d4-a716-446655440000",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(up.status.success());
    let up_out = String::from_utf8_lossy(&up.stdout);
    assert!(up_out.contains("IDEMPOTENT REPLAY"), "stdout:\n{up_out}");
    assert!(up_out.contains("init_domain"), "stdout:\n{up_out}");

    // Rollback unwraps {"result": ...} including rolled_back_entries & manifest_sha256_after
    let rb = Command::new(binary())
        .args([
            "migrate",
            "rollback",
            "--to",
            "0",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(rb.status.success());
    let rb_out = String::from_utf8_lossy(&rb.stdout);
    assert!(
        rb_out.contains("555566667777 -> 111122223333"),
        "stdout:\n{rb_out}"
    );
    assert!(rb_out.contains("init_domain"), "stdout:\n{rb_out}");

    // Diff unwraps {"diff": StudioDiffReport}
    let df = Command::new(binary())
        .args([
            "migrate",
            "diff",
            "--from-studio",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(df.status.success());
    assert!(String::from_utf8_lossy(&df.stdout).contains("studio_export"));

    // Verify `scripts` array was sent on plan & apply with `script` field
    let reqs = server.captured.lock().unwrap();
    let plan_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(plan_body["scripts"][0]["script"], m1);
    assert_eq!(
        plan_body["scripts"][0]["filename"],
        "0001_init_domain.ems.toml"
    );
}
