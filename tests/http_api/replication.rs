//! Continuous-replication integration: a real server shipping to a
//! real (file://) bucket, restored by the real CLI, verified by the
//! real inspect — the round trip issue #127's acceptance names, minus
//! the cloud endpoints (the store client is the same code for all
//! four schemes; what differs per cloud is auth and the wire, which a
//! test without credentials cannot reach).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::support::{Server, group_body};

fn scratch(tag: &str) -> PathBuf {
    let dir = crate::support::common::scratch_dir(&format!("repl-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn bucket_url(dir: &Path) -> String {
    format!("file://{}", dir.display())
}

/// Polls until `check` passes — shipping is asynchronous by design, so
/// the tests wait on observable bucket/metric state, never on sleeps
/// sized by hope alone.
fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

fn published_object(bucket: &Path, generation: u64, name: &str) -> PathBuf {
    let versions = bucket
        .join(format!("gen-{generation:020}"))
        .join("files")
        .join(name);
    let objects: Vec<_> = std::fs::read_dir(&versions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [object] = objects.as_slice() else {
        panic!("{name}: expected exactly one object, got {objects:?}");
    };
    object.clone()
}

fn reports_fenced(server: &Server) -> bool {
    let (status, metrics) = server.call("GET", "/metrics", None);
    assert_eq!(status, 200);
    metrics
        .as_str()
        .unwrap_or_default()
        .lines()
        .any(|line| line == "taguru_replication_fenced 1")
}

/// Every file under `dir` (one level, files only), name → bytes.
fn dir_contents(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_file())
        .map(|entry| {
            (
                entry.file_name().into_string().unwrap(),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

/// Any PUBLISHED segment anywhere under `dir` carrying `needle`?
/// Wal segments are uncompressed JSON lines and land whole (a
/// `LocalFileSystem` put stages a `name#N` temp file, then
/// renames), so finding the bytes in a `*.jsonl` object proves the
/// RECORD shipped. Both halves of the filter matter: waiting for a
/// segment file alone races the shipper (the first segment to
/// appear can predate the write this test must restore), and
/// matching a still-staged `#N` temp file would kill the writer
/// before the rename publishes the segment restore reads.
fn any_segment_under_contains(dir: &Path, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            return any_segment_under_contains(&path, needle);
        }
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".jsonl") && !name.contains('#'))
        {
            return false;
        }
        std::fs::read(&path).is_ok_and(|bytes| {
            bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
        })
    })
}

fn run_cli(args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    crate::support::common::scrub_taguru_env(&mut command);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.args(args).output().expect("CLI must run")
}

#[test]
fn shipped_bucket_restores_to_an_equivalent_directory() {
    let bucket = scratch("roundtrip-bucket");
    let server = Server::start_with_env(
        "repl-roundtrip",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );

    // A context exercising both log lanes and the alias table…
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "酒蔵の知識"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 2.0, "source_id": "第2段落"},
            {"subject": "高瀬", "label": "出身", "object": "南部杜氏", "weight": 1.0, "source_id": "第3段落"},
        ])),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({"passages": {
            "第2段落": "青嶺酒造は、仕込み水に雲居山の伏流水を使う。杜氏は高瀬である。",
        }})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/aliases", server.cx("sake")),
        Some(json!({"concepts": {"あおみね": "青嶺酒造"}})),
    );
    // A schema too (ADR 0009 §13, #384): the ship→restore round trip
    // must carry {stem}.schema.json exactly like every other family
    // member, and export must re-emit it as a schema record so
    // the equivalence check below (source vs restored export streams)
    // actually exercises it rather than passing vacuously.
    server.ok(
        "PUT",
        &format!("/contexts/{}/schema", server.cx("sake")),
        Some(json!({
            "type": "schema",
            "mode": "warn",
            "closed_labels": false,
            "types": {"醸造所": {}},
            "relations": {"杜氏": {"domain": ["醸造所"], "range": []}},
        })),
    );
    // …a group, and a stand-in for the grant store (the shipper moves
    // every published file the same way; a live OAuth flow would only
    // change who wrote the bytes).
    server.ok(
        "POST",
        "/groups",
        group_body(
            "breweries",
            Some(json!({"context_ids": [server.cx("sake")]})),
        ),
    );
    std::fs::write(server.data_dir.join("oauth.json"), b"{\"grants\":[]}").unwrap();

    // The bucket catches up: baseline complete, and the graph lane's
    // first segment present.
    wait_for("the baseline to complete", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });

    // Writes that land AFTER the baseline ride the tail path.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "代表銘柄", "object": "青嶺", "weight": 1.0, "source_id": "第1段落"},
        ])),
    );

    // A graceful stop flushes, then drains the shipper — the bucket
    // must end as current as the disk.
    let data_dir = server.stop_gracefully();

    // Restore with the real CLI…
    let restored = scratch("roundtrip-restored");
    let restore = run_cli(
        &[
            "restore",
            "--out",
            &restored.display().to_string(),
            &bucket_url(&bucket),
        ],
        &[],
    );
    assert!(
        restore.status.success(),
        "restore failed: {}",
        String::from_utf8_lossy(&restore.stderr)
    );

    // …verify it with the real inspect…
    let inspect = run_cli(&["inspect", &restored.display().to_string()], &[]);
    assert!(
        inspect.status.success(),
        "inspect refused the restored directory: {}\n{}",
        String::from_utf8_lossy(&inspect.stdout),
        String::from_utf8_lossy(&inspect.stderr)
    );

    // …and prove equivalence where it is defined: the export streams
    // (graph + passages + groups) of source and restore are identical.
    let export_source = scratch("roundtrip-export-source");
    let out = run_cli(
        &["export", "--out", &export_source.display().to_string()],
        &[("TAGURU_DATA_DIR", &data_dir.display().to_string())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let export_restored = scratch("roundtrip-export-restored");
    let out = run_cli(
        &["export", "--out", &export_restored.display().to_string()],
        &[("TAGURU_DATA_DIR", &restored.display().to_string())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        dir_contents(&export_source),
        dir_contents(&export_restored),
        "the restored directory must export byte-identical streams"
    );
    // Not vacuous: prove the schema actually rode along, both as the
    // family's own file and as the export's schema record.
    assert!(
        restored
            .join(format!(
                "{}.schema.json",
                crate::support::context_stem(&restored, "sake")
            ))
            .exists(),
        "the restored directory must carry the schema file"
    );
    let sake_stream = String::from_utf8(
        dir_contents(&export_restored)
            .remove("sake.jsonl")
            .expect("sake.jsonl must be among the restored exports"),
    )
    .unwrap();
    assert!(sake_stream.contains("\"type\":\"schema\""), "{sake_stream}");

    // The grant store rode along, owner-only like the server writes it.
    let grants = restored.join("oauth.json");
    assert_eq!(std::fs::read(&grants).unwrap(), b"{\"grants\":[]}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&grants).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the restored grant store must stay owner-only");
    }

    // Restore refuses to layer onto a non-empty directory.
    let refused = run_cli(
        &[
            "restore",
            "--out",
            &restored.display().to_string(),
            &bucket_url(&bucket),
        ],
        &[],
    );
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("not empty"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    for dir in [bucket, data_dir, restored, export_source, export_restored] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A restore that fails partway through must not leave `--out` in a
/// state the occupied-directory check mistakes for a second lineage
/// (#616 item 2): whatever landed before the failure is this
/// attempt's own half-written result, never someone else's history,
/// so a retry against the same `--out` must succeed without the
/// operator clearing the directory by hand.
#[test]
fn a_restore_that_fails_partway_cleans_up_so_a_retry_succeeds() {
    let bucket = scratch("partial-restore-bucket");
    let server = Server::start_with_env(
        "repl-partial",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    server.ok("POST", "/contexts", Some(json!({"name": "sake", })));
    wait_for("the baseline to complete", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });
    let sake_stem = server.context_stem("sake");
    let data_dir = server.stop_gracefully();

    // Corrupt the alphabetically LATER of the two published files
    // (`{stem}.ctx` < `{stem}.meta.json`, and the manifest walks a
    // `BTreeMap` in name order): restore lands the image first, then
    // hits the tampered meta and fails — proving the cleanup runs
    // against a genuinely PARTIAL result, not an empty one.
    let meta_key = published_object(&bucket, 1, &format!("{sake_stem}.meta.json"));
    let original = std::fs::read(&meta_key).unwrap();
    std::fs::write(&meta_key, b"not the bytes the manifest promised").unwrap();

    let restored = scratch("partial-restore-out");
    let failed = run_cli(
        &[
            "restore",
            "--out",
            &restored.display().to_string(),
            &bucket_url(&bucket),
        ],
        &[],
    );
    assert!(
        !failed.status.success(),
        "the corrupted file must make restore fail"
    );

    // Back to empty (modulo the advisory lock) — not still holding
    // `sake.ctx` from before the failure.
    let leftovers: Vec<_> = std::fs::read_dir(&restored)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name() != ".taguru.lock")
        .collect();
    assert!(
        leftovers.is_empty(),
        "a failed restore must clean up after itself: {leftovers:?}"
    );

    // Un-corrupt the bucket and retry against the SAME --out — no
    // manual intervention.
    std::fs::write(&meta_key, &original).unwrap();
    let retried = run_cli(
        &[
            "restore",
            "--out",
            &restored.display().to_string(),
            &bucket_url(&bucket),
        ],
        &[],
    );
    assert!(
        retried.status.success(),
        "a retry against the same --out must succeed once the bucket is healthy: {}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert!(restored.join(format!("{sake_stem}.ctx")).exists());
    assert!(restored.join(format!("{sake_stem}.meta.json")).exists());

    for dir in [bucket, data_dir, restored] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_failed_restore_removes_a_shipped_file_named_like_lost_and_found() {
    let bucket = scratch("shipped-lost-and-found-bucket");
    let source = scratch("shipped-lost-and-found-source");
    std::fs::write(source.join("lost+found"), b"a file").unwrap();
    std::fs::write(source.join("notes"), b"restored after it").unwrap();
    let server = Server::start_on_with_env(
        "repl-shipped-lost-and-found",
        source,
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    wait_for("the baseline to complete", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });
    let source = server.stop_gracefully();
    let notes = published_object(&bucket, 1, "notes");
    std::fs::write(&notes, b"not the bytes the manifest promised").unwrap();

    let out = scratch("shipped-lost-and-found-out");
    let target = out.display().to_string();
    let failed = run_cli(&["restore", "--out", &target, &bucket_url(&bucket)], &[]);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("notes"), "{stderr}");
    assert!(!out.join("lost+found").exists());

    for dir in [bucket, source, out] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_restore_into_a_fresh_ext4_volume_ignores_only_its_empty_lost_and_found() {
    let bucket = scratch("fresh-volume-bucket");
    let server = Server::start_with_env(
        "repl-fresh-volume",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    server.ok("POST", "/contexts", Some(json!({"name": "sake"})));
    wait_for("the baseline to complete", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });
    let stem = server.context_stem("sake");
    let data_dir = server.stop_gracefully();

    let volume = scratch("fresh-volume-out");
    let lost_and_found = volume.join("lost+found");
    std::fs::create_dir(&lost_and_found).unwrap();
    let restore = || {
        let out = volume.display().to_string();
        run_cli(&["restore", "--out", &out, &bucket_url(&bucket)], &[])
    };

    let recovered = lost_and_found.join("#12");
    std::fs::write(&recovered, b"recovered").unwrap();
    let refused = restore();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("is not empty"), "{stderr}");
    assert_eq!(std::fs::read(&recovered).unwrap(), b"recovered");
    std::fs::remove_file(&recovered).unwrap();

    let meta = published_object(&bucket, 1, &format!("{stem}.meta.json"));
    let shipped = std::fs::read(&meta).unwrap();
    std::fs::write(&meta, b"not the bytes the manifest promised").unwrap();
    let failed = restore();
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success());
    assert!(!stderr.contains("is not empty"), "{stderr}");
    assert!(lost_and_found.is_dir());
    assert!(!volume.join(format!("{stem}.ctx")).exists());

    std::fs::write(&meta, &shipped).unwrap();
    let restored = restore();
    let stderr = String::from_utf8_lossy(&restored.stderr);
    assert!(restored.status.success(), "{stderr}");
    assert!(volume.join(format!("{stem}.ctx")).exists());

    for dir in [bucket, data_dir, volume] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The concurrency counterpart (a CodeRabbit review finding on #616's
/// PR): a restore racing an ACTIVE writer for the same `--out` must be
/// refused immediately by the directory lock, before it ever looks at
/// what is in the directory — never allowed to treat the active
/// writer's in-progress files as its own leftover partial state and
/// delete them. Reordering the lock ahead of the occupied-directory
/// check (rather than after) is what this test pins: with the lock
/// taken first, a concurrent restore's `lock_data_dir` call fails
/// outright, so it can never reach the cleanup path at all.
#[test]
fn a_restore_racing_an_active_writer_is_refused_and_leaves_its_data_intact() {
    let bucket = scratch("racing-restore-bucket");
    let source = Server::start_with_env(
        "repl-racing-source",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    source.ok("POST", "/contexts", Some(json!({"name": "sake", })));
    wait_for("the baseline to complete", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });
    let source_data_dir = source.stop_gracefully();

    // A SEPARATE, unrelated writer already occupies the restore
    // target directory — boots fresh there and holds it for the whole
    // test, the same flock a real concurrent `taguru serve` or
    // `taguru restore` would hold.
    let target = scratch("racing-restore-target");
    let writer = Server::start_on("repl-racing-target", target.clone());
    writer.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "precious", "description": "must survive"})),
    );

    // The restore must be refused by the lock, not by "not empty" —
    // proving it never got far enough to read the directory's
    // contents, let alone decide to clean any of them up.
    let racing = run_cli(
        &[
            "restore",
            "--out",
            &target.display().to_string(),
            &bucket_url(&bucket),
        ],
        &[],
    );
    assert!(
        !racing.status.success(),
        "a restore racing an active writer for the same directory must be refused"
    );
    let stderr = String::from_utf8_lossy(&racing.stderr);
    assert!(
        stderr.contains("held by another taguru process"),
        "{stderr}"
    );

    // The active writer's own data is untouched — provable while it
    // is still running (the same process, the same lock, the whole
    // time): still there, still answering, not wiped by the racing
    // restore's cleanup path.
    let (status, body) = writer.call("GET", &format!("/contexts/{}", writer.cx("precious")), None);
    assert_eq!(status, 200, "{body}");

    let target_data_dir = writer.stop_gracefully();
    assert_eq!(target_data_dir, target);
    for dir in [bucket, source_data_dir, target] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A generation whose `complete` marker predates the shipping
/// manifest (an EMPTY body — issue #128's baseline shape) is refused
/// outright, not silently reconstructed by listing: every generation
/// any current writer ships carries a manifest (confirmed by
/// `the_manifest_records_every_shipped_extent_and_restore_verifies_it`
/// in `ship/tests.rs`), so an empty marker only ever names a bucket
/// from before #128, and restore no longer supports materializing
/// one. Constructed the same way the pre-#128-compat path used to be
/// exercised (a writer SIGKILLed after a post-baseline write ships,
/// then the marker rewound to its empty shape) so the refusal is
/// pinned against the same generation shape, not a synthetic one.
#[test]
fn a_pre_manifest_generation_is_refused_not_silently_restored() {
    let bucket = scratch("pre-manifest-bucket");
    let server = Server::start_with_env(
        "repl-pre-manifest",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "酒蔵の知識"})),
    );
    let generation = bucket.join("gen-00000000000000000001");
    wait_for("the baseline to complete", || {
        generation.join("complete").exists()
    });

    // A write AFTER the baseline rides the wal tail…
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "代表銘柄", "object": "青嶺", "weight": 1.0, "source_id": "第1段落"},
        ])),
    );
    let wal = generation.join("wal");
    wait_for("the tail write to ship", || {
        any_segment_under_contains(&wal, "代表銘柄")
    });

    // …and a SIGKILL leaves it in the bucket: no drain, no fold-away.
    let data_dir = server.stop_hard();

    // Rewind the marker to the pre-manifest shape (an empty
    // `complete`) — this is also what makes the test deterministic:
    // with a real manifest, whether the tail write is reflected
    // depends on whether the writer's manifest UPDATE beat the
    // SIGKILL, a race this test must not encode.
    std::fs::write(generation.join("complete"), b"").unwrap();

    let restored = scratch("pre-manifest-restored");
    let restore = run_cli(
        &[
            "restore",
            "--out",
            &restored.display().to_string(),
            &bucket_url(&bucket),
        ],
        &[],
    );
    assert!(
        !restore.status.success(),
        "a pre-manifest generation must be refused, not silently restored"
    );
    let stderr = String::from_utf8_lossy(&restore.stderr);
    assert!(
        stderr.contains("predates the shipping manifest"),
        "{stderr}"
    );

    for dir in [bucket, data_dir, restored] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The graph lane's housekeeping WAL reset consults the shipper and
/// proceeds the moment it has read exactly through the watermark
/// (`wal_seq - 1`). This pins BOTH failure directions: a reset that
/// ignores the gate diverges the shipped prefix on every flush, and a
/// watermark claimed one record too high never satisfies the shipper's
/// cursor — the local log then grows until the deferral budget (64
/// MiB) or the WAL cap, neither of which this test would ever reach.
#[test]
fn the_local_graph_wal_resets_once_the_shipper_catches_up() {
    assert_the_local_graph_wal_resets_once_shipped("wal-reset", "100");
}

#[test]
fn the_local_graph_wal_of_an_idle_context_resets_when_it_shipped_after_the_flush() {
    assert_the_local_graph_wal_resets_once_shipped("wal-reset-late", "3000");
}

fn assert_the_local_graph_wal_resets_once_shipped(tag: &str, replicate_interval_ms: &str) {
    let bucket = scratch(&format!("{tag}-bucket"));
    let server = Server::start_with_env(
        &format!("repl-{tag}"),
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", replicate_interval_ms),
        ],
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "酒蔵の知識"})),
    );
    wait_for("the baseline to complete", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });

    // A write grows the local log …
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 1.0, "source_id": "第2段落"},
        ])),
    );
    let wal = server
        .data_dir
        .join(format!("{}.wal.jsonl", server.context_stem("sake")));
    wait_for("the write to land in the local wal", || {
        std::fs::metadata(&wal).is_ok_and(|meta| meta.len() > 0)
    });

    // … the shipper publishes the record's segment — proof the gate's
    // condition is genuinely met, so the reset observed below cannot
    // be a gate-ignoring early reset passing by luck …
    wait_for("the record's segment to publish", || {
        any_segment_under_contains(&bucket.join("gen-00000000000000000001").join("wal"), "杜氏")
    });

    // … and the next flush tick's housekeeping reset is then allowed
    // to run. The file must EXIST and be empty: reset truncates, and
    // treating a vanished (unshipped) log as success would hide it.
    wait_for("the local wal to reset once shipped", || {
        std::fs::metadata(&wal)
            .map(|meta| meta.len() == 0)
            .unwrap_or(false)
    });

    let data_dir = server.stop_gracefully();
    for dir in [bucket, data_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_second_writer_fences_the_first_which_fail_stops_but_keeps_serving() {
    let bucket = scratch("fence-bucket");
    let first = Server::start_with_env(
        "repl-fenced",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    first.ok("POST", "/contexts", Some(json!({"name": "sake", })));
    let sake_stem = first.context_stem("sake");
    wait_for("the first writer's baseline", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });

    // A second instance pointed at the same bucket. Since issue #128
    // deposing a live writer takes stated intent (the takeover guard
    // has its own test below); past the guard, fencing works exactly
    // as before.
    let second = Server::start_with_env(
        "repl-usurper",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
            ("TAGURU_TAKEOVER", "1"),
        ],
    );
    wait_for("the second writer's claim", || {
        bucket.join("fence").join("00000000000000000002").exists()
    });

    // The first writer discovers its deposition on its next DIRTY
    // cycle — give it one.
    first.ok(
        "POST",
        &format!("/contexts/{}/associations", first.cx("sake")),
        Some(json!([
            {"subject": "a", "label": "b", "object": "c", "weight": 1.0},
        ])),
    );
    wait_for("the fenced metric to latch", || reports_fenced(&first));

    // Fail-stop means the SHIPPER stopped — the serve path keeps
    // answering from its local truth.
    let page = first.ok(
        "POST",
        &format!("/contexts/{}/recall", first.cx("sake")),
        Some(json!({"cue": "a", "limit": 3})),
    );
    assert_eq!(page["total"], json!(1));

    // And nothing the fenced writer did after deposition reached the
    // successor's namespace.
    assert!(
        !bucket
            .join("gen-00000000000000000002")
            .join("files")
            .join(format!("{sake_stem}.wal.jsonl"))
            .exists(),
        "a fenced writer must never write into its successor's generation"
    );

    let _ = std::fs::remove_dir_all(first.stop_gracefully());
    let _ = std::fs::remove_dir_all(second.stop_gracefully());
    let _ = std::fs::remove_dir_all(bucket);
}

#[cfg(unix)]
#[test]
fn a_superseded_writer_booted_during_an_outage_never_deposes_its_successor_unasked() {
    use std::os::unix::fs::PermissionsExt as _;
    let bucket = scratch("outage-bucket");
    let url = bucket_url(&bucket);
    let env = [
        ("TAGURU_REPLICATE_URL", url.as_str()),
        ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
    ];
    let complete = |generation: u64| {
        bucket
            .join(format!("gen-{generation:020}"))
            .join("complete")
            .exists()
    };
    let old = Server::start_with_env("repl-outage-old", &env);
    old.ok("POST", "/contexts", Some(json!({"name": "sake"})));
    wait_for("the old writer's baseline", || complete(1));
    let old_dir = old.stop_gracefully();
    let successor = Server::start_with_env("repl-outage-successor", &env);
    wait_for("the successor's baseline", || complete(2));
    let successor_dir = successor.stop_gracefully();

    let fence = bucket.join("fence");
    std::fs::set_permissions(&fence, std::fs::Permissions::from_mode(0o000)).unwrap();
    let old = Server::start_on_with_env("repl-outage-return", old_dir, &env);
    std::fs::set_permissions(&fence, std::fs::Permissions::from_mode(0o755)).unwrap();

    wait_for("the fenced metric to latch", || reports_fenced(&old));
    assert!(!fence.join(format!("{:020}", 3)).exists());
    old.cx("sake");

    let old_dir = old.stop_gracefully();
    let contesting = [env[0], env[1], ("TAGURU_TAKEOVER", "1")];
    let old = Server::start_on_with_env("repl-outage-contest", old_dir, &contesting);
    wait_for("the stated takeover's baseline", || complete(3));
    old.cx("sake");
    for dir in [old.stop_gracefully(), successor_dir, bucket] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn an_empty_disk_boots_from_the_bucket_and_serves_the_lineage() {
    let bucket = scratch("bootstrap-bucket");
    let first = Server::start_with_env(
        "repl-boot-source",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );

    // Two contexts — one pinned (the eager half of hydration), one
    // not (the lazy half) — plus passages and a group, so every file
    // family crosses the bucket.
    first.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "酒蔵の知識"})),
    );
    first.ok(
        "POST",
        &format!("/contexts/{}/associations", first.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 2.0, "source_id": "第2段落"},
        ])),
    );
    first.ok(
        "POST",
        &format!("/contexts/{}/sources", first.cx("sake")),
        Some(json!({"passages": {
            "第2段落": "青嶺酒造は、仕込み水に雲居山の伏流水を使う。杜氏は高瀬である。",
        }})),
    );
    first.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "glossary", "description": "用語集"})),
    );
    first.ok(
        "PATCH",
        &format!("/contexts/{}", first.cx("glossary")),
        Some(json!({"pinned": true})),
    );
    first.ok(
        "POST",
        &format!("/contexts/{}/associations", first.cx("glossary")),
        Some(json!([
            {"subject": "杜氏", "label": "意味", "object": "醸造責任者", "weight": 1.0},
        ])),
    );
    first.ok(
        "POST",
        "/groups",
        group_body(
            "breweries",
            Some(json!({"context_ids": [first.cx("sake")]})),
        ),
    );
    wait_for("the source baseline", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });
    let first_dir = first.stop_gracefully();
    assert!(
        bucket
            .join("gen-00000000000000000001")
            .join("retired")
            .exists(),
        "a graceful stop retires its generation"
    );

    // An EMPTY directory against the same bucket: the successor
    // hydrates the lineage instead of starting blank. The retired
    // marker is why no takeover acknowledgment is needed.
    let second = Server::start_with_env(
        "repl-boot-successor",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );

    // Readiness semantics: the port opened, so the pinned context is
    // already local (preload hydrates it eagerly, before binding).
    assert!(
        second
            .data_dir
            .join(format!("{}.ctx", second.context_stem("glossary")))
            .exists(),
        "a pinned context hydrates before the port opens"
    );

    // The whole directory is enumerable — including the lazy context.
    let page = second.ok("GET", "/contexts", None);
    let names: Vec<&str> = page["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["glossary", "sake"], "{page}");

    // First touch serves the hydrated truth: recall and passages both.
    let recall = second.ok(
        "POST",
        &format!("/contexts/{}/recall", second.cx("sake")),
        Some(json!({"cue": "青嶺酒造", "limit": 5})),
    );
    assert_eq!(recall["total"], json!(1), "{recall}");
    let hits = second.ok(
        "POST",
        &format!("/contexts/{}/sources/search", second.cx("sake")),
        Some(json!({"query": "伏流水", "limit": 3})),
    );
    assert!(!hits["hits"].as_array().unwrap().is_empty(), "{hits}");
    assert_eq!(hits["hits"][0]["source_id"], "第2段落", "{hits}");

    // The successor owns the lineage: once every family settles, its
    // own generation completes — the manifest gate in action.
    wait_for("the successor's own complete generation", || {
        bucket
            .join("gen-00000000000000000002")
            .join("complete")
            .exists()
    });
    let second_dir = second.stop_gracefully();

    // Equivalence where it is defined: both directories export
    // byte-identical batch streams.
    let export_first = scratch("bootstrap-export-first");
    let out = run_cli(
        &["export", "--out", &export_first.display().to_string()],
        &[("TAGURU_DATA_DIR", &first_dir.display().to_string())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let export_second = scratch("bootstrap-export-second");
    let out = run_cli(
        &["export", "--out", &export_second.display().to_string()],
        &[("TAGURU_DATA_DIR", &second_dir.display().to_string())],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        dir_contents(&export_first),
        dir_contents(&export_second),
        "a bucket boot must serve exactly the lineage it inherited"
    );

    for dir in [bucket, first_dir, second_dir, export_first, export_second] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_restart_during_lazy_hydration_keeps_every_context_and_every_accepted_write() {
    let bucket = scratch("resume-bucket");
    let url = bucket_url(&bucket);
    let env = [
        ("TAGURU_REPLICATE_URL", url.as_str()),
        ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
    ];
    let complete = |generation: u64| {
        bucket
            .join(format!("gen-{generation:020}"))
            .join("complete")
            .exists()
    };
    let claim_recorded = |server: &Server, generation: u64| {
        std::fs::read(server.data_dir.join(".taguru.replication"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|record| record["claimed_generation"] == json!(generation))
    };
    let associate = |server: &Server, id: &str, object: &str| {
        server.ok(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(json!([{"subject": "s", "label": "l", "object": object, "weight": 1.0}])),
        );
    };

    let source = Server::start_with_env("repl-resume-source", &env);
    let ids: std::collections::BTreeMap<&str, String> = ["landed", "owed", "doomed"]
        .into_iter()
        .map(|name| {
            source.ok("POST", "/contexts", Some(json!({"name": name})));
            let id = source.cx(name);
            associate(&source, &id, "first");
            (name, id)
        })
        .collect();
    wait_for("the source baseline", || complete(1));
    let source_dir = source.stop_gracefully();

    let assert_edges = |server: &Server| {
        for (name, total) in [("landed", 2), ("owed", 1)] {
            let found = server.ok(
                "POST",
                &format!("/contexts/{}/query", ids[name]),
                Some(json!({"subject": "s"})),
            );
            assert_eq!(found["total"], json!(total), "{name}: {found}");
        }
    };

    let held_back: Vec<(PathBuf, PathBuf)> = ["owed", "doomed"]
        .iter()
        .map(|name| {
            let object = published_object(&bucket, 1, &format!("{}.ctx", ids[name]));
            let aside = object.with_extension("aside");
            std::fs::rename(&object, &aside).unwrap();
            (object, aside)
        })
        .collect();

    let first = Server::start_with_env("repl-resume-target", &env);
    wait_for("the first claim", || claim_recorded(&first, 2));
    associate(&first, &ids["landed"], "second");
    first.ok("POST", "/contexts", Some(json!({"name": "created"})));
    first.ok("DELETE", &format!("/contexts/{}", ids["doomed"]), None);
    first.ok(
        "POST",
        &format!("/contexts/{}/rename", ids["owed"]),
        Some(json!({"to": "owed-renamed"})),
    );
    let expected = ["created", "landed", "owed-renamed"];
    let target_dir = first.stop_hard();

    let second = Server::start_on_with_env("repl-resume-again", target_dir, &env);
    assert_eq!(context_names(&second), expected);
    wait_for("the second claim", || claim_recorded(&second, 3));
    assert!(!complete(2) && !complete(3));
    let target_dir = second.stop_hard();

    for (object, aside) in &held_back {
        std::fs::rename(aside, object).unwrap();
    }
    let third = Server::start_on_with_env("repl-resume-drained", target_dir, &env);
    wait_for("the resumed generation to complete", || complete(4));
    assert_eq!(context_names(&third), expected);
    assert_edges(&third);
    let target_dir = third.stop_gracefully();

    let restored = scratch("resume-restored");
    let out = run_cli(
        &["restore", &url, "--out", &restored.display().to_string()],
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recovered = Server::start_on_with_env("repl-resume-restored", restored, &[]);
    assert_eq!(context_names(&recovered), expected);
    assert_edges(&recovered);
    let restored = recovered.stop_gracefully();

    for dir in [bucket, source_dir, target_dir, restored] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(unix)]
#[test]
fn a_restart_before_the_first_claim_keeps_every_accepted_write() {
    use std::os::unix::fs::PermissionsExt as _;
    let bucket = scratch("unclaimed-bucket");
    let url = bucket_url(&bucket);
    let env = [
        ("TAGURU_REPLICATE_URL", url.as_str()),
        ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
    ];
    let complete = |generation: u64| {
        bucket
            .join(format!("gen-{generation:020}"))
            .join("complete")
            .exists()
    };
    let associate = |server: &Server, id: &str, object: &str| {
        server.ok(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(json!([{"subject": "s", "label": "l", "object": object, "weight": 1.0}])),
        );
    };

    let source = Server::start_with_env("repl-unclaimed-source", &env);
    for name in ["kept", "old-name", "doomed"] {
        source.ok("POST", "/contexts", Some(json!({"name": name})));
        associate(&source, &source.cx(name), "first");
    }
    wait_for("the source baseline", || complete(1));
    let source_dir = source.stop_gracefully();

    let fence = bucket.join("fence");
    std::fs::set_permissions(&fence, std::fs::Permissions::from_mode(0o555)).unwrap();
    let unclaimed = Server::start_with_env("repl-unclaimed-target", &env);
    let kept = unclaimed.cx("kept");
    associate(&unclaimed, &kept, "second");
    unclaimed.ok("POST", "/contexts", Some(json!({"name": "created"})));
    unclaimed.ok(
        "DELETE",
        &format!("/contexts/{}", unclaimed.cx("doomed")),
        None,
    );
    unclaimed.ok(
        "POST",
        &format!("/contexts/{}/rename", unclaimed.cx("old-name")),
        Some(json!({"to": "renamed"})),
    );
    let target_dir = unclaimed.stop_hard();
    std::fs::set_permissions(&fence, std::fs::Permissions::from_mode(0o755)).unwrap();

    let assert_everything = |server: &Server| {
        assert_eq!(context_names(server), ["created", "kept", "renamed"]);
        let found = server.ok(
            "POST",
            &format!("/contexts/{kept}/query"),
            Some(json!({"subject": "s"})),
        );
        assert_eq!(found["total"], json!(2), "{found}");
    };
    let restarted = Server::start_on_with_env("repl-unclaimed-again", target_dir, &env);
    assert_everything(&restarted);
    wait_for("the generation claimed at last", || complete(2));
    let target_dir = restarted.stop_gracefully();

    let restored = scratch("unclaimed-restored");
    let out = run_cli(
        &["restore", &url, "--out", &restored.display().to_string()],
        &[],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recovered = Server::start_on_with_env("repl-unclaimed-restored", restored, &[]);
    assert_everything(&recovered);
    let restored = recovered.stop_gracefully();

    for dir in [bucket, source_dir, target_dir, restored] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_crash_between_claiming_and_recording_the_claim_keeps_every_accepted_write() {
    let bucket = scratch("unrecorded-bucket");
    let url = bucket_url(&bucket);
    let env = [
        ("TAGURU_REPLICATE_URL", url.as_str()),
        ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
    ];
    let complete = |generation: u64| {
        bucket
            .join(format!("gen-{generation:020}"))
            .join("complete")
            .exists()
    };
    let read_json = |path: &Path| -> serde_json::Value {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    };
    let associate = |server: &Server, id: &str, object: &str| {
        server.ok(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(json!([{"subject": "s", "label": "l", "object": object, "weight": 1.0}])),
        );
    };

    let source = Server::start_with_env("repl-unrecorded-source", &env);
    source.ok("POST", "/contexts", Some(json!({"name": "kept"})));
    let kept = source.cx("kept");
    associate(&source, &kept, "first");
    wait_for("the source baseline", || complete(1));
    let source_dir = source.stop_gracefully();

    let writer = Server::start_with_env("repl-unrecorded-target", &env);
    let record_path = writer.data_dir.join(".taguru.replication");
    wait_for("the claim", || {
        read_json(&record_path)["claimed_generation"] == json!(2)
    });
    wait_for("the claimed generation", || complete(2));
    let away = bucket.with_extension("away");
    std::fs::rename(&bucket, &away).unwrap();
    associate(&writer, &kept, "second");
    writer.ok("POST", "/contexts", Some(json!({"name": "created"})));
    let target_dir = writer.stop_hard();
    let _ = std::fs::remove_dir_all(&bucket);
    std::fs::rename(&away, &bucket).unwrap();

    let record_path = target_dir.join(".taguru.replication");
    let mut record = read_json(&record_path);
    let fence = read_json(&bucket.join("fence").join(format!("{:020}", 2)));
    assert!(fence["claim_id"].is_string(), "{fence}");
    record["claimed_generation"] = json!(null);
    record["pending_claim"] = json!({"url": url, "id": fence["claim_id"], "first_bid": 2});
    std::fs::write(&record_path, record.to_string()).unwrap();

    let restarted = Server::start_on_with_env("repl-unrecorded-again", target_dir, &env);
    assert_eq!(context_names(&restarted), ["created", "kept"]);
    let found = restarted.ok(
        "POST",
        &format!("/contexts/{kept}/query"),
        Some(json!({"subject": "s"})),
    );
    assert_eq!(found["total"], json!(2), "{found}");
    let target_dir = restarted.stop_gracefully();

    for dir in [bucket, source_dir, target_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_first_passage_and_association_written_in_an_outage_survive_a_takeover() {
    let bucket = scratch("first-log-bucket");
    let url = bucket_url(&bucket);
    let env = [
        ("TAGURU_REPLICATE_URL", url.as_str()),
        ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ("TAGURU_FLUSH_SECS", "3600"),
        ("TAGURU_TAKEOVER", "1"),
    ];
    let wait_for_image = |generation: u64, stem: &str| {
        let complete = bucket
            .join(format!("gen-{generation:020}"))
            .join("complete");
        let image = format!("{stem}.ctx");
        wait_for("a generation that carries the context", || {
            std::fs::read_to_string(&complete).is_ok_and(|manifest| manifest.contains(&image))
        });
    };

    let seed = Server::start_with_env("repl-first-log-seed", &env);
    seed.ok("POST", "/contexts", Some(json!({"name": "sake"})));
    let stem = seed.context_stem("sake");
    wait_for_image(1, &stem);
    let seed_dir = seed.stop_gracefully();

    let writer = Server::start_with_env("repl-first-log-writer", &env);
    wait_for_image(2, &stem);
    let away = bucket.with_extension("away");
    std::fs::rename(&bucket, &away).unwrap();
    std::fs::write(&bucket, b"not a directory").unwrap();
    writer.ok(
        "POST",
        &format!("/contexts/{stem}/sources"),
        Some(json!({"passages": {"doc.md": "first passage"}})),
    );
    writer.ok(
        "POST",
        &format!("/contexts/{stem}/associations"),
        Some(json!([{"subject": "s", "label": "l", "object": "o", "weight": 1.0}])),
    );
    let writer_dir = writer.stop_hard();
    std::fs::remove_file(&bucket).unwrap();
    std::fs::rename(&away, &bucket).unwrap();

    let successor = Server::start_with_env("repl-first-log-successor", &env);
    wait_for_image(3, &stem);
    let successor_dir = successor.stop_gracefully();

    let returned = Server::start_on_with_env("repl-first-log-returned", writer_dir, &env);
    let passages = returned.ok(
        "POST",
        &format!("/contexts/{stem}/sources/lookup"),
        Some(json!({"source_ids": ["doc.md"]})),
    );
    assert_eq!(
        passages["passages"]["doc.md"], "first passage",
        "{passages}"
    );
    let associations = returned.ok(
        "POST",
        &format!("/contexts/{stem}/query"),
        Some(json!({"subject": "s"})),
    );
    assert_eq!(associations["total"], json!(1), "{associations}");

    let returned_dir = returned.stop_gracefully();
    for dir in [bucket, seed_dir, successor_dir, returned_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn deposing_a_live_writer_needs_stated_intent_but_a_retired_one_does_not() {
    let bucket = scratch("intent-bucket");
    let first = Server::start_with_env(
        "repl-intent-holder",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    first.ok("POST", "/contexts", Some(json!({"name": "sake", })));
    wait_for("the holder's baseline", || {
        bucket
            .join("gen-00000000000000000001")
            .join("complete")
            .exists()
    });

    // While the first writer lives (fresh heartbeat, no retired
    // marker), an empty-disk boot against its bucket refuses fast and
    // names the acknowledgment it wants.
    let refused_dir = scratch("intent-refused");
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    crate::support::common::scrub_taguru_env(&mut command)
        .env("TAGURU_ADDR", "127.0.0.1:0")
        .env("TAGURU_DATA_DIR", &refused_dir)
        .env("TAGURU_REPLICATE_URL", bucket_url(&bucket))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("server binary must spawn");
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the takeover guard must refuse promptly, not boot");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    use std::io::Read as _;
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!status.success(), "the boot must be refused");
    assert!(stderr.contains("take-over"), "{stderr}");

    // A clean stop retires the generation, and the same empty-disk
    // boot proceeds with no acknowledgment at all.
    let first_dir = first.stop_gracefully();
    let second = Server::start_with_env(
        "repl-intent-successor",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    let page = second.ok("GET", "/contexts", None);
    assert_eq!(
        page["contexts"].as_array().unwrap().len(),
        1,
        "the retired lineage hydrates freely: {page}"
    );

    for dir in [bucket, refused_dir, first_dir, second.stop_gracefully()] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The /metrics body as text (it is not JSON; the harness hands it
/// back as a JSON string).
fn metrics_text(server: &Server) -> String {
    let (status, body) = server.call("GET", "/metrics", None);
    assert_eq!(status, 200);
    body.as_str().expect("metrics is text").to_string()
}

/// The names GET /contexts currently answers with.
fn context_names(server: &Server) -> Vec<String> {
    let page = server.ok("GET", "/contexts", None);
    page["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_replica_serves_reads_tails_the_writer_and_refuses_writes() {
    let bucket = scratch("reader-bucket");
    let writer = Server::start_with_env(
        "repl-reader-writer",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );

    // The same spread the bucket-boot test ships: a pinned context
    // (the eager half), a lazy one with passages, and a group.
    writer.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "酒蔵の知識"})),
    );
    writer.ok(
        "POST",
        &format!("/contexts/{}/associations", writer.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 2.0, "source_id": "第2段落"},
        ])),
    );
    writer.ok(
        "POST",
        &format!("/contexts/{}/sources", writer.cx("sake")),
        Some(json!({"passages": {
            "第2段落": "青嶺酒造は、仕込み水に雲居山の伏流水を使う。杜氏は高瀬である。",
        }})),
    );
    // A schema on the writer only (ADR 0009 §13, #384) — proves the
    // replica tails {stem}.schema.json the same way it tails every
    // other family member, not just that ship→restore carries it
    // (already covered by shipped_bucket_restores_to_an_equivalent_
    // directory above).
    writer.ok(
        "PUT",
        &format!("/contexts/{}/schema", writer.cx("sake")),
        Some(json!({
            "type": "schema",
            "mode": "warn",
            "closed_labels": false,
            "types": {"醸造所": {}},
            "relations": {"杜氏": {"domain": ["醸造所"], "range": []}},
        })),
    );
    writer.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "glossary", "description": "用語集"})),
    );
    writer.ok(
        "PATCH",
        &format!("/contexts/{}", writer.cx("glossary")),
        Some(json!({"pinned": true})),
    );
    writer.ok(
        "POST",
        "/groups",
        group_body(
            "breweries",
            Some(json!({"context_ids": [writer.cx("sake")]})),
        ),
    );
    // The writer keeps running (unlike the bucket-boot test's graceful
    // stop), so "complete exists" alone could be an EARLIER cycle's
    // manifest: wait until it carries the whole spread — the pinned
    // meta's current version rode the same (or an earlier) cycle as
    // the group file, since every cycle ships all changed files.
    let glossary_stem = writer.context_stem("glossary");
    let sake_stem = writer.context_stem("sake");
    let breweries_file = format!("{}.group", writer.group_stem("breweries"));
    wait_for("the writer to ship the whole spread", || {
        std::fs::read_to_string(bucket.join("gen-00000000000000000001").join("complete"))
            .map(|manifest| {
                manifest.contains(&breweries_file)
                    && manifest.contains(&format!("{glossary_stem}.ctx"))
                    && manifest.contains(&format!("{sake_stem}.schema.json"))
            })
            .unwrap_or(false)
    });

    // A replica against the same bucket, on an empty directory: it
    // hydrates like a bucket boot (pinned before the port opens),
    // then keeps tailing.
    let replica = Server::start_with_env(
        "repl-reader-replica",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
            ("TAGURU_REPLICA", "1"),
            ("TAGURU_WRITER_URL", "http://writer.internal:8248"),
        ],
    );
    assert!(
        replica
            .data_dir
            .join(format!("{}.ctx", replica.context_stem("glossary")))
            .exists(),
        "a pinned context hydrates before the replica's port opens"
    );
    assert_eq!(context_names(&replica), ["glossary", "sake"]);

    // Every read verb family: graph recall, passage search, the group
    // directory — all serve the lineage.
    let recall = replica.ok(
        "POST",
        &format!("/contexts/{}/recall", replica.cx("sake")),
        Some(json!({"cue": "青嶺酒造", "limit": 5})),
    );
    assert_eq!(recall["total"], json!(1), "{recall}");
    let hits = replica.ok(
        "POST",
        &format!("/contexts/{}/sources/search", replica.cx("sake")),
        Some(json!({"query": "伏流水", "limit": 3})),
    );
    assert_eq!(hits["hits"][0]["source_id"], "第2段落", "{hits}");
    let groups = replica.ok("GET", "/groups", None);
    assert_eq!(groups["groups"][0]["name"], "breweries", "{groups}");
    // `GET /schema` is a read (ADR 0009 §12.5) — it passes the replica
    // gate like every other retrieval GET. `glossary` never installed
    // one, so its 404 is the ordinary "no schema installed" answer,
    // not a replica refusal.
    let (status, answer) = replica.call(
        "GET",
        &format!("/contexts/{}/schema", replica.cx("glossary")),
        None,
    );
    assert_eq!(status, 404, "{answer}");
    assert_eq!(answer["code"], "no_schema", "{answer}");
    // `sake`'s schema installed on the writer must have tailed to the
    // replica along with everything else (ADR 0009 §13, #384).
    let sake_schema = replica.ok(
        "GET",
        &format!("/contexts/{}/schema", replica.cx("sake")),
        None,
    );
    assert_eq!(sake_schema["mode"], "warn", "{sake_schema}");
    assert_eq!(
        sake_schema["types"],
        json!({"醸造所": {"is_a": []}}),
        "{sake_schema}"
    );
    // `schema/audit` and `schema/validate` (#385, ADR 0009 §12.5) are
    // Role::Read too — neither writes anything, so both pass the
    // replica gate exactly like `GET /schema` above.
    let audit = replica.ok(
        "POST",
        &format!("/contexts/{}/schema/audit", replica.cx("sake")),
        None,
    );
    assert_eq!(audit["total"], json!(0), "{audit}");
    let validated = replica.ok(
        "POST",
        &format!("/contexts/{}/schema/validate", replica.cx("sake")),
        Some(json!({"document": {
            "type": "schema", "mode": "strict", "closed_labels": false,
            "types": {}, "relations": {}
        }})),
    );
    assert_eq!(validated["total"], json!(0), "{validated}");

    // The scrape carries the replica shape from boot; the generation
    // gauge lands with the tailer's first poll.
    assert!(
        metrics_text(&replica)
            .lines()
            .any(|line| line == "taguru_replica 1"),
        "the role gauge is a boot fact"
    );
    wait_for("the generation gauge to land", || {
        metrics_text(&replica).contains("taguru_replica_generation 1")
    });

    // Writes refuse crisply, naming the writer — the ingest loop, the
    // operator verbs, and a dispatched MCP write tool alike. Read
    // tools on /mcp work unchanged.
    let sake = replica.cx("sake");
    for (method, path, body) in [
        (
            "POST",
            "/contexts".to_string(),
            Some(json!({"name": "fresh"})),
        ),
        (
            "POST",
            format!("/contexts/{sake}/associations"),
            Some(json!([{"subject": "a", "label": "l", "object": "o", "weight": 1.0}])),
        ),
        (
            "PUT",
            format!("/contexts/{sake}/schema"),
            Some(json!({
                "type": "schema", "mode": "off", "closed_labels": false,
                "types": {}, "relations": {}
            })),
        ),
        ("DELETE", format!("/contexts/{sake}"), None),
        ("POST", "/flush".to_string(), None),
        ("POST", format!("/contexts/{sake}/compact"), None),
    ] {
        let (status, answer) = replica.call(method, &path, body);
        assert_eq!(status, 403, "{method} {path} -> {answer}");
        assert_eq!(answer["code"], "read_only_replica", "{answer}");
        assert!(
            answer["error"]
                .as_str()
                .unwrap()
                .contains("http://writer.internal:8248"),
            "the refusal must name the writer: {answer}"
        );
    }
    // The OAuth grant surface is merged onto the router AFTER
    // routes(), so it exercises the OUTER copy of the gate — minting
    // credentials is a write, and it refuses like one. OAuth needs an
    // API key to boot, so a dedicated replica carries both (its
    // /oauth/register is bearer-exempt by design: the refusal below
    // is the replica gate's, not auth's).
    let oauth_replica = Server::start_with_env(
        "repl-reader-oauth",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
            ("TAGURU_REPLICA", "1"),
            ("TAGURU_API_TOKENS", "ops:sesame"),
            ("TAGURU_PUBLIC_URL", "http://replica.internal:8248"),
        ],
    );
    let (status, answer) = oauth_replica.call(
        "POST",
        "/oauth/register",
        Some(json!({"client_name": "probe", "redirect_uris": ["http://127.0.0.1/cb"]})),
    );
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["code"], "read_only_replica", "{answer}");
    drop(oauth_replica);

    let read_tool = replica.call_tool(
        1,
        "recall",
        json!({"context_id": replica.cx("sake"), "cue": "青嶺酒造"}),
    );
    assert_ne!(read_tool["isError"], json!(true), "{read_tool}");
    let write_tool = replica.call_tool(
        2,
        "add_associations",
        json!({"context_id": replica.cx("sake"), "associations": [
            {"subject": "a", "label": "l", "object": "o", "weight": 1.0}
        ]}),
    );
    assert_eq!(write_tool["isError"], json!(true), "{write_tool}");
    assert!(
        write_tool["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("read replica"),
        "{write_tool}"
    );

    // Live tailing: the writer moves — a new fact, a new context —
    // and the replica follows within shipping lag + poll interval.
    writer.ok(
        "POST",
        &format!("/contexts/{}/associations", writer.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "銘柄", "object": "雲居", "weight": 1.0},
        ])),
    );
    writer.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "news", "description": "新着"})),
    );
    wait_for("the replica to tail the new fact", || {
        let recall = replica.ok(
            "POST",
            &format!("/contexts/{}/recall", replica.cx("sake")),
            Some(json!({"cue": "青嶺酒造", "limit": 5})),
        );
        recall["total"] == json!(2)
    });
    wait_for("the replica to tail the new context", || {
        context_names(&replica).contains(&"news".to_string())
    });

    // The lag arithmetic drains to zero on display.
    wait_for("the lag metrics to drain", || {
        let scrape = metrics_text(&replica);
        scrape.contains(&format!(
            "taguru_replica_behind_seconds{{context=\"sake\",context_id=\"{}\",lane=\"graph\"}} 0",
            replica.cx("sake")
        ))
    });

    // A deletion propagates: the context leaves the directory AND its
    // files leave the replica's disk.
    let news_stem = replica.context_stem("news");
    writer.ok("DELETE", &format!("/contexts/{}", writer.cx("news")), None);
    wait_for("the deletion to propagate", || {
        !context_names(&replica).contains(&"news".to_string())
    });
    wait_for("the deleted family to leave the replica's disk", || {
        !replica.data_dir.join(format!("{news_stem}.ctx")).exists()
            && !replica
                .data_dir
                .join(format!("{news_stem}.meta.json"))
                .exists()
    });

    let writer_dir = writer.stop_gracefully();
    let replica_dir = replica.stop_gracefully();
    for dir in [bucket, writer_dir, replica_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn promotion_rehearsal_the_standby_drains_flips_and_the_pool_follows() {
    let bucket = scratch("promote-bucket");
    let writer = Server::start_with_env(
        "repl-promote-writer",
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
        ],
    );
    writer.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "酒蔵の知識"})),
    );
    writer.ok(
        "POST",
        &format!("/contexts/{}/associations", writer.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 2.0},
        ])),
    );
    // The very first complete can predate the seed (an empty writer's
    // first cycle manifests an empty directory): wait until the
    // manifest actually carries the context.
    let sake_stem = writer.context_stem("sake");
    wait_for("the writer to ship the seed", || {
        std::fs::read_to_string(bucket.join("gen-00000000000000000001").join("complete"))
            .map(|manifest| manifest.contains(&format!("{sake_stem}.ctx")))
            .unwrap_or(false)
    });

    // Two replicas: the standby that will be promoted, and a pool
    // member that must ride through the promotion.
    let standby_env = [
        ("TAGURU_REPLICATE_URL", bucket_url(&bucket)),
        ("TAGURU_REPLICATE_INTERVAL_MS", "100".to_string()),
        ("TAGURU_REPLICA", "1".to_string()),
    ];
    let standby_env: Vec<(&str, &str)> = standby_env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let standby = Server::start_with_env("repl-promote-standby", &standby_env);
    let pool = Server::start_with_env("repl-promote-pool", &standby_env);

    // The writer advances once more; both replicas tail it — the
    // steady state a promotion starts from.
    writer.ok(
        "POST",
        &format!("/contexts/{}/associations", writer.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "銘柄", "object": "雲居", "weight": 1.0},
        ])),
    );
    for (name, replica) in [("standby", &standby), ("pool", &pool)] {
        wait_for(&format!("the {name} to reach the writer's tip"), || {
            let recall = replica.ok(
                "POST",
                &format!("/contexts/{}/recall", replica.cx("sake")),
                Some(json!({"cue": "青嶺酒造", "limit": 5})),
            );
            recall["total"] == json!(2)
        });
    }

    // Runbook step 1 — the writer dies, uncleanly (no retired marker,
    // heartbeat fresh: the worst case the guard exists for).
    let writer_dir = writer.stop_hard();

    // Step 2 — drain: the standby's lag reads zero against the bucket.
    wait_for("the standby to drain the shipped tail", || {
        let scrape = metrics_text(&standby);
        scrape.contains(&format!(
            "taguru_replica_behind_seconds{{context=\"sake\",context_id=\"{}\",lane=\"graph\"}} 0",
            standby.cx("sake")
        ))
    });

    // Step 3+4 — flip: stop the standby, restart its directory as the
    // writer. The crashed predecessor is why bare `serve` refuses and
    // asks for the acknowledgment…
    let standby_dir = standby.stop_gracefully();
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    crate::support::common::scrub_taguru_env(&mut command)
        .env("TAGURU_ADDR", "127.0.0.1:0")
        .env("TAGURU_DATA_DIR", &standby_dir)
        .env("TAGURU_REPLICATE_URL", bucket_url(&bucket))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("server binary must spawn");
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("promoting over a crashed writer must demand stated intent");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    use std::io::Read as _;
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!status.success());
    assert!(stderr.contains("take-over"), "{stderr}");

    // …and with it, the standby's cache becomes the writer: it claims
    // the next generation (fencing the dead predecessor wherever it
    // is) and takes writes.
    let promoted = Server::start_on_with_env(
        "repl-promote-promoted",
        standby_dir,
        &[
            ("TAGURU_REPLICATE_URL", &bucket_url(&bucket)),
            ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
            ("TAGURU_TAKEOVER", "1"),
        ],
    );
    promoted.ok(
        "POST",
        &format!("/contexts/{}/associations", promoted.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "创業", "object": "1897年", "weight": 1.0},
        ])),
    );
    let recall = promoted.ok(
        "POST",
        &format!("/contexts/{}/recall", promoted.cx("sake")),
        Some(json!({"cue": "青嶺酒造", "limit": 5})),
    );
    assert_eq!(
        recall["total"],
        json!(3),
        "the promoted writer serves the whole history plus the new write: {recall}"
    );
    wait_for("the promoted writer's own complete generation", || {
        bucket
            .join("gen-00000000000000000002")
            .join("complete")
            .exists()
    });

    // The pool replica re-aims at the new generation live — no
    // restart — and serves the post-promotion write, while still
    // refusing writes itself.
    wait_for("the pool replica to follow the promoted lineage", || {
        let recall = pool.ok(
            "POST",
            &format!("/contexts/{}/recall", pool.cx("sake")),
            Some(json!({"cue": "青嶺酒造", "limit": 5})),
        );
        recall["total"] == json!(3)
    });
    wait_for("the pool replica's generation gauge to advance", || {
        metrics_text(&pool).contains("taguru_replica_generation 2")
    });
    let (status, answer) = pool.call("POST", "/contexts", Some(json!({"name": "fresh", })));
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["code"], "read_only_replica", "{answer}");

    let promoted_dir = promoted.stop_gracefully();
    let pool_dir = pool.stop_gracefully();
    for dir in [bucket, writer_dir, promoted_dir, pool_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
