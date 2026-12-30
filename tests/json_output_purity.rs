//! `--output json` stdout purity (ENS-3054 W4 §4.1).
//!
//! Anything consuming this CLI programmatically — an agent following
//! `.enscrive/AGENT.md`, a CI step, a `jq` pipeline — parses **stdout**. A
//! single stray human-readable line makes the whole invocation unparseable,
//! and the failure surfaces far from the `println!` that caused it.
//!
//! The rule this file locks in: **in `--output json` mode, stdout is
//! exactly one JSON document and nothing else.** Human-facing prose,
//! progress ticks, and warnings belong on stderr.
//!
//! Purity held across these commands when the test was written; this is a
//! regression lock, not a bug report. It runs the real binary
//! (`CARGO_BIN_EXE_enscrive`) against a mock `/v1` rather than asserting on
//! source, because the thing that matters is the bytes a caller receives.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

/// Mock `/v1` that answers every request with a generic JSON body. The
/// shapes are deliberately uninteresting: this test asserts on stdout
/// framing, not on any endpoint's contract.
fn spawn_mock() -> u16 {
    // `status: "completed"` matters: it makes the job-polling path
    // (`ingest documents`, eval runs) reach a terminal state on its
    // first tick instead of looping to its deadline. Those commands
    // render per-tick progress, which is exactly the output that
    // must land on stderr rather than stdout.
    spawn_mock_with(br#"{"ok":true,"status":"completed","items":[],"results":[],"data":{},"corpora":[],"job_id":"j-1","id":"x-1"}"#)
}

fn spawn_mock_with(body: &'static [u8]) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().unwrap().port();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        }
    });

    port
}

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_enscrive"))
}

/// Every command that can complete against the mock without a running
/// stack. Each is a full argv tail appended after the shared global flags.
fn json_commands() -> Vec<Vec<&'static str>> {
    vec![
        vec!["status"],
        vec!["health"],
        vec!["search", "--query", "anything"],
        vec!["corpus", "list"],
        vec![
            "corpus",
            "ensure",
            "--name",
            "purity-probe",
            "--embedding-model",
            "text-embedding-3-large",
        ],
        vec!["corpus", "stats", "--id", "c-1"],
        vec!["corpus", "documents", "--id", "c-1"],
        vec!["corpus", "get", "--id", "c-1"],
        vec!["corpus", "commits", "--id", "c-1"],
        vec!["corpus", "pending", "--id", "c-1"],
        vec![
            "corpus",
            "document",
            "delete",
            "--corpus-id",
            "c-1",
            "--document-id",
            "d-1",
        ],
        vec!["wallet", "balance"],
        vec!["wallet", "playback"],
        vec!["wallet", "verify"],
        vec!["jobs", "list"],
        vec!["jobs", "get", "--id", "j-1"],
        vec!["voices", "list"],
        vec!["voices", "get", "--id", "v-1"],
        vec!["agents", "list"],
        vec!["agents", "get", "--id", "a-1"],
        vec!["ratecard", "show"],
        vec!["license", "status"],
        vec!["models", "list"],
        vec!["records", "query", "--collection", "c-1"],
        // The polling path: these render per-tick progress, which must go
        // to stderr. The mock answers `status: "completed"` so they reach a
        // terminal state rather than looping to their deadline.
        vec![
            "ingest",
            "documents",
            "--corpus-id",
            "c-1",
            "--content",
            "a memory",
            "--mode",
            "append",
        ],
        vec![
            "ingest",
            "documents",
            "--corpus-id",
            "c-1",
            "--content",
            "a memory",
            "--mode",
            "append",
            "--async",
        ],
    ]
}

#[test]
fn json_mode_stdout_is_exactly_one_json_document() {
    let port = spawn_mock();
    let endpoint = format!("http://127.0.0.1:{port}");

    // Isolated config root: `status` needs a profile to resolve, and no
    // test may read or write the developer's real ~/.config/enscrive.
    let config_home = tempfile::tempdir().expect("tempdir");
    let profile_dir = config_home.path().join("enscrive");
    std::fs::create_dir_all(&profile_dir).expect("create profile dir");
    std::fs::write(
        profile_dir.join("profiles.toml"),
        format!(
            "version = 1\ndefault_profile = \"probe\"\n\n\
             [profiles.probe]\nmode = \"managed\"\nendpoint = \"{endpoint}\"\napi_key = \"probe-key\"\n"
        ),
    )
    .expect("write profiles.toml");

    let mut impure: Vec<String> = Vec::new();

    for tail in json_commands() {
        let output = Command::new(binary())
            .args(["--output", "json", "--endpoint", &endpoint])
            .args(&tail)
            // A project marker anywhere above the test's cwd must not
            // redirect these probes; pin the profile explicitly.
            .args(["--profile", "probe"])
            .env("XDG_CONFIG_HOME", config_home.path())
            .env_remove("ENSCRIVE_API_KEY")
            .env_remove("ENSCRIVE_PROFILE")
            .env_remove("ENSCRIVE_BASE_URL")
            .output()
            .unwrap_or_else(|e| panic!("run `enscrive {}`: {e}", tail.join(" ")));

        let stdout = String::from_utf8_lossy(&output.stdout);
        let label = tail.join(" ");

        // An empty stdout is fine only when clap rejected the arguments
        // before dispatch — that is a usage error, correctly on stderr.
        if stdout.trim().is_empty() {
            continue;
        }

        match serde_json::from_str::<serde_json::Value>(&stdout) {
            Ok(value) => {
                // One document, not a stream: the envelope is always an
                // object carrying `ok`.
                if !value.is_object() || value.get("ok").is_none() {
                    impure.push(format!(
                        "`enscrive {label}` stdout parsed but is not a CliResponse envelope:\n{stdout}"
                    ));
                }
            }
            Err(e) => impure.push(format!(
                "`enscrive {label}` stdout is not valid JSON ({e}). \
                 Something printed to stdout that should have gone to stderr:\n{stdout}"
            )),
        }
    }

    assert!(
        impure.is_empty(),
        "--output json must emit exactly one JSON document on stdout:\n\n{}",
        impure.join("\n\n")
    );
}

/// DEV-72: a search that may lack some matches says so to a person on stderr
/// and to a program in the answer, and stays a success.
#[test]
fn dev72_a_search_that_may_lack_matches_says_so() {
    let config_home = tempfile::tempdir().expect("tempdir");
    for (body, told) in [
        (br#"{"results":[],"may_be_incomplete":true}"#.as_slice(), true),
        (br#"{"results":[],"may_be_incomplete":false}"#.as_slice(), false),
        // An older server leaves the field out.
        (br#"{"results":[]}"#.as_slice(), false),
    ] {
        let endpoint = format!("http://127.0.0.1:{}", spawn_mock_with(body));
        for (format, search) in [
            ("json", vec!["search", "--query", "q"]),
            ("human", vec!["search", "--query", "q"]),
            ("json", vec!["voices", "search", "--query", "q", "--voice-id", "v-1"]),
        ] {
            let output = Command::new(binary())
                .args(["--output", format, "--endpoint", &endpoint, "--api-key", "k"])
                .args(&search)
                .env("XDG_CONFIG_HOME", config_home.path())
                .env_remove("ENSCRIVE_PROFILE")
                .output()
                .expect("run enscrive");
            let (out, err) = (String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(), "{search:?}: {out}{err}");
            assert_eq!(err.contains("There may be more matches than shown."), told, "{search:?}: {err}");
            let answer: serde_json::Value = serde_json::from_str(&out).expect("one JSON document on stdout");
            let data = if format == "json" { &answer["data"] } else { &answer };
            assert_eq!(data["may_be_incomplete"].as_bool().unwrap_or(false), told, "{answer}");
        }
    }
}

/// The complement: a failure must also be machine-readable. An agent that
/// cannot parse the error path has to fall back to scraping human text.
#[test]
fn json_mode_failures_are_machine_readable_on_stdout() {
    let config_home = tempfile::tempdir().expect("tempdir");

    // Port 1 is reserved and never listening, so this is a transport
    // failure — the noisiest error path there is.
    let output = Command::new(binary())
        .args([
            "--output",
            "json",
            "--endpoint",
            "http://127.0.0.1:1",
            "--api-key",
            "probe-key",
            "search",
            "--query",
            "anything",
        ])
        .env("XDG_CONFIG_HOME", config_home.path())
        .env_remove("ENSCRIVE_API_KEY")
        .env_remove("ENSCRIVE_PROFILE")
        .output()
        .expect("run enscrive search");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("a failing command must still emit parseable JSON on stdout ({e}):\n{stdout}")
    });

    assert_eq!(parsed["ok"], false, "failure envelope must carry ok=false");
    assert!(
        parsed.get("error").and_then(|v| v.as_str()).is_some(),
        "failure envelope must carry an `error` string: {stdout}"
    );
    assert!(
        parsed.get("failure_class").is_some(),
        "failure envelope must carry a `failure_class`: {stdout}"
    );
    assert_ne!(
        output.status.code(),
        Some(0),
        "a failing command must exit non-zero"
    );
}
