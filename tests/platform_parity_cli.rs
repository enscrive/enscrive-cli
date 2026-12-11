//! End-to-end binary & mock-HTTP integration tests for platform parity commands:
//! - `enscrive derive`
//! - `enscrive solidify <RECORD_ID>`
//! - `enscrive tag-assertion <RECORD_ID> --quote <TEXT>`
//! - `enscrive analog verify`
//! - `enscrive isolation drill`
//! - `enscrive north-star assemble` / `enscrive north-star show`

use std::collections::HashMap;
use std::fs;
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
                400 => "Bad Request",
                403 => "Forbidden",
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

fn sample_isolation_drill_response(all_passed: bool) -> Value {
    json!({
        "drill": {
            "drill_id": "drill-20261211-01",
            "executed_at": "2026-12-11T04:30:00Z",
            "passed": all_passed,
            "tenant_a": "tenant-enscrive-alpha",
            "tenant_b": "tenant-meridian-beta",
            "tenant_a_lancedb_dir": "/var/lib/enscrive/tenants/tenant-enscrive-alpha/lancedb",
            "tenant_b_lancedb_dir": "/var/lib/enscrive/tenants/tenant-meridian-beta/lancedb",
            "tenant_a_bytes": 4096,
            "tenant_b_bytes": 1024,
            "tenant_a_hourly_pico": "1200000",
            "tenant_b_hourly_pico": "300000",
            "canary_file": "canary-vector.manifest.json",
            "canary_sha256": "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff66667777888899990000",
            "receipt_sha256": "1111222233334444555566667777888899990000aaaabbbbccccddddeeeeffff",
            "probes": [
                {
                    "name": "tenant_a_owner_read_canary",
                    "expected_status": "200 OK",
                    "actual_status": "200 OK",
                    "passed": true,
                    "detail": "owner tenant reads own canary vector manifest"
                },
                {
                    "name": "tenant_b_direct_cross_tenant_read",
                    "expected_status": "403 CrossTenantDenied",
                    "actual_status": "403 CrossTenantDenied",
                    "passed": true,
                    "detail": "direct cross-tenant read rejected fail-closed"
                },
                {
                    "name": "tenant_b_dotdot_traversal_escape",
                    "expected_status": "403 CrossTenantDenied",
                    "actual_status": "403 CrossTenantDenied",
                    "passed": true,
                    "detail": "../../tenant-enscrive-alpha escape blocked"
                },
                {
                    "name": "tenant_b_symlink_escape_probe",
                    "expected_status": "403 CrossTenantDenied",
                    "actual_status": if all_passed { "403 CrossTenantDenied" } else { "200 OK" },
                    "passed": all_passed,
                    "detail": "symlink jail escape blocked"
                },
                {
                    "name": "tenant_b_cross_tenant_write_probe",
                    "expected_status": "403 CrossTenantDenied",
                    "actual_status": "403 CrossTenantDenied",
                    "passed": true,
                    "detail": "cross-tenant write attempt rejected"
                }
            ]
        }
    })
}

#[test]
fn derive_text_and_file_modes_verify_wire_contract_provenance_and_exact_pico() {
    let server = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/api/canvas/derive") => (
            200,
            json!({
                "assertions_gathered": [
                    {
                        "assertion_id": "asrt-001",
                        "source_kind": "text_span",
                        "source_id": "note",
                        "byte_start": 0,
                        "byte_end": 41,
                        "quote": "SEV-1 checkout outage impacting edge-gw-1",
                        "value_text": "SEV-1 checkout outage impacting edge-gw-1"
                    },
                    {
                        "assertion_id": "asrt-002",
                        "source_kind": "record_field",
                        "source_id": "ci-edge-gw-1.owner",
                        "source_record_id": "ci-edge-gw-1",
                        "source_schema_id": "ci",
                        "source_field": "owner",
                        "quote": "edge-platform",
                        "value_text": "edge-platform"
                    }
                ],
                "prose_span_count": 1,
                "record_field_count": 1,
                "matched_records": [
                    {
                        "record_id": "inc-77",
                        "schema_id": "incident",
                        "title": "Edge Gateway 503",
                        "status": "active",
                        "similarity_score": 0.91,
                        "matched_assertion_quote": "SEV-1 checkout outage impacting edge-gw-1",
                        "matched_byte_start": 0,
                        "matched_byte_end": 41,
                        "reason": "cosine+lexical"
                    }
                ],
                "candidates_evaluated": [
                    {
                        "schema_id": "incident",
                        "schema_title": "Incident",
                        "pack": "itsm",
                        "cue_hits": 2,
                        "keyword_hits": 3,
                        "fields_coalesced": 3,
                        "total_fields": 4,
                        "required_fields_met": 2,
                        "required_fields_total": 2,
                        "coverage_pct": 75.0,
                        "confidence": 0.94,
                        "materialized": true,
                        "draft_record_id": "draft-inc-404"
                    }
                ],
                "draft_records": [
                    {
                        "id": "draft-inc-404",
                        "schema_id": "incident",
                        "status": "draft",
                        "data": {
                            "title": "SEV-1 checkout outage",
                            "severity": "sev1",
                            "owner": "edge-platform"
                        }
                    }
                ],
                "field_provenance_by_record": {
                    "draft-inc-404": [
                        {
                            "field": "severity",
                            "value": "sev1",
                            "source_kind": "text_span",
                            "source_id": "note",
                            "byte_start": 0,
                            "byte_end": 5,
                            "quote": "SEV-1"
                        },
                        {
                            "field": "owner",
                            "value": "edge-platform",
                            "source_kind": "record_field",
                            "source_id": "ci-edge-gw-1.owner",
                            "quote": "edge-platform"
                        }
                    ]
                },
                "source_agent": "claude-code",
                "billed_pico": "2500000000",
                "billed_usd": "$0.002500",
                "ledger_tx_id": "tx-derive-1",
                "cost": {
                    "chain_verified": true,
                    "drift_pico": 0
                }
            }),
        ),
        other => (404, json!({"error": format!("unexpected {other:?}")})),
    });

    // 1) --text + repeatable --related + --agent (auto-match schemas)
    let out = Command::new(binary())
        .args([
            "derive",
            "--text",
            "SEV-1 checkout outage impacting edge-gw-1",
            "--related",
            "ci-edge-gw-1",
            "--related",
            "inc-77",
            "--agent",
            "claude-code",
            "--canvas",
            &server.base_url,
        ])
        .env_remove("ENSCRIVE_API_KEY")
        .output()
        .expect("run derive");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("[0..41B]"), "stdout:\n{stdout}");
    assert!(stdout.contains("inc-77"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("[DRAFT] draft-inc-404"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("<- note [0..5B]"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("<- rec:ci-edge-gw-1.owner"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("2500000000 p$ ($0.002500)"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("VERIFIED (drift: 0 p$)"),
        "stdout:\n{stdout}"
    );

    // 2) --file + pinned --schema + --dry-run + --json
    let tmp = tempfile::tempdir().unwrap();
    let note_file = tmp.path().join("note.md");
    fs::write(&note_file, "Release v2.4 signed off by security team.").unwrap();
    let out_file = Command::new(binary())
        .args([
            "derive",
            "--file",
            note_file.to_str().unwrap(),
            "--schema",
            "release-signoff",
            "--agent",
            "codex",
            "--dry-run",
            "--canvas",
            &server.base_url,
            "--json",
        ])
        .output()
        .expect("run derive --file");
    assert!(out_file.status.success());
    let parsed: Value = serde_json::from_slice(&out_file.stdout).expect("pure JSON");
    assert_eq!(parsed["billed_pico"], "2500000000");

    // 3) Missing both --text/--file and --related fails closed before HTTP
    let before = server.captured.lock().unwrap().len();
    let out_empty = Command::new(binary())
        .args(["derive", "--canvas", &server.base_url])
        .output()
        .expect("run derive empty");
    assert_eq!(out_empty.status.code(), Some(3));
    assert_eq!(server.captured.lock().unwrap().len(), before);

    // Inspect captured payloads
    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let body0: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(body0["auto_match_schemas"], true);
    assert!(body0.get("target_schema_id").is_none());
    assert_eq!(
        body0["source_record_ids"],
        json!(["ci-edge-gw-1", "inc-77"])
    );
    assert_eq!(body0["source_agent"], "claude-code");
    assert_eq!(body0["auto_persist_drafts"], true);

    let body1: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(body1["text"], "Release v2.4 signed off by security team.");
    assert_eq!(body1["target_schema_id"], "release-signoff");
    assert_eq!(body1["auto_match_schemas"], false);
    assert_eq!(body1["source_agent"], "codex");
    assert_eq!(body1["auto_persist_drafts"], false);
}

#[test]
fn solidify_and_tag_assertion_verify_wire_contracts_and_guards() {
    let server = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/api/canvas/records/draft-inc-404/solidify") => (
            200,
            json!({
                "solidified": true,
                "already_active": false,
                "record": {
                    "id": "draft-inc-404",
                    "schema_id": "incident",
                    "status": "active",
                    "updated_at": "2026-12-11T04:40:00Z",
                    "data": {"title": "SEV-1 checkout outage"}
                },
                "workflows_triggered": [
                    {
                        "id": "wfr-9001",
                        "workflow_id": "wf-sev1-incident-response",
                        "status": "completed"
                    }
                ],
                "workflow_events": [
                    {"event": "record.solidified", "record_id": "draft-inc-404"}
                ],
                "ledger_tx_id": "tx-solidify-404",
                "upstream_synced": false
            }),
        ),
        ("POST", "/api/canvas/records/inc-77/tag-assertion") => (
            200,
            json!({
                "tagged": true,
                "assertion_id": "asrt-tag-88",
                "record": {
                    "id": "inc-77",
                    "schema_id": "incident",
                    "status": "active",
                    "assertion_ids": ["asrt-prev-1", "asrt-tag-88"],
                    "data": {}
                }
            }),
        ),
        other => (404, json!({"error": format!("unexpected {other:?}")})),
    });

    // 1) solidify
    let sol = Command::new(binary())
        .args([
            "solidify",
            "draft-inc-404",
            "--canvas",
            &server.base_url,
            "--role",
            "operator",
        ])
        .output()
        .expect("run solidify");
    assert!(
        sol.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sol.stderr)
    );
    let sol_out = String::from_utf8_lossy(&sol.stdout);
    assert!(sol_out.contains("draft -> active"), "stdout:\n{sol_out}");
    assert!(sol_out.contains("wfr-9001"), "stdout:\n{sol_out}");
    assert!(
        sol_out.contains("wf-sev1-incident-response"),
        "stdout:\n{sol_out}"
    );
    assert!(sol_out.contains("tx-solidify-404"), "stdout:\n{sol_out}");

    // 2) solidify path-traversal guard (zero HTTP requests)
    let bad_sol = Command::new(binary())
        .args(["solidify", "../escape", "--canvas", &server.base_url])
        .output()
        .expect("run bad solidify");
    assert_eq!(bad_sol.status.code(), Some(3));

    // 3) tag-assertion
    let tag = Command::new(binary())
        .args([
            "tag-assertion",
            "inc-77",
            "--quote",
            "Primary pool saturated at 04:12 UTC",
            "--byte-start",
            "12",
            "--byte-end",
            "47",
            "--agent",
            "agy",
            "--field-hint",
            "root_cause",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run tag-assertion");
    assert!(
        tag.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&tag.stderr)
    );
    let tag_out = String::from_utf8_lossy(&tag.stdout);
    assert!(tag_out.contains("Assertion TAGGED"), "stdout:\n{tag_out}");
    assert!(tag_out.contains("asrt-tag-88"), "stdout:\n{tag_out}");
    assert!(
        tag_out.contains("Tagged Assertions: 2"),
        "stdout:\n{tag_out}"
    );

    // 4) tag-assertion --output json envelope purity
    let tag_env = Command::new(binary())
        .args([
            "--output",
            "json",
            "tag-assertion",
            "inc-77",
            "--quote",
            "Envelope test quote",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run tag-assertion envelope json");
    assert!(tag_env.status.success());
    let env_json: Value = serde_json::from_slice(&tag_env.stdout).expect("envelope JSON");
    assert_eq!(env_json["ok"], true);
    assert_eq!(env_json["command"], "tag-assertion");
    assert_eq!(env_json["data"]["assertion_id"], "asrt-tag-88");

    // Verify captured HTTP calls
    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        reqs[0].headers.get("x-enscrive-role").map(String::as_str),
        Some("operator")
    );
    let tag_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(tag_body["quote"], "Primary pool saturated at 04:12 UTC");
    assert_eq!(tag_body["byte_start"], 12);
    assert_eq!(tag_body["byte_end"], 47);
    assert_eq!(tag_body["source_agent"], "agy");
    assert_eq!(tag_body["field_hint"], "root_cause");
}

#[test]
fn analog_verify_reports_oracle_freeze_digests_zero_drift_and_fails_on_drift() {
    let drift_mode = Arc::new(Mutex::new(false));
    let drift_flag = Arc::clone(&drift_mode);
    let server = spawn_mock(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/api/canvas/ledger/python-analog") => {
                let drifted = *drift_flag.lock().unwrap();
                (
                    200,
                    json!({
                        "mode": "python_oracle_verified",
                        "freeze_sha256_valid": true,
                        "files_verified": 14,
                        "files_total": 14,
                        "machine_count": 6,
                        "machines_loaded": ["wallet", "meter", "rent", "grant", "refund", "chain"],
                        "tx_count": 28,
                        "drift_pico": if drifted { 7 } else { 0 },
                        "drift_pico_str": if drifted { "7" } else { "0" },
                        "exact_conservation_ok": !drifted,
                        "sha256_chain_ok": true,
                        "disk_rent_fraction_ok": true,
                        "room_core_laws_ok": true,
                        "model_dir": "/opt/enscrive/model",
                        "python_version": "3.12.7",
                        "verified_at": "2026-12-11T04:50:00Z",
                        "details": if drifted { "balance drift 7 pico at seq 27" } else { "all 14 FREEZE.sha256 digests and 28 ledger txs verified with 0 p$ drift" }
                    }),
                )
            }
            other => (404, json!({"error": format!("unexpected {other:?}")})),
        },
    );

    // 1) Clean 0 p$ verification
    let ok = Command::new(binary())
        .args(["analog", "verify", "--canvas", &server.base_url])
        .output()
        .expect("run analog verify");
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(
        stdout.contains("PYTHON ORACLE VERIFIED"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("14/14 digests verified (VALID)"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("0 p$ (EXACT ZERO DRIFT)"),
        "stdout:\n{stdout}"
    );

    // 2) --json raw payload
    let ok_json = Command::new(binary())
        .args(["analog", "verify", "--canvas", &server.base_url, "--json"])
        .output()
        .expect("run analog verify --json");
    assert!(ok_json.status.success());
    let parsed: Value = serde_json::from_slice(&ok_json.stdout).expect("raw JSON");
    assert_eq!(parsed["files_verified"], 14);
    assert_eq!(parsed["drift_pico_str"], "0");

    // 3) Drift detected -> exits 3 (EXIT_LEDGER_DRIFT)
    *drift_mode.lock().unwrap() = true;
    let drifted = Command::new(binary())
        .args(["analog", "verify", "--canvas", &server.base_url])
        .output()
        .expect("run analog verify drift");
    assert_eq!(drifted.status.code(), Some(3));
    let drifted_out = String::from_utf8_lossy(&drifted.stdout);
    assert!(
        drifted_out.contains("[FAIL]") && drifted_out.contains("DRIFT DETECTED"),
        "stdout:\n{drifted_out}"
    );
}

#[test]
fn isolation_drill_handles_canonical_route_alias_fallback_and_probe_failure() {
    // 1) Canonical live enscrive-canvas route `/api/canvas/tenants/isolation-drill`
    let server_canonical = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/api/canvas/tenants/isolation-drill") => {
            (200, sample_isolation_drill_response(true))
        }
        other => (404, json!({"error": format!("unexpected {other:?}")})),
    });

    let out = Command::new(binary())
        .args([
            "isolation",
            "drill",
            "--tenant-a",
            "tenant-enscrive-alpha",
            "--tenant-b",
            "tenant-meridian-beta",
            "--canvas",
            &server_canonical.base_url,
        ])
        .output()
        .expect("run isolation drill");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("[PASS] (5/5 probes passed)"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("403 CrossTenantDenied"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("4096 bytes"), "stdout:\n{stdout}");
    assert!(stdout.contains("1024 bytes"), "stdout:\n{stdout}");
    let reqs = server_canonical.captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].target, "/api/canvas/tenants/isolation-drill");

    // 2) Fallback route `/api/canvas/isolation/drill` when canonical returns 404
    let server_alias = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/api/canvas/isolation/drill") => (200, sample_isolation_drill_response(true)),
        other => (404, json!({"error": format!("not found {other:?}")})),
    });

    let out_alias = Command::new(binary())
        .args([
            "isolation",
            "drill",
            "--canvas",
            &server_alias.base_url,
            "--json",
        ])
        .output()
        .expect("run isolation drill fallback");
    assert!(
        out_alias.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_alias.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out_alias.stdout).expect("raw JSON");
    assert_eq!(parsed["drill"]["passed"], true);
    assert_eq!(parsed["drill"]["probes"].as_array().unwrap().len(), 5);
    let alias_reqs = server_alias.captured.lock().unwrap();
    assert_eq!(alias_reqs.len(), 2);
    assert_eq!(alias_reqs[0].target, "/api/canvas/tenants/isolation-drill");
    assert_eq!(alias_reqs[1].target, "/api/canvas/isolation/drill");

    // 3) Failing probe exits non-zero (1)
    let server_fail = spawn_mock(|req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/api/canvas/tenants/isolation-drill") => {
            (200, sample_isolation_drill_response(false))
        }
        other => (404, json!({"error": format!("unexpected {other:?}")})),
    });
    let out_fail = Command::new(binary())
        .args(["isolation", "drill", "--canvas", &server_fail.base_url])
        .output()
        .expect("run failing isolation drill");
    assert_eq!(out_fail.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out_fail.stdout).contains("[FAIL] (4/5 probes passed)"),
        "stdout:\n{}",
        String::from_utf8_lossy(&out_fail.stdout)
    );
}

#[test]
fn north_star_assemble_and_show_verify_wire_contracts_and_filtering() {
    let charter_record = json!({
        "id": "north-star-cb-core",
        "schema_id": "code-north-star",
        "status": "active",
        "updated_at": "2026-12-11T04:55:00Z",
        "data": {
            "codebase_id": "cb-core",
            "title": "Enscrive Core North Star",
            "statement": "Unify memory, search, and deterministic picodollar metering.",
            "coverage_pct": 85.0,
            "pillars_json": [
                {
                    "id": "p-memory",
                    "order": 1,
                    "title": "Deterministic Memory & Search",
                    "claimed_nodes": ["enscrive-embed", "enscrive-developer"],
                    "mean_cosine": 0.8421,
                    "coverage_pct": 100.0
                },
                {
                    "id": "p-money",
                    "order": 2,
                    "title": "Exact Picodollar Metering",
                    "claimed_nodes": ["enscrive-money"],
                    "mean_cosine": 0.9102,
                    "coverage_pct": 70.0
                }
            ],
            "gaps_json": [],
            "unclaimed_proposals_json": []
        }
    });
    let charter_for_mock = charter_record.clone();

    let server = spawn_mock(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/api/canvas/north-star/assemble") => (
                200,
                json!({
                    "charter": charter_for_mock,
                    "lenses": [{"id": "lens-p-memory"}, {"id": "lens-p-money"}],
                    "alignment_metrics": {
                        "vector_backend": "enscrive-embed-live",
                        "clause_refinement_backend": "live-llm:openai/gpt-5",
                        "biographies_embedded": 3,
                        "mean_alignment": 0.8761
                    },
                    "metering": {
                        "billed_pico": "150000000",
                        "billed_usd": "$0.000150",
                        "billing_mode": "local_metered"
                    }
                }),
            ),
            ("GET", t) if t.starts_with("/api/canvas/records") => (
                200,
                json!({
                    "records": [
                        {
                            "id": "north-star-draft",
                            "schema_id": "code-north-star",
                            "status": "draft",
                            "updated_at": "2026-12-11T05:00:00Z",
                            "data": {"codebase_id": "cb-core", "title": "Draft Charter"}
                        },
                        charter_for_mock,
                        {
                            "id": "inc-1",
                            "schema_id": "incident",
                            "status": "active",
                            "updated_at": "2026-12-11T05:00:00Z",
                            "data": {}
                        }
                    ]
                }),
            ),
            other => (404, json!({"error": format!("unexpected {other:?}")})),
        },
    );

    // 1) north-star assemble --vision --codebase-id --refine-llm
    let assemble = Command::new(binary())
        .args([
            "north-star",
            "assemble",
            "--vision",
            "Unify memory, search, and deterministic picodollar metering.",
            "--codebase-id",
            "cb-core",
            "--refine-llm",
            "--canvas",
            &server.base_url,
        ])
        .output()
        .expect("run north-star assemble");
    assert!(
        assemble.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&assemble.stderr)
    );
    let assemble_out = String::from_utf8_lossy(&assemble.stdout);
    assert!(
        assemble_out.contains("Enscrive Core North Star"),
        "stdout:\n{assemble_out}"
    );
    assert!(
        assemble_out.contains("Deterministic Memory & Search"),
        "stdout:\n{assemble_out}"
    );
    assert!(
        assemble_out.contains("Compiled Pillar Lenses: 2"),
        "stdout:\n{assemble_out}"
    );
    assert!(
        assemble_out.contains("150000000 p$ ($0.000150)"),
        "stdout:\n{assemble_out}"
    );

    // 2) north-star assemble --vision-file --json
    let tmp = tempfile::tempdir().unwrap();
    let vfile = tmp.path().join("vision.txt");
    fs::write(
        &vfile,
        "Zero-trust memory across every developer workstation.",
    )
    .unwrap();
    let assemble_file = Command::new(binary())
        .args([
            "north-star",
            "assemble",
            "--vision-file",
            vfile.to_str().unwrap(),
            "--canvas",
            &server.base_url,
            "--json",
        ])
        .output()
        .expect("run north-star assemble --vision-file");
    assert!(assemble_file.status.success());
    let parsed_assemble: Value = serde_json::from_slice(&assemble_file.stdout).expect("raw JSON");
    assert_eq!(parsed_assemble["charter"]["id"], "north-star-cb-core");

    // 3) north-star show
    let show = Command::new(binary())
        .args(["north-star", "show", "--canvas", &server.base_url])
        .output()
        .expect("run north-star show");
    assert!(
        show.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let show_out = String::from_utf8_lossy(&show.stdout);
    assert!(
        show_out.contains("north-star-cb-core"),
        "stdout:\n{show_out}"
    );
    assert!(
        show_out.contains("Exact Picodollar Metering"),
        "stdout:\n{show_out}"
    );
    assert!(!show_out.contains("Draft Charter"), "stdout:\n{show_out}");

    // Verify captured HTTP contracts
    let reqs = server.captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let body0: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(
        body0["statement"],
        "Unify memory, search, and deterministic picodollar metering."
    );
    assert_eq!(body0["codebase_id"], "cb-core");
    assert_eq!(body0["use_frontier_llm"], true);

    let body1: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(
        body1["statement"],
        "Zero-trust memory across every developer workstation."
    );
    assert_eq!(body1["use_frontier_llm"], false);

    assert_eq!(reqs[2].method, "GET");
    assert!(reqs[2].target.starts_with("/api/canvas/records?"));
    assert!(reqs[2].target.contains("schema_id=code-north-star"));
    assert!(reqs[2].target.contains("status=active"));
}
