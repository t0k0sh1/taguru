//! Issues #310, #1551.

use std::process::Command;

use crate::support::common::scrub_taguru_env;

#[test]
fn a_value_set_before_the_scrub_reaches_the_child() {
    let mut command = Command::new("printenv");
    command.env("TAGURU_WAL", "set-by-the-test");
    let output = scrub_taguru_env(&mut command)
        .arg("TAGURU_WAL")
        .output()
        .expect("printenv must run");
    assert_eq!(output.stdout, b"set-by-the-test\n");
}

#[test]
fn settings_exported_by_the_shell_do_not_reach_the_children() {
    let tests = [
        "hermetic_env::a_value_set_before_the_scrub_reaches_the_child",
        "search_log::the_access_log_is_on_by_default",
        "server::graph_writes_survive_a_hard_kill",
        "tracing_pipeline::the_stdio_bridge_exports_its_tool_call_server_span",
    ];
    let output = Command::new(std::env::current_exe().expect("test binary must have a path"))
        .arg("--exact")
        .args(tests)
        .env("RUST_LOG", "warn")
        .env("TAGURU_WAL", "0")
        .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://127.0.0.1:1")
        .output()
        .expect("test binary must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("{} passed; 0 failed", tests.len())),
        "{stdout}"
    );
}
