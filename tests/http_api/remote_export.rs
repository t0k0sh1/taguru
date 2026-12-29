//! `taguru export --url`: remote export via `GET /contexts` and `GET
//! /groups` enumeration (issue #245, ADR 0002 §6/§9) — the counterpart
//! to the local path `tests/cli.rs`'s own round-trip test pins.
//!
//! Pagination itself (the keyset `after`/`limit` walk) is exercised at
//! the unit level instead of here — `src/remote.rs`'s
//! `list_names_paged` tests walk several small pages directly.
//! Provisioning 1000+ contexts in an integration test to cross the
//! server's real page ceiling would be a dishonest cost for the same
//! coverage, and a hidden CLI page-size flag added just to make that
//! provisioning cheaper would be surface added for the tests' sake
//! alone.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;

use serde_json::json;

use crate::support::{Server, batch_dir, fixed_id, group_body, run_cli, run_import};

/// A well-formed id no context carries — subset args are ids (#964),
/// so "unknown context" means an unresolvable id, not an unknown name.
const GHOST: &str = "00000000-0000-4000-8000-00000000dead";

/// Every file directly under `dir`, name → bytes — the same
/// byte-identical comparison `tests/http_api/replication.rs` uses to
/// pin a restored bucket against its source.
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

/// The full remote walk — enumerate, fetch every context and group,
/// write them under --out — must land the exact same files a local
/// export of the same data directory would, byte for byte. One of the
/// two contexts carries a non-ASCII name, exercising `Api::url`'s
/// percent-encoding and `file_stem`'s stem-encoding on the same real
/// request/response round trip a live remote export makes.
#[test]
fn a_full_remote_export_matches_the_local_export_of_the_same_directory() {
    let batches = batch_dir("remote-export-full");
    let file = batches.join("seed.jsonl");
    std::fs::write(
        &file,
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
         \"create\": {\"name\": \"sake\", \"description\": \"酒蔵の知識\"}}\n\
         {\"passage\": \"青嶺酒造の紹介。\\n\\n代表銘柄は青嶺。\"}\n\
         {\"paragraph\": 0, \"section\": \"概要\"}\n\
         {\"subject\": \"青嶺酒造\", \"label\": \"代表銘柄\", \"object\": \"青嶺\", \
          \"weight\": 1.0, \"paragraph\": 1}\n\
         {\"alias\": \"Aomine\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}\n\
         {\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"b.md\"}\n\
         {\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 2.0}\n\
         {\"type\": \"source\", \"context_id\": \"e13aa81d-4ce5-4637-818f-e3b241d28629\", \"id\": \"c.md\", \
          \"create\": {\"name\": \"酒蔵\", \"description\": \"蔵元台帳\"}}\n\
         {\"subject\": \"白鶴\", \"label\": \"所在地\", \"object\": \"神戸\", \"weight\": 1.0}\n\
         {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6b7572610000\", \"name\": \"kura\", \"description\": \"蔵まとめ\", \
          \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"e13aa81d-4ce5-4637-818f-e3b241d28629\"]}\n",
    )
    .expect("fixture must be writable");

    let data_dir = crate::support::common::scratch_dir("remote-export-full");
    let (code, stdout, stderr) = run_import(&data_dir, &[file.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let server = Server::start_on("remote-export-full", data_dir);

    let out_remote = batches.join("out-remote");
    let (code, stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out_remote.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stderr.matches("not a point-in-time snapshot").count(),
        1,
        "the consistency note must print exactly once: {stderr}"
    );
    assert!(
        !stderr.contains("warning:"),
        "same-build CLI and server must not trip the version-skew warning: {stderr}"
    );
    assert!(
        stdout.contains("and 1 of 1 group(s)"),
        "a full export must also report the group: {stdout}"
    );

    // Reclaim the data directory (releasing its lock) and re-export it
    // through the well-established local path for comparison.
    let data_dir = server.stop_gracefully();

    let out_local = batches.join("out-local");
    let (code, stdout, stderr) = run_cli(
        &["export", "--out", out_local.to_str().unwrap()],
        &[("TAGURU_DATA_DIR", data_dir.to_str().unwrap())],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    assert_eq!(
        dir_contents(&out_remote),
        dir_contents(&out_local),
        "a remote export must land byte-identical files to the local export of the same data"
    );

    let _ = std::fs::remove_dir_all(&batches);
}

/// A subset export (explicit CONTEXT names) never enumerates `GET
/// /groups` and writes no `.group.jsonl` file — the same rule
/// `run_local` already follows, since a group's truth can span
/// contexts a subset does not carry.
#[test]
fn a_subset_remote_export_skips_enumeration_and_writes_no_groups() {
    let server = Server::start("remote-export-subset");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "d"})),
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "bunko", "description": "d"})),
    );
    server.ok(
        "POST",
        "/groups",
        group_body(
            "kura",
            Some(json!({"context_ids": [server.cx("sake"), server.cx("bunko")]})),
        ),
    );

    let out = std::env::temp_dir().join(format!(
        "taguru-remote-export-subset-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&out);
    let (code, stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
            &server.cx("sake"),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(!stdout.contains("group(s)"), "{stdout}");

    let contents = dir_contents(&out);
    assert_eq!(contents.len(), 1, "{contents:?}");
    assert!(contents.contains_key("sake.jsonl"), "{contents:?}");

    // The output alone cannot tell "never enumerated" apart from
    // "enumerated, then discarded" — the request-count counter can.
    let (_, metrics_body) = server.call("GET", "/metrics", None);
    let metrics_text = metrics_body
        .as_str()
        .expect("metrics body is text, not JSON");
    // `POST /groups` (the seed above) shares the route template, so
    // the method is part of the check.
    assert!(
        !metrics_text.contains("method=\"GET\",route=\"/groups\""),
        "a subset export must never call GET /groups: {metrics_text}"
    );

    let _ = std::fs::remove_dir_all(&out);
}

/// The bearer rides the same environment variables the server reads
/// (ADR 0002 §7): present, the export succeeds; absent, the server's
/// own 401 surfaces as the per-item failure it is, not a hang or a
/// panic.
#[test]
fn the_environment_token_authenticates_and_its_absence_is_the_servers_401() {
    let server = Server::start_with_env("remote-export-auth", &[("TAGURU_API_TOKEN", "sekrit")]);
    let (status, _) = server.call_with_token(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "d"})),
        Some("sekrit"),
    );
    assert_eq!(status, 200);

    let out = crate::support::common::scratch_dir("remote-export-auth");

    let (code, stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
        ],
        &[("TAGURU_API_TOKEN", "sekrit")],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");

    let (code, _stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("401"), "{stderr}");

    let _ = std::fs::remove_dir_all(&out);
}

/// Enumeration and fetch are independent per item: a name that 404s
/// counts as a per-item failure, exactly like the local path's "no
/// such context", and the rest of the run still lands.
#[test]
fn an_unknown_context_counts_as_a_failure_and_the_rest_still_lands() {
    let server = Server::start("remote-export-unknown");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "d"})),
    );

    let out = std::env::temp_dir().join(format!(
        "taguru-remote-export-unknown-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&out);
    let (code, stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
            &server.cx("sake"),
            GHOST,
        ],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains(&format!("context '{GHOST}'")), "{stderr}");
    assert!(stderr.contains("404"), "{stderr}");
    assert!(stdout.contains("1 of 2 context(s)"), "{stdout}");
    let contents = dir_contents(&out);
    assert!(contents.contains_key("sake.jsonl"), "{contents:?}");

    let _ = std::fs::remove_dir_all(&out);
}

/// A full export against a server with no contexts refuses the same
/// way the local path refuses an empty data directory — naming the
/// server instead of a directory.
#[test]
fn an_empty_server_refuses_the_full_export() {
    let server = Server::start("remote-export-empty");
    let out = crate::support::common::scratch_dir("remote-export-empty");
    let (code, _stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("holds no contexts"), "{stderr}");
}

/// ADR 0002 §5/§7: a bare `--url` with no value, and a URL carrying
/// userinfo, are both usage errors caught before any request leaves
/// the process — no server needs to be running for either check.
#[test]
fn a_userinfo_url_or_a_valueless_url_flag_is_a_usage_error() {
    let (code, _stdout, stderr) = run_cli(&["export", "--url"], &[]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("--url needs a server URL"), "{stderr}");

    let out = std::env::temp_dir().join(format!(
        "taguru-remote-export-userinfo-{}",
        std::process::id()
    ));
    let (code, _stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            "http://user:tok@127.0.0.1:9",
            "--out",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("TAGURU_API_TOKEN"), "{stderr}");

    // Issue #751: a base no request could leave on — unparseable, or a
    // scheme ureq does not speak — is the same upfront usage error
    // `import --url` already gives it, caught before the snapshot note
    // prints (it used to be an exit-1 runtime failure after it).
    let (code, _stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            "not a url at all",
            "--out",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("is not a usable base URL"), "{stderr}");
    assert!(
        !stderr.contains("not a point-in-time snapshot"),
        "the refusal must land before the note: {stderr}"
    );

    let (code, _stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            "ftp://127.0.0.1:9",
            "--out",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("--url only supports http/https"),
        "{stderr}"
    );
}

/// Issue #751: a FULL export owns `--out`'s `*.jsonl` files — one left
/// by an earlier export whose context or group no longer exists on the
/// server is removed, so a directory import can never resurrect the
/// deleted entity. A subset export never prunes, and a file that is
/// not a stream (`notes.txt`) is never touched by either.
#[test]
fn a_full_remote_export_removes_stale_stream_files() {
    let server = Server::start("remote-export-prune");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "d"})),
    );

    let out = crate::support::common::scratch_dir("remote-export-prune");
    std::fs::create_dir_all(&out).expect("out dir must be creatable");
    std::fs::write(out.join("zombie.jsonl"), b"{}").expect("stale file must be writable");
    std::fs::write(out.join("zombie.group.jsonl"), b"{}").expect("stale file must be writable");
    std::fs::write(out.join("notes.txt"), b"keep me").expect("bystander must be writable");

    // Subset export: writes its slice, removes nothing.
    let (code, stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
            &server.cx("sake"),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(!stdout.contains("removed"), "{stdout}");
    assert!(
        out.join("zombie.jsonl").exists(),
        "a subset export must not prune"
    );

    // Full export: both stale stream files go, each named on stdout.
    let (code, stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        stdout
            .matches("removed — no longer exists at the source")
            .count(),
        2,
        "{stdout}"
    );
    let contents = dir_contents(&out);
    assert!(contents.contains_key("sake.jsonl"), "{contents:?}");
    assert!(contents.contains_key("notes.txt"), "{contents:?}");
    assert!(!contents.contains_key("zombie.jsonl"), "{contents:?}");
    assert!(!contents.contains_key("zombie.group.jsonl"), "{contents:?}");

    // An unexpected `*.jsonl` entry the prune cannot unlink — forced
    // with a DIRECTORY, which `remove_file` refuses even for root —
    // is a failure the exit code and stderr both carry.
    std::fs::create_dir_all(out.join("undead.jsonl")).expect("dir must be creatable");
    let (code, stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("cannot remove stale"), "{stderr}");

    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn a_full_export_with_a_scoped_key_keeps_the_backups_the_key_cannot_see() {
    let out = crate::support::common::scratch_dir("remote-export-scoped");
    let grants = format!(
        r#"{{"bot": {{"role": "admin", "contexts": ["{}", "{}"]}}}}"#,
        fixed_id("sake"),
        fixed_id("wine")
    );
    let server = Server::start_with_env(
        "remote-export-scoped",
        &[
            ("TAGURU_API_TOKENS", "adm:atok,bot:btok"),
            ("TAGURU_KEY_GRANTS", grants.as_str()),
        ],
    );
    let stream: String = ["sake", "beer", "wine"]
        .map(|name| {
            format!(
                "{{\"type\": \"source\", \"context_id\": \"{}\", \"id\": \"a.md\", \
                 \"create\": {{\"name\": \"{name}\", \"description\": \"d\"}}}}\n",
                fixed_id(name)
            )
        })
        .concat();
    let seed = batch_dir("remote-export-scoped-seed");
    let file = seed.join("seed.jsonl");
    std::fs::write(&file, stream).expect("fixture must be writable");
    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[("TAGURU_API_TOKEN", "atok")],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let export = |token: &str| {
        run_cli(
            &[
                "export",
                "--url",
                &server.base,
                "--out",
                out.to_str().unwrap(),
            ],
            &[("TAGURU_API_TOKEN", token)],
        )
    };

    let (code, stdout, stderr) = export("atok");
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let beer = std::fs::read(out.join("beer.jsonl")).expect("the unscoped key exports beer");
    std::fs::write(out.join("unnamed.jsonl"), b"{}").expect("stale file must be writable");
    std::fs::write(out.join("named.jsonl"), br#"{"context_id": "beer"}"#)
        .expect("stale file must be writable");
    let (status, body) = server.call_with_token(
        "POST",
        &format!("/contexts/{}/rename", fixed_id("sake")),
        Some(json!({"to": "nihonshu"})),
        Some("atok"),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = server.call_with_token(
        "DELETE",
        &format!("/contexts/{}", fixed_id("wine")),
        None,
        Some("atok"),
    );
    assert_eq!(status, 200, "{body}");

    let (code, stdout, stderr) = export("btok");
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let contents = dir_contents(&out);
    assert_eq!(contents.get("beer.jsonl"), Some(&beer), "{stdout}");
    assert_eq!(
        contents.keys().collect::<Vec<_>>(),
        [
            "beer.jsonl",
            "named.jsonl",
            "nihonshu.jsonl",
            "unnamed.jsonl"
        ],
        "{stdout}"
    );
    assert!(stdout.contains("beer.jsonl: kept"), "{stdout}");
    assert!(stdout.contains("wine.jsonl: removed"), "{stdout}");

    let (status, body) = server.call_with_token(
        "DELETE",
        &format!("/contexts/{}", fixed_id("beer")),
        None,
        Some("atok"),
    );
    assert_eq!(status, 200, "{body}");
    let (code, stdout, stderr) = export("atok");
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        dir_contents(&out).keys().collect::<Vec<_>>(),
        ["nihonshu.jsonl"],
        "{stdout}"
    );

    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&seed);
}

fn exported_ids(dir: &Path) -> std::collections::BTreeMap<String, String> {
    dir_contents(dir)
        .into_iter()
        .map(|(file, bytes)| {
            let first_line = bytes.split(|byte| *byte == b'\n').next().unwrap();
            let header: serde_json::Value = serde_json::from_slice(first_line).unwrap();
            let id = header["context_id"].as_str().or(header["id"].as_str());
            (file, id.unwrap().to_string())
        })
        .collect()
}

fn source_line(id: &str, name: &str) -> String {
    format!(
        "{{\"type\": \"source\", \"context_id\": \"{id}\", \"id\": \"a.md\", \
         \"create\": {{\"name\": \"{name}\", \"description\": \"d\"}}}}\n"
    )
}

#[test]
fn a_scoped_key_never_replaces_a_backup_with_what_it_can_see_of_it() {
    let (hidden, twin, beer, group) = (
        fixed_id("sake"),
        fixed_id("sake-twin"),
        fixed_id("beer"),
        "00000000-0000-4000-9000-647269000000",
    );
    let grants = format!(r#"{{"bot": {{"role": "admin", "contexts": ["{twin}", "{beer}"]}}}}"#);
    let server = Server::start_with_env(
        "remote-export-partial",
        &[
            ("TAGURU_API_TOKENS", "adm:atok,bot:btok"),
            ("TAGURU_KEY_GRANTS", grants.as_str()),
        ],
    );
    let seed = batch_dir("remote-export-partial-seed");
    let import = |path: &Path| {
        let (code, stdout, stderr) = run_cli(
            &["import", "--url", &server.base, path.to_str().unwrap()],
            &[("TAGURU_API_TOKEN", "atok")],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    };
    let out = crate::support::common::scratch_dir("remote-export-partial");
    let export = |token: &str| {
        let (code, stdout, stderr) = run_cli(
            &[
                "export",
                "--url",
                &server.base,
                "--out",
                out.to_str().unwrap(),
            ],
            &[("TAGURU_API_TOKEN", token)],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        stdout
    };
    let group_line = |name: &str, members: &[&str]| {
        json!({"type": "group", "id": group, "name": name, "description": "d",
               "context_ids": members, "group_ids": []})
        .to_string()
            + "\n"
    };
    let first = seed.join("first.jsonl");
    std::fs::write(
        &first,
        source_line(&hidden, "sake")
            + &source_line(&beer, "beer")
            + &group_line("drinks", &[hidden.as_str(), beer.as_str()]),
    )
    .unwrap();
    import(&first);
    export("atok");
    let group_file = format!("{group}.group.jsonl");
    let complete = dir_contents(&out);

    let second = seed.join("second.jsonl");
    std::fs::write(&second, source_line(&twin, "sake")).unwrap();
    import(&second);
    let stdout = export("btok");

    let twin_file = format!("sake.{twin}.jsonl");
    assert_eq!(
        exported_ids(&out),
        [
            (group_file.as_str(), group),
            ("beer.jsonl", &beer),
            ("sake.jsonl", &hidden),
            (&twin_file, &twin),
        ]
        .map(|(file, id)| (file.to_string(), id.to_string()))
        .into()
    );
    let after = dir_contents(&out);
    assert_eq!(after["sake.jsonl"], complete["sake.jsonl"]);
    assert_eq!(after[&group_file], complete[&group_file]);
    assert!(stdout.contains(&format!("{group_file}: kept")), "{stdout}");
    assert_eq!(stdout.matches("sake.jsonl: kept").count(), 1, "{stdout}");
    assert!(stdout.contains("0 of 1 group(s)"), "{stdout}");
    assert!(stdout.contains("1 older group file(s) kept"), "{stdout}");

    import(&out);
    let (status, body) =
        server.call_with_token("GET", &format!("/groups/{group}"), None, Some("atok"));
    assert_eq!(status, 200, "{body}");
    for member in [&hidden, &beer] {
        assert!(body.to_string().contains(member.as_str()), "{body}");
    }

    let third = seed.join("third.jsonl");
    std::fs::write(&third, group_line("beers", &[beer.as_str()])).unwrap();
    import(&third);
    assert!(export("btok").contains(&format!("{group_file}: kept")));
    let stdout = export("atok");
    assert!(!stdout.contains("kept"), "{stdout}");
    let hidden_file = format!("sake.{hidden}.jsonl");
    assert_eq!(dir_contents(&out).into_keys().collect::<Vec<_>>(), {
        let mut files = [group_file.as_str(), "beer.jsonl", &hidden_file, &twin_file];
        files.sort();
        files
    });

    let fourth = seed.join("fourth.jsonl");
    std::fs::write(&fourth, group_line("ales", &[beer.as_str()])).unwrap();
    import(&fourth);
    assert!(!export("btok").contains(&format!("{group_file}: kept")));
    assert!(
        String::from_utf8_lossy(&dir_contents(&out)[&group_file]).contains("ales"),
        "a record that hides nothing older is replaced"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = out.join(&group_file);
        let before = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_err() {
            let (code, _, stderr) = run_cli(
                &[
                    "export",
                    "--url",
                    &server.base,
                    "--out",
                    out.to_str().unwrap(),
                ],
                &[("TAGURU_API_TOKEN", "btok")],
            );
            assert_eq!(code, 1, "{stderr}");
            assert!(stderr.contains("so it stays"), "{stderr}");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&seed);
}

#[test]
fn a_kept_group_file_loses_only_deleted_members_and_takes_the_current_child_groups() {
    let (hidden, seen, removed, deleted) = (
        fixed_id("hidden"),
        fixed_id("seen"),
        fixed_id("removed"),
        fixed_id("deleted"),
    );
    let group_id = |n: u8| format!("00000000-0000-4000-9000-0000000014{n:02}");
    let (group, child, turned_child, deleted_child) =
        (group_id(1), group_id(2), group_id(3), group_id(4));
    let grants = format!(
        r#"{{"bot": {{"role": "admin", "contexts": ["{seen}", "{removed}", "{deleted}"]}}}}"#
    );
    let server = Server::start_with_env(
        "remote-export-kept",
        &[
            ("TAGURU_API_TOKENS", "adm:atok,bot:btok"),
            ("TAGURU_KEY_GRANTS", grants.as_str()),
        ],
    );
    let change = |method: &str, path: &str, body: Option<serde_json::Value>| {
        let (status, answer) = server.call_with_token(method, path, body, Some("atok"));
        assert_eq!(status, 200, "{method} {path}: {answer}");
    };
    let group_line = |id: &str, name: &str, contexts: &[&str], groups: &[&str]| {
        json!({"type": "group", "id": id, "name": name, "description": name,
               "context_ids": contexts, "group_ids": groups})
        .to_string()
            + "\n"
    };
    let seed = batch_dir("remote-export-kept-seed");
    let seed_file = seed.join("seed.jsonl");
    std::fs::write(
        &seed_file,
        source_line(&hidden, "hidden")
            + &source_line(&seen, "seen")
            + &source_line(&removed, "removed")
            + &source_line(&deleted, "deleted")
            + &group_line(&child, "child", &[], &[])
            + &group_line(&turned_child, "turned child", &[], &[])
            + &group_line(&deleted_child, "deleted child", &[], &[])
            + &group_line(
                &group,
                "older name",
                &[&hidden, &seen, &removed, &deleted],
                &[&turned_child, &deleted_child],
            ),
    )
    .unwrap();
    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, seed_file.to_str().unwrap()],
        &[("TAGURU_API_TOKEN", "atok")],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let out = crate::support::common::scratch_dir("remote-export-kept");
    let export = |token: &str| {
        run_cli(
            &[
                "export",
                "--url",
                &server.base,
                "--out",
                out.to_str().unwrap(),
            ],
            &[("TAGURU_API_TOKEN", token)],
        )
    };
    let (code, stdout, stderr) = export("atok");
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let group_file = out.join(format!("{group}.group.jsonl"));
    let complete = std::fs::read_to_string(&group_file).unwrap();

    change("DELETE", &format!("/contexts/{deleted}"), None);
    change("DELETE", &format!("/groups/{deleted_child}"), None);
    change(
        "PATCH",
        &format!("/groups/{group}"),
        Some(
            json!({"description": "newer", "remove_context_ids": [removed],
                    "add_group_ids": [child], "remove_group_ids": [turned_child]}),
        ),
    );
    change(
        "PATCH",
        &format!("/groups/{turned_child}"),
        Some(json!({"add_group_ids": [group]})),
    );

    let with_a_second_record = complete.clone() + &group_line(&group_id(5), "other", &[], &[]);
    std::fs::write(&group_file, &with_a_second_record).unwrap();
    let (code, stdout, stderr) = export("btok");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("so it stays"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&group_file).unwrap(),
        with_a_second_record
    );

    std::fs::write(&group_file, &complete).unwrap();
    let (code, stdout, stderr) = export("btok");
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let report = stdout
        .lines()
        .find(|line| line.contains(".group.jsonl: kept"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(
        report.contains(&deleted) && report.contains(&child),
        "{report}"
    );
    assert!(
        ![&hidden, &seen, &removed]
            .iter()
            .any(|id| report.contains(id.as_str())),
        "{report}"
    );
    let stripped = std::fs::read_to_string(&group_file).unwrap();
    let mut expected: serde_json::Value = serde_json::from_str(&complete).unwrap();
    let mut members = [&hidden, &seen, &removed];
    members.sort();
    expected["context_ids"] = json!(members);
    expected["group_ids"] = json!([child]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stripped).unwrap(),
        expected
    );

    let (code, stdout, stderr) = export("btok");
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !stdout.contains(&deleted) && !stdout.contains("its child groups"),
        "{stdout}"
    );
    assert_eq!(std::fs::read_to_string(&group_file).unwrap(), stripped);

    let restored = crate::support::common::scratch_dir("remote-export-kept-restored");
    let (code, stdout, stderr) = run_import(&restored, &[out.to_str().unwrap()]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("3 of 3 group record(s)"), "{stdout}");

    for dir in [&out, &seed, &restored] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_kept_group_file_never_lists_what_the_same_run_removed() {
    let [seen, deleted, hidden, unjudged] = ["seen", "deleted", "hidden", "unjudged"].map(fixed_id);
    let [group, child] = [1, 2].map(|n| format!("00000000-0000-4000-9000-0000000014{n:02}"));
    let record = |contexts: &[&str], groups: &[&str]| {
        json!({"type": "group", "id": group, "name": "g",
               "context_ids": contexts, "group_ids": groups})
        .to_string()
            + "\n"
    };
    let export_over_older_members = |older_members: &[&str], current_children: &[&str]| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let answers = [
            ("/health".to_string(), (200, r#"{"status": "ok"}"#.into())),
            (
                "/version".to_string(),
                (200, r#"{"record_formats": ["2026-11-13"]}"#.into()),
            ),
            (
                "/contexts?limit=1000".to_string(),
                (
                    200,
                    json!({"result": {"total": 1, "contexts": [
                        {"id": seen, "name": "seen", "description": "", "pinned": false,
                         "loaded": false, "dice_floor": null, "semantic_floor": null,
                         "stats": {}, "usage": {}}]}})
                    .to_string(),
                ),
            ),
            (
                "/groups?limit=1000".to_string(),
                (
                    200,
                    json!({"result": {"total": 1, "groups":
                        [{"id": group, "name": "g", "description": ""}]}})
                    .to_string(),
                ),
            ),
            (
                format!("/contexts/{seen}/export"),
                (200, source_line(&seen, "seen")),
            ),
            (
                format!("/groups/{group}/export"),
                (200, record(&[&seen, &deleted], current_children)),
            ),
            (
                format!("/contexts/{deleted}"),
                (404, r#"{"code": "no_context"}"#.into()),
            ),
            (
                format!("/contexts/{hidden}"),
                (403, r#"{"code": "forbidden"}"#.into()),
            ),
            (
                format!("/contexts/{unjudged}"),
                (503, r#"{"code": "overloaded"}"#.into()),
            ),
        ];
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 2048];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let target = request.split(' ').nth(1).unwrap_or_default();
                let (status, body) = answers
                    .iter()
                    .find(|(path, _)| path == target)
                    .map(|(_, answer)| answer.clone())
                    .unwrap_or((
                        200,
                        r#"{"result": {"total": 1, "contexts": [], "groups": []}}"#.into(),
                    ));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Answer\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let out = batch_dir("remote-export-kept-race");
        let group_file = out.join(format!("{group}.group.jsonl"));
        let older = record(older_members, &[&child]);
        std::fs::write(&group_file, &older).unwrap();
        let (code, stdout, stderr) = run_cli(
            &["export", "--url", &base, "--out", out.to_str().unwrap()],
            &[],
        );
        let kept = std::fs::read_to_string(&group_file).unwrap();
        let _ = std::fs::remove_dir_all(&out);
        (code, format!("{stdout}{stderr}"), older, kept)
    };

    let (code, report, _, kept) = export_over_older_members(&[&seen, &deleted, &hidden], &[]);
    assert_eq!(code, 0, "{report}");
    assert!(report.contains("the group has none now"), "{report}");
    assert!(kept.contains(&seen) && kept.contains(&hidden), "{kept}");
    assert!(!kept.contains(&deleted) && !kept.contains(&child), "{kept}");

    let (code, report, older, kept) = export_over_older_members(&[&hidden, &unjudged], &[]);
    assert_eq!(code, 1, "{report}");
    assert!(report.contains("so it stays"), "{report}");
    assert_eq!(kept, older);

    let (code, report, older, kept) = export_over_older_members(&[&hidden, &deleted], &[&child]);
    assert_eq!(code, 1, "{report}");
    assert!(report.contains("the listing left it out"), "{report}");
    assert_eq!(kept, older);
}

#[test]
fn a_subset_export_never_replaces_the_backup_of_a_context_with_the_same_name() {
    let server = Server::start("remote-export-subset-twin");
    let (first, second) = (fixed_id("sake"), fixed_id("sake-twin"));
    let seed = batch_dir("remote-export-subset-twin-seed");
    let file = seed.join("seed.jsonl");
    std::fs::write(
        &file,
        source_line(&first, "sake") + &source_line(&second, "sake"),
    )
    .unwrap();
    let (code, stdout, stderr) = run_cli(
        &["import", "--url", &server.base, file.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let out = crate::support::common::scratch_dir("remote-export-subset-twin");
    let export = |id: &str| {
        let (code, stdout, stderr) = run_cli(
            &[
                "export",
                "--url",
                &server.base,
                "--out",
                out.to_str().unwrap(),
                id,
            ],
            &[],
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        stdout
    };

    export(&first);
    let stdout = export(&second);
    assert!(stdout.contains("sake.jsonl: kept"), "{stdout}");
    assert_eq!(
        exported_ids(&out),
        [
            ("sake.jsonl".to_string(), first.clone()),
            (format!("sake.{second}.jsonl"), second.clone()),
        ]
        .into()
    );

    server.ok("DELETE", &format!("/contexts/{first}"), None);
    export(&second);
    assert_eq!(
        exported_ids(&out),
        [("sake.jsonl".to_string(), second)].into()
    );

    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&seed);
}

/// Issue #751: a well-formed response naming a DIFFERENT context or
/// group than the one requested is refused, and nothing lands on
/// disk. Import applies each batch/record to its EMBEDDED name,
/// whatever file it rode in on — saved under the wrong name, a later
/// directory import would restore the wrong truth.
#[test]
fn a_response_naming_a_different_context_or_group_is_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            // /health, /version: no skew warning, no record-format refusal.
            ("HTTP/1.1 200 OK", r#"{"status":"ok"}"#.to_string()),
            (
                "HTTP/1.1 200 OK",
                r#"{"record_formats":["2026-11-13"]}"#.to_string(),
            ),
            // GET /contexts, one page then the terminator.
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[{"id":"cef2e28b-43f0-4b6c-8201-abab0785399f","name":"sake","description":"","pinned":false,"loaded":false,"dice_floor":null,"semantic_floor":null,"stats":{},"usage":{}}]}}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[]}}"#.to_string(),
            ),
            // GET /contexts/sake/export: a valid stream — for the
            // WRONG context.
            (
                "HTTP/1.1 200 OK",
                "{\"type\": \"source\",\"context_id\": \"d9298a10-d1b0-4358-b7dc-4bd85dac641b\",\"id\":\"a.md\",\
                 \"create\": {\"name\": \"other\", \"description\":\"d\"}}\n{\"passage\":\"x\"}\n"
                    .to_string(),
            ),
            // GET /groups, one page then the terminator.
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"groups":[{"id":"00000000-0000-4000-9000-00000000000a","name":"g","description":""}]}}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"groups":[]}}"#.to_string(),
            ),
            // GET /groups/{g's id}/export: a valid record — for the
            // WRONG group.
            (
                "HTTP/1.1 200 OK",
                r#"{"type": "group", "id":"00000000-0000-4000-9000-680000000000","name":"h","description":"x","context_ids":["cef2e28b-43f0-4b6c-8201-abab0785399f"]}"#.to_string(),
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
    let base = format!("http://{addr}");

    let out = crate::support::common::scratch_dir("remote-export-wrongname");
    let (code, stdout, stderr) = run_cli(
        &["export", "--url", &base, "--out", out.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("the response carries context 'd9298a10-d1b0-4358-b7dc-4bd85dac641b'"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the response names group '00000000-0000-4000-9000-680000000000'"),
        "{stderr}"
    );
    let contents = dir_contents(&out);
    assert!(
        !contents.contains_key("sake.jsonl")
            && !contents.contains_key("00000000-0000-4000-9000-00000000000a.group.jsonl"),
        "a wrong-name response must never land on disk: {contents:?}"
    );
    let _ = std::fs::remove_dir_all(&out);
}

/// Issue #751: `GET /groups/{id}/export` answering something that is
/// not a group record — here a well-formed JSON object with a 200
/// status — is a per-item failure, and nothing lands on disk for it.
/// "Parses as JSON" alone used to let any such body through as a
/// `.group.jsonl` file reporting 0 members.
#[test]
fn a_group_export_response_that_is_not_a_group_record_is_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            // /health, /version: no skew warning, no record-format refusal.
            ("HTTP/1.1 200 OK", r#"{"status":"ok"}"#.to_string()),
            (
                "HTTP/1.1 200 OK",
                r#"{"record_formats":["2026-11-13"]}"#.to_string(),
            ),
            // GET /contexts, first page then the terminating empty one.
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[{"id":"cef2e28b-43f0-4b6c-8201-abab0785399f","name":"sake","description":"","pinned":false,"loaded":false,"dice_floor":null,"semantic_floor":null,"stats":{},"usage":{}}]}}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[]}}"#.to_string(),
            ),
            // GET /contexts/sake/export: a real batch stream.
            (
                "HTTP/1.1 200 OK",
                "{\"type\": \"source\",\"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\",\"id\":\"a.md\",\
                 \"create\": {\"name\": \"sake\", \"description\":\"d\"}}\n{\"passage\":\"x\"}\n"
                    .to_string(),
            ),
            // GET /groups, one page then the terminator.
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"groups":[{"id":"00000000-0000-4000-9000-00000000000a","name":"g","description":""}]}}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"groups":[]}}"#.to_string(),
            ),
            // GET /groups/{g's id}/export: valid JSON, but no group
            // record.
            ("HTTP/1.1 200 OK", r#"{"status":"ok"}"#.to_string()),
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
    let base = format!("http://{addr}");

    let out = crate::support::common::scratch_dir("remote-export-badgroup");
    let (code, stdout, stderr) = run_cli(
        &["export", "--url", &base, "--out", out.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("group 'g': not a taguru group record"),
        "{stderr}"
    );
    let contents = dir_contents(&out);
    assert!(contents.contains_key("sake.jsonl"), "{contents:?}");
    assert!(
        !contents.contains_key("00000000-0000-4000-9000-00000000000a.group.jsonl"),
        "a refused response must never land on disk: {contents:?}"
    );
    let _ = std::fs::remove_dir_all(&out);
}

/// A minimal stub answering exactly two requests in order: `GET
/// /health` (a deliberately mismatched version, to trigger the ADR
/// 0002 §10 skew warning) then a 500 for whatever comes next. This
/// test only needs to prove the warning fires — `warn_on_version_skew`
/// runs before any real request the export makes — not that a
/// mismatched-version stub can complete a whole export, which would
/// need a far larger fake server for no extra coverage.
fn spawn_mismatched_health_stub() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            ("HTTP/1.1 200 OK", r#"{"status":"ok","version":"0.1.0"}"#),
            // /version: this build's record format, so the preflight
            // passes silently and the skew line is the only warning.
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

/// A server whose `/health` names a different minor version prints
/// the skew warning exactly once, on stderr — the positive case the
/// other tests' "no warning on a matching build" assertions cannot
/// exercise (the unit-level `skew_warning` tests already cover the
/// warning text itself; this proves `export --url` actually calls it).
#[test]
fn a_mismatched_server_version_prints_the_skew_warning_once() {
    let base = spawn_mismatched_health_stub();
    let out = crate::support::common::scratch_dir("remote-export-skew");
    let (_code, _stdout, stderr) = run_cli(
        &["export", "--url", &base, "--out", out.to_str().unwrap()],
        &[],
    );
    assert_eq!(
        stderr.matches("warning:").count(),
        1,
        "a version mismatch must warn exactly once: {stderr}"
    );
    assert!(stderr.contains("0.1.0"), "{stderr}");
}

/// When the groups enumeration itself fails on a full export, the run
/// must end nonzero and the summary must say the enumeration failed —
/// not read like a subset export that never touched groups. Only a
/// stub can force this: the real server always answers `GET /groups`.
/// A failed context fetch rides along, pinning the combined exit rule
/// (either failure kind alone must be enough).
#[test]
fn a_failed_group_enumeration_is_a_failure_the_summary_names() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            // /health: no version key, no skew warning.
            ("HTTP/1.1 200 OK", r#"{"status":"ok"}"#),
            // /version: this build's record format, so no refusal.
            ("HTTP/1.1 200 OK", r#"{"record_formats":["2026-11-13"]}"#),
            // GET /contexts, first page then the terminating empty one.
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[{"id":"cef2e28b-43f0-4b6c-8201-abab0785399f","name":"sake","description":"","pinned":false,"loaded":false,"dice_floor":null,"semantic_floor":null,"stats":{},"usage":{}}]}}"#,
            ),
            ("HTTP/1.1 200 OK", r#"{"result":{"total":1,"contexts":[]}}"#),
            // GET /contexts/sake/export: a per-context failure.
            (
                "HTTP/1.1 500 Internal Server Error",
                r#"{"status":"error","code":"internal","error":"stub"}"#,
            ),
            // GET /groups: the enumeration failure under test.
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
    let base = format!("http://{addr}");

    let out = crate::support::common::scratch_dir("remote-export-groups-fail");
    // Issue #751: without the group list, a stale `.group.jsonl` cannot
    // be told from a live one — a failed enumeration must prune nothing.
    std::fs::create_dir_all(&out).expect("out dir must be creatable");
    std::fs::write(out.join("zombie.group.jsonl"), b"{}").expect("stale file must be writable");
    let (code, stdout, stderr) = run_cli(
        &["export", "--url", &base, "--out", out.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("export: 0 of 1 context(s) and groups: enumeration failed"),
        "{stdout}"
    );
    assert!(stderr.contains("taguru: export: groups:"), "{stderr}");
    assert!(
        out.join("zombie.group.jsonl").exists(),
        "a failed group enumeration must not prune"
    );
    let _ = std::fs::remove_dir_all(&out);
}

/// Issue #753: per-item failures counted independently mid-run — a
/// context whose 200 body is not an export stream, and a group whose
/// own fetch 404s, are each one failure; the group after them still
/// lands, and the summary carries both denominators.
#[test]
fn per_item_failures_count_and_the_rest_still_lands() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            ("HTTP/1.1 200 OK", r#"{"status":"ok"}"#.to_string()),
            (
                "HTTP/1.1 200 OK",
                r#"{"record_formats":["2026-11-13"]}"#.to_string(),
            ),
            // GET /contexts: one context, then the terminator.
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[{"id":"cef2e28b-43f0-4b6c-8201-abab0785399f","name":"sake","description":"","pinned":false,"loaded":false,"dice_floor":null,"semantic_floor":null,"stats":{},"usage":{}}]}}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[]}}"#.to_string(),
            ),
            // GET /contexts/sake/export: a 200 that is no stream.
            ("HTTP/1.1 200 OK", "not an export stream".to_string()),
            // GET /groups: two groups, then the terminator.
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":2,"groups":[{"id":"00000000-0000-4000-9000-00000000000a","name":"g","description":""},{"id":"00000000-0000-4000-9000-00000000000b","name":"h","description":""}]}}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":2,"groups":[]}}"#.to_string(),
            ),
            // GET /groups/{g's id}/export: gone between enumeration and
            // fetch.
            (
                "HTTP/1.1 404 Not Found",
                r#"{"status":"error","code":"no_context","error":"no such group"}"#.to_string(),
            ),
            // GET /groups/{h's id}/export: the survivor still lands.
            (
                "HTTP/1.1 200 OK",
                r#"{"type": "group", "id":"00000000-0000-4000-9000-00000000000b","name":"h","description":"x","context_ids":[]}"#.to_string(),
            ),
            // GET /contexts/{gone.jsonl's id}: deleted at the source.
            (
                "HTTP/1.1 404 Not Found",
                r#"{"status":"error","code":"no_context","error":"no such context"}"#.to_string(),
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
    let base = format!("http://{addr}");

    let out = crate::support::common::scratch_dir("remote-export-per-item");
    std::fs::create_dir_all(&out).expect("out dir must be creatable");
    for (file, id) in [
        (
            "before-rename.jsonl",
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
        ),
        ("gone.jsonl", "e13aa81d-4ce5-4637-818f-e3b241d28629"),
    ] {
        let header = format!("{{\"type\": \"source\", \"context_id\": \"{id}\"}}\n");
        std::fs::write(out.join(file), header).expect("previous stream must be writable");
    }
    let (code, stdout, stderr) = run_cli(
        &["export", "--url", &base, "--out", out.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains(
            "context 'sake' (cef2e28b-43f0-4b6c-8201-abab0785399f): context 'sake': not a \
             taguru export stream"
        ),
        "{stderr}"
    );
    assert!(stderr.contains("group 'g'"), "{stderr}");
    assert!(
        stdout.contains("export: 0 of 1 context(s) and 1 of 2 group(s)"),
        "{stdout}"
    );
    let contents = dir_contents(&out);
    assert!(!contents.contains_key("sake.jsonl"), "{contents:?}");
    assert!(contents.contains_key("before-rename.jsonl"), "{contents:?}");
    assert!(!contents.contains_key("gone.jsonl"), "{contents:?}");
    assert!(
        contents.contains_key("00000000-0000-4000-9000-00000000000b.group.jsonl"),
        "the survivor must land: {contents:?}"
    );
    assert!(
        !contents.contains_key("00000000-0000-4000-9000-00000000000a.group.jsonl"),
        "a failed fetch must leave nothing on disk: {contents:?}"
    );
    let _ = std::fs::remove_dir_all(&out);
}

/// Two `groups` sharing a name are two `groups`: the remote export
/// fetches each and writes each to its own `{id}.group.jsonl` (#996),
/// the same layout the local export makes.
#[test]
fn groups_sharing_a_name_each_export_to_their_own_file() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            ("HTTP/1.1 200 OK", r#"{"status":"ok"}"#.to_string()),
            (
                "HTTP/1.1 200 OK",
                r#"{"record_formats":["2026-11-13"]}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[{"id":"cef2e28b-43f0-4b6c-8201-abab0785399f","name":"sake","description":"","pinned":false,"loaded":false,"dice_floor":null,"semantic_floor":null,"stats":{},"usage":{}}]}}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":1,"contexts":[]}}"#.to_string(),
            ),
            ("HTTP/1.1 200 OK", "not an export stream".to_string()),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":3,"groups":[{"id":"00000000-0000-4000-9000-00000000000a","name":"same","description":""},{"id":"00000000-0000-4000-9000-00000000000b","name":"same","description":""},{"id":"00000000-0000-4000-9000-00000000000c","name":"solo","description":""}]}}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"result":{"total":3,"groups":[]}}"#.to_string(),
            ),
            // Each group is fetched by its id.
            (
                "HTTP/1.1 200 OK",
                r#"{"type": "group", "id":"00000000-0000-4000-9000-00000000000a","name":"same","context_ids":[]}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"type": "group", "id":"00000000-0000-4000-9000-00000000000b","name":"same","context_ids":[]}"#.to_string(),
            ),
            (
                "HTTP/1.1 200 OK",
                r#"{"type": "group", "id":"00000000-0000-4000-9000-00000000000c","name":"solo","context_ids":[]}"#.to_string(),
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
    let base = format!("http://{addr}");

    let out = crate::support::common::scratch_dir("remote-export-shared-name");
    let (code, stdout, stderr) = run_cli(
        &["export", "--url", &base, "--out", out.to_str().unwrap()],
        &[],
    );
    assert_eq!(
        code, 1,
        "the context fails: stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("export: 0 of 1 context(s) and 3 of 3 group(s)"),
        "{stdout}"
    );
    let contents = dir_contents(&out);
    for id in [
        "00000000-0000-4000-9000-00000000000a",
        "00000000-0000-4000-9000-00000000000b",
        "00000000-0000-4000-9000-00000000000c",
    ] {
        assert!(
            contents.contains_key(&format!("{id}.group.jsonl")),
            "{contents:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&out);
}

/// Issue #753: an `--out` that cannot be created — its parent is a
/// FILE — is a clean exit-1 refusal naming the path, for the remote
/// path exactly like the local one (`tests/cli.rs`'s twin).
#[test]
fn an_uncreatable_out_directory_refuses_the_remote_export() {
    let server = Server::start("remote-export-outfail");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "d"})),
    );

    let scratch = crate::support::common::scratch_dir("remote-export-outfail");
    std::fs::create_dir_all(&scratch).expect("scratch dir must be creatable");
    let blocker = scratch.join("blocker");
    std::fs::write(&blocker, b"a file where a directory must go").unwrap();
    let out = blocker.join("out");
    let (code, _stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &server.base,
            "--out",
            out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("cannot create"), "{stderr}");
    assert!(
        stderr.contains(out.to_str().unwrap()),
        "the refusal must name the path it could not create: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Issue #964: the subset remote export resolves each ID to its
/// display name (the stream and the file carry it) before fetching. A
/// row with no `name` — a shape no real build serves — is a counted
/// per-item failure, never a silently empty success.
#[test]
fn a_row_without_a_name_is_a_counted_resolve_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let responses = [
            r#"{"status":"ok"}"#,
            r#"{"record_formats":["2026-11-13"]}"#,
            r#"{"result":{"id":"00000000-0000-4000-8000-000000000001"}}"#,
        ];
        for body in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });

    let out = crate::support::common::scratch_dir("remote-export-no-name-row");
    let (code, stdout, stderr) = run_cli(
        &[
            "export",
            "--url",
            &format!("http://{addr}"),
            "--out",
            out.to_str().unwrap(),
            "00000000-0000-4000-8000-000000000001",
        ],
        &[],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("the row carries no name"), "{stderr}");
    assert!(stdout.contains("0 of 1 context(s)"), "{stdout}");
    let _ = std::fs::remove_dir_all(&out);
}
