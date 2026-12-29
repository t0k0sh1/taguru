//! The `taguru import` CLI path and the /import HTTP endpoint.

use serde_json::{Value, json};

use crate::support::*;

#[test]
fn an_offline_import_lands_facts_passage_and_aliases_the_server_serves() {
    let batches = batch_dir("import-serve");
    let file = batches.join("guide.jsonl");
    std::fs::write(
        &file,
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-guide", "create": {"name": "sake", "description": "酒蔵の記憶"}}
{"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 2.0}
{"subject": "青嶺酒造", "label": "創業年", "object": "1907年", "weight": 1.0}
{"alias": "Aomine", "canonical": "青嶺酒造", "kind": "concept"}
{"passage": "青嶺酒造の杜氏は高瀬。1907年創業。"}
"#,
    )
    .unwrap();

    let data_dir = common::scratch_dir("http-import-serve");
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("+2 association(s)"), "{stdout}");
    assert!(stdout.contains("(created)"), "{stdout}");

    // The server boots on the imported directory and serves it all:
    // the facts, the alias entry point, and the original passage.
    let server = Server::start_on("import-serve", data_dir);
    let brewer = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "Aomine", "label": "杜氏"})),
    );
    assert_eq!(brewer["matches"][0]["subject"], json!("青嶺酒造"));
    assert_eq!(brewer["matches"][0]["object"], json!("高瀬"));
    assert_eq!(brewer["matches"][0]["weight"], json!(2.0));
    let passages = server.ok(
        "POST",
        &format!("/contexts/{}/sources/lookup", server.cx("sake")),
        Some(json!({"source_ids": ["doc-guide"]})),
    );
    assert_eq!(
        passages["passages"]["doc-guide"],
        json!("青嶺酒造の杜氏は高瀬。1907年創業。")
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// A reader's note is free text a search serves back, so the gate reads
/// it too: a source clean but for its annotation is refused whole.
#[test]
fn an_offline_import_refuses_a_source_whose_only_secret_is_in_an_annotation() {
    let batches = batch_dir("import-refuse-sensitive-note");
    let file = batches.join("noted.jsonl");
    let key = "AKIAIOSFODNN7EXAMPLE";
    std::fs::write(
        &file,
        format!(
            "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"noted.md\", \"create\": {{\"name\": \"sake\"}}}}\n\
             {{\"passage\": \"青嶺酒造の杜氏は高瀬。\"}}\n\
             {{\"annotation\": \"鍵は {key}\", \"id\": \"n1\", \"text_sha256\": \"{}\", \"created_at\": 1}}\n",
            "0".repeat(64)
        ),
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-refuse-sensitive-note");

    let (code, stdout, stderr) =
        run_import(&data_dir, &["--refuse-sensitive", file.to_str().unwrap()]);

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("batches[0].annotations[0]: sensitive: aws_access_key"),
        "{stderr}"
    );
    assert!(
        stdout.contains("import: 1 source(s) refused (sensitive)"),
        "{stdout}"
    );
    assert!(
        !stdout.contains(key) && !stderr.contains(key),
        "{stdout}\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// Two files claiming one source are refused by a message that names
/// it: with the gate on, that name is masked like the gate's own.
#[test]
fn a_duplicate_source_refusal_masks_a_sensitive_id() {
    let mail = "takase@example.com";
    let headers = [
        (
            "current",
            format!(
                "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"{mail}\"}}\n"
            ),
        ),
        (
            "legacy",
            format!("{{\"taguru_batch\": 1, \"context\": \"sake\", \"source\": \"{mail}\"}}\n"),
        ),
    ];
    for (format, header) in headers {
        let batches = batch_dir(&format!("import-duplicate-sensitive-{format}"));
        let (a, b) = (batches.join("a.jsonl"), batches.join("b.jsonl"));
        std::fs::write(&a, &header).unwrap();
        std::fs::write(&b, &header).unwrap();
        let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
        let data_dir = common::scratch_dir("http-import-duplicate-sensitive");
        let mut runs = vec![vec!["--refuse-sensitive", a, b]];
        if format == "current" {
            // Refused during validation: nothing is ever sent.
            runs.push(vec![
                "--refuse-sensitive",
                "--url",
                "http://127.0.0.1:1",
                a,
                b,
            ]);
        }
        for args in runs {
            let (code, stdout, stderr) = run_import(&data_dir, &args);
            assert_eq!(code, 1, "{args:?}: {stderr}");
            assert!(
                stderr.contains("already stated by an earlier file"),
                "{stderr}"
            );
            assert!(stderr.contains("source '«redacted email "), "{stderr}");
            assert!(!stdout.contains(mail) && !stderr.contains(mail), "{stderr}");
        }
        let _ = std::fs::remove_dir_all(&batches);
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}

/// The gate reads a `group` record's name and description too, offline
/// and with `--url`: the record is refused by path and rule, never
/// stored or sent, and the clean one beside it restores.
#[test]
fn the_sensitive_gate_refuses_a_group_record_and_restores_the_rest() {
    let mail = "takase@example.com";
    let key = "AKIAIOSFODNN7EXAMPLE";
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let id = |last: u32| format!("00000000-0000-4000-9000-00000000000{last}");
    let batches = batch_dir("import-sensitive-group");
    let file = batches.join("groups.jsonl");
    std::fs::write(
        &file,
        format!(
            "{{\"type\": \"source\", \"context_id\": \"{context}\", \"id\": \"a.md\", \"create\": {{\"name\": \"sake\", \"description\": \"酒蔵\"}}}}\n\
             {{\"passage\": \"青嶺酒造の紹介。\"}}\n\
             {{\"type\": \"group\", \"id\": \"{}\", \"name\": \"kura\", \"description\": \"酒蔵\", \"context_ids\": [\"{context}\"]}}\n\
             {{\"type\": \"group\", \"id\": \"{}\", \"name\": \"of {mail}\"}}\n\
             {{\"type\": \"group\", \"id\": \"{}\", \"name\": \"ops\", \"description\": \"鍵は {key}\"}}\n",
            id(1),
            id(2),
            id(3)
        ),
    )
    .unwrap();
    let file = file.to_str().unwrap();
    let broken = batches.join("broken.jsonl");
    std::fs::write(&broken, "not json\n").unwrap();
    let broken = broken.to_str().unwrap();

    let data_dir = common::scratch_dir("http-import-sensitive-group");
    let remote = Server::start("import-sensitive-group-remote");
    for url in [None, Some(remote.base.as_str())] {
        let run = |flags: &[&str]| {
            let mut args = vec!["--refuse-sensitive"];
            args.extend(url.iter().flat_map(|url| ["--url", *url]));
            args.extend(flags);
            args.push(file);
            let (code, stdout, stderr) = run_import(&data_dir, &args);
            assert_eq!(code, 1, "{args:?}: {stdout}\n{stderr}");
            for secret in [mail, key] {
                assert!(
                    !stdout.contains(secret) && !stderr.contains(secret),
                    "{args:?}: {stdout}\n{stderr}"
                );
            }
            (stdout, stderr)
        };
        let refused = |report: &Value| {
            let rows = report["failed_groups"].as_array().unwrap();
            assert_eq!(rows.len(), 2, "{report}");
            assert_eq!(rows[0]["id"], json!(id(2)));
            assert!(
                rows[0]["name"]
                    .as_str()
                    .unwrap()
                    .starts_with("of «redacted email "),
                "{report}"
            );
            assert_eq!(
                rows[0]["error"],
                json!("sensitive: groups[1].name: sensitive: email")
            );
            assert_eq!(rows[1]["name"], json!("ops"));
            assert_eq!(
                rows[1]["error"],
                json!("sensitive: groups[2].description: sensitive: aws_access_key")
            );
        };

        let (stdout, stderr) = run(&["--dry-run"]);
        assert!(
            stdout.contains("dry run: 1 source(s) and 1 group record(s) valid"),
            "{stdout}"
        );
        assert!(
            stdout.contains("import: 2 group record(s) refused (sensitive)"),
            "{stdout}"
        );
        assert!(!stdout.contains("source(s) refused"), "{stdout}");
        assert!(
            stderr.contains("groups[1].name: sensitive: email")
                && stderr.contains("groups[2] (group 'ops') refused: sensitive content"),
            "{stderr}"
        );
        let (stdout, _) = run(&["--dry-run", "--json"]);
        refused(&serde_json::from_str(&stdout).unwrap());

        let (stdout, _) = run(&[]);
        assert!(
            stdout.contains("import: 1 of 1 group record(s) restored"),
            "{stdout}"
        );
        assert!(
            stdout.contains("import: 2 group record(s) refused (sensitive)"),
            "{stdout}"
        );
        assert!(!stdout.contains("source(s) refused"), "{stdout}");
        let (stdout, _) = run(&["--json"]);
        let report: Value = serde_json::from_str(&stdout).unwrap();
        refused(&report);
        assert!(report.get("failed_batches").is_none(), "{report}");
        assert_eq!(report["groups"].as_array().unwrap().len(), 1, "{report}");

        // A file that fails validation ends the run early: the document
        // still names the refused records.
        let (stdout, _) = run(&["--json", broken]);
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert!(report["error"].is_string(), "{report}");
        refused(&report);
    }

    let local = Server::start_on("import-sensitive-group", data_dir);
    for server in [&local, &remote] {
        let listed = server.ok("GET", "/groups", None);
        let listed = listed.to_string();
        assert!(listed.contains(&id(1)), "{listed}");
        assert!(
            !listed.contains(&id(2)) && !listed.contains(&id(3)),
            "{listed}"
        );
    }
    let _ = std::fs::remove_dir_all(&batches);
}

/// A v0.9.7 group record is judged in a dry run and in the import, and
/// the refusals that quote a name from the stream print it masked.
#[test]
fn the_sensitive_gate_reads_v097_group_records_and_masks_their_names() {
    let mail = "takase@example.com";
    let clean = "{\"taguru_group\": 1, \"name\": \"kura\"}\n";
    let leaky = format!("{{\"taguru_group\": 1, \"name\": \"{mail}\"}}\n");
    let schema = format!(
        "{{\"taguru_schema\": 1, \"context\": \"{mail}\", \"mode\": \"warn\", \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n"
    );
    let batches = batch_dir("import-sensitive-v097-group");
    let write = |name: &str, text: &str| {
        let path = batches.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    };
    let mixed = write("mixed.jsonl", &format!("{clean}{leaky}"));
    let (group_a, group_b) = (write("ga.jsonl", &leaky), write("gb.jsonl", &leaky));
    let (schema_a, schema_b) = (write("sa.jsonl", &schema), write("sb.jsonl", &schema));
    let data_dir = common::scratch_dir("http-import-sensitive-v097-group");
    let run = |args: &[&str]| {
        let mut all = vec!["--refuse-sensitive"];
        all.extend(args);
        let (code, stdout, stderr) = run_import(&data_dir, &all);
        assert_eq!(code, 1, "{all:?}: {stdout}\n{stderr}");
        assert!(
            !stdout.contains(mail) && !stderr.contains(mail),
            "{all:?}: {stdout}\n{stderr}"
        );
        (stdout, stderr)
    };

    let (stdout, stderr) = run(&["--dry-run", &mixed]);
    assert!(
        stdout.contains("dry run: 0 source(s) and 1 group record(s) valid"),
        "{stdout}"
    );
    assert!(stdout.contains("group 'kura'"), "{stdout}");
    assert!(
        stderr.contains("groups[1].name: sensitive: email"),
        "{stderr}"
    );
    let (stdout, _) = run(&[&mixed]);
    assert!(
        stdout.contains("import: 1 of 1 group record(s) restored"),
        "{stdout}"
    );

    let (_, stderr) = run(&[&group_a, &group_b]);
    assert!(
        stderr.contains("group '«redacted email ") && stderr.contains("is already stated"),
        "{stderr}"
    );
    let (_, stderr) = run(&[&schema_a, &schema_b]);
    assert!(
        stderr.contains("schema is already stated by an earlier file"),
        "{stderr}"
    );
    // No source creates the context the schema names.
    let (_, stderr) = run(&[&schema_a]);
    assert!(
        stderr.contains("context '«redacted email ") && stderr.contains("is not on this server"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// A v0.9.7 file states a context's create block on its first source
/// only, and the import gives it to the others: a dry run refuses those
/// for it too, and never prints the context's name.
#[test]
fn a_v097_dry_run_refuses_every_source_the_import_refuses() {
    let mail = "takase@example.com";
    let fact =
        "{\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n";
    let first = format!(
        "{{\"taguru_batch\": 1, \"context\": \"{mail}\", \"source\": \"a.md\", \"create\": {{}}}}\n{fact}"
    );
    let second =
        format!("{{\"taguru_batch\": 1, \"context\": \"{mail}\", \"source\": \"b.md\"}}\n{fact}");
    let secret = format!(
        "{{\"taguru_batch\": 1, \"context\": \"{mail}\", \"source\": \"c.md\"}}\n\
         {{\"subject\": \"{mail}\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}}\n"
    );
    let schema = format!(
        "{{\"taguru_schema\": 1, \"context\": \"{mail}\", \"mode\": \"warn\", \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n"
    );
    let batches = batch_dir("import-sensitive-v097-create");
    let write = |name: &str, text: &str| {
        let path = batches.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    };
    // The create block's file comes last: order must not matter.
    let (b, a) = (write("b.jsonl", &second), write("a.jsonl", &first));
    let lone = write("lone.jsonl", &format!("{second}{secret}{schema}"));
    let data_dir = common::scratch_dir("http-import-sensitive-v097-create");
    let run = |args: &[&str]| {
        let mut all = vec!["--refuse-sensitive"];
        all.extend(args);
        let (code, stdout, stderr) = run_import(&data_dir, &all);
        assert_eq!(code, 1, "{all:?}: {stdout}\n{stderr}");
        assert!(
            !stdout.contains(mail) && !stderr.contains(mail),
            "{all:?}: {stdout}\n{stderr}"
        );
        (stdout, stderr)
    };

    for args in [&["--dry-run", &b, &a][..], &[&b, &a]] {
        let (stdout, stderr) = run(args);
        assert!(
            stdout.contains("import: 2 source(s) refused (sensitive)"),
            "{args:?}: {stdout}"
        );
        assert_eq!(
            stderr
                .matches("batches[0].create.name: sensitive: email")
                .count(),
            2,
            "{args:?}: {stderr}"
        );
    }

    // Nothing in the run creates the context, so only the source with a
    // secret of its own is refused; the name is masked all the same.
    let (stdout, stderr) = run(&["--dry-run", &lone]);
    assert!(
        stdout.contains("context '«redacted email ") && stdout.contains("source 'b.md'"),
        "{stdout}"
    );
    assert!(stdout.contains("' schema (mode: warn)"), "{stdout}");
    assert!(
        stderr.contains("batches[1] (context '«redacted email "),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// ADR 0038 §3.4 (#883): `--refuse-sensitive` refuses the batch that
/// carries a secret — by path and rule, never by content — and the
/// rest of the file still applies; `--json` names it under
/// `failed_batches`; a dry run judges the same; without the flag the
/// same file applies whole.
#[test]
fn an_offline_import_refuses_a_sensitive_batch_by_path_and_applies_the_rest() {
    let batches = batch_dir("import-refuse-sensitive");
    let file = batches.join("mixed.jsonl");
    let key = "AKIAIOSFODNN7EXAMPLE";
    std::fs::write(
        &file,
        format!(
            "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"clean.md\", \"create\": {{\"name\": \"sake\", \"description\": \"酒蔵\"}}}}\n\
             {{\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}}\n\
             {{\"passage\": \"青嶺酒造の杜氏は高瀬。\"}}\n\
             {{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"leaky.md\"}}\n\
             {{\"subject\": \"高瀬\", \"label\": \"鍵\", \"object\": \"{key}\", \"weight\": 1.0}}\n\
             {{\"passage\": \"高瀬の鍵。\\n\\n鍵は {key} である。\"}}\n"
        ),
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-refuse-sensitive");

    // Dry run: judged, nothing applied, exit 1.
    let (code, stdout, stderr) = run_import(
        &data_dir,
        &["--dry-run", "--refuse-sensitive", file.to_str().unwrap()],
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
    assert!(
        stderr.contains("batches[1].associations[0].object: sensitive: aws_access_key"),
        "{stderr}"
    );
    assert!(
        stderr.contains("batches[1].passage: sensitive: aws_access_key (paragraph 1)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("source 'leaky.md') refused: sensitive content"),
        "{stderr}"
    );
    assert!(
        !stdout.contains(key) && !stderr.contains(key),
        "{stdout}\n{stderr}"
    );

    // The real run: the clean batch lands, the leaky one does not.
    let (code, stdout, stderr) =
        run_import(&data_dir, &["--refuse-sensitive", file.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("source 'clean.md'"), "{stdout}");
    assert!(
        stdout.contains("import: 1 of 1 source(s) applied across 1 context(s)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("import: 1 source(s) refused (sensitive)"),
        "{stdout}"
    );
    assert!(
        !stdout.contains(key) && !stderr.contains(key),
        "{stdout}\n{stderr}"
    );

    // `--json`: the refusal under failed_batches, path-first, no content.
    let (code, stdout, _) = run_import(
        &data_dir,
        &["--json", "--refuse-sensitive", file.to_str().unwrap()],
    );
    assert_eq!(code, 1);
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["batches"].as_array().unwrap().len(), 1);
    assert_eq!(report["failed_batches"][0]["source_id"], json!("leaky.md"));
    let error = report["failed_batches"][0]["error"].as_str().unwrap();
    assert!(error.starts_with("sensitive: batches[1]."), "{error}");
    assert!(!error.contains(key), "{error}");

    let server = Server::start_on("import-refuse-sensitive", data_dir.clone());
    let passages = server.ok(
        "POST",
        &format!("/contexts/{}/sources/lookup", server.cx("sake")),
        Some(json!({"source_ids": ["clean.md", "leaky.md"]})),
    );
    assert_eq!(
        passages["passages"]["clean.md"],
        json!("青嶺酒造の杜氏は高瀬。")
    );
    assert!(passages["passages"]["leaky.md"].is_null(), "{passages}");
    // Nothing of the refused batch — not its association either.
    let leaky = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "高瀬", "label": "鍵"})),
    );
    assert_eq!(
        leaky["matches"].as_array().map(Vec::len),
        Some(0),
        "{leaky}"
    );
    drop(server);

    // A refused batch and a file that fails validation, under --json:
    // the run ends early, the document still names both.
    let broken = batches.join("broken.jsonl");
    std::fs::write(
        &broken,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"b.md\"}\nnot json\n",
    )
    .unwrap();
    let (code, stdout, _) = run_import(
        &data_dir,
        &[
            "--json",
            "--refuse-sensitive",
            file.to_str().unwrap(),
            broken.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1);
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("refused during validation"),
        "{report}"
    );
    assert_eq!(report["failed_batches"][0]["source_id"], json!("leaky.md"));
    assert!(!stdout.contains(key), "{stdout}");

    // Without the flag, the same file applies whole — import judges
    // nothing it was not asked to — and the leaky batch is served.
    let data_dir = common::scratch_dir("http-import-refuse-sensitive-off");
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 2 of 2 source(s) applied"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("refused") && !stderr.contains("sensitive"),
        "{stdout}\n{stderr}"
    );
    let (code, stdout, _) = run_import(&data_dir, &["--dry-run", file.to_str().unwrap()]);
    assert_eq!(code, 0, "{stdout}");
    assert!(!stdout.contains("refused"), "{stdout}");
    let server = Server::start_on("import-refuse-sensitive-off", data_dir);
    let passages = server.ok(
        "POST",
        &format!("/contexts/{}/sources/lookup", server.cx("sake")),
        Some(json!({"source_ids": ["leaky.md"]})),
    );
    assert!(
        passages["passages"]["leaky.md"]
            .as_str()
            .unwrap()
            .contains(key),
        "{passages}"
    );
    let leaky = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "高瀬", "label": "鍵"})),
    );
    assert_eq!(leaky["matches"][0]["object"], json!(key), "{leaky}");
    drop(server);
    let _ = std::fs::remove_dir_all(&batches);
}

/// The offline exit code is 1 for EACH failure kind on its own — a
/// schema record for a context that does not exist, a group naming a
/// member that does not exist, an embedding refresh that cannot reach
/// its provider — with the batches themselves applied and reported.
#[test]
fn an_offline_import_exits_one_for_each_failure_kind_alone() {
    let batches = batch_dir("import-exit-code-per-failure");
    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \"create\": {\"name\": \"sake\", \"description\": \"酒蔵\"}}\n\
                 {\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n";
    // A schema record for a context no batch creates.
    let schema = batches.join("schema.jsonl");
    std::fs::write(
        &schema,
        format!(
            "{batch}{{\"type\": \"schema\", \"context_id\": \"20aeff04-94e8-48d1-88c7-04e1f488a589\", \"mode\": \"warn\", \
             \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n"
        ),
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-exit-schema");
    let (code, stdout, stderr) = run_import(&data_dir, &[schema.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 of 1 source(s) applied"),
        "{stdout}"
    );
    assert!(
        stdout.contains("import: 0 of 1 schema record(s) installed"),
        "{stdout}"
    );
    assert!(
        stderr.contains("context '20aeff04-94e8-48d1-88c7-04e1f488a589'"),
        "{stderr}"
    );

    // A group naming a member that does not exist.
    let group = batches.join("group.jsonl");
    std::fs::write(
        &group,
        format!("{batch}{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"context_ids\": [\"20aeff04-94e8-48d1-88c7-04e1f488a589\"]}}\n"),
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-exit-group");
    let (code, stdout, stderr) = run_import(&data_dir, &[group.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 of 1 source(s) applied"),
        "{stdout}"
    );
    assert!(
        stdout.contains("import: 0 of 1 group record(s) restored"),
        "{stdout}"
    );

    // A batch refused at the apply stage — the second re-points an
    // alias the first registered — with the first applied: exit 1.
    let conflict = batches.join("conflict.jsonl");
    std::fs::write(
        &conflict,
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s1\", \"create\": {\"name\": \"c\"}}\n\
         {\"subject\": \"X\", \"label\": \"l\", \"object\": \"Z\", \"weight\": 1.0}\n\
         {\"alias\": \"A\", \"canonical\": \"X\", \"kind\": \"concept\"}\n\
         {\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s2\"}\n\
         {\"subject\": \"Y\", \"label\": \"l\", \"object\": \"Z\", \"weight\": 1.0}\n\
         {\"alias\": \"A\", \"canonical\": \"Y\", \"kind\": \"concept\"}\n",
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-exit-apply");
    let (code, stdout, stderr) = run_import(&data_dir, &[conflict.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 of 2 source(s) applied"),
        "{stdout}"
    );
    assert!(stderr.contains("alias 'A'"), "{stderr}");

    // An embedding provider nothing listens on, with a passage to
    // embed: the graph and the passage land, the refresh fails, and
    // that alone is exit 1.
    let plain = batches.join("plain.jsonl");
    std::fs::write(
        &plain,
        format!("{batch}{{\"passage\": \"青嶺酒造の杜氏は高瀬。\"}}\n"),
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-exit-embed");
    let (code, stdout, stderr) = run_cli(
        &["import", plain.to_str().unwrap()],
        &[
            ("TAGURU_DATA_DIR", &data_dir.to_string_lossy()),
            ("TAGURU_EMBED_URL", "http://127.0.0.1:9/v1/embeddings"),
            ("TAGURU_EMBED_MODEL", "dead-mock"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 of 1 source(s) applied"),
        "{stdout}"
    );
    assert!(stderr.contains("embedding refresh failed"), "{stderr}");
    let _ = std::fs::remove_dir_all(&batches);
}

/// An offline run flushes every 100,000 ops it wrote, refused batches'
/// partial writes included, so that no context's log stays at
/// `TAGURU_WAL_MAX_BYTES`, where every write is refused. `full`'s log is
/// brought to the cap twice; whether its next batch lands shows whether
/// a flush came in between.
#[test]
fn an_offline_import_flushes_mid_run_so_a_full_log_takes_writes_again() {
    const FULL: &str = "00000000-0000-4000-8000-000000000001";
    const OTHER: &str = "00000000-0000-4000-8000-000000000002";
    let batches = batch_dir("import-mid-run-flush");
    let file = batches.join("stream.jsonl");
    let source = |context: &str, id: &str, facts: usize| {
        let mut lines = format!(
            "{{\"type\": \"source\", \"context_id\": \"{context}\", \"id\": \"{id}\", \
             \"create\": {{\"name\": \"{context}\"}}}}\n"
        );
        lines.push_str(
            &"{\"subject\": \"s\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}\n"
                .repeat(facts),
        );
        lines
    };
    // Facts are logged 10,000 at a time, about 1.18 MB each (the id is
    // part of every record, so all ids are equally long). The fifth such
    // write crosses the cap: 60,000 facts land 50,000, then refuse, and
    // 50,000 land whole.
    let stream = [
        source(FULL, "full-1a", 60_000),
        source(FULL, "full-1b", 1),
        source(OTHER, "other-1", 50_000),
        source(FULL, "full-1c", 1),
        source(OTHER, "other-2", 50_000),
        source(FULL, "full-2a", 60_000),
        source(FULL, "full-2b", 1),
    ]
    .concat();
    std::fs::write(&file, stream).unwrap();

    let data_dir = common::scratch_dir("http-import-mid-run-flush");
    let (code, stdout, stderr) = run_cli(
        &["import", "--json", file.to_str().unwrap()],
        &[
            ("TAGURU_DATA_DIR", &data_dir.to_string_lossy()),
            ("TAGURU_WAL_MAX_BYTES", "5300000"),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let sources = |key: &str| -> Vec<&str> {
        report[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|batch| batch["source_id"].as_str().unwrap())
            .collect()
    };
    assert_eq!(
        sources("batches"),
        ["other-1", "full-1c", "other-2", "full-2b"],
        "{stderr}"
    );
    assert_eq!(
        sources("failed_batches"),
        ["full-1a", "full-1b", "full-2a"],
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// #884: `--redact-rules` joins the built-ins for the import gate; it
/// needs `--refuse-sensitive`, and a bad file is a usage error.
#[test]
fn an_offline_import_refuses_by_a_user_rule_and_needs_the_gate_for_it() {
    let batches = batch_dir("import-refuse-user-rule");
    let file = batches.join("ids.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"ids.md\", \"create\": {\"name\": \"sake\", \"description\": \"酒蔵\"}}\n\
         {\"subject\": \"高瀬\", \"label\": \"社員番号\", \"object\": \"EMP-123456\", \"weight\": 1.0}\n",
    )
    .unwrap();
    let rules = batches.join("rules.tsv");
    std::fs::write(&rules, "emp_id\t\\bEMP-\\d{6}\\b\n").unwrap();
    let data_dir = common::scratch_dir("http-import-refuse-user-rule");

    let (code, stdout, stderr) = run_import(
        &data_dir,
        &[
            "--refuse-sensitive",
            "--redact-rules",
            rules.to_str().unwrap(),
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("batches[0].associations[0].object: sensitive: emp_id"),
        "{stderr}"
    );
    assert!(!stderr.contains("EMP-123456"), "{stderr}");
    // The built-ins alone let it through.
    let (code, stdout, stderr) =
        run_import(&data_dir, &["--refuse-sensitive", file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    // Usage errors: the file without the gate, and a bad file.
    let (code, _, stderr) = run_import(
        &data_dir,
        &[
            "--redact-rules",
            rules.to_str().unwrap(),
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("--redact-rules needs --refuse-sensitive"),
        "{stderr}"
    );
    let (code, _, stderr) = run_import(
        &data_dir,
        &[
            "--refuse-sensitive",
            "--redact-rules",
            rules.to_str().unwrap(),
            "--redact-rules",
            rules.to_str().unwrap(),
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("--redact-rules given twice"), "{stderr}");
    std::fs::write(&rules, "email\t.+\n").unwrap();
    let (code, _, stderr) = run_import(
        &data_dir,
        &[
            "--refuse-sensitive",
            "--redact-rules",
            rules.to_str().unwrap(),
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("line 1: 'email' is a built-in rule's name"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// `import --json` (issue #371) must answer the same shape `POST
/// /import` does for the identical batch against an equally-empty
/// starting state — one schema, not two that could drift.
#[test]
fn an_offline_import_json_matches_the_http_endpoints_own_shape() {
    let batches = batch_dir("import-json-parity");
    let file = batches.join("guide.jsonl");
    let body = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-guide\", \
                \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 2.0}\n\
                {\"passage\": \"蔵の杜氏は高瀬。\"}\n";
    std::fs::write(&file, body).unwrap();

    let data_dir = common::scratch_dir("http-import-json");
    let (code, stdout, stderr) = run_import(&data_dir, &["--json", file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let local: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("--json must be one JSON document: {error}\n{stdout}"));
    assert_eq!(local["dry_run"], json!(false));
    let local_outcome = &local["batches"][0];
    assert_eq!(
        local_outcome["context_id"],
        json!("cef2e28b-43f0-4b6c-8201-abab0785399f")
    );
    assert_eq!(local_outcome["source_id"], json!("doc-guide"));
    assert_eq!(local_outcome["created"], json!(true));
    assert_eq!(local_outcome["associations"], json!(1));
    assert_eq!(local_outcome["passage_stored"], json!(true));
    assert!(local.get("groups").is_none(), "{local}");

    // The same batch, POSTed to a freshly booted server (same
    // empty-context starting state) — the per-batch outcome must
    // match field for field.
    let server = Server::start("http-import-json-parity");
    let (status, remote) = post_import(&server, body, None);
    assert_eq!(status, 200, "{remote}");
    let remote_outcome = &remote["result"]["batches"][0];
    assert_eq!(local_outcome, remote_outcome, "local vs remote outcome");

    let _ = std::fs::remove_dir_all(&batches);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// A batch refused mid-run must still leave `--json`'s stdout as one
/// parseable document: the succeeded batch stays under `batches`, the
/// refused one moves to `failed_batches` instead (there is no
/// `ImportOutcome` to build for it), and the run continues past it —
/// the same "keep going" contract the human-readable path has, now
/// visible to a machine reader instead of only stderr.
#[test]
fn an_offline_import_json_represents_a_refused_batch_in_failed_batches() {
    let batches = batch_dir("import-json-failed-batch");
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
    .unwrap();

    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-json-failed-batch-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, stdout, stderr) = run_import(&data_dir, &["--json", file.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("--json must be one JSON document: {error}\n{stdout}"));

    // Two batches landed — one before the refusal, one after — proving
    // the run keeps going past a refused batch the same way the
    // human-readable path does; only the middle one is missing.
    let landed = report["batches"].as_array().unwrap();
    assert_eq!(landed.len(), 2, "{report}");
    assert_eq!(
        landed[0]["context_id"],
        "ca978112-ca1b-4dca-bac2-31b39a23dc4d"
    );
    assert_eq!(
        landed[1]["context_id"],
        "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5"
    );

    let failed = &report["failed_batches"][0];
    assert_eq!(failed["context_id"], "ffa63583-dfa6-406b-87d2-84b86b0d693a");
    assert_eq!(failed["source_id"], "bad.md");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("does not exist and the source file brought no create block"),
        "{report}"
    );

    let server = Server::start_on("import-json-failed-batch", data_dir);
    let (status, _) = server.call("GET", &format!("/contexts/{}", server.cx("a")), None);
    assert_eq!(status, 200, "the batch before the refusal must have landed");
    let (status, _) = server.call("GET", &format!("/contexts/{}", server.cx("c")), None);
    assert_eq!(
        status, 200,
        "the batch after the refusal must still have landed"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// `import --dry-run --json` offline never boots the registry, so it
/// cannot know `created`/`retracted`/`annotations_stored` the way a
/// real apply (or the server's own `?dry_run=true`, which does boot)
/// can — those report as 0/false rather than a guess, and `groups`
/// stays absent even when
/// the stream carries one, per the `--help` text's own honesty
/// commitment.
#[test]
fn an_offline_dry_run_json_reports_pre_apply_counts_only() {
    let batches = batch_dir("import-json-dry-run");
    let file = batches.join("guide.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-guide\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"passage\": \"蔵の杜氏は高瀬。\"}\n\
         {\"annotation\": \"note\", \"id\": \"n1\", \"text_sha256\": \"0000000000000000000000000000000000000000000000000000000000000000\", \"created_at\": 1}\n\
         {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 2.0}\n\
         {\"alias\": \"Aomine\", \"canonical\": \"蔵\", \"kind\": \"concept\"}\n\
         {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-627265776572\", \"name\": \"brewers\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}\n",
    )
    .unwrap();

    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-json-dry-run-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, stdout, stderr) =
        run_import(&data_dir, &["--dry-run", "--json", file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("--json must be one JSON document: {error}\n{stdout}"));
    assert_eq!(report["dry_run"], json!(true));
    let outcome = &report["batches"][0];
    assert_eq!(
        outcome["context_id"],
        json!("cef2e28b-43f0-4b6c-8201-abab0785399f")
    );
    assert_eq!(outcome["associations"], json!(1));
    assert_eq!(outcome["aliases"], json!(1));
    assert_eq!(
        outcome["created"],
        json!(false),
        "unknowable without a boot — must not guess: {outcome}"
    );
    assert_eq!(outcome["retracted"], json!(0), "{outcome}");
    assert_eq!(
        outcome["annotations_stored"],
        json!(0),
        "which ids the context already holds is unknowable without a boot: {outcome}"
    );
    assert!(
        report.get("groups").is_none(),
        "a dry run never previews group restoration: {report}"
    );

    // Nothing was touched: no data directory was even created.
    assert!(
        !data_dir.exists(),
        "a dry run must not create TAGURU_DATA_DIR"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// `apply_batch`'s question bookkeeping (src/ingest.rs) had no coverage
/// of its own — only the direct `POST .../sources` path (see
/// `store_passages_accepts_questions_and_reports_the_bookkeeping`) was
/// exercised. This drives the same stored/dropped counters through a
/// batch file and confirms a stored question actually rides the
/// passage into the search index under the paragraph it names.
#[test]
fn an_offline_import_carries_questions_through_to_the_search_index() {
    let batches = batch_dir("import-questions");
    let file = batches.join("guide.jsonl");
    std::fs::write(
        &file,
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-guide", "create": {"name": "sake", "description": "酒蔵の記憶"}}
{"passage": "青嶺酒造は1907年に創業した。\n\n杜氏は高瀬。"}
{"question": "杜氏は誰?", "paragraph": 1}
{"question": "存在しない段落への質問?", "paragraph": 9}
"#,
    )
    .unwrap();

    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-questions-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("+1 question(s) (1 dropped: no such paragraph)"),
        "{stdout}"
    );

    // The stored question rides the passage into the search index: a
    // query using the QUESTION's wording, not the paragraph's own,
    // still finds the paragraph it names.
    let server = Server::start_on("import-questions", data_dir);
    let hits = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("sake")),
        Some(json!({"query": "杜氏は誰?", "limit": 3})),
    );
    let hit = &hits["hits"][0];
    assert_eq!(hit["source_id"], "doc-guide");
    assert_eq!(hit["paragraph"], 1, "the hit names the answering PARAGRAPH");
    let _ = std::fs::remove_dir_all(&batches);
}

/// The import-time bookkeeping for storing/dropping section markers —
/// the same drop-and-count convention as questions. Resolving a stored
/// section back out through recall/query is covered separately by
/// `an_attributions_section_label_resolves_on_read_but_is_never_fabricated`.
#[test]
fn an_offline_import_carries_sections_through_and_drops_out_of_range_ones() {
    let batches = batch_dir("import-sections");
    let file = batches.join("guide.jsonl");
    std::fs::write(
        &file,
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-guide", "create": {"name": "sake", "description": "酒蔵の記憶"}}
{"passage": "青嶺酒造は1907年に創業した。\n\n杜氏は高瀬。"}
{"paragraph": 1, "section": "杜氏"}
{"paragraph": 9, "section": "存在しない段落"}
"#,
    )
    .unwrap();

    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-sections-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("+1 section(s) (1 dropped: no such paragraph)"),
        "{stdout}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// The locator line (ADR 0007 §7) rides the same batch shape and the
/// same range-check-at-store-time rule as `section` above, independent
/// of it.
#[test]
fn an_offline_import_carries_locators_through_and_drops_out_of_range_ones() {
    let batches = batch_dir("import-locators");
    let file = batches.join("guide.jsonl");
    std::fs::write(
        &file,
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-guide", "create": {"name": "sake", "description": "酒蔵の記憶"}}
{"passage": "青嶺酒造は1907年に創業した。\n\n杜氏は高瀬。"}
{"paragraph": 1, "locator": {"kind": "page", "value": "12"}}
{"paragraph": 9, "locator": {"kind": "page", "value": "存在しない段落"}}
"#,
    )
    .unwrap();

    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-locators-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("+1 locator(s) (1 dropped: no such paragraph)"),
        "{stdout}"
    );

    let server = Server::start_on("import-locators", data_dir);
    let citation = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "doc-guide", "paragraph": 1})),
    );
    assert_eq!(
        citation["locator"],
        json!({"kind": "page", "value": "12"}),
        "{citation}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// Unlike questions/sections above, an association's paragraph is
/// incidental metadata, not its reason for existing — so an out-of-range
/// one clears just the locator and keeps the whole fact, where a
/// question or section drops entirely. But the drop is still surfaced
/// with its own count and report line, symmetric with those two: a
/// locator silently vanishing is exactly the kind of loss the report
/// exists to name.
#[test]
fn an_offline_import_drops_an_out_of_range_association_paragraph_but_keeps_the_fact() {
    let batches = batch_dir("import-assoc-paragraph");
    let file = batches.join("guide.jsonl");
    std::fs::write(
        &file,
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-guide", "create": {"name": "sake", "description": "酒蔵の記憶"}}
{"subject": "青嶺酒造", "label": "創業年", "object": "1907年", "weight": 1.0, "paragraph": 0}
{"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 1.0, "paragraph": 9}
{"passage": "青嶺酒造は1907年に創業した。\n\n杜氏は高瀬。"}
"#,
    )
    .unwrap();

    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-assoc-paragraph-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    // Both facts land — the out-of-range locator does not cost its
    // association — and the one dropped locator is named, not silent.
    assert!(stdout.contains("+2 association(s)"), "{stdout}");
    assert!(
        stdout.contains("1 association paragraph locator(s) dropped: no such paragraph"),
        "{stdout}"
    );

    let server = Server::start_on("import-assoc-paragraph", data_dir);
    let founding = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造", "label": "創業年"})),
    );
    assert_eq!(
        founding["matches"][0]["attributions"][0]["paragraph"],
        json!(0),
        "an in-range paragraph must survive: {founding}"
    );
    let brewer = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造", "label": "杜氏"})),
    );
    assert_eq!(
        brewer["matches"][0]["weight"],
        json!(1.0),
        "the fact itself must survive even though its locator did not: {brewer}"
    );
    assert_eq!(
        brewer["matches"][0]["attributions"][0]["paragraph"],
        json!(null),
        "an out-of-range paragraph must be cleared, not left dangling: {brewer}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// The same silent clamp, reached through the direct HTTP path instead
/// of an import batch: nothing between `store_passages` and
/// `associations` has the passage text in hand, so
/// `AppState::add_associations` must check the resident passage store
/// itself before honoring a paragraph locator.
#[test]
fn http_associations_drops_an_out_of_range_paragraph_against_a_stored_passage() {
    let server = Server::start("http-assoc-paragraph");
    server.create_with_id(
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        json!({"name": "sake", "description": "酒蔵の記憶"}),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {"doc-guide": "青嶺酒造は1907年に創業した。\n\n杜氏は高瀬。"}
        })),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "創業年", "object": "1907年", "weight": 1.0, "source_id": "doc-guide", "paragraph": 0},
            {"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 1.0, "source_id": "doc-guide", "paragraph": 9},
        ])),
    );

    let founding = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造", "label": "創業年"})),
    );
    assert_eq!(
        founding["matches"][0]["attributions"][0]["paragraph"],
        json!(0),
        "an in-range paragraph must survive: {founding}"
    );

    let brewer = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造", "label": "杜氏"})),
    );
    assert_eq!(
        brewer["matches"][0]["weight"],
        json!(1.0),
        "the fact itself must survive even though its locator did not: {brewer}"
    );
    assert_eq!(
        brewer["matches"][0]["attributions"][0]["paragraph"],
        json!(null),
        "an out-of-range paragraph must be cleared, not left dangling: {brewer}"
    );
}

/// Issue #11: an attribution whose paragraph locator falls inside a
/// stored section resolves that section's label on read — recall,
/// query, and (through the same conversion) explore, activate, and
/// unreachable_from all carry it. A paragraph that exists but sits
/// before every marker, and an attribution with no paragraph locator
/// at all, must both report `section: null` — resolution never
/// fabricates a label. Those two null outcomes come out of the one
/// shared `attribution_out` conversion every endpoint routes through,
/// so recall and query (which exhaust them) are sufficient — repeating
/// them per endpoint would not catch a broken wiring the way a
/// resolved assertion does (null passes whether or not resolution ran
/// at all).
#[test]
fn an_attributions_section_label_resolves_on_read_but_is_never_fabricated() {
    let batches = batch_dir("import-section-resolution");
    let file = batches.join("guide.jsonl");
    std::fs::write(
        &file,
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-guide", "create": {"name": "sake", "description": "酒蔵の記憶"}}
{"passage": "青嶺酒造は1907年に創業した。\n\n杜氏は高瀬。\n\n仕込み水は雲居山の伏流水である。"}
{"paragraph": 1, "section": "杜氏"}
{"paragraph": 1, "locator": {"kind": "page", "value": "12"}}
{"subject": "青嶺酒造", "label": "創業年", "object": "1907年", "weight": 1.0, "paragraph": 0}
{"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 1.0, "paragraph": 1}
{"subject": "青嶺酒造", "label": "仕込み水源", "object": "雲居山", "weight": 1.0}
{"subject": "廻船問屋", "label": "取引先", "object": "山田", "weight": 1.0, "paragraph": 1}
"#,
    )
    .unwrap();

    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-section-resolution-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let server = Server::start_on("import-section-resolution", data_dir);

    // Paragraph 1 sits inside the "杜氏" section (which starts at
    // paragraph 1 and runs to the passage's end): recall must resolve
    // it, matching what a manual read of the source would show.
    let recalled = server.ok(
        "POST",
        &format!("/contexts/{}/recall", server.cx("sake")),
        Some(json!({"cue": "青嶺酒造", "limit": 10})),
    );
    let brewer = recalled["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["label"] == "杜氏")
        .expect("the 杜氏 association must recall from its subject");
    assert_eq!(
        brewer["attributions"][0]["section"],
        json!("杜氏"),
        "a paragraph inside a stored section must resolve its label: {brewer}"
    );
    // The locator (ADR 0007 §7) stored at the very same paragraph
    // resolves alongside the section — independent fields, one shared
    // marker resolution pass.
    assert_eq!(
        brewer["attributions"][0]["locator"],
        json!({"kind": "page", "value": "12"}),
        "a paragraph carrying a locator must resolve it: {brewer}"
    );

    // Paragraph 0 exists but sits BEFORE the first section marker: no
    // section governs it, so resolution must report null rather than
    // guessing at the nearest one. The locator at paragraph 1 must not
    // leak backward either — unlike section, a locator never extends.
    let founding = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造", "label": "創業年"})),
    );
    assert_eq!(
        founding["matches"][0]["attributions"][0]["paragraph"],
        json!(0),
        "sanity: the paragraph locator itself must still be present: {founding}"
    );
    assert_eq!(
        founding["matches"][0]["attributions"][0]["section"],
        json!(null),
        "a paragraph before every marker must not resolve to a section: {founding}"
    );
    assert_eq!(
        founding["matches"][0]["attributions"][0]["locator"],
        json!(null),
        "a paragraph with no locator of its own must not resolve to one: {founding}"
    );

    // No paragraph locator at all: section is null with nothing to
    // resolve from.
    let water = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造", "label": "仕込み水源"})),
    );
    assert_eq!(
        water["matches"][0]["attributions"][0]["paragraph"],
        json!(null),
        "sanity: this attribution carries no locator: {water}"
    );
    assert_eq!(
        water["matches"][0]["attributions"][0]["section"],
        json!(null),
        "an attribution without a paragraph must not resolve to a section: {water}"
    );

    // explore nests associations one level deeper
    // (matches[].association.attributions[]) — check the same
    // resolution reaches that shape too.
    let explored = server.ok(
        "POST",
        &format!("/contexts/{}/explore", server.cx("sake")),
        Some(json!({"origins": ["青嶺酒造"], "max_depth": 1})),
    );
    let brewer_hop = explored["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["association"]["label"] == "杜氏")
        .expect("the 杜氏 association must be one hop from 青嶺酒造");
    assert_eq!(
        brewer_hop["association"]["attributions"][0]["section"],
        json!("杜氏"),
        "explore's nested association must resolve sections too: {brewer_hop}"
    );
    assert_eq!(
        brewer_hop["association"]["attributions"][0]["locator"],
        json!({"kind": "page", "value": "12"}),
        "explore's nested association must resolve locators too: {brewer_hop}"
    );

    // activate nests associations the same one level deep
    // (matches[].association) — check the same resolution reaches that
    // shape too.
    let activated = server.ok(
        "POST",
        &format!("/contexts/{}/activate", server.cx("sake")),
        Some(json!({"origins": ["青嶺酒造"], "limit": 10})),
    );
    let brewer_activation = activated["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["association"]["label"] == "杜氏")
        .expect("the 杜氏 association must activate from 青嶺酒造");
    assert_eq!(
        brewer_activation["association"]["attributions"][0]["section"],
        json!("杜氏"),
        "activate's nested association must resolve sections too: {brewer_activation}"
    );

    // unreachable_from returns associations no walk from the origin can
    // reach — 廻船問屋 is isolated from 青嶺酒造's graph, so it
    // qualifies; check its section resolves too.
    let orphaned = server.ok(
        "POST",
        &format!("/contexts/{}/unreachable_from", server.cx("sake")),
        Some(json!({"origins": ["青嶺酒造"]})),
    );
    let orphan_match = orphaned["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["subject"] == "廻船問屋")
        .expect("the isolated association must be unreachable from 青嶺酒造");
    assert_eq!(
        orphan_match["attributions"][0]["section"],
        json!("杜氏"),
        "unreachable_from's associations must resolve sections too: {orphan_match}"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

#[test]
fn reimporting_a_source_replaces_it_instead_of_doubling() {
    let batches = batch_dir("import-idem");
    let file = batches.join("facts.jsonl");
    let header = r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-1", "create": {"name": "sake", "description": "d"}}"#;
    std::fs::write(
        &file,
        format!(
            "{header}\n{}\n",
            r#"{"subject": "蔵", "label": "杜氏", "object": "高瀬", "weight": 2.0}"#
        ),
    )
    .unwrap();

    let data_dir = common::scratch_dir("http-import-idem");
    // Twice: the weight must not accumulate across identical imports.
    for _ in 0..2 {
        let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    }
    let server = Server::start_on("import-idem", data_dir);
    let edge = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "蔵", "label": "杜氏"})),
    );
    assert_eq!(edge["matches"][0]["weight"], json!(2.0));
    assert_eq!(
        edge["matches"][0]["attributions"].as_array().unwrap().len(),
        1
    );
    let data_dir = server.stop_gracefully();

    // A revised file for the same source: its truth replaces, never
    // stacks onto, the old one.
    std::fs::write(
        &file,
        format!(
            "{header}\n{}\n",
            r#"{"subject": "蔵", "label": "杜氏", "object": "高瀬", "weight": 5.0}"#
        ),
    )
    .unwrap();
    let (code, _, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");
    let server = Server::start_on("import-idem-2", data_dir);
    let edge = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "蔵", "label": "杜氏"})),
    );
    assert_eq!(edge["matches"][0]["weight"], json!(5.0));
    let _ = std::fs::remove_dir_all(&batches);
}

/// A predicted alias rejection is caught before the first mutation, so
/// a batch that pairs a valid association with a conflicting alias
/// must not touch the context at all — not the association, not the
/// alias, and the run's summary (which the embeddings-refresh pass
/// mirrors) must not claim the context needs a tick either, since
/// nothing new landed for it to embed.
#[test]
fn a_predicted_alias_rejection_touches_no_context_for_the_refresh_pass() {
    let batches = batch_dir("import-partial-touch");
    let setup = batches.join("setup.jsonl");
    std::fs::write(
        &setup,
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-1", "create": {"name": "sake", "description": "d"}}
{"subject": "青嶺酒造", "label": "所在地", "object": "京都酒造", "weight": 1.0}
{"alias": "kyo", "canonical": "京都酒造", "kind": "concept"}
"#,
    )
    .unwrap();
    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-partial-touch-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, stdout, stderr) = run_import(&data_dir, &[setup.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    // BTreeMap order: "aomine" would resolve fine, but "kyo" would
    // conflict by re-pointing an existing alias — predicted before
    // either the association or "aomine" ever lands, so the whole
    // batch is refused up front.
    let partial = batches.join("partial.jsonl");
    std::fs::write(
        &partial,
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-2"}
{"subject": "新蔵", "label": "特徴", "object": "辛口", "weight": 1.0}
{"alias": "aomine", "canonical": "青嶺酒造", "kind": "concept"}
{"alias": "kyo", "canonical": "青嶺酒造", "kind": "concept"}
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run_import(&data_dir, &[partial.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("nothing was applied"), "{stderr}");
    assert!(
        stdout.contains("across 0 context(s)"),
        "a predicted rejection touches nothing: {stdout}"
    );

    // And the association the rejected batch carried really is
    // nowhere to be found.
    let server = Server::start_on("import-partial-touch", data_dir);
    let edge = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "新蔵", "label": "特徴"})),
    );
    assert_eq!(
        edge["matches"],
        json!([]),
        "the rejected batch's association must not have landed"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// The CLI-facing test above confirms nothing NEW landed; this
/// confirms the same thing from the alias catalog's own side — the
/// "valid" alias must not register just because it sorts before the
/// conflicting one in the batch's `BTreeMap`. Predicting one bad entry
/// refuses the whole alias step, valid entries included.
#[test]
fn a_batch_with_one_valid_and_one_conflicting_alias_registers_neither() {
    let server = Server::start("http-import-mixed-aliases");
    let (status, _) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"subject\": \"青嶺酒造\", \"label\": \"所在地\", \"object\": \"京都酒造\", \"weight\": 1.0}\n\
         {\"alias\": \"kyo\", \"canonical\": \"京都酒造\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 200);

    // BTreeMap order: "avalid" sorts first and would register cleanly
    // on its own; "kyo" sorts after it and conflicts by re-pointing
    // the alias set up above. Predicting the second entry's rejection
    // must refuse the first entry too.
    let (status, body) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}\n\
         {\"alias\": \"avalid\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}\n\
         {\"alias\": \"kyo\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 409, "{body}");

    let listing = server.ok(
        "GET",
        &format!("/contexts/{}/aliases", server.cx("sake")),
        None,
    );
    assert_eq!(
        listing["concepts"],
        json!({"kyo": "京都酒造"}),
        "the valid alias must not register just because it sorts first: {listing}"
    );
}

#[test]
fn import_refuses_a_data_directory_a_live_server_holds() {
    let server = Server::start("import-locked");
    let batches = batch_dir("import-locked");
    let file = batches.join("late.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s\", \"create\": {\"name\": \"c\"}}\n",
    )
    .unwrap();
    let (code, _, stderr) = run_import(&server.data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("another taguru process"), "{stderr}");
    // ADR 0002 §5: the refusal gains one added line pointing at the
    // way out — importing into a RUNNING server is `import --url`,
    // not a second offline process racing the first.
    assert!(stderr.contains("import --url"), "{stderr}");
    let _ = std::fs::remove_dir_all(&batches);
}

#[test]
fn a_malformed_file_refuses_the_whole_import_before_any_write() {
    let batches = batch_dir("import-refuse");
    let good = batches.join("good.jsonl");
    std::fs::write(
        &good,
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s\", \"create\": {\"name\": \"c\"}}\n",
    )
    .unwrap();
    let bad = batches.join("bad.jsonl");
    std::fs::write(
        &bad,
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"t\"}\n\n{\"foo\": 1}\n",
    )
    .unwrap();

    let data_dir = common::scratch_dir("http-import-refuse");
    let (code, _, stderr) = run_import(&data_dir, &[good.to_str().unwrap(), bad.to_str().unwrap()]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("line 3"), "{stderr}");
    assert!(stderr.contains("nothing was applied"), "{stderr}");
    // Refused during validation: the good file was NOT applied either —
    // the data directory was never even created.
    assert!(!data_dir.exists(), "validation must not touch the disk");

    // The same holds for a clean --dry-run.
    let (code, stdout, stderr) = run_import(&data_dir, &["--dry-run", good.to_str().unwrap()]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("dry run"), "{stdout}");
    assert!(!data_dir.exists(), "a dry run must not touch the disk");
    let _ = std::fs::remove_dir_all(&batches);
}

#[test]
fn the_import_endpoint_applies_batches_to_a_live_server() {
    let server = Server::start_with_env("http-import", &[("TAGURU_API_TOKEN", "opskey")]);
    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-live\", \
                 \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                 {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 2.0}\n\
                 {\"passage\": \"蔵の杜氏は高瀬。\"}\n";

    // The endpoint sits behind bearer auth like any other write.
    let (status, _) = post_import(&server, batch, None);
    assert_eq!(status, 401);

    let (status, first) = post_import(&server, batch, Some("opskey"));
    assert_eq!(status, 200, "{first}");
    // A single-batch body answers the same {batches: [...]} shape a
    // stream does — one shape to parse, with one entry here.
    let outcome = &first["result"]["batches"][0];
    assert_eq!(first["result"]["batches"].as_array().map(Vec::len), Some(1));
    assert_eq!(outcome["created"], json!(true));
    assert_eq!(outcome["associations"], json!(1));
    assert_eq!(outcome["passage_stored"], json!(true));
    assert_eq!(outcome["retracted"], json!(0));

    // Same batch again: the source is replaced, not doubled — the
    // no-downtime spelling of the CLI's idempotency.
    let (status, second) = post_import(&server, batch, Some("opskey"));
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["result"]["batches"][0]["retracted"], json!(1));
    let (status, edge) = server.call_with_token(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "蔵", "label": "杜氏"})),
        Some("opskey"),
    );
    assert_eq!(status, 200);
    assert_eq!(edge["result"]["matches"][0]["weight"], json!(2.0));
}

/// `?dry_run=true` reports the same shape a real import would without
/// writing anything — the counts it previews match exactly what the
/// same batch applies for real right after.
#[test]
fn import_dry_run_previews_without_writing_anything() {
    let server = Server::start("http-import-dry-run");
    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-preview\", \
                 \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                 {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 2.0}\n\
                 {\"passage\": \"蔵の杜氏は高瀬。\"}\n";

    let (status, preview) = post_import_dry_run(&server, batch, None);
    assert_eq!(status, 200, "{preview}");
    let outcome = &preview["result"]["batches"][0];
    assert_eq!(outcome["created"], json!(true));
    assert_eq!(outcome["associations"], json!(1));
    assert_eq!(outcome["passage_stored"], json!(true));
    assert_eq!(outcome["retracted"], json!(0));

    // A preview writes nothing: the context it would create doesn't
    // exist yet.
    assert!(
        server.try_cx("sake").is_none(),
        "dry_run must not create the context"
    );

    // The real import right after previews identically — same counts,
    // this time durable.
    let (status, real) = post_import(&server, batch, None);
    assert_eq!(status, 200, "{real}");
    assert_eq!(real["result"]["batches"][0], *outcome, "{real}");
    let (status, _) = server.call("GET", &format!("/contexts/{}", server.cx("sake")), None);
    assert_eq!(status, 200, "the real import did create the context");

    // Previewing a source replacement counts the retraction without
    // performing it — the edge the first import landed is still live.
    let (status, replace_preview) = post_import_dry_run(&server, batch, None);
    assert_eq!(status, 200, "{replace_preview}");
    assert_eq!(
        replace_preview["result"]["batches"][0]["created"],
        json!(false)
    );
    assert_eq!(
        replace_preview["result"]["batches"][0]["retracted"],
        json!(1),
        "{replace_preview}"
    );
    let (status, edge) = server.call(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "蔵", "label": "杜氏"})),
    );
    assert_eq!(status, 200);
    assert_eq!(
        edge["result"]["matches"][0]["weight"],
        json!(2.0),
        "the preview did not actually retract anything"
    );
}

/// A predicted alias rejection reaches the identical decision whether
/// or not the caller is previewing — `dry_run=true` must not let a
/// batch through that a real import would refuse, nor invent a
/// refusal a real import would not hit. Builds on the happy-path
/// parity above, this time down the refusal path.
#[test]
fn dry_run_and_a_real_import_reach_the_same_predicted_alias_rejection() {
    let server = Server::start("http-import-dry-run-parity");
    let (status, _) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"subject\": \"青嶺酒造\", \"label\": \"所在地\", \"object\": \"京都酒造\", \"weight\": 1.0}\n\
         {\"alias\": \"kyo\", \"canonical\": \"京都酒造\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 200);

    let conflicting = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}\n\
                        {\"alias\": \"kyo\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}\n";
    let (dry_status, dry_body) = post_import_dry_run(&server, conflicting, None);
    assert_eq!(dry_status, 409, "{dry_body}");
    let (real_status, real_body) = post_import(&server, conflicting, None);
    assert_eq!(real_status, 409, "{real_body}");
    assert_eq!(
        dry_body["error"], real_body["error"],
        "a preview must reach the exact same refusal text as the real import"
    );
    assert_eq!(dry_body["code"], real_body["code"]);
}

/// The aliases an earlier source of the stream declares count for a
/// later one in the preview as they do in the import.
#[test]
fn a_dry_run_judges_an_alias_against_the_aliases_earlier_sources_declare() {
    let first = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \
                 \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                 {\"subject\": \"X\", \"label\": \"r\", \"object\": \"Y\", \"weight\": 1.0}\n\
                 {\"alias\": \"a\", \"canonical\": \"X\", \"kind\": \"concept\"}\n\
                 {\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}\n";
    for (tag, second, expected) in [
        (
            "http-import-dry-run-alias-taken",
            "{\"subject\": \"Z\", \"label\": \"r\", \"object\": \"W\", \"weight\": 1.0}\n\
             {\"alias\": \"a\", \"canonical\": \"Z\", \"kind\": \"concept\"}\n",
            409,
        ),
        (
            "http-import-dry-run-alias-onto-alias",
            "{\"alias\": \"b\", \"canonical\": \"a\", \"kind\": \"concept\"}\n",
            200,
        ),
    ] {
        let server = Server::start(tag);
        let stream = format!("{first}{second}");
        let (dry_status, dry_body) = post_import_dry_run(&server, &stream, None);
        let (real_status, real_body) = post_import(&server, &stream, None);
        assert_eq!(real_status, expected, "{tag}: {real_body}");
        assert_eq!(dry_status, expected, "{tag}: {dry_body}");
        assert_eq!(dry_body["issues"], real_body["issues"], "{tag}");
        assert_eq!(dry_body["result"], real_body["result"], "{tag}");
    }
}

/// A stream that mixes batches with a `group` record previews
/// the batches but skips the group record entirely — the response
/// omits `groups`, and no group is created.
#[test]
fn import_dry_run_skips_group_records() {
    let server = Server::start("http-import-dry-run-groups");
    let stream = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}\n\
                  {\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
                   \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n";
    let (status, preview) = post_import_dry_run(&server, stream, None);
    assert_eq!(status, 200, "{preview}");
    assert_eq!(
        preview["result"]["batches"].as_array().map(Vec::len),
        Some(1)
    );
    assert!(
        preview["result"].get("groups").is_none(),
        "dry_run previews no group records: {preview}"
    );

    assert!(
        server.try_gx("kura").is_none(),
        "dry_run must not create the group"
    );
    assert!(
        server.try_cx("sake").is_none(),
        "dry_run must not create the context either"
    );
}

/// A live import whose alias step is predicted to fail is refused
/// before the first mutation — no context created, no batch-open
/// marker written, so #59's tear detection has nothing to name.
/// Marker survival across a genuine mid-batch tear (one prediction
/// cannot catch, e.g. a disk fault) and its repairs — re-importing the
/// corrected batch, or retracting the source — are covered beside
/// `apply_batch` itself, since this endpoint and the CLI import share
/// that one function.
#[test]
fn a_predicted_alias_rejection_leaves_no_marker_on_a_live_import() {
    let server = Server::start("http-import-marker");
    // An alias whose canonical nothing interned is caught by
    // predicting the alias step's outcome before anything runs.
    let torn = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-torn\", \
                 \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                 {\"alias\": \"Aomine\", \"canonical\": \"存在しない\", \"kind\": \"concept\"}\n";
    let (status, body) = post_import(&server, torn, None);
    assert_eq!(
        status, 409,
        "the batch must be refused as a conflict: {body}"
    );

    let markers = |dir: &std::path::Path| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("importing"))
            .collect()
    };
    assert!(
        markers(&server.data_dir).is_empty(),
        "a predicted rejection opens no marker"
    );
    assert!(
        server.try_cx("sake").is_none(),
        "a predicted rejection must not create the context"
    );
}

/// The issue #187 regression check: an import batch for a brand-new
/// source, refused because its own alias step is predicted to
/// conflict, must leave that source entirely absent from `GET
/// /contexts/{name}/sources` — not applied-with-an-error, not
/// partially there, not there at all.
#[test]
fn a_rejected_new_source_import_never_appears_in_list_sources() {
    let server = Server::start("http-import-reject-list-sources");
    let (status, _) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-old\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"passage\": \"蔵の杜氏は高瀬。\"}\n",
        None,
    );
    assert_eq!(status, 200);

    let (status, body) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-new\"}\n\
         {\"subject\": \"新蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
         {\"passage\": \"新しい文章。\"}\n\
         {\"alias\": \"Aomine\", \"canonical\": \"存在しない\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 409, "{body}");

    let sources = server.ok(
        "GET",
        &format!("/contexts/{}/sources", server.cx("sake")),
        None,
    );
    assert_eq!(
        listed_source_ids(&sources),
        json!(["doc-old"]),
        "the rejected batch's new source must never appear: {sources}"
    );
}

/// The multi-batch "durable prefix" guarantee is a different axis from
/// this batch's own atomicity, and the fix must not blur the two:
/// batch 1 landing durably and batch 2 being refused before its first
/// mutation are both true of the same stream at once.
#[test]
fn a_rejected_batch_in_a_stream_leaves_the_earlier_batch_durable_and_its_own_source_absent() {
    let server = Server::start("http-import-stream-prefix");
    let stream = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \
                   \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                  {\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
                  {\"passage\": \"青嶺酒造の杜氏は高瀬。\"}\n\
                  {\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}\n\
                  {\"alias\": \"Aomine\", \"canonical\": \"存在しない\", \"kind\": \"concept\"}\n";
    let (status, body) = post_import(&server, stream, None);
    assert_eq!(status, 409, "{body}");
    let message = body["error"].as_str().unwrap();
    assert!(message.contains("source file 2 of 2"), "{message}");
    assert!(
        message.contains("landed durably"),
        "the note must credit the earlier batch as durable: {message}"
    );

    // Batch 1's write stands...
    let edge = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造", "label": "杜氏"})),
    );
    assert_eq!(edge["matches"][0]["object"], json!("高瀬"));

    // ...but batch 2's own source never appears at all.
    let sources = server.ok(
        "GET",
        &format!("/contexts/{}/sources", server.cx("sake")),
        None,
    );
    assert_eq!(
        listed_source_ids(&sources),
        json!(["doc-1"]),
        "batch 2's own source must never appear: {sources}"
    );
}

/// issue #182: a single-batch stream's predicted alias rejection
/// reports `integrity: "nothing_written"` (no earlier batch could have
/// landed) with a path-addressed issue naming the offending alias.
#[test]
fn a_single_batch_predicted_alias_rejection_reports_nothing_written() {
    let server = Server::start("http-import-nothing-written");
    let stream = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \
                   \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                  {\"alias\": \"Aomine\", \"canonical\": \"存在しない\", \"kind\": \"concept\"}\n";
    let (status, body) = post_import(&server, stream, None);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], json!("conflict"), "{body}");
    assert_eq!(body["integrity"], json!("nothing_written"), "{body}");
    assert!(body.get("durable_batches").is_none(), "{body}");
    assert_eq!(body["retryable_after_correction"], json!(true), "{body}");
    let issues = body["issues"].as_array().expect("issues array");
    assert_eq!(issues.len(), 1, "{body}");
    assert_eq!(
        issues[0]["path"],
        json!("batches[0].concepts['Aomine']"),
        "{body}"
    );
    assert_eq!(issues[0]["kind"], json!("unknown_reference"), "{body}");
}

/// issue #182: a multi-batch stream's rejection reports the exact
/// durable prefix — the batches that landed before the refused one —
/// via `integrity: "durable_prefix"` and `durable_batches`, with the
/// issue's path naming which stream element (`batches[1]`) failed.
#[test]
fn a_multi_batch_rejection_reports_its_durable_prefix() {
    let server = Server::start("http-import-durable-prefix");
    let stream = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \
                   \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                  {\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
                  {\"passage\": \"青嶺酒造の杜氏は高瀬。\"}\n\
                  {\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}\n\
                  {\"alias\": \"Aomine\", \"canonical\": \"存在しない\", \"kind\": \"concept\"}\n";
    let (status, body) = post_import(&server, stream, None);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["integrity"], json!("durable_prefix"), "{body}");
    assert_eq!(body["durable_batches"], json!(1), "{body}");
    let issues = body["issues"].as_array().expect("issues array");
    assert_eq!(issues.len(), 1, "{body}");
    assert_eq!(
        issues[0]["path"],
        json!("batches[1].concepts['Aomine']"),
        "{body}"
    );

    // A dry run over the identical stream never claims a durable
    // prefix — nothing is ever written on a preview, however many
    // batches "previewed clean" before the one that fails.
    let (dry_status, dry_body) = post_import_dry_run(&server, stream, None);
    assert_eq!(dry_status, 409, "{dry_body}");
    assert_eq!(
        dry_body["integrity"],
        json!("nothing_written"),
        "{dry_body}"
    );
    assert!(dry_body.get("durable_batches").is_none(), "{dry_body}");
}

#[test]
fn the_import_endpoint_reports_section_bookkeeping() {
    let server = Server::start("http-import-sections");
    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-sections\", \
                 \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                 {\"passage\": \"蔵の杜氏は高瀬。\\n\\n創業は1907年。\"}\n\
                 {\"paragraph\": 1, \"section\": \"沿革\"}\n\
                 {\"paragraph\": 9, \"section\": \"存在しない段落\"}\n";

    let (status, result) = post_import(&server, batch, None);
    assert_eq!(status, 200, "{result}");
    assert_eq!(
        result["result"]["batches"][0]["sections_stored"],
        json!(1),
        "{result}"
    );
    assert_eq!(
        result["result"]["batches"][0]["sections_dropped"],
        json!(1),
        "{result}"
    );
}

#[test]
fn the_import_endpoint_reports_locator_bookkeeping() {
    let server = Server::start("http-import-locators");
    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-locators\", \
                 \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                 {\"passage\": \"蔵の杜氏は高瀬。\\n\\n創業は1907年。\"}\n\
                 {\"paragraph\": 1, \"locator\": {\"kind\": \"page\", \"value\": \"12\"}}\n\
                 {\"paragraph\": 9, \"locator\": {\"kind\": \"page\", \"value\": \"存在しない段落\"}}\n";

    let (status, result) = post_import(&server, batch, None);
    assert_eq!(status, 200, "{result}");
    assert_eq!(
        result["result"]["batches"][0]["locators_stored"],
        json!(1),
        "{result}"
    );
    assert_eq!(
        result["result"]["batches"][0]["locators_dropped"],
        json!(1),
        "{result}"
    );
}

/// The import endpoint surfaces a dropped association paragraph locator
/// in its JSON just as the CLI report does: the fact still lands (unlike
/// a dropped question or section, which vanishes whole), only the
/// out-of-range locator is cleared — and counted, never silent.
#[test]
fn the_import_endpoint_reports_dropped_association_paragraphs() {
    let server = Server::start("http-import-assoc-drop");
    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-guide\", \
                 \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                 {\"passage\": \"蔵の杜氏は高瀬。\\n\\n創業は1907年。\"}\n\
                 {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0, \"paragraph\": 9}\n";

    let (status, result) = post_import(&server, batch, None);
    assert_eq!(status, 200, "{result}");
    assert_eq!(
        result["result"]["batches"][0]["associations"],
        json!(1),
        "the fact lands: {result}"
    );
    assert_eq!(
        result["result"]["batches"][0]["association_paragraphs_dropped"],
        json!(1),
        "the out-of-range locator is cleared and counted: {result}"
    );
}

/// The backup loop, live: build a context over the API, pull it back
/// out at GET /contexts/{name}/export, delete the context, and restore
/// it by POSTing the stream to /import — facts, aliases, passages,
/// questions, and sections all round-trip, and the stream response
/// reports one outcome per batch.
#[test]
fn a_context_round_trips_through_the_export_endpoint_and_import() {
    let server = Server::start("http-export-roundtrip");
    server.create_with_id(
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        json!({"name": "sake", "description": "酒蔵の知識", "dice_floor": 0.25}),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            {"subject": "青嶺酒造", "label": "代表銘柄", "object": "青嶺",
             "weight": 1.0, "source_id": "a.md", "paragraph": 0},
            {"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬",
             "weight": 2.0, "source_id": "b.md"},
        ])),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {"a.md": "青嶺酒造の紹介。\n\n代表銘柄は青嶺。"},
            "questions": {"a.md": [{"paragraph": 0, "question": "どこの蔵?"}]},
            "sections": {"a.md": [{"paragraph": 0, "section": "概要"}]},
            "locators": {"a.md": [{"paragraph": 0, "locator": {"kind": "page", "value": "1"}}]},
        })),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/aliases", server.cx("sake")),
        Some(json!({"concepts": {"Aomine": "青嶺酒造"}})),
    );

    let (status, exported) = server.call(
        "GET",
        &format!("/contexts/{}/export", server.cx("sake")),
        None,
    );
    assert_eq!(status, 200, "{exported}");
    let stream = exported
        .as_str()
        .expect("the export body is JSONL, not the envelope");
    // The doc2query question rides the export stream (its round trip is
    // otherwise invisible in a lexical-only test).
    assert!(
        stream.contains("どこの蔵?"),
        "export must emit the question: {stream}"
    );
    assert_eq!(
        stream.matches("\"type\":\"source\"").count(),
        2,
        "one batch per source: {stream}"
    );
    assert!(
        stream.contains("\"description\":\"酒蔵の知識\""),
        "{stream}"
    );

    // Exporting a context that does not exist is the ordinary 404.
    let (status, missing) = server.call(
        "GET",
        &format!(
            "/contexts/{}/export",
            "00000000-0000-4000-8000-00000000dead"
        ),
        None,
    );
    assert_eq!(status, 404, "{missing}");

    server.ok("DELETE", &format!("/contexts/{}", server.cx("sake")), None);
    let (status, restored) = post_import(&server, stream, None);
    assert_eq!(status, 200, "{restored}");
    let outcomes = restored["result"]["batches"]
        .as_array()
        .expect("a stream answers one outcome per batch");
    assert_eq!(outcomes.len(), 2, "{restored}");
    assert_eq!(outcomes[0]["created"], json!(true), "{restored}");

    let facts = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造"})),
    );
    assert_eq!(facts["total"], json!(2), "{facts}");
    let citation = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "a.md", "paragraph": 0})),
    );
    assert_eq!(citation["text"], json!("青嶺酒造の紹介。"), "{citation}");
    assert_eq!(citation["section"], json!("概要"), "{citation}");
    assert_eq!(
        citation["locator"],
        json!({"kind": "page", "value": "1"}),
        "{citation}"
    );
    let aliases = server.ok(
        "GET",
        &format!("/contexts/{}/aliases", server.cx("sake")),
        None,
    );
    assert_eq!(
        aliases["concepts"]["Aomine"],
        json!("青嶺酒造"),
        "{aliases}"
    );
    let row = server.ok("GET", &format!("/contexts/{}", server.cx("sake")), None);
    assert_eq!(row["dice_floor"], json!(0.25), "{row}");
    // The question survived the delete+restore: re-exporting the
    // restored context still carries it.
    let (status, re_exported) = server.call(
        "GET",
        &format!("/contexts/{}/export", server.cx("sake")),
        None,
    );
    assert_eq!(status, 200);
    assert!(
        re_exported.as_str().unwrap().contains("どこの蔵?"),
        "the question must survive the round trip: {re_exported}"
    );

    // Restoring over the restored context is a per-source replace, not
    // a doubling — the same idempotency the CLI import promises.
    let (status, again) = post_import(&server, stream, None);
    assert_eq!(status, 200, "{again}");
    let facts = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "青嶺酒造"})),
    );
    assert_eq!(facts["total"], json!(2), "no doubling: {facts}");
}

/// Group records ride the import stream and restore AFTER every batch
/// — one body can create the member contexts and the groups bundling
/// them, in any order — as a create-or-replace of the whole record,
/// reported under `groups: [...]` (absent when the stream carried
/// none, so the pre-group response shape is untouched).
#[test]
fn import_restores_group_records_after_the_batches() {
    let server = Server::start("http-import-groups");
    // The group records sit FIRST: apply order is batches-then-groups,
    // not stream order — and `kura` names `kid`, which only this same
    // stream brings.
    let stream = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"description\": \"蔵まとめ\", \
                   \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"98a4dbfd-92a8-4c44-be61-6b69e8c34c26\"], \"group_ids\": [\"00000000-0000-4000-9000-6b6964000000\"]}\n\
                  {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b6964000000\", \"name\": \"kid\", \"context_ids\": [\"98a4dbfd-92a8-4c44-be61-6b69e8c34c26\"]}\n\
                  {\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
                   \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                  {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
                  {\"type\": \"source\", \"context_id\": \"98a4dbfd-92a8-4c44-be61-6b69e8c34c26\", \"id\": \"b.md\", \
                   \"create\": {\"name\": \"bunko\", \"description\": \"d\"}}\n";
    let (status, first) = post_import(&server, stream, None);
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["result"]["batches"].as_array().map(Vec::len), Some(2));
    let restored = first["result"]["groups"]
        .as_array()
        .expect("group outcomes ride the response");
    assert_eq!(restored.len(), 2, "{first}");
    assert_eq!(restored[0]["name"], json!("kura"), "{first}");
    assert_eq!(restored[0]["outcome"], json!("created"), "{first}");
    assert_eq!(restored[0]["contexts"], json!(2), "{first}");
    assert_eq!(restored[0]["groups"], json!(1), "{first}");
    let row = server.ok("GET", &format!("/groups/{}", server.gx("kura")), None);
    assert_eq!(
        row["context_ids"],
        server.cx_sorted(&["bunko", "sake"]),
        "{row}"
    );
    assert_eq!(row["group_ids"], json!([server.gx("kid")]), "{row}");
    assert_eq!(row["description"], json!("蔵まとめ"), "{row}");

    // Re-POSTing converges: the records already stand.
    let (status, second) = post_import(&server, stream, None);
    assert_eq!(status, 200, "{second}");
    assert_eq!(
        second["result"]["groups"][0]["outcome"],
        json!("unchanged"),
        "{second}"
    );

    // A stream with no group records keeps the pre-group shape: no
    // `groups` field at all.
    let batches_only = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"c.md\"}\n";
    let (status, plain) = post_import(&server, batches_only, None);
    assert_eq!(status, 200, "{plain}");
    assert!(plain["result"].get("groups").is_none(), "{plain}");

    // A restore REPLACES the record: whatever it omits drops.
    let shrunk = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}\n";
    let (status, third) = post_import(&server, shrunk, None);
    assert_eq!(status, 200, "{third}");
    assert_eq!(
        third["result"]["groups"][0]["outcome"],
        json!("replaced"),
        "{third}"
    );
    let row = server.ok("GET", &format!("/groups/{}", server.gx("kura")), None);
    assert_eq!(row["context_ids"], server.cx_sorted(&["sake"]), "{row}");
    assert_eq!(row["group_ids"], json!([]), "{row}");
    assert_eq!(
        row["description"],
        json!(""),
        "a replace is the whole record: {row}"
    );
}

/// A group record that would dangle or misshape refuses every group
/// record — with the batches already durable — under the API's usual
/// codes: `no_context` for a missing member, `no_group` for a missing
/// child, `invalid_argument` for a cycle.
#[test]
fn import_refuses_group_records_that_would_dangle_or_misshape() {
    let server = Server::start("http-import-group-refuse");
    let stream = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
                   \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                  {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"ead6ef03-d61e-460c-933d-6d450c50a1e5\"]}\n";
    let (status, refusal) = post_import(&server, stream, None);
    assert_eq!(status, 404, "{refusal}");
    assert_eq!(refusal["code"], json!("no_context"), "{refusal}");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("ead6ef03-d61e-460c-933d-6d450c50a1e5"),
        "{refusal}"
    );
    // The batch landed; no group did.
    let (status, _) = server.call("GET", &format!("/contexts/{}", server.cx("sake")), None);
    assert_eq!(
        status, 200,
        "the batches before the group refusal are durable"
    );
    assert!(server.try_gx("kura").is_none(), "no group landed");

    // A child that neither exists nor rides the stream: no_group.
    let stream = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"], \
                   \"group_ids\": [\"00000000-0000-4000-9000-6e6f70650000\"]}\n";
    let (status, refusal) = post_import(&server, stream, None);
    assert_eq!(status, 404, "{refusal}");
    assert_eq!(refusal["code"], json!("no_group"), "{refusal}");

    // A cycle the incoming set closes with itself: the request's own
    // shape, 400.
    let stream = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-610000000000\", \"name\": \"a\", \"group_ids\": [\"00000000-0000-4000-9000-620000000000\"]}\n\
                  {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-620000000000\", \"name\": \"b\", \"group_ids\": [\"00000000-0000-4000-9000-610000000000\"]}\n";
    let (status, refusal) = post_import(&server, stream, None);
    assert_eq!(status, 400, "{refusal}");
    assert_eq!(refusal["code"], json!("invalid_argument"), "{refusal}");

    // Restating one group in one stream is a parse-stage refusal.
    let stream = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-610000000000\", \"name\": \"a\"}\n{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-610000000000\", \"name\": \"a\"}\n";
    let (status, refusal) = post_import(&server, stream, None);
    assert_eq!(status, 400, "{refusal}");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("one record owns one group's truth"),
        "{refusal}"
    );
}

/// A context-scoped key's group records are judged like any group
/// write — by the transitive context closure, the standing record's
/// and the prospective one's both — before anything at all applies.
#[test]
fn a_context_scoped_key_cannot_import_group_records_beyond_its_grant() {
    let server = Server::start_with_env(
        "http-import-group-scope",
        &[
            ("TAGURU_API_TOKENS", "boss:atok,curator:ctok"),
            (
                "TAGURU_KEY_GRANTS",
                r#"{"curator": {"role": "admin", "contexts": ["cef2e28b-43f0-4b6c-8201-abab0785399f"]}}"#,
            ),
        ],
    );
    let call = |method: &str, path: &str, body: Option<Value>, token: &str| {
        server.call_with_token(method, path, body, Some(token))
    };
    let create = |id: &str, name: &str| {
        let header = json!({
            "type": "source", "context_id": id, "id": "seed:create",
            "create": {"name": name, "description": "d"},
        });
        post_import(&server, &format!("{header}\n"), Some("atok"))
    };
    assert_eq!(
        create("cef2e28b-43f0-4b6c-8201-abab0785399f", "sake").0,
        200
    );
    assert_eq!(
        create("98a4dbfd-92a8-4c44-be61-6b69e8c34c26", "bunko").0,
        200
    );

    // Out of grant through the record's own members: the whole request
    // refuses — the in-grant batch beside it included.
    let stream = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"s.md\"}\n\
                  {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"98a4dbfd-92a8-4c44-be61-6b69e8c34c26\"]}\n";
    let (status, refusal) = post_import(&server, stream, Some("ctok"));
    assert_eq!(status, 403, "{refusal}");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("98a4dbfd-92a8-4c44-be61-6b69e8c34c26"),
        "the refusal names the out-of-grant id: {refusal}"
    );
    assert!(
        server.try_gx("kura").is_none(),
        "the refusal precedes every apply"
    );
    let (_, sources) = call(
        "GET",
        "/contexts/cef2e28b-43f0-4b6c-8201-abab0785399f/sources",
        None,
        "atok",
    );
    assert!(
        !sources.to_string().contains("s.md"),
        "the batch must not land either: {sources}"
    );

    // Inside the grant the same key restores normally.
    let stream = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}\n";
    let (status, applied) = post_import(&server, stream, Some("ctok"));
    assert_eq!(status, 200, "{applied}");

    // The replace side is judged too: shrinking a standing group that
    // bundles an out-of-grant member would release that member, so the
    // context-scoped replace refuses.
    let wide = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-776964650000\", \"name\": \"wide\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"98a4dbfd-92a8-4c44-be61-6b69e8c34c26\"]}\n";
    let (status, seeded) = post_import(&server, wide, Some("atok"));
    assert_eq!(status, 200, "{seeded}");
    let shrink = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-776964650000\", \"name\": \"wide\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}\n";
    let (status, refusal) = post_import(&server, shrink, Some("ctok"));
    assert_eq!(status, 403, "{refusal}");
}

/// A rename touches no grant (#966): grants name the id, which a rename
/// never changes, so a context-scoped key may rename its own context to
/// ANY display name — one already carried by an out-of-grant context
/// included — without gaining or losing a thing. The grant keeps
/// following the id, and the other context stays out of reach.
#[test]
fn a_rename_moves_no_grant_because_grants_name_the_id() {
    let sake_id = fixed_id("sake");
    let grants = format!(r#"{{"curator": {{"role": "admin", "contexts": ["{sake_id}"]}}}}"#);
    let server = Server::start_with_env(
        "http-rename-scope",
        &[
            ("TAGURU_API_TOKENS", "boss:atok,curator:ctok"),
            ("TAGURU_KEY_GRANTS", grants.as_str()),
        ],
    );
    let call = |method: &str, path: &str, body: Option<Value>, token: &str| {
        server.call_with_token(method, path, body, Some(token))
    };
    server.create_fixed_as("sake", "d", Some("atok"));
    server.create_fixed_as("bunko", "d", Some("atok"));
    let bunko_id = fixed_id("bunko");

    // The scoped key renames its context to the name an out-of-grant
    // context carries: allowed — a name is a label, not an address.
    let (status, applied) = call(
        "POST",
        &format!("/contexts/{sake_id}/rename"),
        Some(json!({"to": "bunko"})),
        "ctok",
    );
    assert_eq!(status, 200, "{applied}");
    let (status, row) = call("GET", &format!("/contexts/{sake_id}"), None, "ctok");
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["result"]["name"], json!("bunko"), "{row}");

    // The grant followed the id, not the name: the key still reads and
    // writes its own context, and the same-named one stays out of reach.
    let (status, refusal) = call("GET", &format!("/contexts/{bunko_id}"), None, "ctok");
    assert_eq!(status, 403, "{refusal}");
    let (status, refusal) = call(
        "POST",
        &format!("/contexts/{bunko_id}/rename"),
        Some(json!({"to": "mine"})),
        "ctok",
    );
    assert_eq!(status, 403, "{refusal}");
    // The scoped directory shows exactly one row — its own, under the
    // new name.
    let (status, listing) = call("GET", "/contexts", None, "ctok");
    assert_eq!(status, 200, "{listing}");
    assert_eq!(listing["result"]["total"], json!(1), "{listing}");
    assert_eq!(
        listing["result"]["contexts"][0]["id"],
        json!(sake_id),
        "{listing}"
    );
}

/// `GET /groups/{name}/export` serves one `group` record that
/// `POST /import` restores whole — and a context-scoped key exports
/// exactly the slice its grant lets it read.
#[test]
fn a_group_exports_as_one_import_record() {
    let grants = format!(
        r#"{{"curator": {{"role": "read", "contexts": ["{}"]}}}}"#,
        fixed_id("sake")
    );
    let server = Server::start_with_env(
        "http-group-export",
        &[
            ("TAGURU_API_TOKENS", "boss:atok,curator:ctok"),
            ("TAGURU_KEY_GRANTS", grants.as_str()),
        ],
    );
    let call = |method: &str, path: &str, body: Option<Value>, token: &str| {
        server.call_with_token(method, path, body, Some(token))
    };
    server.create_fixed_as("sake", "d", Some("atok"));
    server.create_fixed_as("bunko", "d", Some("atok"));
    assert_eq!(
        call(
            "POST",
            "/groups",
            group_body("kid", Some(json!({}))),
            "atok"
        )
        .0,
        200
    );
    assert_eq!(
        call(
            "POST",
            "/groups",
            group_body("kura", Some(
                json!({"description": "蔵まとめ", "context_ids": [server.cx("sake"), server.cx("bunko")],
                        "group_ids": [server.gx("kid")]})
            )),
            "atok"
        )
        .0,
        200
    );

    // One JSONL line is itself valid JSON, so the harness hands it
    // back parsed — assert the record's shape (the byte-exact
    // rendering, field order and omitted empties, is pinned by
    // export's own unit test).
    let (status, exported) = call(
        "GET",
        &format!("/groups/{}/export", server.gx("kura")),
        None,
        "atok",
    );
    assert_eq!(status, 200, "{exported}");
    assert_eq!(
        exported,
        json!({"type": "group", "version": "2026-11-13", "id": server.gx("kura"), "name": "kura",
               "description": "蔵まとめ",
               "context_ids": server.cx_sorted(&["bunko", "sake"]), "group_ids": [server.gx("kid")]})
    );

    // Deleting and re-importing the record restores the group whole.
    assert_eq!(
        call(
            "DELETE",
            &format!("/groups/{}", server.gx("kura")),
            None,
            "atok"
        )
        .0,
        200
    );
    let line = format!("{exported}\n");
    let (status, restored) = post_import(&server, &line, Some("atok"));
    assert_eq!(status, 200, "{restored}");
    assert_eq!(
        restored["result"]["groups"][0]["outcome"],
        json!("created"),
        "{restored}"
    );
    let (_, row) = call(
        "GET",
        &format!("/groups/{}", server.gx("kura")),
        None,
        "atok",
    );
    assert_eq!(
        row["result"]["context_ids"],
        server.cx_sorted(&["bunko", "sake"]),
        "{row}"
    );

    // A context-scoped key exports its grant's slice — the row it can
    // read IS the record it takes away.
    let (status, sliced) = call(
        "GET",
        &format!("/groups/{}/export", server.gx("kura")),
        None,
        "ctok",
    );
    assert_eq!(status, 200, "{sliced}");
    assert_eq!(
        sliced["context_ids"],
        server.cx_sorted(&["sake"]),
        "{sliced}"
    );

    // Unknown group: the ordinary 404.
    let (status, missing) = call(
        "GET",
        &format!("/groups/{GHOST_GROUP_ID}/export"),
        None,
        "atok",
    );
    assert_eq!(status, 404, "{missing}");
}

#[test]
fn the_import_endpoint_refuses_with_the_cli_wording_and_api_statuses() {
    let server = Server::start("http-import-refuse");

    // Malformed op line: 400, named by line number.
    let (status, refusal) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s\"}\n\n{\"foo\": 1}\n",
        None,
    );
    assert_eq!(status, 400);
    assert!(
        refusal["error"].as_str().unwrap().contains("line 3"),
        "{refusal}"
    );
    // Nothing in the stream was touched, and the refusal's structured
    // fields (issue #182) say so — a correcting host resends the fixed
    // stream whole rather than guessing from the prose.
    assert_eq!(refusal["integrity"], json!("nothing_written"), "{refusal}");
    assert_eq!(
        refusal["retryable_after_correction"],
        json!(true),
        "{refusal}"
    );

    // Absent context, no create block: 404.
    let (status, refusal) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"ead6ef03-d61e-460c-933d-6d450c50a1e5\", \"id\": \"s\"}\n",
        None,
    );
    assert_eq!(status, 404);
    assert!(
        refusal["error"].as_str().unwrap().contains("create block"),
        "{refusal}"
    );

    // Re-pointing an existing alias is the API's usual conflict: 409,
    // predicted before anything in the batch runs — its association
    // never lands either.
    let (status, _) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s1\", \"create\": {\"name\": \"c\"}}\n\
         {\"subject\": \"X\", \"label\": \"l\", \"object\": \"Z\", \"weight\": 1.0}\n\
         {\"alias\": \"A\", \"canonical\": \"X\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 200);
    let (status, refusal) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s2\"}\n\
         {\"subject\": \"Y\", \"label\": \"l\", \"object\": \"Z\", \"weight\": 1.0}\n\
         {\"alias\": \"A\", \"canonical\": \"Y\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 409, "{refusal}");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("nothing was applied"),
        "{refusal}"
    );
}

#[test]
fn aliases_withdraw_and_the_spelling_is_reusable() {
    let server = Server::start("alias-remove");
    server.create_with_id(
        "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5",
        json!({"name": "c", "description": "d"}),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("c")),
        Some(json!([
            {"subject": "X", "label": "l", "object": "Z", "weight": 1.0},
            {"subject": "Y", "label": "l", "object": "Z", "weight": 1.0},
        ])),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/aliases", server.cx("c")),
        Some(json!({"concepts": {"A": "X"}})),
    );

    let removed = server.ok(
        "DELETE",
        &format!("/contexts/{}/aliases", server.cx("c")),
        Some(json!({"concepts": ["A"]})),
    );
    assert_eq!(removed, json!(1));
    let listing = server.ok(
        "GET",
        &format!("/contexts/{}/aliases", server.cx("c")),
        None,
    );
    assert_eq!(listing["concepts"], json!({}));

    // The spelling is free to point elsewhere — the un-wedging move.
    server.ok(
        "POST",
        &format!("/contexts/{}/aliases", server.cx("c")),
        Some(json!({"concepts": {"A": "Y"}})),
    );
    let via = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("c")),
        Some(json!({"subject": "A"})),
    );
    assert_eq!(via["matches"][0]["subject"], json!("Y"));

    // Refusals: absent spellings and canonical names are conflicts,
    // and an empty withdrawal is malformed rather than a silent no-op.
    let (status, body) = server.call(
        "DELETE",
        &format!("/contexts/{}/aliases", server.cx("c")),
        Some(json!({"concepts": ["ghost"]})),
    );
    assert_eq!(status, 409, "{body}");
    let (status, _) = server.call(
        "DELETE",
        &format!("/contexts/{}/aliases", server.cx("c")),
        Some(json!({"concepts": ["X"]})),
    );
    assert_eq!(status, 409);
    let (status, _) = server.call(
        "DELETE",
        &format!("/contexts/{}/aliases", server.cx("c")),
        Some(json!({})),
    );
    assert_eq!(status, 400);
}

#[test]
fn an_import_alias_conflict_heals_with_a_withdrawal_then_reimport() {
    let server = Server::start("alias-heal");
    let (status, _) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s1\", \"create\": {\"name\": \"c\"}}\n\
         {\"subject\": \"X\", \"label\": \"l\", \"object\": \"Z\", \"weight\": 1.0}\n\
         {\"alias\": \"A\", \"canonical\": \"X\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 200);
    let revised = "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s2\"}\n\
         {\"subject\": \"Y\", \"label\": \"l\", \"object\": \"Z\", \"weight\": 1.0}\n\
         {\"alias\": \"A\", \"canonical\": \"Y\", \"kind\": \"concept\"}\n";
    let (status, _) = post_import(&server, revised, None);
    assert_eq!(status, 409);

    // The heal the import docs prescribe: withdraw the old
    // registration deliberately, then re-import — retract-then-apply
    // makes the second attempt exact.
    server.ok(
        "DELETE",
        &format!("/contexts/{}/aliases", server.cx("c")),
        Some(json!({"concepts": ["A"]})),
    );
    let (status, body) = post_import(&server, revised, None);
    assert_eq!(status, 200, "{body}");
    let listing = server.ok(
        "GET",
        &format!("/contexts/{}/aliases", server.cx("c")),
        None,
    );
    assert_eq!(listing["concepts"]["A"], json!("Y"));
}

/// A REPLACEMENT batch (same source name as one already on file) that
/// is refused by a predicted alias conflict must not even reach the
/// retraction step — the old passage, its association, and the
/// context's aliases (which live independently of any one source) all
/// stay exactly as they were.
#[test]
fn a_rejected_replacement_batch_leaves_the_old_version_of_its_source_untouched() {
    let server = Server::start("http-import-reject-replacement");
    let (status, _) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
         {\"passage\": \"元の文章。\"}\n\
         {\"alias\": \"kyo\", \"canonical\": \"蔵\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 200);

    // Same source, a revised truth — but its alias step re-points
    // "kyo" from the existing 蔵 to a name this very batch freshly
    // interns, a predicted conflict that must refuse before the
    // retraction that would otherwise clear the old passage/association.
    let (status, body) = post_import(
        &server,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\"}\n\
         {\"subject\": \"新蔵\", \"label\": \"特徴\", \"object\": \"辛口\", \"weight\": 1.0}\n\
         {\"passage\": \"新しい文章。\"}\n\
         {\"alias\": \"kyo\", \"canonical\": \"新蔵\", \"kind\": \"concept\"}\n",
        None,
    );
    assert_eq!(status, 409, "{body}");

    // The old passage is exactly as it was — never retracted, never
    // overwritten.
    let passages = server.ok(
        "POST",
        &format!("/contexts/{}/sources/lookup", server.cx("sake")),
        Some(json!({"source_ids": ["doc-1"]})),
    );
    assert_eq!(passages["passages"]["doc-1"], json!("元の文章。"));

    // The old association still stands...
    let old = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "蔵", "label": "杜氏"})),
    );
    assert_eq!(old["matches"][0]["object"], json!("高瀬"));

    // ...and the replacement's own association never landed.
    let new = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("sake")),
        Some(json!({"subject": "新蔵", "label": "特徴"})),
    );
    assert_eq!(new["matches"], json!([]));

    // The alias, which lives independently of any one source, is
    // untouched too.
    let aliases = server.ok(
        "GET",
        &format!("/contexts/{}/aliases", server.cx("sake")),
        None,
    );
    assert_eq!(aliases["concepts"]["kyo"], json!("蔵"));
}

#[test]
fn importing_into_an_absent_context_needs_a_create_block() {
    let batches = batch_dir("import-nocreate");
    let file = batches.join("orphan.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"ead6ef03-d61e-460c-933d-6d450c50a1e5\", \"id\": \"s\"}\n",
    )
    .unwrap();
    let data_dir = std::env::temp_dir().join(format!(
        "taguru-http-import-nocreate-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data_dir);
    let (code, _, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("no create block"), "{stderr}");
    let _ = std::fs::remove_dir_all(&batches);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// A schema document (#382, S4 of #218's ADR 0009 split): one relation
/// (`杜氏`: domain `Brewery`, range `Person`) — mirrors
/// `tests/http_api/schema_import.rs::document`, kept as its own small
/// copy since offline import needs no other schema fixture.
fn schema_document(mode: &str) -> Value {
    json!({
        "type": "schema",
        "mode": mode,
        "closed_labels": false,
        "types": {
            "Brewery": {"is_a": []},
            "Person": {"is_a": []}
        },
        "relations": {
            "杜氏": {"domain": ["Brewery"], "range": ["Person"]}
        }
    })
}

/// A domain violation: `田中` typed `Person`, disjoint from `杜氏`'s
/// declared `domain: [Brewery]` — the offline-import twin of
/// `schema_import.rs::domain_violation_batch`.
const DOMAIN_VIOLATION_BATCH: &str = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\"}\n\
     {\"subject\": \"田中\", \"label\": \"schema:type\", \"object\": \"Person\", \"weight\": 1.0}\n\
     {\"subject\": \"田中\", \"label\": \"杜氏\", \"object\": \"青嶺酒造\", \"weight\": 1.0}\n";

/// `taguru import`'s report line gains `schema warnings: N` in `warn`
/// mode (ADR 0009 §8.3) — the offline CLI's only view of a warning,
/// since it has no JSON envelope to carry path-addressed `Issue`s in.
#[test]
fn import_report_line_names_schema_warnings_in_warn_mode() {
    let server = Server::start("schema-import-cli-warn");
    server.create_with_id(
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        json!({"name": "sake", "description": "d"}),
    );
    server.ok(
        "PUT",
        &format!("/contexts/{}/schema", server.cx("sake")),
        Some(schema_document("warn")),
    );
    let data_dir = server.stop_gracefully();

    let batches = batch_dir("schema-import-cli-warn");
    let file = batches.join("batch.jsonl");
    std::fs::write(&file, DOMAIN_VIOLATION_BATCH).unwrap();

    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("schema warnings: 1"), "{stdout}");

    let _ = std::fs::remove_dir_all(&batches);
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// `strict`: a schema violation refuses the batch — exit 1, the
/// refusal on stderr, and nothing landed (the same predicted-rejection
/// guarantee `apply_batch` gives an alias conflict).
#[test]
fn import_refuses_a_strict_schema_violation_and_writes_nothing() {
    let server = Server::start("schema-import-cli-strict");
    server.create_with_id(
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        json!({"name": "sake", "description": "d"}),
    );
    server.ok(
        "PUT",
        &format!("/contexts/{}/schema", server.cx("sake")),
        Some(schema_document("strict")),
    );
    let data_dir = server.stop_gracefully();

    let batches = batch_dir("schema-import-cli-strict");
    let file = batches.join("batch.jsonl");
    std::fs::write(&file, DOMAIN_VIOLATION_BATCH).unwrap();

    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("nothing was applied"), "{stderr}");

    let server = Server::start_on("schema-import-cli-strict-reboot", data_dir);
    assert_eq!(
        server.ok("GET", &format!("/contexts/{}", server.cx("sake")), None)["stats"]["associations"],
        json!(0),
        "the refused batch must not have written the type assertion or the fact"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// An embeddings stub: every call answers 200 with one width-4 vector
/// per input, except a call whose inputs carry `fail_marker`, which
/// answers 500 — so the passage half (which embeds passage text) can
/// fail while the gloss half (which embeds concept glosses) succeeds.
fn spawn_marker_failing_embeddings(fail_marker: &'static str) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let body_start = loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                    }
                    if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&buffer[..body_start]).to_string();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                while buffer.len() < body_start + length {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                    }
                }
                let request: Value =
                    serde_json::from_slice(&buffer[body_start..body_start + length]).unwrap();
                let inputs: Vec<&str> = request["input"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                let response = if inputs.iter().any(|text| text.contains(fail_marker)) {
                    "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                } else {
                    let data: Vec<Value> = inputs
                        .iter()
                        .map(|_| json!({ "embedding": [1.0f32, 0.0, 0.0, 0.0] }))
                        .collect();
                    let body = json!({ "data": data }).to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    format!("http://{addr}/v1/embeddings")
}

const EMBED_BATCH: &str = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \"create\": {\"name\": \"sake\", \"description\": \"酒蔵\"}}\n\
     {\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
     {\"passage\": \"PASSAGE-MARKER 青嶺酒造の杜氏は高瀬。\"}\n";

/// A gloss refresh failing alone — passage embedding not enabled — is
/// enough for exit 1, with the graph applied.
#[test]
fn an_offline_import_exits_one_when_only_the_gloss_refresh_fails() {
    let batches = batch_dir("import-exit-gloss-only");
    let file = batches.join("a.jsonl");
    std::fs::write(&file, EMBED_BATCH).unwrap();
    let data_dir = common::scratch_dir("http-import-exit-gloss-only");
    let (code, stdout, stderr) = run_cli(
        &["import", file.to_str().unwrap()],
        &[
            ("TAGURU_DATA_DIR", &data_dir.to_string_lossy()),
            ("TAGURU_EMBED_URL", "http://127.0.0.1:9/v1/embeddings"),
            ("TAGURU_EMBED_MODEL", "dead-mock"),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("import: 1 of 1 source(s) applied"),
        "{stdout}"
    );
    assert!(stderr.contains("embedding refresh failed"), "{stderr}");
    assert!(
        !stderr.contains("passage embedding refresh failed"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// The passage refresh failing while the gloss refresh succeeds is
/// enough for exit 1 on its own, and the successful gloss half is
/// still reported.
#[test]
fn an_offline_import_exits_one_when_only_the_passage_refresh_fails() {
    let provider = spawn_marker_failing_embeddings("PASSAGE-MARKER");
    let batches = batch_dir("import-exit-passage-only");
    let file = batches.join("a.jsonl");
    std::fs::write(&file, EMBED_BATCH).unwrap();
    let data_dir = common::scratch_dir("http-import-exit-passage-only");
    let (code, stdout, stderr) = run_cli(
        &["import", file.to_str().unwrap()],
        &[
            ("TAGURU_DATA_DIR", &data_dir.to_string_lossy()),
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "marker-mock"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("sake: embedded "), "{stdout}");
    assert!(
        stderr.contains("passage embedding refresh failed"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("sake: embedding refresh failed"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// With a working provider the human report names both embedding
/// halves, and `--json` keeps stdout exactly one JSON document — the
/// per-context "embedded" lines never leak into it.
#[test]
fn an_offline_import_reports_embedding_lines_only_outside_json() {
    let provider = spawn_marker_failing_embeddings("never-present-marker");
    let batches = batch_dir("import-embed-lines");
    let file = batches.join("a.jsonl");
    std::fs::write(&file, EMBED_BATCH).unwrap();
    let env = |data_dir: &std::path::Path| {
        vec![
            ("TAGURU_DATA_DIR", data_dir.to_string_lossy().into_owned()),
            ("TAGURU_EMBED_URL", provider.clone()),
            ("TAGURU_EMBED_MODEL", "ok-mock".to_string()),
            ("TAGURU_EMBED_PASSAGES", "1".to_string()),
        ]
    };

    let data_dir = common::scratch_dir("http-import-embed-lines-text");
    let owned = env(&data_dir);
    let pairs: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (code, stdout, stderr) = run_cli(&["import", file.to_str().unwrap()], &pairs);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("sake: embedded 3 glosses"), "{stdout}");
    assert!(stdout.contains("sake: embedded 1 passages"), "{stdout}");

    let data_dir = common::scratch_dir("http-import-embed-lines-json");
    let owned = env(&data_dir);
    let pairs: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (code, stdout, stderr) = run_cli(&["import", "--json", file.to_str().unwrap()], &pairs);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("--json must be one JSON document: {error}\n{stdout}"));
    assert_eq!(report["batches"][0]["source_id"], json!("a.md"));
    let _ = std::fs::remove_dir_all(&batches);
}

/// `--dry-run --json` counts concept and label aliases together, and
/// the text dry run describes a schema record by mode and size.
#[test]
fn an_offline_dry_run_counts_every_alias_kind_and_describes_schemas() {
    let batches = batch_dir("import-dry-run-aliases-schema");
    let file = batches.join("guide.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-guide\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
         {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 2.0}\n\
         {\"alias\": \"Aomine\", \"canonical\": \"蔵\", \"kind\": \"concept\"}\n\
         {\"alias\": \"Takase\", \"canonical\": \"高瀬\", \"kind\": \"concept\"}\n\
         {\"alias\": \"醸造責任者\", \"canonical\": \"杜氏\", \"kind\": \"label\"}\n\
         {\"type\": \"schema\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {}, \"relations\": {}}\n",
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-dry-run-aliases-schema");

    let (code, stdout, stderr) =
        run_import(&data_dir, &["--dry-run", "--json", file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["batches"][0]["source_id"], json!("doc-guide"));
    assert_eq!(report["batches"][0]["aliases"], json!(3), "{report}");

    let (code, stdout, stderr) = run_import(&data_dir, &["--dry-run", file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(&format!(
            "{}: context 'cef2e28b-43f0-4b6c-8201-abab0785399f' schema (mode: warn): 0 type(s), 0 relation(s)",
            file.display()
        )),
        "{stdout}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// A v0.9.7 export directory as that release's `taguru export --out`
/// wrote it (ADR 0057): a schema record first, then the source batches
/// with the create block on the first, a context whose name carries a
/// `/`, a header-only context, and nested groups whose parent's file
/// (`all`) sorts before its child's (`drinks`).
const V097_KURA: &str = concat!(
    "{\"taguru_schema\":1,\"context\":\"sake/kura\",\"mode\":\"warn\",\"closed_labels\":false,",
    "\"types\":{\"Brewery\":{}},\"relations\":{}}\n",
    "{\"taguru_batch\":1,\"context\":\"sake/kura\",\"source\":\"a.md\",",
    "\"create\":{\"description\":\"酒蔵\",\"pinned\":true,\"dice_floor\":0.5}}\n",
    "{\"passage\":\"青嶺酒造の杜氏は高瀬。\\n\\n高瀬は新潟の出身。\",\"stored_at\":1700000000,",
    "\"date\":1600000000,\"tags\":[\"kura\",\"新潟\"]}\n",
    "{\"paragraph\":0,\"question\":\"青嶺酒造の杜氏は誰?\"}\n",
    "{\"paragraph\":1,\"section\":\"人物\"}\n",
    "{\"paragraph\":0,\"locator\":{\"kind\":\"page\",\"value\":\"3\"}}\n",
    "{\"subject\":\"青嶺酒造\",\"label\":\"杜氏\",\"object\":\"高瀬\",\"weight\":2.0,\"paragraph\":0}\n",
    "{\"taguru_batch\":1,\"context\":\"sake/kura\",\"source\":\"b.md\"}\n",
    "{\"subject\":\"高瀬\",\"label\":\"出身\",\"object\":\"新潟\",\"weight\":1.0}\n",
    "{\"alias\":\"Aomine\",\"canonical\":\"青嶺酒造\",\"kind\":\"concept\"}\n",
);
const V097_WINE: &str = "{\"taguru_batch\":1,\"context\":\"wine\",\"source\":\"export:empty\",\
                         \"create\":{\"description\":\"ワイン\"}}\n";
const V097_ALL: &str = "{\"taguru_group\":1,\"name\":\"all\",\"groups\":[\"drinks\"]}\n";
const V097_DRINKS: &str = "{\"taguru_group\":1,\"name\":\"drinks\",\"description\":\"飲み物\",\
                           \"contexts\":[\"sake/kura\",\"wine\"]}\n";

fn write_v097_export(tag: &str) -> std::path::PathBuf {
    let dir = batch_dir(tag);
    std::fs::write(dir.join("sake%2Fkura.jsonl"), V097_KURA).unwrap();
    std::fs::write(dir.join("wine.jsonl"), V097_WINE).unwrap();
    std::fs::write(dir.join("all.group.jsonl"), V097_ALL).unwrap();
    std::fs::write(dir.join("drinks.group.jsonl"), V097_DRINKS).unwrap();
    dir
}

/// The same data in the current format, under ids chosen here — what a
/// v0.9.7 import must read back equal to.
fn write_current_equivalent(tag: &str) -> std::path::PathBuf {
    let kura = "3f2a9c1e-5b7d-4e86-9a10-0c4d8e2f7a63";
    let wine = "1d8b4cf8-54cd-42f4-8688-49c4ce329da7";
    let all = "00000000-0000-4000-9000-0000000000a1";
    let drinks = "00000000-0000-4000-9000-0000000000a2";
    let dir = batch_dir(tag);
    let current = V097_KURA
        .replace(
            "{\"taguru_schema\":1,\"context\":\"sake/kura\",",
            &format!("{{\"type\":\"schema\",\"context_id\":\"{kura}\","),
        )
        .replace(
            "{\"taguru_batch\":1,\"context\":\"sake/kura\",\"source\":\"a.md\",\"create\":{",
            &format!(
                "{{\"type\":\"source\",\"context_id\":\"{kura}\",\"id\":\"a.md\",\"create\":{{\
                 \"name\":\"sake/kura\","
            ),
        )
        .replace(
            "{\"taguru_batch\":1,\"context\":\"sake/kura\",\"source\":\"b.md\"}",
            &format!("{{\"type\":\"source\",\"context_id\":\"{kura}\",\"id\":\"b.md\"}}"),
        );
    assert!(!current.contains("taguru_"), "{current}");
    std::fs::write(dir.join("kura.jsonl"), current).unwrap();
    std::fs::write(
        dir.join("wine.jsonl"),
        format!(
            "{{\"type\":\"source\",\"context_id\":\"{wine}\",\"id\":\"export:empty\",\
             \"create\":{{\"name\":\"wine\",\"description\":\"ワイン\"}}}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("groups.jsonl"),
        format!(
            "{{\"type\":\"group\",\"id\":\"{all}\",\"name\":\"all\",\"group_ids\":[\"{drinks}\"]}}\n\
             {{\"type\":\"group\",\"id\":\"{drinks}\",\"name\":\"drinks\",\"description\":\"飲み物\",\
             \"context_ids\":[\"{kura}\",\"{wine}\"]}}\n"
        ),
    )
    .unwrap();
    dir
}

/// What `data_dir` exports, offline, with every id replaced by the name
/// it stands for (and id lists sorted after that), so two directories
/// that hold the same data under different ids compare equal.
fn export_by_name(
    data_dir: &std::path::Path,
    tag: &str,
) -> std::collections::BTreeMap<String, String> {
    let out = common::scratch_dir(&format!("legacy-export-{tag}"));
    let (code, stdout, stderr) = run_cli(
        &["export", "--out", out.to_str().unwrap()],
        &[("TAGURU_DATA_DIR", data_dir.to_str().unwrap())],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let mut renames: Vec<(String, String)> = Vec::new();
    for name in ["sake/kura", "wine"] {
        renames.push((
            common::context_stem(data_dir, name),
            format!("<context {name}>"),
        ));
    }
    for name in ["all", "drinks"] {
        renames.push((
            common::group_stem(data_dir, name),
            format!("<group {name}>"),
        ));
    }
    let rename = |text: &str| {
        renames
            .iter()
            .fold(text.to_string(), |text, (id, name)| text.replace(id, name))
    };
    let mut files = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(&out).unwrap() {
        let path = entry.unwrap().path();
        let file_name = path.file_name().unwrap().to_str().unwrap().to_string();
        let text = rename(&std::fs::read_to_string(&path).unwrap());
        let text = if file_name.ends_with(".group.jsonl") {
            let mut record: Value = serde_json::from_str(text.trim()).unwrap();
            for field in ["context_ids", "group_ids"] {
                if let Some(list) = record[field].as_array_mut() {
                    list.sort_by_key(|value| value.as_str().unwrap_or_default().to_string());
                }
            }
            record.to_string()
        } else {
            text
        };
        files.insert(rename(&file_name), text);
    }
    let _ = std::fs::remove_dir_all(&out);
    files
}

/// ReviewImportExport BLOCKER 1 (ADR 0057): a v0.9.7 export imports
/// offline into an empty data directory and reads back exactly as the
/// same data imported in the current format; importing it again
/// changes nothing.
#[test]
fn a_v097_export_imports_offline_and_reads_back_equal() {
    let legacy = write_v097_export("legacy-offline");
    let reference = write_current_equivalent("legacy-offline-reference");
    let data_dir = common::scratch_dir("http-import-legacy-offline");
    let reference_dir = common::scratch_dir("http-import-legacy-offline-reference");

    // A dry run names each v0.9.7 batch by the context name its header
    // carried (no id is settled before the import runs) and writes
    // nothing.
    let (code, stdout, stderr) = run_import(&data_dir, &["--dry-run", legacy.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("context 'sake/kura' ← source 'a.md'"),
        "{stdout}"
    );
    assert!(
        stdout.contains("dry run: 3 source(s), 1 schema record(s) and 2 group record(s) valid"),
        "{stdout}"
    );
    assert!(
        stdout.contains("group 'drinks' (v0.9.7 record, id settled at import): 2 member context(s), 0 child group(s)"),
        "{stdout}"
    );
    assert!(common::try_context_stem(&data_dir, "sake/kura").is_none());

    let (code, stdout, stderr) = run_import(&data_dir, &[legacy.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("3 of 3 source(s) applied across 2 context(s)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("1 of 1 schema record(s) installed"),
        "{stdout}"
    );
    assert!(
        stdout.contains("2 of 2 group record(s) restored"),
        "{stdout}"
    );
    let (code, stdout, stderr) = run_import(&reference_dir, &[reference.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let imported = export_by_name(&data_dir, "offline");
    assert_eq!(
        imported,
        export_by_name(&reference_dir, "offline-reference")
    );
    assert_eq!(imported.len(), 4, "{imported:?}");

    // Idempotent: every name now resolves to the id the first run minted.
    let kura = common::context_stem(&data_dir, "sake/kura");
    let (code, stdout, stderr) = run_import(&data_dir, &[legacy.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(!stdout.contains("(created)"), "{stdout}");
    assert_eq!(common::context_stem(&data_dir, "sake/kura"), kura);
    assert_eq!(export_by_name(&data_dir, "offline-again"), imported);

    // The server boots on the imported directory and serves it by id.
    let server = Server::start_on("legacy-offline-serve", data_dir);
    let row = server.ok("GET", &format!("/contexts/{kura}"), None);
    assert_eq!(row["name"], json!("sake/kura"), "{row}");
    assert_eq!(row["pinned"], json!(true), "{row}");
    let brewer = server.ok(
        "POST",
        &format!("/contexts/{kura}/query"),
        Some(json!({"subject": "Aomine", "label": "杜氏"})),
    );
    assert_eq!(brewer["matches"][0]["object"], json!("高瀬"), "{brewer}");
    let drinks = server.ok("GET", &format!("/groups/{}", server.gx("drinks")), None);
    assert_eq!(
        drinks["context_ids"],
        server.cx_sorted(&["sake/kura", "wine"])
    );
    let _ = std::fs::remove_dir_all(&legacy);
    let _ = std::fs::remove_dir_all(&reference);
}

/// Concurrent v0.9.7 bodies naming the same absent context: each one
/// resolves names against what the ones before it wrote, so the name
/// mints one id, never one per request.
#[test]
fn concurrent_v097_imports_of_one_absent_name_create_it_once() {
    let server = Server::start("legacy-concurrent");
    std::thread::scope(|scope| {
        let posts: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| post_import(&server, V097_WINE, None)))
            .collect();
        for post in posts {
            let (status, body) = post.join().unwrap();
            assert_eq!(status, 200, "{body}");
        }
    });
    let rows = server.ok("GET", "/contexts", None);
    let wines: Vec<&Value> = rows["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["name"] == json!("wine"))
        .collect();
    assert_eq!(wines.len(), 1, "{rows}");
}

/// The same export through `POST /import` on a single instance: each
/// context file on its own, then every group file in one body (the
/// parent's record first), and again to prove idempotence.
#[test]
fn a_v097_export_imports_over_post_import_and_reads_back_equal() {
    let reference = write_current_equivalent("legacy-post-reference");
    let reference_dir = common::scratch_dir("http-import-legacy-post-reference");
    let (code, stdout, stderr) = run_import(&reference_dir, &[reference.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let data_dir = common::scratch_dir("http-import-legacy-post");
    let server = Server::start_on("legacy-post", data_dir.clone());
    let groups = format!("{V097_ALL}{V097_DRINKS}");
    for round in 0..2 {
        for body in [V097_KURA, V097_WINE, groups.as_str()] {
            let (status, answer) = post_import(&server, body, None);
            assert_eq!(status, 200, "round {round}: {answer}");
        }
    }
    let (_, answer) = post_import(&server, V097_WINE, None);
    assert_eq!(
        answer["result"]["batches"][0]["created"],
        json!(false),
        "{answer}"
    );
    let data_dir = server.stop_gracefully();

    assert_eq!(
        export_by_name(&data_dir, "post"),
        export_by_name(&reference_dir, "post-reference")
    );
    let _ = std::fs::remove_dir_all(&reference);
}

/// A v0.9.7 name several standing contexts carry is refused by name,
/// offline and over HTTP, and nothing of the import is written.
#[test]
fn a_v097_name_several_contexts_carry_is_refused_and_nothing_written() {
    let legacy = write_v097_export("legacy-ambiguous");
    let twins = batch_dir("legacy-ambiguous-twins");
    std::fs::write(
        twins.join("twins.jsonl"),
        "{\"type\":\"source\",\"context_id\":\"3f2a9c1e-5b7d-4e86-9a10-0c4d8e2f7a63\",\
         \"id\":\"seed\",\"create\":{\"name\":\"wine\"}}\n\
         {\"type\":\"source\",\"context_id\":\"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\",\
         \"id\":\"seed\",\"create\":{\"name\":\"wine\"}}\n",
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-legacy-ambiguous");
    let (code, stdout, stderr) = run_import(&data_dir, &[twins.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let (code, stdout, stderr) = run_import(&data_dir, &[legacy.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("2 contexts on this server are named 'wine'")
            && stderr.contains("nothing was applied"),
        "{stderr}"
    );
    assert!(
        common::try_context_stem(&data_dir, "sake/kura").is_none(),
        "a refused import creates nothing"
    );
    assert!(common::try_group_stem(&data_dir, "drinks").is_none());

    let server = Server::start_on("legacy-ambiguous", data_dir);
    let (status, body) = post_import(&server, V097_WINE, None);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], json!("conflict"), "{body}");
    assert_eq!(body["integrity"], json!("nothing_written"), "{body}");
    // The caller resolves the ambiguity (rename or delete a twin) and
    // re-sends: the refusal says that retry is expected to work.
    assert_eq!(body["retryable_after_correction"], json!(true), "{body}");
    let (status, body) = post_import(&server, V097_KURA, None);
    assert_eq!(status, 200, "an unambiguous name still imports: {body}");
    let _ = std::fs::remove_dir_all(&legacy);
    let _ = std::fs::remove_dir_all(&twins);
}

/// A file mixing v0.9.7 records with current-format ones is refused by
/// line, offline and over HTTP, before anything is written.
#[test]
fn a_file_mixing_v097_and_current_records_is_refused() {
    let batches = batch_dir("legacy-mixed");
    let file = batches.join("mixed.jsonl");
    let mixed = format!(
        "{V097_WINE}{{\"type\":\"source\",\"context_id\":\"3f2a9c1e-5b7d-4e86-9a10-0c4d8e2f7a63\",\
         \"id\":\"a.md\",\"create\":{{\"name\":\"sake\"}}}}\n"
    );
    std::fs::write(&file, &mixed).unwrap();
    let data_dir = common::scratch_dir("http-import-legacy-mixed");
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("line 2: ") && stderr.contains("may not be mixed in one file"),
        "{stderr}"
    );
    assert!(stderr.contains("nothing was applied"), "{stderr}");

    let server = Server::start_on("legacy-mixed", data_dir);
    let (status, body) = post_import(&server, &mixed, None);
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["integrity"], json!("nothing_written"), "{body}");
    assert!(server.try_cx("wine").is_none() && server.try_cx("sake").is_none());
    let _ = std::fs::remove_dir_all(&batches);
}

/// Two v0.9.7 files stating the same source of the same context conflict
/// once their names settle on one id: the run refuses whole, counting the
/// file that lost, and writes nothing.
#[test]
fn two_v097_files_stating_one_source_refuse_the_run() {
    let batches = batch_dir("legacy-duplicate");
    let first = batches.join("wine-a.jsonl");
    let second = batches.join("wine-b.jsonl");
    std::fs::write(&first, V097_WINE).unwrap();
    std::fs::write(&second, V097_WINE).unwrap();
    let data_dir = common::scratch_dir("http-import-legacy-duplicate");
    let (code, stdout, stderr) = run_import(
        &data_dir,
        &[first.to_str().unwrap(), second.to_str().unwrap()],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("is already stated by an earlier file"),
        "{stderr}"
    );
    assert!(
        stderr.contains("1 of 2 file(s) refused during validation; nothing was applied"),
        "{stderr}"
    );
    assert!(common::try_context_stem(&data_dir, "wine").is_none());
    let _ = std::fs::remove_dir_all(&batches);
}

/// The conflict only ids reveal: a v0.9.7 file naming a standing
/// context and a current-format file addressing that context's id state
/// the same source. Neither the per-file name check nor the id check of
/// current files can see it before boot; once the name settles on the id
/// the run refuses whole and writes nothing.
#[test]
fn a_v097_file_and_a_current_file_claiming_one_source_by_id_refuse_the_run() {
    let id = "3f2a9c1e-5b7d-4e86-9a10-0c4d8e2f7a63";
    let batches = batch_dir("legacy-id-conflict");
    let seed = batches.join("seed.jsonl");
    std::fs::write(
        &seed,
        format!(
            "{{\"type\":\"source\",\"context_id\":\"{id}\",\"id\":\"seed.md\",\
             \"create\":{{\"name\":\"sake\"}}}}\n\
             {{\"subject\":\"蔵\",\"label\":\"杜氏\",\"object\":\"高瀬\",\"weight\":1.0}}\n"
        ),
    )
    .unwrap();
    let data_dir = common::scratch_dir("http-import-legacy-id-conflict");
    let (code, stdout, stderr) = run_import(&data_dir, &[seed.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let current = batches.join("a-current.jsonl");
    std::fs::write(
        &current,
        format!(
            "{{\"type\":\"source\",\"context_id\":\"{id}\",\"id\":\"a.md\"}}\n\
             {{\"subject\":\"蔵\",\"label\":\"所在地\",\"object\":\"霧沢\",\"weight\":1.0}}\n"
        ),
    )
    .unwrap();
    let old = batches.join("b-legacy.jsonl");
    std::fs::write(
        &old,
        "{\"taguru_batch\":1,\"context\":\"sake\",\"source\":\"a.md\"}\n\
         {\"subject\":\"蔵\",\"label\":\"銘柄\",\"object\":\"青嶺\",\"weight\":1.0}\n",
    )
    .unwrap();
    let (code, stdout, stderr) = run_import(
        &data_dir,
        &[current.to_str().unwrap(), old.to_str().unwrap()],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("is already stated by an earlier file")
            && stderr.contains("1 of 2 file(s) refused during validation; nothing was applied"),
        "{stderr}"
    );

    let server = Server::start_on("legacy-id-conflict", data_dir);
    // Only the seed's fact stands: neither file of the refused run
    // wrote its association.
    let facts = server.ok(
        "POST",
        &format!("/contexts/{id}/query"),
        Some(json!({"subject": "蔵"})),
    );
    let labels: Vec<&str> = facts["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fact| fact["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels,
        ["杜氏"],
        "nothing of the refused run landed: {facts}"
    );
    let _ = std::fs::remove_dir_all(&batches);
}

/// `import --url` does not read a v0.9.7 file: it refuses before
/// sending anything, naming the entrances that do.
#[test]
fn import_url_refuses_a_v097_file_naming_the_entrances_that_read_it() {
    let legacy = write_v097_export("legacy-url");
    let server = Server::start("legacy-url");
    let (code, stdout, stderr) = run_cli(
        &[
            "import",
            "--url",
            &server.base,
            legacy.join("wine.jsonl").to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("v0.9.7 export stream") && stderr.contains("#upgrading-from-0-9-7"),
        "{stderr}"
    );
    assert!(server.try_cx("wine").is_none());
    let _ = std::fs::remove_dir_all(&legacy);
}
