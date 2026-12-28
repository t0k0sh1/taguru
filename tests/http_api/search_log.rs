//! The opt-in search-event log.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use crate::support::*;

/// One request against a manually spawned server — the JSON-log
/// sessions below run outside the `Server` harness so they can own
/// stderr. Returns the status; bodies are irrelevant to log tests.
fn raw_call(base: &str, method: &str, path: &str, body: Option<Value>) -> u16 {
    raw_call_read(base, method, path, body).0
}

/// [`raw_call`] returning the parsed body too — for the create whose
/// minted id the id-addressed paths need (#964).
fn raw_call_read(base: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let request = ureq::http::Request::builder()
        .method(method)
        .uri(format!("{base}{path}"));
    let response = match body {
        Some(body) => request
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .map(|request| test_agent().run(request)),
        None => request.body(()).map(|request| test_agent().run(request)),
    };
    match response.expect("request must assemble") {
        Ok(mut response) => {
            let status = response.status().as_u16();
            let text = response.body_mut().read_to_string().unwrap_or_default();
            let parsed = serde_json::from_str(&text).unwrap_or(Value::Null);
            (status, parsed)
        }
        Err(error) => panic!("{method} {path} failed: {error}"),
    }
}

/// `POST /contexts` for `name`, returning the minted id.
fn raw_create(base: &str, name: &str) -> String {
    let (status, body) = raw_call_read(
        base,
        "POST",
        "/contexts",
        Some(json!({"name": name, "description": "d"})),
    );
    assert_eq!(status, 200, "{body}");
    body["result"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("create must answer the row: {body}"))
        .to_string()
}

/// Spawns the binary with JSON logs on a piped stderr, runs `drive`,
/// stops the server gracefully, and returns every stderr line that
/// parsed as JSON. The child has exited before the scan, so an absent
/// line is a real absence, not a race.
fn json_log_session(tag: &str, extra_env: &[(&str, &str)], drive: impl FnOnce(&str)) -> Vec<Value> {
    json_log_session_with_inherited_rust_log(tag, None, extra_env, drive)
}

/// [`json_log_session`], but first sets `RUST_LOG` on the command as
/// `inherited_rust_log` before `scrub_taguru_env` runs — standing in
/// for a developer shell's own `RUST_LOG` reaching this spawn via
/// inheritance, which `env_remove` blocks exactly the same way
/// whether the value was set by the shell or by this call.
fn json_log_session_with_inherited_rust_log(
    tag: &str,
    inherited_rust_log: Option<&str>,
    extra_env: &[(&str, &str)],
    drive: impl FnOnce(&str),
) -> Vec<Value> {
    let json_env = [&[("TAGURU_LOG_FORMAT", "json")], extra_env].concat();
    stderr_session(tag, inherited_rust_log, &json_env, drive)
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn stderr_session(
    tag: &str,
    inherited_rust_log: Option<&str>,
    extra_env: &[(&str, &str)],
    drive: impl FnOnce(&str),
) -> Vec<String> {
    let data_dir = common::scratch_dir(&format!("log-{tag}"));
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    if let Some(value) = inherited_rust_log {
        command.env("RUST_LOG", value);
    }
    common::scrub_taguru_env(&mut command)
        .env("TAGURU_ADDR", "127.0.0.1:0")
        .env("TAGURU_DATA_DIR", &data_dir);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("server binary must spawn");

    let stdout = child.stdout.take().expect("stdout must be piped");
    let (addr, _stdout_lines) = common::read_listen_line("server", stdout);
    let base = format!("http://{addr}");
    // Drain stderr concurrently: a session can log more than one pipe
    // buffer holds, and a full pipe blocks the server's workers.
    let stderr = child.stderr.take().expect("stderr must be piped");
    let reader = std::thread::spawn(move || {
        BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
            .collect::<Vec<String>>()
    });

    drive(&base);

    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill must run");
    let _ = child.wait();
    let lines = reader.join().expect("stderr reader must finish");
    let _ = std::fs::remove_dir_all(&data_dir);
    lines
}

#[test]
fn search_events_carry_cue_and_hits_when_opted_in() {
    let lines = json_log_session(
        "searchlog-on",
        &[("TAGURU_LOG_SEARCHES", "1"), ("RUST_LOG", "info")],
        |base| {
            let s = raw_create(base, "s");
            assert_eq!(
                raw_call(
                    base,
                    "POST",
                    &format!("/contexts/{s}/associations"),
                    Some(json!([{
                        "subject": "青嶺酒造", "label": "代表銘柄", "object": "青嶺",
                        "weight": 1.0, "source_id": "p1"
                    }]))
                ),
                200
            );
            assert_eq!(
                raw_call(
                    base,
                    "POST",
                    &format!("/contexts/{s}/recall"),
                    Some(json!({"cue": "青嶺酒造"}))
                ),
                200
            );
            assert_eq!(
                raw_call(
                    base,
                    "POST",
                    &format!("/contexts/{s}/resolve"),
                    Some(json!({"cue": "qqqq"}))
                ),
                200
            );
        },
    );

    let searches: Vec<&Value> = lines
        .iter()
        .filter(|line| line["target"] == "taguru::search")
        .collect();
    let recall = searches
        .iter()
        .find(|line| line["fields"]["op"] == "recall")
        .expect("a recall event must be logged");
    let context = recall["fields"]["context"].as_str().unwrap();
    assert_eq!(context.len(), 36, "the search event names the id: {recall}");
    assert_eq!(recall["fields"]["cue"], json!("青嶺酒造"), "{recall}");
    assert_eq!(recall["fields"]["hits"], json!(1), "{recall}");
    let resolve = searches
        .iter()
        .find(|line| line["fields"]["op"] == "resolve")
        .expect("a resolve event must be logged");
    assert_eq!(resolve["fields"]["cue"], json!("qqqq"), "{resolve}");
    assert_eq!(resolve["fields"]["hits"], json!(0), "{resolve}");
    assert_eq!(resolve["fields"]["tier"], json!("miss"), "{resolve}");
}

#[test]
fn search_events_stay_absent_without_the_opt_in() {
    let lines = json_log_session("searchlog-off", &[("RUST_LOG", "info")], |base| {
        assert_eq!(
            raw_call(
                base,
                "POST",
                &format!("/contexts/{}/recall", raw_create(base, "s")),
                Some(json!({"cue": "秘匿の合い言葉"}))
            ),
            200
        );
    });

    // The stream is alive — access-log lines prove the scan saw real
    // output — yet carries no search events, and so no cue content.
    assert!(
        lines.iter().any(|line| line["fields"]["message"] == "http"),
        "expected access-log lines in the scanned stderr"
    );
    assert!(
        lines.iter().all(|line| line["target"] != "taguru::search"),
        "a search event leaked without the opt-in"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.to_string().contains("秘匿の合い言葉")),
        "cue content leaked into the default log stream"
    );
}

/// Issue #310: a parent shell's `RUST_LOG=warn` must not reach the
/// spawned server and silence the info-level access log this whole
/// test file's assertions (and `scrub_taguru_env`'s own contract)
/// depend on.
#[test]
fn access_log_survives_an_inherited_rust_log_warn() {
    let lines = json_log_session_with_inherited_rust_log(
        "searchlog-inherited-warn",
        Some("warn"),
        &[],
        |base| {
            assert_eq!(
                raw_call(
                    base,
                    "POST",
                    "/contexts",
                    Some(json!({"name": "s", "description": "d"}))
                ),
                200
            );
        },
    );
    assert!(
        lines.iter().any(|line| line["fields"]["message"] == "http"),
        "expected access-log lines despite an inherited RUST_LOG=warn: {lines:?}"
    );
}

#[test]
fn a_request_value_cannot_forge_an_audit_line() {
    let forged = "x\r\n2026-01-01T00:00:00.000000Z  INFO taguru::audit: context deleted key=adm";
    let source_id = format!("{forged}\u{2028}\u{1b}[2K");
    let retract = |base: &str| {
        let own = raw_create(base, "own");
        let path = format!("/contexts/{own}/sources/retract");
        let body = json!({"source_id": source_id});
        assert_eq!(raw_call(base, "POST", &path, Some(body)), 200);
    };

    let text = stderr_session("forged-text", None, &[("RUST_LOG", "info")], retract);
    let mentions: Vec<&String> = text
        .iter()
        .filter(|line| line.contains("context deleted"))
        .collect();
    assert_eq!(mentions.len(), 1, "{text:?}");
    assert!(
        mentions[0].contains(" INFO taguru::audit: source retracted key=- context="),
        "{mentions:?}"
    );
    assert!(
        mentions[0].contains(
            r" source=x\r\n2026-01-01T00:00:00.000000Z  INFO taguru::audit: context deleted key=adm\u{2028}\u{1b}[2K associations_touched=0"
        ),
        "{mentions:?}"
    );

    let json = json_log_session("forged-json", &[("RUST_LOG", "info")], retract);
    let retracted = json
        .iter()
        .find(|line| line["fields"]["message"] == "source retracted")
        .expect("the retraction must be logged");
    assert_eq!(retracted["fields"]["source"], json!(source_id));
}
