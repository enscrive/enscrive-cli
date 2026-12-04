//! End-to-end binary tests for `enscrive wallet playback` and `enscrive wallet verify`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_enscrive"))
}

fn clean_playback_json() -> Value {
    json!({
        "summary_only": false,
        "clean": true,
        "schema_version": "enscrive_ledger_playback_v1",
        "tenant_id": "11111111-1111-4111-8111-111111111111",
        "generated_at": "2026-12-04T00:00:00Z",
        "opening_balance_pico": "0",
        "final_balance_pico": "17250000000000",
        "wallet_balance_pico": "17250000000000",
        "total_credits_pico": "20000000000000",
        "total_debits_pico": "3000000000000",
        "total_refunds_pico": "250000000000",
        "total_clawbacks_pico": "0",
        "transaction_count": 3,
        "event_count": 1,
        "chain_ok": true,
        "conservation_ok": true,
        "disposition_ok": true,
        "anomaly_count": 0,
        "transactions": [
            {
                "id": "a0000000-0000-4000-8000-000000000001",
                "created_at": "2026-12-03T10:00:00Z",
                "transaction_type": "fund_lemonsqueezy",
                "reference_id": "order-1",
                "metering_event_id": null,
                "rate_card_version": null,
                "amount_pico": "20000000000000",
                "balance_after_pico": "20000000000000",
                "chain_ok": true
            },
            {
                "id": "a0000000-0000-4000-8000-000000000002",
                "created_at": "2026-12-03T11:00:00Z",
                "transaction_type": "debit_request",
                "reference_id": "metering:b0000000-0000-4000-8000-000000000001",
                "metering_event_id": "b0000000-0000-4000-8000-000000000001",
                "rate_card_version": "v2026-07-08",
                "amount_pico": "-3000000000000",
                "balance_after_pico": "17000000000000",
                "chain_ok": true
            },
            {
                "id": "a0000000-0000-4000-8000-000000000003",
                "created_at": "2026-12-03T12:00:00Z",
                "transaction_type": "refund",
                "reference_id": "refund:c3-1",
                "metering_event_id": null,
                "rate_card_version": "v2026-07-08",
                "amount_pico": "250000000000",
                "balance_after_pico": "17250000000000",
                "chain_ok": true
            }
        ],
        "events": [
            {
                "event_id": "b0000000-0000-4000-8000-000000000001",
                "event_type": "search.query.served",
                "endpoint": "/v1/search",
                "occurred_at": "2026-12-03T11:00:00Z",
                "disposition": "debited",
                "debit_count": 1,
                "paid_pico": "3000000000000"
            }
        ]
    })
}

fn empty_account_playback_json() -> Value {
    json!({
        "summary_only": false,
        "clean": true,
        "schema_version": "enscrive_ledger_playback_v1",
        "tenant_id": "22222222-2222-4222-8222-222222222222",
        "generated_at": "2026-12-04T00:00:00Z",
        "opening_balance_pico": "0",
        "final_balance_pico": "0",
        "wallet_balance_pico": "0",
        "total_credits_pico": "0",
        "total_debits_pico": "0",
        "total_refunds_pico": "0",
        "total_clawbacks_pico": "0",
        "transaction_count": 0,
        "event_count": 0,
        "chain_ok": true,
        "conservation_ok": true,
        "disposition_ok": true,
        "anomaly_count": 0,
        "transactions": [],
        "events": []
    })
}

fn spawn_playback_mock(playback_body: String, ratecard_version: String) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().unwrap().port();
    let ratecard_body = json!({
        "version": ratecard_version,
        "effective_from": "2026-07-08T00:00:00Z",
        "effective_to": null,
        "buckets": {},
        "byok": {},
        "storage": {},
        "subscriptions": {},
        "soft_stop": {},
        "hard_stop": {},
        "reasoning": {}
    })
    .to_string();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /v1/ratecard") {
                ratecard_body.as_bytes()
            } else {
                playback_body.as_bytes()
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
    });
    port
}

#[test]
fn offline_verify_valid_zero_drift_exits_zero_in_human_and_json_modes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proof_path = dir.path().join("clean.json");
    std::fs::write(
        &proof_path,
        serde_json::to_string_pretty(&clean_playback_json()).unwrap(),
    )
    .unwrap();

    // Human mode — zero network, zero API key, isolated XDG_CONFIG_HOME
    let human = Command::new(binary())
        .args(["wallet", "verify", "--file", proof_path.to_str().unwrap()])
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("ENSCRIVE_API_KEY")
        .env_remove("ENSCRIVE_PROFILE")
        .env_remove("ENSCRIVE_BASE_URL")
        .output()
        .expect("run wallet verify");
    assert_eq!(
        human.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(human_stdout.contains("0 picodollars drift"), "{human_stdout}");

    // --json mode — pure single JSON document
    let json_out = Command::new(binary())
        .args([
            "wallet",
            "verify",
            "--file",
            proof_path.to_str().unwrap(),
            "--json",
        ])
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("ENSCRIVE_API_KEY")
        .env_remove("ENSCRIVE_PROFILE")
        .env_remove("ENSCRIVE_BASE_URL")
        .output()
        .expect("run wallet verify --json");
    assert_eq!(json_out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&json_out.stdout).expect("pure JSON stdout");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["verified"], true);
    assert_eq!(parsed["data"]["drift_pico"], "0");
    assert_eq!(parsed["data"]["transactions_replayed"], 3);
}

#[test]
fn offline_verify_tampered_balance_drift_exits_3() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut tampered = clean_playback_json();
    tampered["wallet_balance_pico"] = json!("17249999999999"); // 1 pico drift!
    let proof_path = dir.path().join("drift.json");
    std::fs::write(&proof_path, serde_json::to_string_pretty(&tampered).unwrap()).unwrap();

    let out = Command::new(binary())
        .args([
            "wallet",
            "verify",
            "--file",
            proof_path.to_str().unwrap(),
            "--json",
        ])
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("ENSCRIVE_API_KEY")
        .env_remove("ENSCRIVE_PROFILE")
        .output()
        .expect("run tampered verify");

    assert_eq!(out.status.code(), Some(3), "balance drift must exit 3");
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("pure JSON stdout on drift");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["exit_code"], 3);
    assert_eq!(parsed["data"]["verified"], false);
    assert_eq!(parsed["data"]["drift_pico"], "1");
}

#[test]
fn offline_verify_tampered_chain_exits_3() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut tampered = clean_playback_json();
    tampered["transactions"][1]["balance_after_pico"] = json!("17000000000005");
    let proof_path = dir.path().join("chain.json");
    std::fs::write(&proof_path, serde_json::to_string_pretty(&tampered).unwrap()).unwrap();

    let out = Command::new(binary())
        .args([
            "wallet",
            "verify",
            "--file",
            proof_path.to_str().unwrap(),
            "--json",
        ])
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("ENSCRIVE_API_KEY")
        .env_remove("ENSCRIVE_PROFILE")
        .output()
        .expect("run tampered chain verify");

    assert_eq!(out.status.code(), Some(3), "chain tamper must exit 3");
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("pure JSON stdout");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["data"]["chain_verified"], false);
}

#[test]
fn offline_verify_empty_account_exits_zero() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proof_path = dir.path().join("empty.json");
    std::fs::write(
        &proof_path,
        serde_json::to_string_pretty(&empty_account_playback_json()).unwrap(),
    )
    .unwrap();

    let out = Command::new(binary())
        .args([
            "wallet",
            "verify",
            "--file",
            proof_path.to_str().unwrap(),
            "--json",
        ])
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("ENSCRIVE_API_KEY")
        .env_remove("ENSCRIVE_PROFILE")
        .output()
        .expect("run empty verify");

    assert_eq!(out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("pure JSON stdout");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["verified"], true);
    assert_eq!(parsed["data"]["transactions_replayed"], 0);
}

#[test]
fn online_playback_out_and_live_verify_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let port = spawn_playback_mock(
        clean_playback_json().to_string(),
        "v2026-07-08".to_string(),
    );
    let endpoint = format!("http://127.0.0.1:{port}");
    let downloaded = dir.path().join("downloaded-proof.json");

    // 1. Download via `enscrive wallet playback --out <FILE>`
    let dl = Command::new(binary())
        .args([
            "--output",
            "json",
            "--endpoint",
            &endpoint,
            "--api-key",
            "test-key",
            "wallet",
            "playback",
            "--out",
            downloaded.to_str().unwrap(),
        ])
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("ENSCRIVE_PROFILE")
        .output()
        .expect("run wallet playback --out");
    assert_eq!(
        dl.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&dl.stderr)
    );
    let dl_json: Value = serde_json::from_slice(&dl.stdout).expect("pure JSON stdout");
    assert_eq!(dl_json["ok"], true);
    assert!(downloaded.exists());

    // 2. Verify the downloaded file offline
    let offline = Command::new(binary())
        .args([
            "wallet",
            "verify",
            "--file",
            downloaded.to_str().unwrap(),
            "--json",
        ])
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("ENSCRIVE_API_KEY")
        .env_remove("ENSCRIVE_PROFILE")
        .output()
        .expect("verify downloaded file");
    assert_eq!(offline.status.code(), Some(0));

    // 3. Verify live online (fetches /v1/wallet/playback + /v1/ratecard)
    let online = Command::new(binary())
        .args([
            "--endpoint",
            &endpoint,
            "--api-key",
            "test-key",
            "wallet",
            "verify",
            "--json",
        ])
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("ENSCRIVE_PROFILE")
        .output()
        .expect("verify live online");
    assert_eq!(
        online.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&online.stderr)
    );
    let online_json: Value = serde_json::from_slice(&online.stdout).expect("pure JSON stdout");
    assert_eq!(online_json["ok"], true);
    assert_eq!(online_json["data"]["verified"], true);
    assert_eq!(online_json["data"]["active_rate_card_version"], "v2026-07-08");
    assert_eq!(online_json["data"]["rate_card_matches_active"], true);
}
