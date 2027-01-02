use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Lines};
use std::process::{ChildStdout, Command};

pub fn scrub_taguru_env(command: &mut Command) -> &mut Command {
    let set_by_the_test: Vec<OsString> = command
        .get_envs()
        .map(|(key, _)| key.to_os_string())
        .collect();
    for (key, _) in std::env::vars_os() {
        if is_taguru_setting(&key) && !set_by_the_test.contains(&key) {
            command.env_remove(key);
        }
    }
    command
}

fn is_taguru_setting(key: &OsStr) -> bool {
    let key = key.as_encoded_bytes();
    key.starts_with(b"TAGURU_") || key.starts_with(b"OTEL_") || key == b"RUST_LOG"
}

/// A fresh scratch directory under the OS temp dir, named
/// `taguru-<prefix>-<pid>`: any previous run's leftovers under this
/// exact name are removed first. Does not create the directory —
/// callers that need it to exist call `std::fs::create_dir_all`
/// themselves (some want the bare directory, some a subdirectory,
/// some let the spawned server create it on first write).
#[allow(dead_code)]
pub fn scratch_dir(prefix: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("taguru-{prefix}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Reads `stdout` until a `"listening on <addr>"` line appears,
/// returning the address plus the still-open line iterator so the
/// caller can decide whether to keep draining it. `label` names the
/// process in the panic message if it exits before listening.
#[allow(dead_code)]
pub fn read_listen_line(
    label: &str,
    stdout: ChildStdout,
) -> (String, Lines<BufReader<ChildStdout>>) {
    let mut lines = BufReader::new(stdout).lines();
    let addr = loop {
        let line = lines
            .next()
            .unwrap_or_else(|| panic!("{label} exited before listening"))
            .expect("server stdout must be readable");
        if let Some(addr) = line.strip_prefix("listening on ") {
            break addr.to_string();
        }
    };
    (addr, lines)
}

/// The file stem (the `context`'s id, ADR 0045) of the context named
/// `name` in `data_dir`, read from the sidecar metas — integration
/// tests address files through this since stems stopped encoding
/// names. Panics when no sidecar records the name.
#[allow(dead_code)] // not every integration target reaches into the data dir
pub fn try_context_stem(data_dir: &std::path::Path, name: &str) -> Option<String> {
    for entry in std::fs::read_dir(data_dir).ok()? {
        let path = entry.ok()?.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = file_name.strip_suffix(".meta.json") else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if value.get("name").and_then(|v| v.as_str()) == Some(name) {
            return Some(stem.to_string());
        }
    }
    None
}

#[allow(dead_code)] // not every integration target reaches into the data dir
pub fn context_stem(data_dir: &std::path::Path, name: &str) -> String {
    for entry in std::fs::read_dir(data_dir).expect("data dir must list") {
        let path = entry.expect("entry must read").path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = file_name.strip_suffix(".meta.json") else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if value.get("name").and_then(|v| v.as_str()) == Some(name) {
            return stem.to_string();
        }
    }
    panic!(
        "no sidecar in {} records the name '{name}'",
        data_dir.display()
    );
}

/// The id-stem of the `group` whose `.group` file records `name` — the
/// group counterpart of [`context_stem`] (a `group`'s file is stemmed by
/// its id since #994, and the name lives inside the record).
#[allow(dead_code)]
pub fn group_stem(data_dir: &std::path::Path, name: &str) -> String {
    try_group_stem(data_dir, name).unwrap_or_else(|| {
        panic!(
            "no .group file in {} records the name '{name}'",
            data_dir.display()
        )
    })
}

/// [`group_stem`] for a name that may not resolve — `None` where
/// `group_stem` panics. For asserting that no `group` carries the name.
#[allow(dead_code)]
pub fn try_group_stem(data_dir: &std::path::Path, name: &str) -> Option<String> {
    for entry in std::fs::read_dir(data_dir).expect("data dir must list") {
        let path = entry.expect("entry must read").path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = file_name.strip_suffix(".group") else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if value.get("name").and_then(|v| v.as_str()) == Some(name) {
            return Some(stem.to_string());
        }
    }
    None
}
