use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::support::common::{context_stem, scratch_dir, scrub_taguru_env, try_context_stem};
use crate::support::{Server, run_cli, run_import};

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn refusal_of(data_dir: &Path, bucket: &str, args: &[&str]) -> String {
    let log = scratch_dir("unshipped-refusal-log");
    let stderr = std::fs::File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    let mut child = scrub_taguru_env(&mut command)
        .args(args)
        .env("TAGURU_ADDR", "127.0.0.1:0")
        .env("TAGURU_DATA_DIR", data_dir)
        .env("TAGURU_REPLICATE_URL", bucket)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("{args:?} served instead of refusing");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success());
    let refusal = std::fs::read_to_string(&log).unwrap();
    std::fs::remove_file(log).unwrap();
    refusal
}

fn former_replica(tag: &str, env: &[(&str, &str)]) -> PathBuf {
    let as_replica = [env, &[("TAGURU_REPLICA", "1")]].concat();
    Server::start_with_env(tag, &as_replica).stop_gracefully()
}

#[test]
fn writes_taken_without_the_bucket_survive_until_they_are_exported_and_given_up() {
    let bucket = scratch_dir("unshipped-bucket");
    std::fs::create_dir_all(&bucket).unwrap();
    let url = format!("file://{}", bucket.display());
    let env = [
        ("TAGURU_REPLICATE_URL", url.as_str()),
        ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
    ];
    let served = former_replica("unshipped-served", &env);
    let imported = former_replica("unshipped-imported", &env);
    let only_read = former_replica("unshipped-only-read", &env);

    let standalone = Server::start_on("unshipped-standalone", served);
    standalone.create_context("local");
    let served = standalone.stop_hard();

    let batch = scratch_dir("unshipped-batch");
    let header = json!({
        "type": "source",
        "id": "doc",
        "context_id": "00000000-0000-4000-8000-000000000001",
        "create": {"name": "local"},
    });
    std::fs::write(&batch, format!("{header}\n")).unwrap();
    let (code, stdout, stderr) = run_import(&imported, &[batch.to_str().unwrap()]);
    assert_eq!(code, 0, "{stdout}{stderr}");

    let reader = Server::start_on("unshipped-reader", only_read);
    reader.ok("GET", "/contexts", None);
    let only_read = reader.stop_gracefully();

    let other = Server::start_with_env("unshipped-other-writer", &env);
    other.create_context("shipped");
    wait_for("the other writer's baseline", || {
        let complete = bucket.join("gen-00000000000000000001/complete");
        std::fs::read_to_string(complete).is_ok_and(|manifest| manifest.contains(".ctx"))
    });
    let other = other.stop_gracefully();

    for dir in [&served, &imported] {
        let refused = refusal_of(dir, &url, &["serve", "--replica"]);
        assert!(refused.contains("taguru export"), "{refused}");
        let refused = refusal_of(dir, &url, &["serve"]);
        for advice in ["taguru export", "--take-over"] {
            assert!(refused.contains(advice), "{refused}");
        }
        assert!(try_context_stem(dir, "local").is_some());
    }

    let replica_env = [&env[..], &[("TAGURU_REPLICA", "1")]].concat();
    let replica = Server::start_on_with_env("unshipped-replica", only_read, &replica_env);
    replica.cx("shipped");
    let only_read = replica.stop_gracefully();

    let local = context_stem(&served, "local");
    let backup = scratch_dir("unshipped-backup");
    let (code, stdout, stderr) = run_cli(
        &["export", "--out", backup.to_str().unwrap()],
        &[("TAGURU_DATA_DIR", served.to_str().unwrap())],
    );
    assert_eq!(code, 0, "{stdout}{stderr}");
    let take_over = [&env[..], &[("TAGURU_TAKEOVER", "1")]].concat();
    let taken_over = Server::start_on_with_env("unshipped-take-over", served, &take_over);
    taken_over.cx("shipped");
    assert_eq!(taken_over.try_cx("local"), None);
    let served = taken_over.stop_gracefully();
    let (code, stdout, stderr) = run_import(&served, &[backup.to_str().unwrap()]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    let restarted = Server::start_on_with_env("unshipped-restarted", served, &env);
    let page = restarted.ok("GET", "/contexts", None);
    assert_eq!(page["total"], json!(2), "{page}");
    assert_eq!(restarted.context_stem("local"), local);

    std::fs::remove_file(batch).unwrap();
    for dir in [
        bucket,
        other,
        imported,
        only_read,
        backup,
        restarted.stop_gracefully(),
    ] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
