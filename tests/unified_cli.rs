//! End-to-end binary tests for the unified CLI surface:
//! `enscrive ql`, `enscrive env`, `enscrive pack`, and `enscrive workflow`.
//!
//! Spawns a local mock HTTP server capturing every request's method, path,
//! headers, and JSON body to verify exact wire contracts, Fable metering /
//! idempotency guardrails, and both `/v1/*` and `--canvas` (`/api/canvas/*`) modes.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_enscrive"))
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
                402 => "Payment Required",
                400 => "Bad Request",
                404 => "Not Found",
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

fn ql_sample_response(gear: u8, explain_only: bool, cost_pico: &str) -> Value {
    json!({
        "spec_version": "1.0",
        "gear": gear,
        "explain_only": explain_only,
        "query_mode": if explain_only { "explain_gear1" } else { "bounded_graph_follow" },
        "target_table": "incident",
        "estimated_cost_pico": cost_pico,
        "charged_cost_pico": if explain_only { "0" } else { cost_pico },
        "cost_pico": if explain_only { "0" } else { cost_pico },
        "elapsed_ms": 14.2,
        "plan_summary": format!("Gear {gear} on 'incident' | FOLLOW [affects_ci -> ci AS ci] | est. {cost_pico} pico"),
        "follow_hops": [
            {
                "depth": 1,
                "from_alias": "_root",
                "relation": "affects_ci",
                "target_schema": "ci",
                "alias": "ci",
                "via_field": "ci_ref",
                "cardinality": "many_to_one"
            }
        ],
        "columns": [
            {"name": "id", "is_inferred": false, "origin": "verbatim"},
            {"name": "title", "is_inferred": false, "origin": "asserted"},
            {"name": "risk_note", "is_inferred": gear == 2, "origin": if gear == 2 { "inferred" } else { "asserted" }}
        ],
        "rows": if explain_only {
            json!([])
        } else {
            json!([
                {
                    "provenance": "asserted",
                    "cells": [
                        {"value": "inc-101", "origin": "verbatim"},
                        {"value": "Checkout 503 spike", "origin": "asserted"},
                        {"value": "Pool exhaustion", "origin": if gear == 2 { "inferred" } else { "asserted" }, "confidence": if gear == 2 { json!(0.92) } else { Value::Null }}
                    ]
                }
            ])
        }
    })
}

#[test]
fn ql_gear1_default_and_explain_work_in_both_cloud_and_canvas_modes() {
    let server = spawn_mock(|req| match req.target.as_str() {
        "/v1/enscriveql" | "/api/canvas/enscriveql" => (200, ql_sample_response(1, false, "0")),
        "/v1/enscriveql/explain" | "/api/canvas/enscriveql/explain" => {
            (200, ql_sample_response(1, true, "0"))
        }
        other => (404, json!({"error": format!("unexpected path {other}")})),
    });

    // 1) Cloud /v1 via --api-url (defaults to Gear 1, allow_infer: false)
    let out = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "test-key",
            "ql",
            "SELECT id, title FROM incident LIMIT 10",
            "--env",
            "stage",
        ])
        .output()
        .expect("run ql cloud");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("GEAR 1"), "stdout:\n{stdout}");
    assert!(stdout.contains("0 pico"), "stdout:\n{stdout}");
    assert!(stdout.contains("[V] inc-101"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("[A] Checkout 503 spike"),
        "stdout:\n{stdout}"
    );

    // 2) Local Canvas Studio via --canvas-url (no API key needed) + --explain
    let out_canvas = Command::new(binary())
        .args([
            "ql",
            "--canvas-url",
            &server.base_url,
            "--explain",
            "SELECT id, title FROM incident LIMIT 10",
        ])
        .env_remove("ENSCRIVE_API_KEY")
        .output()
        .expect("run ql canvas explain");
    assert!(
        out_canvas.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_canvas.stderr)
    );
    let stdout_canvas = String::from_utf8_lossy(&out_canvas.stdout);
    assert!(
        stdout_canvas.contains("EXPLAIN") && stdout_canvas.contains("0 pico"),
        "stdout:\n{stdout_canvas}"
    );

    // Inspect captured requests
    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].target, "/v1/enscriveql");
    assert_eq!(
        reqs[0].headers.get("x-api-key").map(String::as_str),
        Some("test-key")
    );
    assert_eq!(
        reqs[0]
            .headers
            .get("x-enscrive-environment")
            .map(String::as_str),
        Some("stage")
    );
    let body0: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(body0["allow_infer"], false);

    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].target, "/api/canvas/enscriveql/explain");
    assert!(
        !reqs[1].headers.contains_key("x-api-key"),
        "canvas mode must not require or send empty X-API-Key"
    );
}

#[test]
fn ql_allow_infer_forwards_deterministic_sha256_idempotency_key_and_handles_402() {
    let server = spawn_mock(|req| {
        let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
        if body["allow_infer"] == true {
            (200, ql_sample_response(2, false, "15000000"))
        } else {
            (
                402,
                json!({
                    "error": "infer_requires_opt_in",
                    "estimated_cost_pico": 15000000,
                    "message": "Query contains INFER(...) which requires allow_infer: true"
                }),
            )
        }
    });

    // Without --allow-infer -> server returns 402 -> CLI exits 5 (ConfirmationRequired)
    let out_402 = Command::new(binary())
        .args([
            "ql",
            "--canvas-url",
            &server.base_url,
            "SELECT id, INFER('root cause') FROM incident LIMIT 5",
        ])
        .output()
        .expect("run ql 402");
    assert_eq!(out_402.status.code(), Some(5));
    let stderr_402 = String::from_utf8_lossy(&out_402.stderr);
    assert!(
        stderr_402.contains("--explain") && stderr_402.contains("--allow-infer"),
        "stderr:\n{stderr_402}"
    );

    // With --allow-infer twice on same env -> deterministic identical Idempotency-Key
    for _ in 0..2 {
        let out = Command::new(binary())
            .args([
                "ql",
                "--canvas-url",
                &server.base_url,
                "--allow-infer",
                "--env",
                "prod",
                "SELECT id, INFER('root cause') FROM incident LIMIT 5",
            ])
            .output()
            .expect("run ql allow-infer");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("GEAR 2"), "stdout:\n{stdout}");
        assert!(
            stdout.contains("[I 92%] Pool exhaustion"),
            "stdout:\n{stdout}"
        );
    }

    // With explicit --idempotency-key -> forwards verbatim
    let out_explicit = Command::new(binary())
        .args([
            "ql",
            "--canvas-url",
            &server.base_url,
            "--allow-infer",
            "--idempotency-key",
            "custom-idem-123",
            "--json",
            "SELECT id, INFER('root cause') FROM incident LIMIT 5",
        ])
        .output()
        .expect("run ql explicit idem");
    assert!(out_explicit.status.success());
    let parsed_json: Value =
        serde_json::from_slice(&out_explicit.stdout).expect("--json must output pure valid JSON");
    assert_eq!(parsed_json["gear"], 2);

    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    let key1 = reqs[1].headers.get("idempotency-key").expect("auto key 1");
    let key2 = reqs[2].headers.get("idempotency-key").expect("auto key 2");
    assert_eq!(key1, key2, "auto-generated key must be deterministic");
    assert!(key1.starts_with("eql-") && key1.len() == 68);
    assert_eq!(
        reqs[3].headers.get("idempotency-key").map(String::as_str),
        Some("custom-idem-123")
    );
}

#[test]
fn env_commands_promote_rollback_and_clone_twin_guardrails() {
    let server = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/v1/environments") => (
            200,
            json!({
                "environments": [
                    {"slug": "dev", "name": "Development", "protected": false, "requires_approval": false, "promotion_target": "test", "manifest_sha": "1111aaaa2222bbbb"},
                    {"slug": "prod", "name": "Production", "protected": true, "requires_approval": true, "promotion_target": null, "manifest_sha": "9999ffff8888eeee"}
                ]
            }),
        ),
        ("POST", "/v1/environments") => (
            200,
            json!({
                "environment": {
                    "slug": "uat",
                    "name": "User Acceptance",
                    "protected": true,
                    "requires_approval": true,
                    "promotion_target": "stage",
                    "manifest_sha": "aaaa1111bbbb"
                }
            }),
        ),
        ("GET", t) if t.starts_with("/v1/environments/diff?") => (
            200,
            json!({
                "from_manifest_sha": "1111aaaa",
                "to_manifest_sha": "9999ffff",
                "changes": [
                    {"action": "added", "kind": "workflow", "id": "wf-cab-release", "summary": "New CAB gate"}
                ]
            }),
        ),
        ("POST", "/v1/environments/promote") => (
            200,
            json!({
                "promotion": {
                    "id": "promo-77",
                    "from": "stage",
                    "to": "prod",
                    "status": "awaiting_approval",
                    "manifest_sha": "deadbeef1234",
                    "gates": [
                        {"name": "base_lock_integrity", "verdict": "pass", "message": "ok"},
                        {"name": "relation_graph_integrity", "verdict": "pass", "message": "ok"},
                        {"name": "hook_dry_run", "verdict": "pass", "message": "ok"},
                        {"name": "workflow_validation", "verdict": "pass", "message": "ok"},
                        {"name": "approval_gate", "verdict": "pending", "message": "CAB required"}
                    ]
                }
            }),
        ),
        ("POST", "/v1/environments/promotions/promo-77/approve") => (
            200,
            json!({
                "promotion": {
                    "id": "promo-77",
                    "from": "stage",
                    "to": "prod",
                    "status": "promoted",
                    "manifest_sha": "deadbeef1234",
                    "gates": [
                        {"name": "approval_gate", "verdict": "pass", "message": "approved"}
                    ]
                }
            }),
        ),
        ("POST", "/v1/environments/prod/rollback") => (
            200,
            json!({
                "rollback": {
                    "status": "rolled_back",
                    "previous_manifest_sha": "deadbeef1234",
                    "restored_manifest_sha": "9999ffff8888"
                }
            }),
        ),
        ("POST", "/v1/environments/clone-twin") => {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let gear = body["gear"].as_u64().unwrap_or(1);
            (
                200,
                json!({
                    "gear": gear,
                    "generated_count": body["count"],
                    "cost_pico": if gear == 2 { "25000000" } else { "0" },
                    "attestation": {
                        "sha256": "f00dbabe12345678",
                        "pii_gate_passed": true,
                        "k_min": body["k_min"],
                        "min_nndr_distance": 0.3821,
                        "rejected_count": 1
                    }
                }),
            )
        }
        other => (404, json!({"error": format!("unexpected {other:?}")})),
    });

    // 1) env list
    let list_out = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "list",
        ])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    assert!(String::from_utf8_lossy(&list_out.stdout).contains("1111aaaa2222"));

    // 2) env create
    let create_out = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "create",
            "uat",
            "--name",
            "User Acceptance",
            "--promotion-target",
            "stage",
            "--protected",
            "--requires-approval",
        ])
        .output()
        .unwrap();
    assert!(create_out.status.success());

    // 3) env diff
    let diff_out = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "diff",
            "dev",
            "prod",
        ])
        .output()
        .unwrap();
    assert!(diff_out.status.success());
    assert!(String::from_utf8_lossy(&diff_out.stdout).contains("wf-cab-release"));

    // 4) env promote + approve
    let promo_out = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "promote",
            "stage",
            "prod",
        ])
        .output()
        .unwrap();
    assert!(promo_out.status.success());
    let promo_stdout = String::from_utf8_lossy(&promo_out.stdout);
    assert!(promo_stdout.contains("CI Gate Verdicts (5)"));
    assert!(promo_stdout.contains("enscrive env promote stage prod --approve promo-77"));

    let approve_out = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "promote",
            "stage",
            "prod",
            "--approve",
            "promo-77",
        ])
        .output()
        .unwrap();
    assert!(approve_out.status.success());
    assert!(String::from_utf8_lossy(&approve_out.stdout).contains("[PROMOTED]"));

    // 5) env rollback
    let rb_out = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "rollback",
            "prod",
            "promo-77",
        ])
        .output()
        .unwrap();
    assert!(rb_out.status.success());
    assert!(String::from_utf8_lossy(&rb_out.stdout).contains("9999ffff8888"));

    // 6) env clone-twin default Gear 1 (0 pico)
    let g1_out = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "clone-twin",
            "prod",
            "dev",
        ])
        .output()
        .unwrap();
    assert!(g1_out.status.success());
    let g1_stdout = String::from_utf8_lossy(&g1_out.stdout);
    assert!(g1_stdout.contains("SanitizationAttestation"));
    assert!(g1_stdout.contains("f00dbabe12345678"));
    assert!(g1_stdout.contains("pii_gate_passed:   PASSED"));
    assert!(g1_stdout.contains("min_nndr_distance: 0.3821"));

    // 7) env clone-twin --gear 2 WITHOUT --allow-metered MUST FAIL CLOSED with ZERO HTTP request
    let before_count = server.captured.lock().unwrap().len();
    let g2_blocked = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "clone-twin",
            "prod",
            "dev",
            "--gear",
            "2",
        ])
        .output()
        .unwrap();
    assert_eq!(g2_blocked.status.code(), Some(5));
    assert_eq!(
        server.captured.lock().unwrap().len(),
        before_count,
        "Gear 2 without --allow-metered must never send an HTTP request"
    );

    // 8) env clone-twin --gear 2 WITH --allow-metered forwards deterministic Idempotency-Key
    let g2_ok = Command::new(binary())
        .args([
            "--api-url",
            &server.base_url,
            "--api-key",
            "k",
            "env",
            "clone-twin",
            "prod",
            "dev",
            "--gear",
            "2",
            "--k-min",
            "12",
            "--count",
            "40",
            "--allow-metered",
        ])
        .output()
        .unwrap();
    assert!(g2_ok.status.success());
    let reqs = server.captured.lock().unwrap();
    let last_req = reqs.last().unwrap();
    assert_eq!(last_req.target, "/v1/environments/clone-twin");
    let idem = last_req
        .headers
        .get("idempotency-key")
        .expect("Gear 2 clone-twin must include Idempotency-Key");
    assert!(idem.starts_with("twin-") && idem.len() == 69);
    let body: Value = serde_json::from_str(&last_req.body).unwrap();
    assert_eq!(body["gear"], 2);
    assert_eq!(body["k_min"], 12);
    assert_eq!(body["count"], 40);
    assert_eq!(body["allow_metered"], true);
}

#[test]
fn pack_list_export_and_import_roundtrip() {
    let server = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/api/canvas/packs") => (
            200,
            json!({
                "packs": [
                    {
                        "id": "itsm",
                        "name": "ITSM & CMDB",
                        "origin_tier": "enscrive_base",
                        "version": "1.0.0",
                        "schema_count": 6,
                        "record_count": 14,
                        "owner": "Enscrive Core"
                    }
                ]
            }),
        ),
        ("GET", "/api/canvas/packs/itsm/export") => (
            200,
            json!({
                "format": "enscrive-domain-pack-bundle/v1",
                "pack": {"id": "itsm", "name": "ITSM & CMDB"},
                "schemas": [{"id": "incident"}, {"id": "ci"}],
                "hooks": [{"id": "hook-sev1"}],
                "workflows": [{"id": "wf-sev1"}]
            }),
        ),
        ("POST", "/api/canvas/packs/import") => (
            200,
            json!({
                "status": "imported",
                "pack_id": "itsm",
                "schemas_imported": 2,
                "hooks_imported": 1,
                "workflows_imported": 1
            }),
        ),
        other => (404, json!({"error": format!("unexpected {other:?}")})),
    });

    let dir = tempfile::tempdir().unwrap();
    let out_file = dir.path().join("itsm-pack.json");

    // 1) pack list
    let list_out = Command::new(binary())
        .args(["pack", "list", "--canvas-url", &server.base_url])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    assert!(String::from_utf8_lossy(&list_out.stdout).contains("enscrive_base"));

    // 2) pack export --out
    let exp_out = Command::new(binary())
        .args([
            "pack",
            "export",
            "itsm",
            "--out",
            out_file.to_str().unwrap(),
            "--canvas-url",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(exp_out.status.success());
    assert!(out_file.exists());
    let exported_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(exported_json["format"], "enscrive-domain-pack-bundle/v1");

    // 3) pack import <file>
    let imp_out = Command::new(binary())
        .args([
            "pack",
            "import",
            out_file.to_str().unwrap(),
            "--canvas-url",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(imp_out.status.success());
    let imp_stdout = String::from_utf8_lossy(&imp_out.stdout);
    assert!(imp_stdout.contains("Domain Pack Imported [IMPORTED]"));

    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs[2].target, "/api/canvas/packs/import");
    let imported_body: Value = serde_json::from_str(&reqs[2].body).unwrap();
    assert_eq!(imported_body["pack"]["id"], "itsm");
}

#[test]
fn workflow_list_run_runs_approve_and_reject() {
    let server = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/api/canvas/workflows") => (
            200,
            json!({
                "workflows": [
                    {
                        "id": "wf-sev1-incident-response",
                        "name": "SEV-1 Incident Response",
                        "origin_tier": "enscrive_base",
                        "enabled": true,
                        "nodes": [{}, {}, {}],
                        "edges": [{}, {}]
                    }
                ]
            }),
        ),
        ("POST", "/api/canvas/workflows/wf-sev1-incident-response/run") => (
            200,
            json!({
                "run": {
                    "id": "wfr-555",
                    "workflow_id": "wf-sev1-incident-response",
                    "status": "awaiting_approval",
                    "current_node_id": "n-approve",
                    "approver_role": "Incident Commander",
                    "approval_prompt": "Approve failover?",
                    "step_traces": [
                        {"step_index": 1, "status": "completed", "node_kind": "trigger", "node_label": "Incident Write", "elapsed_us": 4, "message": "Triggered"}
                    ]
                }
            }),
        ),
        ("GET", "/api/canvas/workflow-runs") => (
            200,
            json!({
                "runs": [
                    {"id": "wfr-555", "workflow_id": "wf-sev1-incident-response", "status": "awaiting_approval", "current_node_id": "n-approve", "started_at": "2026-12-07T17:00:00Z", "step_traces": [{}]}
                ]
            }),
        ),
        ("POST", "/api/canvas/workflow-runs/wfr-555/approve") => (
            200,
            json!({
                "run": {
                    "id": "wfr-555",
                    "workflow_id": "wf-sev1-incident-response",
                    "status": "completed",
                    "current_node_id": "n-notify",
                    "step_traces": [
                        {"step_index": 1, "status": "completed", "node_kind": "trigger", "node_label": "Incident Write", "elapsed_us": 4, "message": "Triggered"},
                        {"step_index": 2, "status": "completed", "node_kind": "approval", "node_label": "IC Gate", "elapsed_us": 12, "message": "Approved"}
                    ]
                }
            }),
        ),
        ("POST", "/api/canvas/workflow-runs/wfr-555/reject") => (
            200,
            json!({
                "run": {
                    "id": "wfr-555",
                    "workflow_id": "wf-sev1-incident-response",
                    "status": "rejected",
                    "current_node_id": "n-approve",
                    "step_traces": []
                }
            }),
        ),
        other => (404, json!({"error": format!("unexpected {other:?}")})),
    });

    // 1) workflow list
    let list_out = Command::new(binary())
        .args(["workflow", "list", "--canvas-url", &server.base_url])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    assert!(String::from_utf8_lossy(&list_out.stdout).contains("wf-sev1-incident-response"));

    // 2) workflow run --payload
    let run_out = Command::new(binary())
        .args([
            "workflow",
            "run",
            "wf-sev1-incident-response",
            "--payload",
            r#"{"severity":"SEV-1"}"#,
            "--canvas-url",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(run_out.status.success());
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(run_stdout.contains("AWAITING APPROVAL"));
    assert!(run_stdout.contains("enscrive workflow approve wfr-555 --canvas"));

    // 3) workflow runs
    let runs_out = Command::new(binary())
        .args(["workflow", "runs", "--canvas-url", &server.base_url])
        .output()
        .unwrap();
    assert!(runs_out.status.success());
    assert!(String::from_utf8_lossy(&runs_out.stdout).contains("wfr-555"));

    // 4) workflow approve
    let approve_out = Command::new(binary())
        .args([
            "workflow",
            "approve",
            "wfr-555",
            "--actor",
            "oncall-ic",
            "--canvas-url",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(approve_out.status.success());
    assert!(String::from_utf8_lossy(&approve_out.stdout).contains("[COMPLETED]"));

    // 5) workflow reject
    let reject_out = Command::new(binary())
        .args([
            "workflow",
            "reject",
            "wfr-555",
            "--note",
            "maintenance window closed",
            "--canvas-url",
            &server.base_url,
        ])
        .output()
        .unwrap();
    assert!(reject_out.status.success());
    assert!(String::from_utf8_lossy(&reject_out.stdout).contains("[REJECTED]"));

    let reqs = server.captured.lock().unwrap();
    let run_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(run_body["payload"]["severity"], "SEV-1");
}

#[test]
fn output_json_envelope_purity_and_api_url_env_and_promote_reject() {
    let server = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/v1/enscriveql") => (200, ql_sample_response(1, false, "0")),
        ("GET", "/v1/environments") => (200, json!({"environments": []})),
        ("POST", "/v1/environments/promotions/promo-9/reject") => (
            200,
            json!({
                "promotion": {
                    "id": "promo-9",
                    "from": "stage",
                    "to": "prod",
                    "status": "rejected",
                    "manifest_sha": "abc",
                    "gates": []
                }
            }),
        ),
        ("GET", "/v1/packs/itsm/export") => (
            200,
            json!({"format": "enscrive-domain-pack-bundle/v1", "pack": {"id": "itsm"}}),
        ),
        ("GET", "/v1/workflows") => (200, json!({"workflows": []})),
        other => (404, json!({"error": format!("unexpected {other:?}")})),
    });

    // Global --output json uses CliResponse envelope and honors ENSCRIVE_API_URL
    for tail in [
        vec!["ql", "SELECT id FROM incident"],
        vec!["env", "list"],
        vec!["env", "promote", "stage", "prod", "--reject", "promo-9"],
        vec!["pack", "export", "itsm"],
        vec!["workflow", "list"],
    ] {
        let out = Command::new(binary())
            .args(["--output", "json", "--api-key", "env-key"])
            .args(&tail)
            .env("ENSCRIVE_API_URL", &server.base_url)
            .env_remove("ENSCRIVE_BASE_URL")
            .output()
            .expect("run command in --output json mode");
        assert!(
            out.status.success(),
            "cmd {:?} failed: {}",
            tail,
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "cmd {:?} emitted impure JSON ({e}): {}",
                tail,
                String::from_utf8_lossy(&out.stdout)
            )
        });
        assert_eq!(
            parsed["ok"], true,
            "cmd {:?} must emit ok:true envelope",
            tail
        );
        assert!(
            parsed.get("data").is_some(),
            "cmd {:?} must include data",
            tail
        );
    }

    // pack export without --out in human mode prints pure bundle JSON to stdout
    let stdout_export = Command::new(binary())
        .args(["--api-key", "env-key", "pack", "export", "itsm"])
        .env("ENSCRIVE_API_URL", &server.base_url)
        .env_remove("ENSCRIVE_BASE_URL")
        .output()
        .expect("run pack export to stdout");
    assert!(stdout_export.status.success());
    let bundle: Value = serde_json::from_slice(&stdout_export.stdout)
        .expect("pack export to stdout must be valid JSON");
    assert_eq!(bundle["pack"]["id"], "itsm");
}
