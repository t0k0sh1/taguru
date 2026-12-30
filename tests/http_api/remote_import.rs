//! `taguru import --url`: chunked remote import via `POST /import`
//! (issue #247, ADR 0002 §6/§8/§9) — the counterpart to the local
//! path's own pins in `tests/http_api/offline_import.rs`.
//!
//! 503 shed and the heavy-ops semaphore are not reproduced here for
//! the same reason `remote_compact.rs` skips them: this harness cannot
//! force a saturation condition deterministically. `Retry-After`
//! display and the structured envelope decoding are pinned at the
//! unit level instead — `src/remote.rs`'s `import_chunk` tests.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;

use serde_json::{Value, json};

use crate::support::{Server, batch_dir, post_import, run_cli, run_import};

/// Every file directly under `dir`, name → bytes — the same
/// byte-identical comparison `remote_export.rs` uses to pin a remote
/// walk against the local path of the same data.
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

/// A full remote import of a multi-source, multi-context stream (with
/// a passage, an alias, and an association) must land byte-identical
/// content to importing the same file locally — proven by exporting
/// both afterward and comparing the files, the same round-trip
/// `remote_export.rs`'s own full-export test uses.
/// ADR 0038 §3.4 (#883): with `--url`, a refused batch is never
/// packed — the server ends up with the clean source and nothing of
/// the leaky one — and the refusal is named the same way as offline.
#[test]
fn a_remote_import_never_sends_a_batch_the_sensitive_gate_refused() {
    let batches = batch_dir("remote-import-refuse-sensitive");
    let file = batches.join("mixed.jsonl");
    let mail = "takase@example.com";
    std::fs::write(
        &file,
        format!(
            "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"clean.md\", \"create\": {{\"name\": \"sake\", \"description\": \"酒蔵\"}}}}\n\
             {{\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}}\n\
             {{\"passage\": \"青嶺酒造の杜氏は高瀬。\"}}\n\
             {{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"leaky.md\"}}\n\
             {{\"subject\": \"高瀬\", \"label\": \"連絡先\", \"object\": \"{mail}\", \"weight\": 1.0}}\n\
             {{\"passage\": \"高瀬の連絡先は {mail}。\"}}\n"
        ),
    )
    .expect("fixture must be writable");

    let server = Server::start("remote-import-refuse-sensitive");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--refuse-sensitive",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 source(s) applied across 1 context(s)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("import: 1 source(s) refused (sensitive)"),
        "{stdout}"
    );
    assert!(
        stderr.contains("batches[1].associations[0].object: sensitive: email"),
        "{stderr}"
    );
    assert!(
        stderr.contains("batches[1].passage: sensitive: email (paragraph 0)"),
        "{stderr}"
    );
    assert!(
        !stdout.contains(mail) && !stderr.contains(mail),
        "{stdout}\n{stderr}"
    );
    let passages = server.ok(
        "POST",
        &format!("/contexts/{}/sources/lookup", server.cx("sake")),
        Some(serde_json::json!({"source_ids": ["clean.md", "leaky.md"]})),
    );
    assert_eq!(
        passages["passages"]["clean.md"],
        serde_json::json!("青嶺酒造の杜氏は高瀬。")
    );
    assert!(passages["passages"]["leaky.md"].is_null(), "{passages}");

    // A dry run judges the same and exits 1; without the gate the same
    // dry run says nothing about refusals and exits 0.
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--dry-run",
            "--refuse-sensitive",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("dry run: 1 source(s) valid, nothing applied"),
        "{stdout}"
    );
    assert!(
        stdout.contains("import: 1 source(s) refused (sensitive)"),
        "{stdout}"
    );
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--dry-run",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stdout.contains("refused") && !stderr.contains("sensitive"),
        "{stdout}\n{stderr}"
    );
    // Applied without the gate: both batches land, no refusal line.
    let (code, stdout, _) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("import: 2 source(s) applied across 1 context(s)"),
        "{stdout}"
    );
    assert!(!stdout.contains("refused"), "{stdout}");

    // `--json` over the wire: the same failed_batches key as offline.
    let (code, stdout, _) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--json",
            "--refuse-sensitive",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1);
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["batches"].as_array().unwrap().len(), 1);
    assert_eq!(
        report["failed_batches"][0]["source_id"],
        serde_json::json!("leaky.md")
    );
    assert!(
        report["failed_batches"][0]["error"]
            .as_str()
            .unwrap()
            .starts_with("sensitive: batches[1]."),
        "{report}"
    );
    assert!(
        !stdout.contains(mail) && !stderr.contains(mail),
        "{stdout}\n{stderr}"
    );

    // A refused batch and a file that fails validation: nothing is
    // sent, and the --json document still names the refusal.
    let broken = batches.join("broken.jsonl");
    std::fs::write(
        &broken,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"b.md\"}\nnot json\n",
    )
    .expect("fixture must be writable");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--json",
            "--refuse-sensitive",
            file.to_str().unwrap(),
            broken.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("refused during validation"),
        "{report}"
    );
    assert_eq!(
        report["failed_batches"][0]["source_id"],
        serde_json::json!("leaky.md")
    );
    assert!(
        !stdout.contains(mail) && !stderr.contains(mail),
        "{stdout}\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

#[test]
fn a_full_remote_import_matches_the_local_import_of_the_same_stream() {
    let batches = batch_dir("remote-import-full");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"sake\", \"description\": \"酒蔵の知識\"}}\n\
         {\"passage\": \"青嶺酒造の紹介。\\n\\n代表銘柄は青嶺。\", \"stored_at\": 1700000000}\n\
         {\"subject\": \"青嶺酒造\", \"label\": \"代表銘柄\", \"object\": \"青嶺\", \
          \"weight\": 1.0, \"paragraph\": 1}\n\
         {\"alias\": \"Aomine\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}\n\
         {\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"b.md\"}\n\
         {\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 2.0}\n",
    )
    .expect("fixture must be writable");

    let server = Server::start("remote-import-full");
    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stderr.matches("import → ").count(),
        1,
        "the target must print exactly once: {stderr}"
    );
    assert!(
        !stderr.contains("warning:"),
        "same-build CLI and server must not trip the version-skew warning: {stderr}"
    );

    let out_remote = batches.join("out-remote");
    let (code, _stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out_remote.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");

    let local_data = batches.join("local-data");
    let (code, _stdout, stderr) = run_import(&local_data, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");
    let out_local = batches.join("out-local");
    let (code, _stdout, stderr) = run_cli(
        &["export", "--out", out_local.to_str().unwrap()],
        &[("TAGURU_DATA_DIR", local_data.to_str().unwrap())],
    );
    assert_eq!(code, 0, "{stderr}");

    assert_eq!(
        dir_contents(&out_remote),
        dir_contents(&out_local),
        "a remote import must land the same content as the local import of the same stream"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// `--dry-run` sends every request with `?dry_run=true` and writes nothing
/// — the context named in the batch must not exist afterward.
#[test]
fn a_remote_dry_run_previews_every_chunk_and_writes_nothing() {
    let batches = batch_dir("remote-import-dryrun");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n",
    )
    .expect("fixture must be writable");

    let server = Server::start("remote-import-dryrun");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--dry-run",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("dry run:"), "{stdout}");
    assert!(stdout.contains("nothing applied"), "{stdout}");

    assert!(
        server.try_cx("sake").is_none(),
        "a dry run must write nothing"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// `import --json --url` (issue #371) accumulates every chunk's
/// server-answered outcome into one JSON document — proven identical
/// to the local path's own `--json` output for the same stream against
/// an equally empty starting state (the same parity property
/// `a_full_remote_import_matches_the_local_import_of_the_same_stream`
/// pins for the human-readable path).
#[test]
fn remote_json_matches_the_local_jsons_own_shape() {
    let batches = batch_dir("remote-import-json");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n",
    )
    .expect("fixture must be writable");

    let server = Server::start("remote-import-json");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--json",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let remote: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("--json must be one JSON document: {error}\n{stdout}"));
    assert_eq!(remote["dry_run"], serde_json::json!(false));
    let remote_outcome = &remote["batches"][0];
    assert_eq!(
        remote_outcome["context_id"],
        serde_json::json!("cef2e28b-43f0-4b6c-8201-abab0785399f")
    );
    assert_eq!(remote_outcome["created"], serde_json::json!(true));
    assert_eq!(remote_outcome["associations"], serde_json::json!(1));
    assert!(remote.get("groups").is_none(), "{remote}");

    let local_data = batches.join("local-data");
    let (code, local_stdout, stderr) = run_import(&local_data, &["--json", file.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");
    let local: serde_json::Value = serde_json::from_str(&local_stdout).unwrap_or_else(|error| {
        panic!("--json must be one JSON document: {error}\n{local_stdout}")
    });
    assert_eq!(
        local["batches"][0], remote["batches"][0],
        "local and remote --json must report the same outcome for the same stream"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// `--dry-run --json --url` decodes every chunk's server-side preview
/// (`preview_batch`, the exact code path a real apply runs) — exact,
/// unlike the offline `--dry-run --json` path, which never boots and
/// so cannot know `created`/`retracted`.
#[test]
fn remote_dry_run_json_is_exact_because_the_server_previews_it() {
    let batches = batch_dir("remote-import-json-dryrun");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n",
    )
    .expect("fixture must be writable");

    let server = Server::start("remote-import-json-dryrun");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--dry-run",
            "--json",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("--json must be one JSON document: {error}\n{stdout}"));
    assert_eq!(report["dry_run"], serde_json::json!(true));
    let outcome = &report["batches"][0];
    assert_eq!(
        outcome["context_id"],
        serde_json::json!("cef2e28b-43f0-4b6c-8201-abab0785399f")
    );
    assert_eq!(
        outcome["created"],
        serde_json::json!(true),
        "the server's preview_batch knows this even though the offline path cannot: {outcome}"
    );
    assert_eq!(outcome["associations"], serde_json::json!(1));

    assert!(
        server.try_cx("sake").is_none(),
        "a dry run must write nothing"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// A server whose body cap is far smaller than the client's starting
/// 4 MiB budget forces the 413-halving path repeatedly until every
/// chunk fits — and the import still lands every source, across
/// however many chunks that takes.
#[test]
fn a_small_body_cap_forces_multiple_requests_and_the_import_still_lands() {
    let batches = batch_dir("remote-import-smallcap");
    let file = batches.join("seed.jsonl");
    let mut content = String::new();
    for i in 0..6 {
        content.push_str(&format!(
            "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"s{i}.md\", \
             \"create\": {{\"name\": \"sake\", \"description\": \"d\"}}}}\n\
             {{\"subject\": \"s{i}\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}}\n"
        ));
    }
    std::fs::write(&file, &content).expect("fixture must be writable");

    let server = Server::start_with_env(
        "remote-import-smallcap",
        &[("TAGURU_MAX_BODY_BYTES", "600")],
    );
    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.matches("request ").count() > 1,
        "a 600-byte cap must force more than one request: {stdout}"
    );
    assert!(
        stdout.contains("6 source(s) applied across 1 context(s)"),
        "{stdout}"
    );

    let (_, export) = server.call(
        "GET",
        &format!("/contexts/{}/export", server.cx("sake")),
        None,
    );
    let export_text = export.as_str().expect("export is raw text, not JSON");
    for i in 0..6 {
        assert!(
            export_text.contains(&format!("s{i}.md")),
            "source s{i}.md must have landed: {export_text}"
        );
    }

    let _ = std::fs::remove_dir_all(&batches);
}

/// A single batch that alone exceeds the server's (tiny) body cap is a
/// hard, pre-send-style failure naming the source and both remedies —
/// the server's own 413 words ride along too, since this is the one
/// case the client cannot avoid ever sending it.
#[test]
fn a_lone_batch_the_server_still_413s_is_a_hard_error_naming_both_remedies() {
    let batches = batch_dir("remote-import-lone413");
    let file = batches.join("seed.jsonl");
    let passage: String = "青".repeat(500);
    std::fs::write(
        &file,
        format!(
            "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"big.md\", \
             \"create\": {{\"name\": \"sake\", \"description\": \"d\"}}}}\n{{\"passage\": \"{passage}\"}}\n"
        ),
    )
    .expect("fixture must be writable");

    let server =
        Server::start_with_env("remote-import-lone413", &[("TAGURU_MAX_BODY_BYTES", "512")]);
    let (code, _stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("big.md"), "{stderr}");
    assert!(stderr.contains("TAGURU_MAX_BODY_BYTES"), "{stderr}");
    assert!(stderr.contains("split"), "{stderr}");

    assert!(
        server.try_cx("sake").is_none(),
        "a refused lone batch must apply nothing"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// A `group` record in an earlier file, naming contexts a later
/// file's batches create, still restores — proof that group units ride
/// after every batch unit on the wire, the same order the local path
/// already applies them in.
#[test]
fn groups_ride_after_every_batch_chunk_and_restore_remotely() {
    let batches = batch_dir("remote-import-groups");
    let group_file = batches.join("00-group.jsonl");
    std::fs::write(
        &group_file,
        "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\"]}\n",
    )
    .expect("fixture must be writable");
    let batch_file = batches.join("01-batches.jsonl");
    std::fs::write(
        &batch_file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n\
         {\"type\": \"source\", \"context_id\": \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\", \"id\": \"b.md\", \
         \"create\": {\"name\": \"beer\", \"description\": \"d\"}}\n\
         {\"subject\": \"s2\", \"label\": \"l2\", \"object\": \"o2\", \"weight\": 1.0}\n",
    )
    .expect("fixture must be writable");

    let server = Server::start("remote-import-groups");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            group_file.to_str().unwrap(),
            batch_file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("group 'kura'"), "{stdout}");

    let (status, group) = server.call("GET", &format!("/groups/{}", server.gx("kura")), None);
    assert_eq!(status, 200, "{group}");
    assert_eq!(
        group["result"]["context_ids"].as_array().map(Vec::len),
        Some(2)
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// A batch naming a nonexistent context with no `create` block refuses
/// (404, the ordinary `NoContext` refusal) — with a tiny body cap
/// forcing each batch onto its own chunk, the batch before the refusal
/// must have landed and the batch after it must never have been sent.
#[test]
fn a_mid_stream_refusal_reports_the_prefix_and_what_was_never_sent() {
    let batches = batch_dir("remote-import-midrefusal");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"a\", \"description\": \"d\"}}\n\
         {\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n\
         {\"type\": \"source\", \"context_id\": \"ffa63583-dfa6-406b-87d2-84b86b0d693a\", \"id\": \"bad.md\"}\n\
         {\"subject\": \"s2\", \"label\": \"l2\", \"object\": \"o2\", \"weight\": 1.0}\n\
         {\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"c.md\", \
         \"create\": {\"name\": \"c\", \"description\": \"d\"}}\n\
         {\"subject\": \"s3\", \"label\": \"l3\", \"object\": \"o3\", \"weight\": 1.0}\n\
         {\"type\": \"source\", \"context_id\": \"3f79bb7b-435b-4532-9651-daefd374cdc6\", \"id\": \"e.md\", \
         \"create\": {\"name\": \"e\", \"description\": \"d\"}}\n\
         {\"subject\": \"s4\", \"label\": \"l4\", \"object\": \"o4\", \"weight\": 1.0}\n\
         {\"type\": \"schema\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {}, \"relations\": {}}\n\
         {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"context_ids\": [\"ca978112-ca1b-4dca-bac2-31b39a23dc4d\"]}\n",
    )
    .expect("fixture must be writable");

    let server = Server::start_with_env(
        "remote-import-midrefusal",
        &[("TAGURU_MAX_BODY_BYTES", "220")],
    );
    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("refused"), "{stderr}");
    assert!(stderr.contains("landed durably"), "{stderr}");
    // Each unsent KIND is tallied separately — two batches (c, e), one
    // schema record, one group record sat behind the refusal, so each
    // line must carry ITS OWN count, never another kind's (issue #728:
    // groups used to be missing from this tally).
    // …and each names the first never-sent unit of its kind by file
    // and source, and the refused request says what it carried (#863).
    let path = file.display();
    for line in [
        format!(
            "2 source(s) after this request were never sent, from {path}: context 'c' source 'c.md'"
        ),
        format!(
            "1 schema record(s) after this request were never sent, from {path}: context 'ca978112-ca1b-4dca-bac2-31b39a23dc4d' schema"
        ),
        format!("1 group record(s) after this request were never sent, from {path}: group 'g'"),
        format!(
            "this request carried 1 record: {path}: context 'ffa63583-dfa6-406b-87d2-84b86b0d693a' source 'bad.md'"
        ),
    ] {
        assert!(stderr.contains(&line), "missing {line:?} in: {stderr}");
    }

    let (status, _) = server.call("GET", &format!("/contexts/{}", server.cx("a")), None);
    assert_eq!(status, 200, "the batch before the refusal must have landed");
    assert!(
        server.try_cx("c").is_none(),
        "the batch after the refusal must never have been sent"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// The same mid-stream refusal as the test above, but with `--json`:
/// a refused chunk must still print exactly one JSON document — an
/// `error` string naming the refusal, and `batches` holding what
/// already landed before it (the `a` context), never the batch after
/// (`c`, never sent) and never silent stdout on the exit-1 failure.
#[test]
fn a_mid_stream_refusal_with_json_still_emits_one_document_with_an_error_field() {
    let batches = batch_dir("remote-import-midrefusal-json");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"a\", \"description\": \"d\"}}\n\
         {\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n\
         {\"type\": \"source\", \"context_id\": \"ffa63583-dfa6-406b-87d2-84b86b0d693a\", \"id\": \"bad.md\"}\n\
         {\"subject\": \"s2\", \"label\": \"l2\", \"object\": \"o2\", \"weight\": 1.0}\n\
         {\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"c.md\", \
         \"create\": {\"name\": \"c\", \"description\": \"d\"}}\n\
         {\"subject\": \"s3\", \"label\": \"l3\", \"object\": \"o3\", \"weight\": 1.0}\n",
    )
    .expect("fixture must be writable");

    let server = Server::start_with_env(
        "remote-import-midrefusal-json",
        &[("TAGURU_MAX_BODY_BYTES", "220")],
    );
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--json",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!(
            "--json must be one JSON document even on failure: \
             {error}\nstdout: {stdout}\nstderr: {stderr}"
        )
    });
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("context 'ffa63583-dfa6-406b-87d2-84b86b0d693a' does not exist"),
        "{report}"
    );
    let landed: Vec<&str> = report["batches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|outcome| outcome["context_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        landed,
        vec!["ca978112-ca1b-4dca-bac2-31b39a23dc4d"],
        "{report}"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// ADR 0002 §5/§7: a bare `--url` with no value, and a URL carrying
/// userinfo, are both usage errors caught before any request leaves
/// the process — no server needs to be running for either check.
#[test]
fn a_userinfo_url_or_a_valueless_url_flag_is_a_usage_error() {
    let (code, _stdout, stderr) = run_cli(&["import", "--url"], &[]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("--url needs a server URL"), "{stderr}");

    let batches = batch_dir("remote-import-userinfo");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"a.md\", \"create\": {\"name\": \"a\"}}\n",
    )
    .expect("fixture must be writable");
    let (code, _stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            "http://user:tok@127.0.0.1:9",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("TAGURU_API_TOKEN"), "{stderr}");

    let _ = std::fs::remove_dir_all(&batches);
}

/// A malformed `--url`, or one using a scheme `ureq` cannot speak
/// (`file://`, `ftp://` — `url::Url::parse` alone accepts both), is a
/// usage error caught up front — exit 2, never the exit-1
/// "connection lost" shape a request that actually reached `ureq`'s
/// transport would produce. Both checked before any file is even
/// read, so a bad `--url` cannot slip past an otherwise-empty batch
/// stream and exit 0.
#[test]
fn a_malformed_or_non_http_url_is_a_usage_error_not_a_transport_failure() {
    let batches = batch_dir("remote-import-bad-url");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"a.md\", \"create\": {\"name\": \"a\"}}\n",
    )
    .expect("fixture must be writable");

    for (url, needle) in [
        ("not a url at all", "is not a usable base URL"),
        ("file:///etc/passwd", "only supports http/https"),
        ("ftp://127.0.0.1:9/", "only supports http/https"),
    ] {
        let (code, _stdout, stderr) =
            run_cli(&["import", "--url", url, file.to_str().unwrap()], &[]);
        assert_eq!(code, 2, "{url}: {stderr}");
        assert!(stderr.contains(needle), "{url}: {stderr}");
    }

    let _ = std::fs::remove_dir_all(&batches);
}

/// ADR 0002 §5: `--no-embed` only means something offline; combined
/// with `--url` it is a usage error caught before any request leaves
/// the process — proven by pointing `--url` at a port nothing listens
/// on and still getting the usage-error exit code, not a connection
/// failure.
#[test]
fn no_embed_combined_with_url_is_a_usage_error_before_any_request() {
    let batches = batch_dir("remote-import-noembed");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"a.md\", \"create\": {\"name\": \"a\"}}\n",
    )
    .expect("fixture must be writable");
    let (code, _stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            "http://127.0.0.1:1",
            "--no-embed",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("--no-embed"), "{stderr}");
    assert!(stderr.contains("--url"), "{stderr}");

    let _ = std::fs::remove_dir_all(&batches);
}

/// The bearer rides the same environment variables the server reads
/// (ADR 0002 §7): present, the import succeeds; absent, the server's
/// own 401 surfaces as the refusal it is — re-importing is idempotent,
/// so the second (token-less) attempt is safe to make against the same
/// already-landed source.
#[test]
fn the_environment_token_authenticates_and_its_absence_is_the_servers_401() {
    let server = Server::start_with_env("remote-import-auth", &[("TAGURU_API_TOKEN", "sekrit")]);

    let batches = batch_dir("remote-import-auth");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n",
    )
    .expect("fixture must be writable");

    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[("TAGURU_API_TOKEN", "sekrit")],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let (code, _stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("401"), "{stderr}");

    let _ = std::fs::remove_dir_all(&batches);
}

/// A minimal stub answering exactly two requests in order: `GET
/// /health` (a deliberately mismatched version, to trigger the ADR
/// 0002 §10 skew warning) then a 500 for whatever comes next — the
/// same shape `remote_export.rs`'s own stub uses, since only the
/// preflight (which runs before any real request) is under test here.
fn spawn_mismatched_health_stub() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            ("HTTP/1.1 200 OK", r#"{"status":"ok","version":"0.1.0"}"#),
            // /version: this build's record format, so the preflight
            // passes and the import itself is what fails below.
            ("HTTP/1.1 200 OK", r#"{"record_formats":["2026-11-13"]}"#),
            (
                "HTTP/1.1 500 Internal Server Error",
                r#"{"status":"error","code":"internal","error":"stub"}"#,
            ),
        ];
        for (status_line, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{addr}")
}

/// A server whose `/health` names a different minor version prints the
/// skew warning exactly once, on stderr — the positive case the other
/// tests' "no warning on a matching build" assertions cannot exercise.
#[test]
fn a_mismatched_server_version_prints_the_skew_warning_once() {
    let base = spawn_mismatched_health_stub();
    let batches = batch_dir("remote-import-skew");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"a.md\", \"create\": {\"name\": \"a\"}}\n",
    )
    .expect("fixture must be writable");
    let (_code, _stdout, stderr) =
        run_cli(&["import", "--url", &base, file.to_str().unwrap()], &[]);
    assert_eq!(
        stderr.matches("warning:").count(),
        1,
        "a version mismatch must warn exactly once: {stderr}"
    );
    assert!(stderr.contains("0.1.0"), "{stderr}");

    let _ = std::fs::remove_dir_all(&batches);
}

/// A scripted stub: `GET /health` (matching version, no skew warning),
/// `GET /version` (this build's record format), then `POST /import`
/// answers 413 for the whole (2-batch) chunk, 200 for the first half after the client halves it at the batch
/// boundary, then drops the connection on the second half without
/// answering at all — proving both halves of ADR 0002 §9's 413
/// adaptation and §8's "connection lost after chunk N/M" wording,
/// against real accept()/read()/write() rather than a fake `Api`.
fn spawn_413_then_drop_stub() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        // 1) GET /health — matching version, so no skew warning muddies
        //    the assertions below.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let body = format!(
                r#"{{"status":"ok","version":"{}"}}"#,
                env!("CARGO_PKG_VERSION")
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 1b) GET /version — this build's record format, so the
        //     preflight passes.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let body = r#"{"record_formats":["2026-11-13"]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 2) POST /import — the whole (2-batch) chunk is too large.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let body = r#"{"status":"error","code":"payload_too_large","error":"stub: too large"}"#;
            let response = format!(
                "HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 3) POST /import — the first half, after halving at the batch
        //    boundary, lands.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let body = r#"{"status":"ok","result":{"batches":[{"context":"a","source_id":"a.md","created":true,"retracted":0,"associations":1,"aliases":0,"passage_stored":false,"passage_dropped":false,"questions_stored":0,"questions_dropped":0,"sections_stored":0,"sections_dropped":0,"locators_stored":0,"locators_dropped":0,"association_paragraphs_dropped":0}]},"time":0.0}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 4) POST /import — the second half's connection drops with no
        //    response at all.
        if let Ok((stream, _)) = listener.accept() {
            drop(stream);
        }
    });
    format!("http://{addr}")
}

fn spawn_413_twice_then_drop_stub() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        // 1) GET /health — matching version, so no skew warning muddies
        //    the assertions below.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let body = format!(
                r#"{{"status":"ok","version":"{}"}}"#,
                env!("CARGO_PKG_VERSION")
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 1b) GET /version — this build's record format, so the
        //     preflight passes.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let body = r#"{"record_formats":["2026-11-13"]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 2) POST /import — the whole (4-batch) chunk is too large.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let body = r#"{"status":"error","code":"payload_too_large","error":"stub: too large"}"#;
            let response = format!(
                "HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 2b) POST /import — the first half (a, b) is still too large.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let body = r#"{"status":"error","code":"payload_too_large","error":"stub: too large"}"#;
            let response = format!(
                "HTTP/1.1 413 Payload Too Large\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 3) POST /import — the first quarter (a) lands.
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let body = r#"{"status":"ok","result":{"batches":[{"context":"a","source_id":"a.md","created":true,"retracted":0,"associations":1,"aliases":0,"passage_stored":false,"passage_dropped":false,"questions_stored":0,"questions_dropped":0,"sections_stored":0,"sections_dropped":0,"locators_stored":0,"locators_dropped":0,"association_paragraphs_dropped":0}]},"time":0.0}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
        // 4) POST /import — the second quarter (b) drops with no response;
        //    (c, d) are still queued behind it.
        if let Ok((stream, _)) = listener.accept() {
            drop(stream);
        }
    });
    format!("http://{addr}")
}

#[test]
fn a_413_halves_at_the_batch_boundary_and_a_lost_connection_names_the_resume() {
    let base = spawn_413_then_drop_stub();
    let batches = batch_dir("remote-import-413drop");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"a\", \"description\": \"d\"}}\n\
         {\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n\
         {\"type\": \"source\", \"context_id\": \"3e23e816-0039-494a-b389-4f6564e1b134\", \"id\": \"b.md\", \
         \"create\": {\"name\": \"b\", \"description\": \"d\"}}\n\
         {\"subject\": \"s2\", \"label\": \"l2\", \"object\": \"o2\", \"weight\": 1.0}\n",
    )
    .expect("fixture must be writable");

    let (code, stdout, stderr) = run_cli(&["import", "--url", &base, file.to_str().unwrap()], &[]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stderr.contains("warning:"),
        "the matching health version must not warn: {stderr}"
    );
    assert!(stdout.contains("request 1/2"), "stdout: {stdout}");
    assert!(
        stderr.contains("connection lost after request 1/2"),
        "{stderr}"
    );
    assert!(stderr.contains("--dry-run"), "{stderr}");
    // The confirmed prefix ends at a named unit and the unconfirmed
    // chunk says what it carried (#863) — by file and source, since a
    // chunk number maps to nothing the operator holds.
    let path = file.display();
    assert!(
        stderr.contains(&format!(
            "last confirmed: {path}: context 'a' source 'a.md'"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "not confirmed — this request carried 1 record: {path}: context 'b' source 'b.md'"
        )),
        "{stderr}"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// A refusal that carries `issues[]` (a strict schema's domain
/// violation, predicted before any write) names each issue on stderr
/// re-addressed to the file, context, and source of the batch unit it
/// is about (#863) — `batches[0].associations[1].subject` on the wire
/// reads as `<file>: context 'a' source 'b.md': associations[1].subject`
/// for the operator, with the server's expected/actual beside it.
#[test]
fn a_refusal_with_issues_names_the_file_and_item_of_each() {
    let batches = batch_dir("remote-import-issues");
    let seed = batches.join("seed.jsonl");
    std::fs::write(
        &seed,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"a\", \"description\": \"d\"}}\n\
         {\"subject\": \"青嶺酒造\", \"label\": \"schema:type\", \"object\": \"Brewery\", \"weight\": 1.0}\n\
         {\"type\": \"schema\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"mode\": \"strict\", \"closed_labels\": false, \
         \"types\": {\"Brewery\": {\"is_a\": []}, \"Person\": {\"is_a\": []}}, \
         \"relations\": {\"杜氏\": {\"domain\": [\"Brewery\"], \"range\": [\"Person\"]}}}\n",
    )
    .expect("fixture must be writable");
    let violating = batches.join("violating.jsonl");
    std::fs::write(
        &violating,
        "{\"type\": \"source\", \"context_id\": \"ca978112-ca1b-4dca-bac2-31b39a23dc4d\", \"id\": \"b.md\"}\n\
         {\"subject\": \"高瀬\", \"label\": \"schema:type\", \"object\": \"Person\", \"weight\": 1.0}\n\
         {\"subject\": \"高瀬\", \"label\": \"杜氏\", \"object\": \"個人A\", \"weight\": 1.0}\n",
    )
    .expect("fixture must be writable");

    let server = Server::start("remote-import-issues");
    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, seed.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, violating.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("request 1/1 refused"), "{stderr}");
    let addressed = format!(
        "taguru: import: {}: context 'ca978112-ca1b-4dca-bac2-31b39a23dc4d' source 'b.md': associations[1].subject: expected ",
        violating.display()
    );
    assert!(stderr.contains(&addressed), "{stderr}");
    assert!(
        !stderr.contains("the server did not list"),
        "one issue, fully listed — no remainder line: {stderr}"
    );
}

/// A lost connection with chunks still queued behind the dropped one
/// tallies them exactly as a refusal does (#863, CodeRabbit on #888):
/// two 413s split four batches into (a), (b), (c, d); (a) lands, (b)'s
/// connection drops, and the stderr names the two never-sent batches
/// from the first of them.
#[test]
fn a_lost_connection_tallies_the_chunks_still_queued_behind_it() {
    let base = spawn_413_twice_then_drop_stub();
    let batches = batch_dir("remote-import-drop-queued");
    let file = batches.join("seed.jsonl");
    let mut stream = String::new();
    for (context, id) in [
        ("a", "ca978112-ca1b-4dca-bac2-31b39a23dc4d"),
        ("b", "3e23e816-0039-494a-b389-4f6564e1b134"),
        ("c", "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5"),
        ("d", "18ac3e73-43f0-4689-8c51-0e93f9352611"),
    ] {
        stream.push_str(&format!(
            "{{\"type\": \"source\", \"context_id\": \"{id}\", \"id\": \"{context}.md\", \
             \"create\": {{\"name\": \"{context}\", \"description\": \"d\"}}}}\n\
             {{\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}}\n"
        ));
    }
    std::fs::write(&file, stream).expect("fixture must be writable");

    let (code, stdout, stderr) = run_cli(&["import", "--url", &base, file.to_str().unwrap()], &[]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    let path = file.display();
    assert!(
        stderr.contains(&format!(
            "last confirmed: {path}: context 'a' source 'a.md'"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "not confirmed — this request carried 1 record: {path}: context 'b' source 'b.md'"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "2 source(s) after this request were never sent, from {path}: context 'c' source 'c.md'"
        )),
        "{stderr}"
    );
}

/// One batch unit with `pad` extra bytes of subject — for fixtures that
/// need units of chosen relative sizes.
fn padded_batch(id: &str, pad: usize) -> String {
    format!(
        "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"{id}\", \
         \"create\": {{\"name\": \"sake\", \"description\": \"d\"}}}}\n\
         {{\"subject\": \"s{id}{}\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}}\n",
        "x".repeat(pad)
    )
}

/// After a 413 the budget halves to half the refused chunk, and a
/// queued chunk still over that budget is split before it is sent —
/// counted in the live chunk total. Units a, b (≈2×), c, d: the 413'd
/// whole halves into [a b] and [c d]; [a b] is over the halved budget
/// and splits proactively, so three chunks land.
#[test]
fn a_queued_chunk_over_the_halved_budget_is_split_before_sending() {
    let batches = batch_dir("remote-import-proactive-halve");
    let file = batches.join("seed.jsonl");
    let unit = padded_batch("a.md", 0).len();
    let content = [
        padded_batch("a.md", 0),
        padded_batch("b.md", unit),
        padded_batch("c.md", 0),
        padded_batch("d.md", 0),
    ]
    .concat();
    std::fs::write(&file, &content).expect("fixture must be writable");
    // Under the whole stream (5 units' worth), over the [a b] half (3).
    let cap = (unit * 4).to_string();
    let server = Server::start_with_env(
        "remote-import-proactive-halve",
        &[("TAGURU_MAX_BODY_BYTES", cap.as_str())],
    );
    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("request 1/3: 1 source(s)"), "{stdout}");
    assert!(stdout.contains("request 2/3: 1 source(s)"), "{stdout}");
    assert!(stdout.contains("request 3/3: 2 source(s)"), "{stdout}");
    assert!(
        stdout.contains("import: 4 source(s) applied across 1 context(s) in 3 request(s)"),
        "{stdout}"
    );
    // A run with no schema or group records prints no line for either.
    assert!(!stdout.contains("schema record(s)"), "{stdout}");
    assert!(!stdout.contains("group record(s)"), "{stdout}");
    let _ = std::fs::remove_dir_all(&batches);
}

const SCHEMA_GROUP_STREAM: &str = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
     \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
     {\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n\
     {\"type\": \"schema\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"mode\": \"warn\", \
     \"closed_labels\": false, \"types\": {}, \"relations\": {}}\n\
     {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610001\", \"name\": \"kura\", \
     \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}\n";

/// The remote summary tallies schema and group records the server
/// confirmed against the ones sent; `--json` carries them as arrays;
/// a dry run counts them in its one summary line.
#[test]
fn a_remote_import_summarizes_its_schema_and_group_records() {
    let batches = batch_dir("remote-import-schema-group-summary");
    let file = batches.join("seed.jsonl");
    std::fs::write(&file, SCHEMA_GROUP_STREAM).expect("fixture must be writable");

    let server = Server::start("remote-import-schema-group-dry");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--dry-run",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(
            "dry run: 1 source(s), 1 schema record(s) and 1 group record(s) valid, nothing applied"
        ),
        "{stdout}"
    );

    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 of 1 schema record(s) installed"),
        "{stdout}"
    );
    assert!(
        stdout.contains("import: 1 of 1 group record(s) restored"),
        "{stdout}"
    );

    let server = Server::start("remote-import-schema-group-json");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--json",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("--json must be one JSON document: {error}\n{stdout}"));
    assert_eq!(report["batches"][0]["source_id"], json!("a.md"));
    assert_eq!(
        report["schemas"].as_array().map(Vec::len),
        Some(1),
        "{report}"
    );
    assert_eq!(
        report["groups"].as_array().map(Vec::len),
        Some(1),
        "{report}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// A schema-less, group-less remote `--json` run omits both keys,
/// matching the local document byte for byte.
#[test]
fn a_remote_json_without_schemas_or_groups_omits_both_keys() {
    let batches = batch_dir("remote-import-json-omits");
    let file = batches.join("seed.jsonl");
    std::fs::write(&file, padded_batch("a.md", 0)).expect("fixture must be writable");
    let server = Server::start("remote-import-json-omits");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--json",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert!(report.get("schemas").is_none(), "{report}");
    assert!(report.get("groups").is_none(), "{report}");
    let _ = std::fs::remove_dir_all(&batches);
}

/// The client's pre-send budget is half the server's default body cap
/// and inclusive: a unit of exactly that many bytes passes the check
/// (and reaches for the network), one byte more is refused before any
/// request is made.
#[test]
fn the_pre_send_budget_admits_a_unit_exactly_at_it_and_refuses_one_byte_more() {
    const BUDGET: usize = 4 * 1024 * 1024;
    let batches = batch_dir("remote-import-budget-edge");
    let header = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"big.md\", \
                  \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n";
    let fact = "{\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}";
    // No trailing newline: the unit is the whole file, byte for byte.
    let sized = |size: usize| {
        format!(
            "{header}{fact}{}",
            " ".repeat(size - header.len() - fact.len())
        )
    };

    let exact = batches.join("exact.jsonl");
    std::fs::write(&exact, sized(BUDGET)).unwrap();
    let (code, _stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            "http://127.0.0.1:9",
            exact.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(!stderr.contains("alone is"), "{stderr}");
    assert!(stderr.contains("import → http://127.0.0.1:9"), "{stderr}");

    let over = batches.join("over.jsonl");
    std::fs::write(&over, sized(BUDGET + 1)).unwrap();
    let (code, _stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            "http://127.0.0.1:9",
            over.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("alone is 4194305 byte(s), over the 4194304-byte request budget"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("import →"),
        "nothing may be sent: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// A file that exists but cannot be read refuses the whole remote run
/// during validation, counted per file, before any request.
#[cfg(unix)]
#[test]
fn an_unreadable_file_refuses_the_remote_run_during_validation() {
    use std::os::unix::fs::PermissionsExt;
    let batches = batch_dir("remote-import-unreadable");
    let good = batches.join("a.jsonl");
    std::fs::write(&good, padded_batch("a.md", 0)).unwrap();
    let locked = batches.join("b.jsonl");
    std::fs::write(&locked, padded_batch("b.md", 0)).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&locked).is_ok() {
        // Running as root: permissions cannot make a file unreadable.
        let _ = std::fs::remove_dir_all(&batches);
        return;
    }
    let (code, _stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            "http://127.0.0.1:9",
            good.to_str().unwrap(),
            locked.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("1 of 2 file(s) refused during validation; nothing was applied"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("import →"),
        "nothing may be sent: {stderr}"
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    let _ = std::fs::remove_dir_all(&batches);
}

const OVER_HALF_THE_REQUEST_BUDGET: usize = 2_500_000;

fn large_source(context_id: &str, id: &str, create: Option<&str>) -> String {
    let mut header = json!({"type": "source", "context_id": context_id, "id": id});
    if let Some(name) = create {
        header["create"] = json!({"name": name, "description": "d"});
    }
    format!(
        "{header}\n{}\n{}\n",
        json!({"subject": format!("s-{id}"), "label": "l", "object": "o", "weight": 1.0}),
        json!({"passage": "z".repeat(OVER_HALF_THE_REQUEST_BUDGET)}),
    )
}

fn answer_of(report: &Value) -> String {
    let error = report["error"]
        .as_str()
        .expect("a refused run reports its error");
    let (_, answer) = error
        .split_once(" answered ")
        .unwrap_or_else(|| panic!("the error quotes the server's answer: {error}"));
    answer.to_string()
}

fn small_source(context_id: &str, id: &str) -> String {
    format!(
        "{}\n{}\n",
        json!({"type": "source", "context_id": context_id, "id": id}),
        json!({"subject": format!("s-{id}"), "label": "l", "object": "o", "weight": 1.0}),
    )
}

fn dry_run_then_import(
    server: &Server,
    file: &Path,
) -> ((i32, Value, String), (i32, Value, String)) {
    let run = |dry_run: bool| {
        let mut args = vec!["import", "--url", server.base.as_str(), "--json"];
        if dry_run {
            args.push("--dry-run");
        }
        args.push(file.to_str().unwrap());
        let (code, stdout, stderr) = run_cli(&args, &[]);
        let report: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|error| panic!("--json must be one JSON document: {error}\n{stdout}"));
        (code, report, stderr)
    };
    let previewed = run(true);
    let applied = run(false);
    (previewed, applied)
}

#[test]
fn a_remote_dry_run_finds_the_context_an_earlier_request_of_the_run_creates() {
    let batches = batch_dir("remote-import-dryrun-carried-create");
    let file = batches.join("two-requests.jsonl");
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    std::fs::write(
        &file,
        format!(
            "{}{}{}{}{}",
            large_source(context, "a.md", Some("sake")),
            small_source(context, "a2.md"),
            large_source(context, "b.md", None),
            large_source(context, "c.md", None),
            small_source(context, "d.md"),
        ),
    )
    .expect("fixture must be writable");
    let server = Server::start("remote-import-dryrun-carried-create");

    let ((previewed_code, previewed, previewed_stderr), (applied_code, applied, applied_stderr)) =
        dry_run_then_import(&server, &file);

    assert_eq!(applied_code, 0, "{applied}\n{applied_stderr}");
    assert_eq!(previewed_code, 0, "{previewed}\n{previewed_stderr}");
    assert_eq!(
        previewed["batches"], applied["batches"],
        "dry run: {previewed}\nimport: {applied}"
    );
    assert_eq!(
        applied["batches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|outcome| outcome["created"].clone())
            .collect::<Vec<_>>(),
        vec![
            json!(true),
            json!(false),
            json!(false),
            json!(false),
            json!(false)
        ],
        "{applied}"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

#[test]
fn a_remote_dry_run_still_refuses_a_context_no_request_of_the_run_creates() {
    let batches = batch_dir("remote-import-dryrun-uncreated");
    let file = batches.join("two-requests.jsonl");
    let created = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let never_created = "0b0b7f4e-6f6f-4c0a-9d53-2f5c8b1f6a10";
    std::fs::write(
        &file,
        format!(
            "{}{}",
            large_source(created, "a.md", Some("sake")),
            large_source(never_created, "b.md", None),
        ),
    )
    .expect("fixture must be writable");
    let server = Server::start("remote-import-dryrun-uncreated");

    let ((previewed_code, previewed, previewed_stderr), (applied_code, applied, applied_stderr)) =
        dry_run_then_import(&server, &file);

    assert_eq!(applied_code, 1, "{applied}\n{applied_stderr}");
    assert_eq!(previewed_code, 1, "{previewed}\n{previewed_stderr}");
    assert_eq!(answer_of(&previewed), answer_of(&applied), "{previewed}");
    assert_eq!(previewed["batches"], applied["batches"], "{previewed}");
    assert!(
        applied_stderr.contains("does not exist"),
        "{applied_stderr}"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

#[test]
fn a_remote_dry_run_agrees_with_the_import_about_a_type_stated_earlier_in_the_request() {
    let batches = batch_dir("remote-import-dryrun-stream-type");
    let file = batches.join("typed.jsonl");
    let server = Server::start("remote-import-dryrun-stream-type");
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    server.create_with_id(context, json!({"name": "sake", "description": "d"}));
    server.ok(
        "PUT",
        &format!("/contexts/{context}/schema"),
        Some(json!({
            "type": "schema", "mode": "strict", "closed_labels": false,
            "types": {"Brewery": {"is_a": []}, "Person": {"is_a": []}},
            "relations": {"杜氏": {"domain": ["Brewery"], "range": []}}
        })),
    );
    std::fs::write(
        &file,
        format!(
            "{}\n{}\n{}\n{}\n",
            json!({"type": "source", "context_id": context, "id": "types.md"}),
            json!({"subject": "田中", "label": "schema:type", "object": "Person", "weight": 1.0}),
            json!({"type": "source", "context_id": context, "id": "facts.md"}),
            json!({"subject": "田中", "label": "杜氏", "object": "高瀬", "weight": 1.0}),
        ),
    )
    .expect("fixture must be writable");

    let ((previewed_code, previewed, previewed_stderr), (applied_code, applied, applied_stderr)) =
        dry_run_then_import(&server, &file);

    assert_eq!(applied_code, 1, "{applied}\n{applied_stderr}");
    assert_eq!(previewed_code, 1, "{previewed}\n{previewed_stderr}");
    let issues_of = |report: &Value| {
        let answer = answer_of(report);
        let (status, _) = answer
            .split_once(':')
            .expect("the answer starts with its status");
        let (_, issues) = answer
            .split_once("this source file's associations refused")
            .unwrap_or_else(|| panic!("a schema refusal lists its issues: {answer}"));
        (status.to_string(), issues.to_string())
    };
    assert_eq!(issues_of(&previewed), issues_of(&applied), "{previewed}");
    assert!(
        issues_of(&applied).1.contains("got typed as [Person]"),
        "{applied}"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

fn source_of(context_id: &str, id: &str, create: bool, records: &[Value]) -> String {
    let mut header = json!({"type": "source", "context_id": context_id, "id": id});
    if create {
        header["create"] = json!({"name": "sake", "description": "d"});
    }
    std::iter::once(&header)
        .chain(records)
        .map(|record| format!("{record}\n"))
        .collect()
}

fn fact(subject: &str, label: &str, object: &str) -> Value {
    json!({"subject": subject, "label": label, "object": object, "weight": 1.0})
}

fn concept_alias(alias: &str, canonical: &str) -> Value {
    json!({"alias": alias, "canonical": canonical, "kind": "concept"})
}

fn passage_filling_a_request() -> Value {
    json!({"passage": "z".repeat(OVER_HALF_THE_REQUEST_BUDGET)})
}

/// Runs the dry run and then the import of `content` against `server`
/// and requires one answer from both: the exit code, the sources
/// reported, and the refusal's last words. Returns the import's exit
/// code and its error.
fn assert_dry_run_agrees_with_the_import(
    tag: &str,
    server: &Server,
    content: &str,
) -> (i32, String) {
    let file = stream_file(tag, content);
    let ((previewed_code, previewed, previewed_stderr), (applied_code, applied, applied_stderr)) =
        dry_run_then_import(server, &file);
    assert_eq!(
        previewed_code, applied_code,
        "{tag}\ndry run: {previewed_stderr}\nimport: {applied_stderr}"
    );
    assert_eq!(previewed["batches"], applied["batches"], "{tag}");
    let error_of = |report: &Value| report["error"].as_str().unwrap_or_default().to_string();
    let applied_error = error_of(&applied);
    if applied_code != 0 {
        let (status, _) = answer_of(&applied)
            .split_once(':')
            .map(|(status, rest)| (status.to_string(), rest.to_string()))
            .expect("the answer starts with its status");
        assert!(answer_of(&previewed).starts_with(&status), "{previewed}");
        let words = applied_error
            .rsplit_once(" expected ")
            .or_else(|| applied_error.rsplit_once("concept alias "))
            .expect("the refusal names an issue")
            .1;
        assert!(
            error_of(&previewed).contains(words),
            "{tag}\ndry run: {previewed}\nimport: {applied}"
        );
    }
    (applied_code, applied_error)
}

#[test]
fn a_remote_dry_run_judges_types_an_earlier_request_states_or_replaces() {
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let typed = |type_name: &str| fact("田中", "schema:type", type_name);
    let start = |tag: &str| {
        let server = Server::start(tag);
        server.create_with_id(context, json!({"name": "sake", "description": "d"}));
        server.ok(
            "PUT",
            &format!("/contexts/{context}/schema"),
            Some(json!({
                "type": "schema", "mode": "strict", "closed_labels": false,
                "types": {"Brewery": {"is_a": []}, "Person": {"is_a": []}},
                "relations": {"杜氏": {"domain": ["Brewery"], "range": []}}
            })),
        );
        server
    };
    let over_two_requests = |type_name: &str| {
        source_of(
            context,
            "types.md",
            false,
            &[typed(type_name), passage_filling_a_request()],
        ) + &source_of(
            context,
            "facts.md",
            false,
            &[fact("田中", "杜氏", "高瀬"), passage_filling_a_request()],
        )
    };

    let tag = "remote-dryrun-type-violated";
    let (code, error) =
        assert_dry_run_agrees_with_the_import(tag, &start(tag), &over_two_requests("Person"));
    assert_eq!(code, 1);
    assert!(error.contains("got typed as [Person]"), "{error}");

    let tag = "remote-dryrun-type-corrected";
    let server = start(tag);
    let (status, body) = post_import(
        &server,
        &source_of(context, "types.md", false, &[typed("Person")]),
        None,
    );
    assert_eq!(status, 200, "{body}");
    let (code, error) =
        assert_dry_run_agrees_with_the_import(tag, &server, &over_two_requests("Brewery"));
    assert_eq!(code, 0, "{error}");
}

#[test]
fn a_remote_dry_run_judges_aliases_against_the_names_and_aliases_of_earlier_requests() {
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let first = source_of(
        context,
        "a.md",
        true,
        &[
            fact("X", "r", "Y"),
            concept_alias("a", "X"),
            passage_filling_a_request(),
        ],
    );
    for (tag, second, expected) in [
        (
            "remote-dryrun-alias-of-an-earlier-name",
            vec![
                concept_alias("y", "Y"),
                json!({"alias": "rel", "canonical": "r", "kind": "label"}),
            ],
            0,
        ),
        (
            "remote-dryrun-alias-onto-an-earlier-alias",
            vec![concept_alias("b", "a")],
            0,
        ),
        (
            "remote-dryrun-alias-taken-by-an-earlier-request",
            vec![fact("Z", "r", "W"), concept_alias("a", "Z")],
            1,
        ),
    ] {
        let mut second = second;
        second.push(passage_filling_a_request());
        let content = format!("{first}{}", source_of(context, "b.md", false, &second));
        let (code, error) =
            assert_dry_run_agrees_with_the_import(tag, &Server::start(tag), &content);
        assert_eq!(code, expected, "{tag}: {error}");
    }
}

/// Many requests under a small body cap, whose sources lean on each
/// other: aliases, a source that is only a passage, one that is only a
/// header, an annotation id two sources bring, two contexts.
#[test]
fn a_remote_dry_run_over_many_requests_reports_what_the_import_reports() {
    let contexts = [
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        "0b0b7f4e-6f6f-4c0a-9d53-2f5c8b1f6a10",
    ];
    let note = |id: &str| {
        json!({"annotation": "a note", "id": id, "text_sha256": "a".repeat(64),
            "created_at": 1})
    };
    let passage = json!({"passage": "z".repeat(1_500)});
    let mut content = String::new();
    for (index, id) in ["s0", "s1", "s2", "s3", "s4", "s5"].into_iter().enumerate() {
        for context in contexts {
            let mut records = match index {
                0 => vec![fact("X", "r", "Y"), concept_alias("a", "X")],
                1 => vec![],
                2 => vec![concept_alias("b", "a")],
                3 => vec![fact("b", "r", "Z")],
                4 => vec![fact("b", "r", "Z"), concept_alias("c", "Z")],
                _ => vec![concept_alias("a", "b")],
            };
            if index != 3 {
                records.push(passage.clone());
                records.push(note(if index % 2 == 0 { "even" } else { id }));
            }
            content.push_str(&source_of(context, id, index == 0, &records));
        }
    }
    let tag = "remote-dryrun-many-requests";
    let server = Server::start_with_env(tag, &[("TAGURU_MAX_BODY_BYTES", "4096")]);
    let file = stream_file(tag, &content);

    let ((previewed_code, previewed, previewed_stderr), (applied_code, applied, applied_stderr)) =
        dry_run_then_import(&server, &file);

    assert_eq!(applied_code, 0, "{applied}\n{applied_stderr}");
    assert_eq!(previewed_code, 0, "{previewed}\n{previewed_stderr}");
    assert_eq!(previewed["batches"], applied["batches"]);
    assert_eq!(applied["batches"].as_array().unwrap().len(), 12);

    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--dry-run",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    let reported: usize = stdout
        .lines()
        .filter(|line| line.starts_with("request "))
        .map(|line| {
            let (_, summary) = line.split_once(": ").unwrap();
            let (count, _) = summary.split_once(' ').unwrap();
            count.parse::<usize>().unwrap()
        })
        .sum();
    assert_eq!(reported, 12, "{stdout}");
}

/// The router cuts a request wherever the shard changes, so each
/// `context`'s repeated sources have to arrive beside its own ones.
#[test]
fn a_remote_dry_run_through_the_router_judges_each_context_against_its_earlier_sources() {
    let contexts = [
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        "0b0b7f4e-6f6f-4c0a-9d53-2f5c8b1f6a10",
    ];
    let shards = [
        Server::start("remote-dryrun-router-a"),
        Server::start("remote-dryrun-router-b"),
    ];
    let router = Server::start_router(
        "remote-dryrun-router",
        &format!(
            "{} = {}\n{} = {}\n* = {}\n",
            contexts[0], shards[0].base, contexts[1], shards[1].base, shards[0].base
        ),
        &[],
    );
    let naming = [fact("X", "r", "Y"), concept_alias("a", "X")];
    let leaning = [concept_alias("b", "a")];
    let filling = [passage_filling_a_request()];
    let content = [
        source_of(contexts[1], "a.md", true, &naming),
        source_of(contexts[0], "a.md", true, &naming),
        source_of(contexts[0], "b.md", false, &filling),
        source_of(contexts[1], "b.md", false, &filling),
        source_of(contexts[1], "c.md", false, &leaning),
        source_of(contexts[0], "c.md", false, &leaning),
    ]
    .concat();
    let (code, error) =
        assert_dry_run_agrees_with_the_import("remote-dryrun-router", &router, &content);
    assert_eq!(code, 0, "{error}");
}

/// The issue of a refusal behind repeated sources is addressed to the
/// source that has it, not to the one at the same place of the request
/// the import would send.
#[test]
fn a_refusal_behind_repeated_sources_names_the_source_it_is_about() {
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let content = [
        source_of(
            context,
            "a.md",
            true,
            &[
                fact("X", "r", "Y"),
                concept_alias("a", "X"),
                passage_filling_a_request(),
            ],
        ),
        source_of(context, "b.md", false, &[passage_filling_a_request()]),
        source_of(
            context,
            "c.md",
            false,
            &[fact("Z", "r", "W"), concept_alias("a", "Z")],
        ),
    ]
    .concat();
    let tag = "remote-dryrun-refusal-address";
    let server = Server::start(tag);
    let file = stream_file(tag, &content);

    let ((previewed_code, _, previewed_stderr), (applied_code, _, applied_stderr)) =
        dry_run_then_import(&server, &file);

    assert_eq!((previewed_code, applied_code), (1, 1));
    let issue_line = |stderr: &str| {
        stderr
            .lines()
            .find(|line| {
                line.contains("already resolves to a different record")
                    && !line.contains(" answered ")
            })
            .unwrap_or_else(|| panic!("the refusal lists its issue: {stderr}"))
            .to_string()
    };
    assert!(
        issue_line(&previewed_stderr).contains("source 'c.md': concepts['a']"),
        "{previewed_stderr}"
    );
    assert_eq!(issue_line(&previewed_stderr), issue_line(&applied_stderr));
    assert!(
        previewed_stderr.contains("also counts the 1 source(s) of earlier requests"),
        "{previewed_stderr}"
    );
}

fn facts_with_long_names(id: &str, bytes: usize) -> Vec<Value> {
    (0..bytes / 1_000)
        .map(|index| fact(&format!("{id}-{index}-{}", "x".repeat(920)), "l", "o"))
        .collect()
}

#[test]
fn a_remote_dry_run_that_cannot_repeat_the_earlier_sources_stops_and_says_so() {
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let content: String = ["a.md", "b.md", "c.md", "d.md"]
        .iter()
        .map(|id| source_of(context, id, true, &facts_with_long_names(id, 2_200_000)))
        .collect();
    let tag = "remote-dryrun-cannot-repeat";
    let server = Server::start(tag);
    let file = stream_file(tag, &content);

    let ((previewed_code, previewed, previewed_stderr), (applied_code, applied, applied_stderr)) =
        dry_run_then_import(&server, &file);

    assert_eq!(previewed_code, 1, "{previewed_stderr}");
    let error = previewed["error"].as_str().unwrap();
    assert!(
        error.contains("cannot preview the rest of this run, from ")
            && error.contains("source 'c.md'")
            && error.contains("The real import repeats nothing and is not affected"),
        "{error}"
    );
    assert!(previewed_stderr.contains(error), "{previewed_stderr}");
    assert!(
        previewed_stderr.contains("1 source(s) after this request were never sent, from ")
            && previewed_stderr.contains(
                "2 request(s) of the dry run previewed cleanly before this; nothing was applied"
            ),
        "{previewed_stderr}"
    );
    assert_eq!(applied_code, 0, "{applied_stderr}");
    assert_eq!(
        previewed["batches"].as_array().unwrap()[..],
        applied["batches"].as_array().unwrap()[..2]
    );
}

#[test]
fn a_413_for_the_repeated_sources_is_told_apart_from_a_413_for_the_source_itself() {
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let cap = [("TAGURU_MAX_BODY_BYTES", "65536")];
    let first = source_of(context, "a.md", true, &facts_with_long_names("a", 40_000));

    let tag = "remote-dryrun-413-repeated";
    let server = Server::start_with_env(tag, &cap);
    let file = stream_file(
        tag,
        &format!(
            "{first}{}",
            source_of(context, "b.md", false, &facts_with_long_names("b", 40_000))
        ),
    );
    let ((previewed_code, previewed, previewed_stderr), (applied_code, _, applied_stderr)) =
        dry_run_then_import(&server, &file);
    assert_eq!(previewed_code, 1, "{previewed_stderr}");
    assert!(
        previewed["error"]
            .as_str()
            .unwrap()
            .contains("cannot preview the rest of this run"),
        "{previewed}"
    );
    assert_eq!(previewed["batches"].as_array().unwrap().len(), 1);
    assert_eq!(applied_code, 0, "{applied_stderr}");

    let tag = "remote-dryrun-413-itself";
    let server = Server::start_with_env(tag, &cap);
    let file = stream_file(
        tag,
        &format!(
            "{first}{}",
            source_of(context, "b.md", false, &facts_with_long_names("b", 80_000))
        ),
    );
    let ((previewed_code, previewed, previewed_stderr), (applied_code, applied, applied_stderr)) =
        dry_run_then_import(&server, &file);
    assert_eq!((previewed_code, applied_code), (1, 1), "{previewed_stderr}");
    assert_eq!(previewed["batches"], applied["batches"]);
    for stderr in [&previewed_stderr, &applied_stderr] {
        assert!(
            stderr.contains("source 'b.md'")
                && stderr.contains(
                    "was refused by the server as too large, and cannot be split further"
                ),
            "{stderr}"
        );
    }
}

const SAKE: &str = "cef2e28b-43f0-4b6c-8201-abab0785399f";
const TINY_BODY_CAP: (&str, &str) = ("TAGURU_MAX_BODY_BYTES", "260");

fn nested_group_id(name: &str) -> String {
    let mut tail = String::new();
    for byte in name.bytes().take(6) {
        tail.push_str(&format!("{byte:02x}"));
    }
    format!("00000000-0000-4000-9000-{tail:0<12}")
}

fn group_line(name: &str, contexts: &[&str], children: &[&str]) -> String {
    let mut record = json!({"type": "group", "id": nested_group_id(name), "name": name});
    if !contexts.is_empty() {
        record["context_ids"] = json!(contexts);
    }
    if !children.is_empty() {
        record["group_ids"] = json!(
            children
                .iter()
                .map(|child| nested_group_id(child))
                .collect::<Vec<_>>()
        );
    }
    format!("{record}\n")
}

fn source_creating_sake() -> String {
    format!(
        "{}\n{}\n",
        json!({"type": "source", "context_id": SAKE, "id": "a.md",
            "create": {"name": "sake", "description": "d"}}),
        json!({"subject": "s", "label": "l", "object": "o", "weight": 1.0}),
    )
}

fn nesting_by_group_name(server: &Server) -> std::collections::BTreeMap<String, Value> {
    let listing = server.ok("GET", "/groups", None);
    listing["groups"]
        .as_array()
        .expect("group rows")
        .iter()
        .map(|row| {
            (
                row["name"].as_str().expect("a group name").to_string(),
                json!({"id": row["id"], "context_ids": row["context_ids"],
                    "group_ids": row["group_ids"]}),
            )
        })
        .collect()
}

struct OfflineImport {
    code: i32,
    stderr: String,
    nesting: std::collections::BTreeMap<String, Value>,
    sake_exists: bool,
}

fn offline_import_of(tag: &str, file: &Path) -> OfflineImport {
    let data_dir = batch_dir(&format!("{tag}-offline-data"));
    let (code, _stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    let server = Server::start_on(&format!("{tag}-offline"), data_dir);
    OfflineImport {
        code,
        stderr,
        nesting: nesting_by_group_name(&server),
        sake_exists: server.try_cx("sake").is_some(),
    }
}

fn remote_import(server: &Server, file: &Path) -> (i32, String, String) {
    run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    )
}

fn restored_group_names(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("group '"))
        .filter_map(|rest| rest.split('\'').next())
        .collect()
}

struct StreamFile(std::path::PathBuf);

impl std::ops::Deref for StreamFile {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for StreamFile {
    fn drop(&mut self) {
        if let Some(directory) = self.0.parent() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

fn stream_file(tag: &str, content: &str) -> StreamFile {
    let file = batch_dir(tag).join("seed.jsonl");
    std::fs::write(&file, content).expect("fixture must be writable");
    StreamFile(file)
}

#[test]
fn a_parent_group_the_request_budget_cuts_off_from_its_child_still_restores() {
    let tag = "remote-import-nested-over-budget";
    let request_budget = 4 * 1024 * 1024;
    let source = format!(
        "{}\n{}\n",
        json!({"type": "source", "context_id": SAKE, "id": "a.md",
            "create": {"name": "sake", "description": "d"}}),
        json!({"passage": "z".repeat(request_budget - 2_000)}),
    );
    let child = format!(
        "{}\n",
        json!({"type": "group", "id": nested_group_id("child"), "name": "child",
            "description": "d".repeat(4_000), "context_ids": [SAKE]})
    );
    let content = [source, group_line("parent", &[], &["child"]), child].concat();
    let file = stream_file(tag, &content);
    let offline = offline_import_of(tag, &file);
    assert_eq!(offline.code, 0, "{}", offline.stderr);

    let server = Server::start(tag);
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            "--dry-run",
            file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("request 2/2: schema/group record(s) only"),
        "{stdout}"
    );
    assert!(
        stdout.contains("dry run: 1 source(s) and 2 group record(s) valid, nothing applied"),
        "{stdout}"
    );
    assert!(
        server.try_gx("parent").is_none(),
        "a dry run writes nothing"
    );

    let (code, stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 source(s) applied across 1 context(s) in 2 request(s)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("import: 2 of 2 group record(s) restored"),
        "{stdout}"
    );
    assert_eq!(restored_group_names(&stdout), vec!["parent", "child"]);
    assert_eq!(nesting_by_group_name(&server), offline.nesting);
    assert_eq!(
        offline.nesting["parent"]["group_ids"],
        json!([nested_group_id("child")])
    );

    let (code, stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.matches("— unchanged").count(), 2, "{stdout}");
    assert_eq!(nesting_by_group_name(&server), offline.nesting);
}

fn assert_remote_matches_offline_one_record_per_request(
    tag: &str,
    content: &str,
    sent_in_order: &[&str],
) {
    let file = stream_file(tag, content);
    let offline = offline_import_of(tag, &file);
    assert_eq!(offline.code, 0, "{}", offline.stderr);
    assert_eq!(offline.nesting.len(), sent_in_order.len());

    let server = Server::start_with_env(tag, &[TINY_BODY_CAP]);
    let (code, stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(restored_group_names(&stdout), sent_in_order, "{stdout}");
    assert_eq!(
        stdout.matches("schema/group record(s) only").count(),
        sent_in_order.len(),
        "every group record must have travelled alone: {stdout}"
    );
    assert_eq!(nesting_by_group_name(&server), offline.nesting);
}

#[test]
fn three_levels_of_groups_sent_one_per_request_restore_from_the_leaf_up() {
    let content = [
        source_creating_sake(),
        group_line("top", &[], &["middle"]),
        group_line("middle", &[], &["leaf"]),
        group_line("leaf", &[SAKE], &[]),
    ]
    .concat();
    assert_remote_matches_offline_one_record_per_request(
        "remote-import-nested-chain",
        &content,
        &["leaf", "middle", "top"],
    );
}

#[test]
fn a_diamond_of_groups_sent_one_per_request_restores_the_shared_child_first() {
    let content = [
        source_creating_sake(),
        group_line("top", &[], &["left", "right"]),
        group_line("left", &[], &["bottom"]),
        group_line("right", &[], &["bottom"]),
        group_line("bottom", &[SAKE], &[]),
    ]
    .concat();
    assert_remote_matches_offline_one_record_per_request(
        "remote-import-nested-diamond",
        &content,
        &["bottom", "left", "right", "top"],
    );
}

#[test]
fn a_parent_group_naming_a_child_the_server_already_has_restores_alone() {
    let tag = "remote-import-nested-standing-child";
    let server = Server::start_with_env(tag, &[TINY_BODY_CAP]);
    let standing = server.create_group("standing", None);
    let parent = json!({"type": "group", "id": nested_group_id("parent"), "name": "parent",
        "group_ids": [standing, nested_group_id("fresh")]});
    let content = format!("{parent}\n{}", group_line("fresh", &[], &[]));
    let file = stream_file(tag, &content);

    let (code, stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(restored_group_names(&stdout), vec!["fresh", "parent"]);
    assert_eq!(
        nesting_by_group_name(&server)["parent"]["group_ids"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

fn refusal_of(stderr: &str) -> &str {
    let from = stderr
        .find("group '")
        .unwrap_or_else(|| panic!("the refusal names a group: {stderr}"));
    stderr[from..].lines().next().unwrap()
}

#[test]
fn a_nesting_loop_is_refused_as_the_offline_import_refuses_it() {
    let tag = "remote-import-nested-loop";
    let content = [
        source_creating_sake(),
        group_line("apart", &[SAKE], &[]),
        group_line("ring-a", &[], &["ring-b"]),
        group_line("ring-b", &[], &["ring-a"]),
    ]
    .concat();
    let file = stream_file(tag, &content);
    let offline = offline_import_of(tag, &file);
    assert_eq!(offline.code, 1, "{}", offline.stderr);
    assert!(offline.sake_exists);
    assert!(offline.nesting.is_empty(), "{:?}", offline.nesting);

    let server = Server::start(tag);
    let (code, _stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 1, "{stderr}");
    assert!(server.try_cx("sake").is_some());
    assert_eq!(nesting_by_group_name(&server), offline.nesting);
    assert!(
        refusal_of(&stderr).starts_with(refusal_of(&offline.stderr).trim_end()),
        "offline: {}\nremote: {stderr}",
        offline.stderr
    );
}

#[test]
fn a_child_group_nothing_brings_is_refused_as_the_offline_import_refuses_it() {
    let tag = "remote-import-nested-missing-child";
    let content = [
        source_creating_sake(),
        group_line("apart", &[SAKE], &[]),
        group_line("parent", &[], &["absent"]),
    ]
    .concat();
    let file = stream_file(tag, &content);
    let offline = offline_import_of(tag, &file);
    assert_eq!(offline.code, 1, "{}", offline.stderr);
    assert!(offline.sake_exists);
    assert!(offline.nesting.is_empty(), "{:?}", offline.nesting);

    let server = Server::start(tag);
    let (code, _stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 1, "{stderr}");
    assert!(server.try_cx("sake").is_some());
    assert_eq!(nesting_by_group_name(&server), offline.nesting);
    assert!(
        refusal_of(&stderr).starts_with(refusal_of(&offline.stderr).trim_end()),
        "offline: {}\nremote: {stderr}",
        offline.stderr
    );
}

#[test]
fn a_run_refused_between_its_group_requests_converges_when_the_corrected_stream_is_rerun() {
    let tag = "remote-import-nested-rerun";
    let naming_an_absent_child = [
        source_creating_sake(),
        group_line("top", &[], &["middle"]),
        group_line("middle", &[], &["leaf", "absent"]),
        group_line("leaf", &[SAKE], &[]),
    ]
    .concat();
    let server = Server::start_with_env(tag, &[TINY_BODY_CAP]);
    let broken = stream_file(tag, &naming_an_absent_child);
    let (code, stdout, stderr) = remote_import(&server, &broken);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("answered 404"), "{stderr}");
    assert!(stderr.contains(&nested_group_id("absent")), "{stderr}");
    assert!(
        stderr.contains("1 group record(s) after this request were never sent"),
        "{stderr}"
    );
    assert!(server.try_cx("sake").is_some());
    assert_eq!(
        nesting_by_group_name(&server)
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["leaf"],
        "the request before the refused one stays applied"
    );

    let corrected_tag = format!("{tag}-corrected");
    let corrected = stream_file(
        &corrected_tag,
        &[naming_an_absent_child, group_line("absent", &[], &[])].concat(),
    );
    let offline = offline_import_of(&corrected_tag, &corrected);
    assert_eq!(offline.code, 0, "{}", offline.stderr);
    let (code, stdout, stderr) = remote_import(&server, &corrected);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        restored_group_names(&stdout),
        vec!["leaf", "absent", "middle", "top"]
    );
    assert!(
        stdout.contains("group 'leaf'") && stdout.matches("— unchanged").count() == 1,
        "{stdout}"
    );
    assert_eq!(nesting_by_group_name(&server), offline.nesting);

    let (code, stdout, stderr) = remote_import(&server, &corrected);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(stdout.matches("— unchanged").count(), 4, "{stdout}");
    assert_eq!(nesting_by_group_name(&server), offline.nesting);
}

#[test]
fn group_records_over_the_servers_body_cap_are_split_with_every_child_ahead_of_its_parent() {
    let tag = "remote-import-nested-groups-over-cap";
    let parents = 8;
    let children = 100;
    let child_name = |index: usize| format!("child-{index:04}");
    let parent_name = |index: usize| format!("parent-{index}");
    let mut content = String::new();
    for index in 0..parents {
        let child = child_name(children - 1 - index);
        content.push_str(&format!(
            "{}\n",
            json!({"type": "group", "id": nested_group_id(&format!("p{index}")),
                "name": parent_name(index),
                "group_ids": [numbered_group_id(&child)]})
        ));
    }
    for index in 0..children {
        let name = child_name(index);
        content.push_str(&format!(
            "{}\n",
            json!({"type": "group", "id": numbered_group_id(&name), "name": name,
                "description": "d".repeat(4_000)})
        ));
    }
    let file = stream_file(tag, &content);
    let offline = offline_import_of(tag, &file);
    assert_eq!(offline.code, 0, "{}", offline.stderr);

    let server = Server::start_with_env(tag, &[("TAGURU_MAX_BODY_BYTES", "150000")]);
    let (code, stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(&format!(
            "import: {0} of {0} group record(s) restored",
            parents + children
        )),
        "{stdout}"
    );
    assert!(
        stdout.matches("schema/group record(s) only").count() >= 3,
        "{stdout}"
    );
    let sent = restored_group_names(&stdout);
    let sent_at = |name: &str| {
        sent.iter()
            .position(|sent| *sent == name)
            .unwrap_or_else(|| panic!("{name} was not restored: {stdout}"))
    };
    for index in 0..parents {
        assert!(
            sent_at(&child_name(children - 1 - index)) < sent_at(&parent_name(index)),
            "{stdout}"
        );
    }
    assert_eq!(sent[..2], ["child-0099", "parent-0"]);
    assert_eq!(sent[parents * 2], "child-0000");
    assert_eq!(nesting_by_group_name(&server), offline.nesting);
}

#[test]
fn group_records_are_sent_whole_after_a_413_for_a_request_that_carried_sources_too() {
    let tag = "remote-import-nested-whole-after-413";
    let server = Server::start_with_env(tag, &[("TAGURU_MAX_BODY_BYTES", "600")]);
    let standing = stream_file(
        &format!("{tag}-standing"),
        &[
            group_line("a", &[], &["b"]),
            group_line("b", &[], &["c"]),
            group_line("c", &[], &[]),
        ]
        .concat(),
    );
    let (code, stdout, stderr) = remote_import(&server, &standing);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let source = format!(
        "{}\n{}\n",
        json!({"type": "source", "context_id": SAKE, "id": "a.md",
            "create": {"name": "sake", "description": "d"}}),
        json!({"passage": "z".repeat(200)}),
    );
    let moving_a_off_b = [
        source,
        group_line("c", &[], &["d"]),
        group_line("d", &[], &[]),
        group_line("a", &[], &["z"]),
        group_line("z", &[], &[]),
    ]
    .concat();
    let file = stream_file(tag, &moving_a_off_b);
    let (code, stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 source(s) applied across 1 context(s) in 2 request(s)"),
        "{stdout}"
    );
    assert_eq!(restored_group_names(&stdout), vec!["c", "d", "a", "z"]);
    let nesting = nesting_by_group_name(&server);
    assert_eq!(nesting["a"]["group_ids"], json!([nested_group_id("z")]));
    assert_eq!(nesting["b"]["group_ids"], json!([nested_group_id("c")]));
    assert_eq!(nesting["c"]["group_ids"], json!([nested_group_id("d")]));
}

#[test]
fn group_records_over_the_request_budget_are_split_with_every_child_ahead_of_its_parent() {
    let tag = "remote-import-nested-groups-over-budget";
    let parents = 4;
    let children = 172;
    let description_sent_at_six_times_its_size = "\u{1}".repeat(4_096);
    let child_name = |index: usize| format!("child-{index:04}");
    let mut content = String::new();
    let mut groups_without_a_parent = String::new();
    for index in 0..parents {
        let child = child_name(children - 1 - index);
        content.push_str(&format!(
            "{}\n",
            json!({"type": "group", "id": nested_group_id(&format!("p{index}")),
                "name": format!("parent-{index}"),
                "group_ids": [numbered_group_id(&child)]})
        ));
    }
    for index in 0..children {
        let name = child_name(index);
        let line = format!(
            "{}\n",
            json!({"type": "group", "id": numbered_group_id(&name), "name": name,
                "description": description_sent_at_six_times_its_size})
        );
        content.push_str(&line);
        if index < children - parents {
            groups_without_a_parent.push_str(&line);
        }
    }
    assert!(content.len() > 4 * 1024 * 1024 + 4_096 * parents);
    let file = stream_file(tag, &content);

    let already_restored = stream_file(&format!("{tag}-standing"), &groups_without_a_parent);
    let data_dir = batch_dir(&format!("{tag}-data"));
    let (code, _stdout, stderr) = run_import(&data_dir, &[already_restored.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");

    let server = Server::start_on(tag, data_dir);
    let (code, stdout, stderr) = remote_import(&server, &file);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(&format!(
            "import: {0} of {0} group record(s) restored",
            parents + children
        )),
        "{stdout}"
    );
    assert_eq!(stdout.matches("— created").count(), 2 * parents, "{stdout}");
    assert!(stdout.contains("in 2 request(s)"), "{stdout}");
    let sent = restored_group_names(&stdout);
    assert_eq!(
        sent[..9],
        [
            "child-0171",
            "parent-0",
            "child-0170",
            "parent-1",
            "child-0169",
            "parent-2",
            "child-0168",
            "parent-3",
            "child-0000"
        ]
    );
    let last_parent = server.ok("GET", &format!("/groups/{}", nested_group_id("p3")), None);
    assert_eq!(
        last_parent["group_ids"],
        json!([numbered_group_id(&child_name(children - 4))])
    );
    assert_eq!(
        server.ok("GET", "/groups", None)["total"],
        json!(parents + children)
    );
}

fn numbered_group_id(name: &str) -> String {
    let digits: String = name.chars().filter(char::is_ascii_digit).collect();
    format!("00000000-0000-4000-9000-{digits:0>12}")
}

#[derive(Clone, Copy, PartialEq)]
enum OverTheCap {
    Answers413ThenCloses,
    ClosesWithoutAnAnswer,
}

#[derive(Clone, Copy, PartialEq)]
enum UnderTheCap {
    Lands,
    ClosesWithoutAnAnswer,
}

struct BodyReadingStub {
    base: String,
    import_sizes: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
}

impl BodyReadingStub {
    fn import_sizes(&self) -> Vec<usize> {
        self.import_sizes.lock().unwrap().clone()
    }
}

const STUB_CAP: usize = 64 * 1024;
const STUB_CONTEXT: &str = "cef2e28b-43f0-4b6c-8201-abab0785399f";

fn read_head(stream: &mut std::net::TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap_or(0) == 0 {
            break;
        }
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

fn answer(stream: &mut std::net::TcpStream, status_line: &str, body: &str) {
    let response = format!(
        "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

/// A server as taguru was before #1454: it invites the body of every
/// `POST /import` with `100 Continue`, and for one over [`STUB_CAP`]
/// stops reading after the first kilobyte and closes on the rest.
fn spawn_body_reading_stub(over: OverTheCap, under: UnderTheCap) -> BodyReadingStub {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let import_sizes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = import_sizes.clone();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let head = read_head(&mut stream);
            if head.starts_with("GET /health") {
                let body = json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")});
                answer(&mut stream, "HTTP/1.1 200 OK", &body.to_string());
                continue;
            }
            if head.starts_with("GET /version") {
                answer(
                    &mut stream,
                    "HTTP/1.1 200 OK",
                    r#"{"record_formats":["2026-11-13"]}"#,
                );
                continue;
            }
            let size: usize = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())?
                })
                .expect("an import request declares its length");
            seen.lock().unwrap().push(size);
            let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            if size > STUB_CAP {
                let mut start_of_body = [0u8; 1024];
                let _ = stream.read_exact(&mut start_of_body);
                if over == OverTheCap::Answers413ThenCloses {
                    answer(
                        &mut stream,
                        "HTTP/1.1 413 Payload Too Large",
                        r#"{"status":"error","code":"payload_too_large","error":"stub: too large"}"#,
                    );
                }
                continue;
            }
            let mut body = vec![0u8; size];
            if stream.read_exact(&mut body).is_err() || under == UnderTheCap::ClosesWithoutAnAnswer
            {
                continue;
            }
            let sources = String::from_utf8_lossy(&body)
                .lines()
                .filter(|line| line.contains(r#""type":"source""#))
                .count();
            let outcome = json!({"context_id": STUB_CONTEXT, "source_id": "s", "created": false,
                "retracted": 0, "associations": 0, "aliases": 0, "passage_stored": true});
            let landed = json!({"status": "ok", "result": {"batches": vec![outcome; sources]}});
            answer(&mut stream, "HTTP/1.1 200 OK", &landed.to_string());
        }
    });
    BodyReadingStub {
        base: format!("http://{addr}"),
        import_sizes,
    }
}

fn sources_with_passages(count: usize, passage_bytes: usize) -> String {
    (0..count)
        .map(|index| {
            format!(
                "{}\n{}\n",
                json!({"type": "source", "context_id": STUB_CONTEXT, "id": format!("s{index}"),
                    "create": {"name": "sake", "description": "d"}}),
                json!({"passage": "z".repeat(passage_bytes)}),
            )
        })
        .collect()
}

const SOURCES_FAR_OVER_THE_STUB_CAP: usize = 800;
const SOURCES_JUST_OVER_THE_STUB_CAP: usize = 17;

#[test]
fn a_413_from_a_server_that_closes_on_the_unread_body_is_halved_until_every_source_lands() {
    for sources in [
        SOURCES_FAR_OVER_THE_STUB_CAP,
        SOURCES_JUST_OVER_THE_STUB_CAP,
    ] {
        let stub = spawn_body_reading_stub(OverTheCap::Answers413ThenCloses, UnderTheCap::Lands);
        let content = sources_with_passages(sources, 4_000);
        let file = stream_file("remote-import-413-then-close", &content);

        let (code, stdout, stderr) = run_cli(
            &["import", "--url", &stub.base, file.to_str().unwrap()],
            &[],
        );

        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains(&format!("import: {sources} source(s) applied")),
            "{stdout}"
        );
        let sizes = stub.import_sizes();
        assert!(sizes[0] > STUB_CAP, "{sizes:?}");
        assert_eq!(
            sizes
                .iter()
                .filter(|size| **size <= STUB_CAP)
                .sum::<usize>(),
            content.len(),
            "every source is sent once in a request the server takes: {sizes:?}"
        );
    }
}

#[test]
fn a_single_source_a_closing_server_answers_413_for_is_the_hard_error_and_is_sent_once() {
    let stub = spawn_body_reading_stub(OverTheCap::Answers413ThenCloses, UnderTheCap::Lands);
    let file = stream_file(
        "remote-import-lone-413-then-close",
        &sources_with_passages(1, 3_000_000),
    );

    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &stub.base, file.to_str().unwrap()],
        &[],
    );

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("was refused by the server as too large, and cannot be split further"),
        "{stderr}"
    );
    assert_eq!(stub.import_sizes().len(), 1);
}

#[test]
fn a_connection_closed_during_the_upload_without_an_answer_is_reported_and_not_resent() {
    for sources in [
        SOURCES_FAR_OVER_THE_STUB_CAP,
        SOURCES_JUST_OVER_THE_STUB_CAP,
    ] {
        let stub = spawn_body_reading_stub(OverTheCap::ClosesWithoutAnAnswer, UnderTheCap::Lands);
        let file = stream_file(
            "remote-import-close-during-upload",
            &sources_with_passages(sources, 4_000),
        );

        let (code, stdout, stderr) = run_cli(
            &["import", "--url", &stub.base, file.to_str().unwrap()],
            &[],
        );

        assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stderr.contains("connection lost after request 0/1"),
            "{stderr}"
        );
        assert!(
            stderr.contains(&format!(
                "not confirmed — this request carried {sources} records"
            )),
            "{stderr}"
        );
        assert_eq!(stub.import_sizes().len(), 1, "{stderr}");
    }
}

#[test]
fn a_connection_lost_after_a_whole_request_is_not_confirmed_and_not_resent() {
    let stub = spawn_body_reading_stub(
        OverTheCap::Answers413ThenCloses,
        UnderTheCap::ClosesWithoutAnAnswer,
    );
    let file = stream_file(
        "remote-import-close-after-whole-request",
        &sources_with_passages(4, 4_000),
    );

    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &stub.base, file.to_str().unwrap()],
        &[],
    );

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("connection lost after request 0/1"),
        "{stderr}"
    );
    assert!(
        stderr.contains("not confirmed — this request carried 4 records"),
        "{stderr}"
    );
    assert_eq!(stub.import_sizes().len(), 1, "{stderr}");
}

#[test]
fn sources_far_over_and_just_over_the_servers_body_cap_are_halved_and_land() {
    for (sources, tag) in [
        (30, "remote-import-far-over-cap"),
        (10, "remote-import-just-over-cap"),
    ] {
        let server = Server::start_with_env(tag, &[("TAGURU_MAX_BODY_BYTES", "1048576")]);
        let file = stream_file(tag, &sources_with_passages(sources, 120_000));

        let (code, stdout, stderr) = remote_import(&server, &file);

        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains(&format!("import: {sources} source(s) applied")),
            "{stdout}"
        );
    }
}
