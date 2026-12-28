//! A credential or security setting whose value is not valid UTF-8 is
//! refused by name, never read as unset (issue #1286).

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use crate::support::{FakeShard, batch_dir, common};

const NOT_UTF8: &[u8] = b"do-not-print-this\xff";

struct Run {
    code: Option<i32>,
    stderr: String,
}

impl Run {
    fn assert_refused(&self, code: i32, variable: &str) {
        assert_eq!(self.code, Some(code), "{variable}: {}", self.stderr);
        assert!(
            self.stderr
                .contains(&format!("{variable} is set but is not valid UTF-8")),
            "{variable}: {}",
            self.stderr
        );
        assert!(
            !self.stderr.contains("do-not-print-this"),
            "{variable}: {}",
            self.stderr
        );
    }
}

fn run_until_exit_or_listening(binary: &str, args: &[&str], env: &[(&str, &[u8])]) -> Run {
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    let data_dir = batch_dir(&format!("non-utf8-env-data-{run}"));
    let mut command = Command::new(binary);
    common::scrub_taguru_env(&mut command)
        .env("TAGURU_ADDR", "127.0.0.1:0")
        .env("TAGURU_DATA_DIR", &data_dir)
        .args(args);
    for (key, value) in env {
        command.env(key, OsStr::from_bytes(value));
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary must spawn");
    let listening = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|line| line.starts_with("listening on "));
    if listening {
        child.kill().unwrap();
    }
    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    let _ = std::fs::remove_dir_all(&data_dir);
    Run {
        code: status.code(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }
}

fn taguru(args: &[&str], env: &[(&str, &[u8])]) -> Run {
    run_until_exit_or_listening(env!("CARGO_BIN_EXE_taguru"), args, env)
}

#[test]
fn serve_refuses_to_boot() {
    for (variable, value) in [
        ("TAGURU_API_TOKEN", NOT_UTF8),
        ("TAGURU_API_TOKENS", b"ci:do-not-print-this\xff"),
        ("TAGURU_CONTEXT_QUOTAS", NOT_UTF8),
    ] {
        taguru(&["serve"], &[(variable, value)]).assert_refused(1, variable);
    }
    taguru(
        &["serve"],
        &[
            ("TAGURU_API_TOKENS", b"ci:sekrit"),
            ("TAGURU_KEY_GRANTS", b"{\"ci\":\"read\"}\xff"),
        ],
    )
    .assert_refused(1, "TAGURU_KEY_GRANTS");
}

#[test]
fn a_config_path_is_used_instead_of_dropped() {
    for args in [&["serve"][..], &["router"], &["restore", "--out", "unused"]] {
        let run = taguru(args, &[("TAGURU_CONFIG", b"/no-such-dir/\xff.env")]);
        assert_eq!(run.code, Some(2), "{args:?}: {}", run.stderr);
        assert!(
            run.stderr.contains("cannot read config"),
            "{args:?}: {}",
            run.stderr
        );
    }
}

#[test]
fn the_router_refuses_the_variables_it_cannot_honor() {
    let dir = batch_dir("non-utf8-env-map");
    let map = dir.join("map");
    std::fs::write(&map, "* = http://127.0.0.1:1\n").unwrap();
    let map = map.as_os_str().as_bytes();
    for variable in [
        "TAGURU_API_TOKEN",
        "TAGURU_API_TOKENS",
        "TAGURU_KEY_GRANTS",
        "TAGURU_PUBLIC_URL",
    ] {
        let run = taguru(
            &["router"],
            &[("TAGURU_ROUTE_MAP", map), (variable, NOT_UTF8)],
        );
        assert_eq!(run.code, Some(1), "{variable}: {}", run.stderr);
        assert!(run.stderr.contains(variable), "{}", run.stderr);
        assert!(!run.stderr.contains("do-not-print-this"), "{}", run.stderr);

        let blank = taguru(&["router"], &[("TAGURU_ROUTE_MAP", map), (variable, b" ")]);
        assert_eq!(blank.code, None, "{variable}: {}", blank.stderr);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remote_verbs_refuse_before_sending_a_request() {
    let server = FakeShard::start(json!({"result": {}}));
    let out = batch_dir("non-utf8-env-export");
    let export = [
        "export",
        "--url",
        &server.endpoint,
        "--out",
        out.to_str().unwrap(),
    ];
    taguru(
        &export,
        &[
            ("TAGURU_API_TOKEN", NOT_UTF8),
            ("TAGURU_API_TOKENS", b"other:another-key"),
        ],
    )
    .assert_refused(2, "TAGURU_API_TOKEN");
    taguru(&export, &[("TAGURU_API_TOKENS", NOT_UTF8)]).assert_refused(2, "TAGURU_API_TOKENS");
    assert_eq!(server.requests().len(), 0);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn the_stdio_bridge_refuses_to_start() {
    let bridge = |env: &[(&str, &[u8])]| {
        run_until_exit_or_listening(env!("CARGO_BIN_EXE_taguru-mcp"), &[], env)
    };
    bridge(&[
        ("TAGURU_URL", b"http://127.0.0.1:1"),
        ("TAGURU_API_TOKEN", NOT_UTF8),
    ])
    .assert_refused(1, "TAGURU_API_TOKEN");
    bridge(&[("TAGURU_URL", NOT_UTF8), ("TAGURU_API_TOKEN", b"sekrit")])
        .assert_refused(1, "TAGURU_URL");
}

#[test]
fn an_optional_provider_stays_off_with_a_warning() {
    for (provider, consequence) in [
        ("EMBED", "the embedding lane stays off"),
        ("RERANK", "the reranker stays off"),
    ] {
        let key = format!("TAGURU_{provider}_API_KEY");
        let run = taguru(
            &["serve"],
            &[
                (
                    &format!("TAGURU_{provider}_URL"),
                    b"http://127.0.0.1:1/v1".as_slice(),
                ),
                (&format!("TAGURU_{provider}_MODEL"), b"m"),
                (&key, NOT_UTF8),
            ],
        );
        assert_eq!(run.code, None, "{}", run.stderr);
        assert!(
            run.stderr.contains(&format!(
                "{key} is set but is not valid UTF-8; {consequence}"
            )),
            "{}",
            run.stderr
        );
        assert!(!run.stderr.contains("do-not-print-this"), "{}", run.stderr);
    }
}

#[test]
fn extract_refuses_its_key_and_redaction_settings() {
    let dir = batch_dir("non-utf8-env-extract");
    let doc = dir.join("a.md");
    std::fs::write(&doc, "text").unwrap();
    let out = dir.join("out");
    let args = [
        "extract",
        "--context",
        "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5",
        "--out",
        out.to_str().unwrap(),
        doc.to_str().unwrap(),
    ];
    let provider: [(&str, &[u8]); 2] = [
        ("TAGURU_EXTRACT_URL", b"http://127.0.0.1:1/v1"),
        ("TAGURU_EXTRACT_MODEL", b"m"),
    ];
    for replay in [b"off".as_slice(), b"strict"] {
        taguru(
            &args,
            &[
                provider[0],
                provider[1],
                ("TAGURU_EXTRACT_REPLAY", replay),
                ("TAGURU_EXTRACT_API_KEY", NOT_UTF8),
            ],
        )
        .assert_refused(2, "TAGURU_EXTRACT_API_KEY");
    }
    taguru(
        &args,
        &[
            provider[0],
            provider[1],
            ("TAGURU_EXTRACT_REDACT", NOT_UTF8),
        ],
    )
    .assert_refused(2, "TAGURU_EXTRACT_REDACT");

    let rules = taguru(
        &args,
        &[
            provider[0],
            provider[1],
            ("TAGURU_EXTRACT_REDACT", b"1"),
            ("TAGURU_EXTRACT_REDACT_RULES", b"/no-such-dir/\xff.rules"),
        ],
    );
    assert_eq!(rules.code, Some(2), "{}", rules.stderr);
    assert!(rules.stderr.contains("/no-such-dir/"), "{}", rules.stderr);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn benchmark_refuses_a_models_file_naming_the_variable() {
    let dir = batch_dir("non-utf8-env-benchmark");
    let docs = dir.join("docs");
    std::fs::create_dir(&docs).unwrap();
    std::fs::write(docs.join("a.md"), "text").unwrap();
    let models = dir.join("models.json");
    std::fs::write(
        &models,
        r#"{"type": "benchmark_models", "models": [{"id": "m", "model": "x",
            "url": "http://127.0.0.1:1/v1/chat/completions", "api_key_env": "BENCH_KEY"}]}"#,
    )
    .unwrap();
    taguru(
        &[
            "benchmark",
            "extract",
            "--models",
            models.to_str().unwrap(),
            "--context",
            "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5",
            "--out",
            dir.join("out").to_str().unwrap(),
            docs.to_str().unwrap(),
        ],
        &[("BENCH_KEY", NOT_UTF8)],
    )
    .assert_refused(2, "BENCH_KEY");
    let _ = std::fs::remove_dir_all(&dir);
}
