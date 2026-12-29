//! `--config FILE` loading and the byte-count formatting used in every
//! size report — pulled out of the CLI dispatcher because the offline
//! subcommands (compact, export, import, extract, estimate, inspect)
//! and `main`'s own `serve` all need them without depending on the
//! dispatcher itself. [`usage_error`] moves with them since
//! [`load_config`] is one of its callers; `cli.rs` pulls it back in
//! for its own argument-parsing errors.

use std::path::Path;
use std::process::exit;

/// Prints a `taguru: MESSAGE — try 'taguru --help'` line and exits
/// with the CLI's usage-error status (2) — the shared choke point for
/// every subcommand's argument-parsing and config-loading failures.
pub(crate) fn usage_error(message: &str) -> ! {
    eprintln!("taguru: {message} — try 'taguru --help'");
    exit(2)
}

/// [`usage_error`] for a subcommand's own flag parsing. Returns the
/// code as a plain `i32` instead of exiting outright, since each
/// subcommand's `run` is meant as a pure `args -> exit code` function —
/// `cli.rs`'s dispatch line for it is the one place that actually
/// calls `exit`.
pub(crate) fn subcommand_usage_error(subcommand: &str, message: &str) -> i32 {
    eprintln!("taguru: {subcommand}: {message} — try 'taguru {subcommand} --help'");
    2
}

/// Human-readable byte count: exact under a KiB, one decimal above —
/// these sit in report lines, not accounting ledgers.
pub(crate) fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u64); 3] = [("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)];
    for (unit, size) in UNITS {
        let value = bytes as f64 / size as f64;
        // One byte under a GiB is 1023.99… MiB, which "{:.1}" prints
        // as "1024.0 MiB" — this unit's own boundary in the smaller
        // unit's spelling. A value that ROUNDS to that boundary wears
        // this unit instead ("1.0 GiB"); anything below it keeps the
        // smaller unit's precision.
        if bytes >= size || value * 1024.0 >= 1023.95 {
            return format!("{value:.1} {unit}");
        }
    }
    format!("{bytes} B")
}

/// Every variable the server reads, for typo detection: a config file
/// is where a misspelled knob silently becomes a no-op, and unlike the
/// shell it is worth linting.
pub(crate) const KNOWN_KEYS: [&str; 73] = [
    "TAGURU_ADDR",
    "TAGURU_DATA_DIR",
    "TAGURU_CACHE_BYTES",
    "TAGURU_RETRIEVAL_CACHE_BYTES",
    "TAGURU_SEMANTIC_CACHE_THRESHOLD",
    "TAGURU_FLUSH_SECS",
    "TAGURU_WAL",
    "TAGURU_WAL_MAX_BYTES",
    "TAGURU_PASSAGES_WAL_MAX_BYTES",
    "TAGURU_REPLICATE_URL",
    "TAGURU_REPLICATE_INTERVAL_MS",
    "TAGURU_TAKEOVER",
    "TAGURU_REPLICA",
    "TAGURU_WRITER_URL",
    "TAGURU_ROUTE_MAP",
    "TAGURU_API_TOKEN",
    "TAGURU_API_TOKENS",
    "TAGURU_KEY_GRANTS",
    "TAGURU_PUBLIC_URL",
    "TAGURU_MAX_BODY_BYTES",
    "TAGURU_MCP_MAX_RESULT_BYTES",
    "TAGURU_REQUEST_TIMEOUT_SECS",
    "TAGURU_RATE_LIMIT_PER_MIN",
    "TAGURU_AUTH_FAIL_LIMIT_PER_MIN",
    "TAGURU_MAX_CONCURRENT_REQUESTS",
    "TAGURU_MAX_CONCURRENT_HEAVY_OPS",
    "TAGURU_AUTO_COMPACT",
    "TAGURU_AUTO_COMPACT_RATIO",
    "TAGURU_CONTEXT_QUOTAS",
    "TAGURU_CROSS_SEARCH_CONCURRENCY",
    "TAGURU_EMBED_URL",
    "TAGURU_EMBED_MODEL",
    "TAGURU_EMBED_API_KEY",
    "TAGURU_EMBED_TIMEOUT_SECS",
    "TAGURU_EMBED_AUTO",
    "TAGURU_EMBED_PARALLEL",
    "TAGURU_EMBED_PASSAGES",
    "TAGURU_PASSAGE_VECTOR_LIMIT",
    "TAGURU_SEMANTIC_FLOOR",
    "TAGURU_RERANK_URL",
    "TAGURU_RERANK_MODEL",
    "TAGURU_RERANK_API_KEY",
    "TAGURU_RERANK_TIMEOUT_SECS",
    "TAGURU_EXTRACT_URL",
    "TAGURU_EXTRACT_MODEL",
    "TAGURU_EXTRACT_API_KEY",
    "TAGURU_EXTRACT_TIMEOUT_SECS",
    "TAGURU_EXTRACT_PARALLEL",
    "TAGURU_EXTRACT_FACT_BUDGET",
    "TAGURU_EXTRACT_MAX_ATTEMPTS",
    "TAGURU_EXTRACT_CORRECTIVE_REPLAY_BYTES",
    "TAGURU_EXTRACT_STRUCTURED_OUTPUT",
    "TAGURU_EXTRACT_MAX_OUTPUT_TOKENS",
    "TAGURU_EXTRACT_ESCALATION_FACTOR",
    "TAGURU_EXTRACT_RUNAWAY_RATIO",
    "TAGURU_EXTRACT_CHUNK_BYTES",
    "TAGURU_EXTRACT_CHUNK_BRIEFING",
    "TAGURU_EXTRACT_LOSSY",
    "TAGURU_EXTRACT_CANDIDATES",
    "TAGURU_EXTRACT_REDACT",
    "TAGURU_EXTRACT_REDACT_RULES",
    "TAGURU_EXTRACT_VOCABULARY",
    "TAGURU_EXTRACT_COVERAGE",
    "TAGURU_EXTRACT_DIAGNOSTICS",
    "TAGURU_EXTRACT_DIAGNOSTICS_RAW_BYTES",
    "TAGURU_EXTRACT_TRACE_ATTEMPTS",
    "TAGURU_EXTRACT_SCHEMA",
    "TAGURU_EXTRACT_REPLAY",
    "TAGURU_EXTRACT_REPLAY_FROM",
    "TAGURU_LOG_FORMAT",
    "TAGURU_LOG_SEARCHES",
    "TAGURU_METRICS_PER_CONTEXT",
    "TAGURU_CONFIG",
];

/// Test support for the per-command usage-text consistency checks
/// (cli.rs, extract.rs, ...): every `TAGURU_*` variable a usage text
/// names — as a documented knob or in passing prose — must be in
/// [`KNOWN_KEYS`], or configuring that documented variable would earn
/// the "typo?" warning above.
#[cfg(test)]
pub(crate) fn assert_usage_vars_are_known_keys(usage: &str) {
    fn is_ident(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }
    let bytes = usage.as_bytes();
    let mut start = 0;
    while let Some(offset) = usage[start..].find("TAGURU_") {
        let begin = start + offset;
        let mut end = begin;
        while end < bytes.len() && is_ident(bytes[end]) {
            end += 1;
        }
        start = end;
        if begin > 0 && is_ident(bytes[begin - 1]) {
            continue;
        }
        // `--url "$TAGURU_URL"` (export, import) documents a shell
        // substitution the reader's own environment supplies — the
        // stdio bridge's variable — never a knob this process reads.
        if begin > 0 && bytes[begin - 1] == b'$' {
            continue;
        }
        let name = &usage[begin..end];
        // A family wildcard ("unknown TAGURU_*" in cli.rs,
        // "TAGURU_EXTRACT_*" in extract.rs) ends at its trailing
        // underscore — a reference to many variables, never the name
        // of one.
        if name.ends_with('_') {
            continue;
        }
        assert!(KNOWN_KEYS.contains(&name), "{name} missing from KNOWN_KEYS");
    }
}

/// Whether `name` occurs in `haystack` as a whole `TAGURU_*`
/// identifier — a plain substring search would let e.g. `TAGURU_WAL`
/// pass merely because `TAGURU_WAL_MAX_BYTES` appears somewhere, even
/// if `TAGURU_WAL` itself were never documented on its own.
#[cfg(test)]
pub(crate) fn documented_as_whole_word(haystack: &str, name: &str) -> bool {
    fn is_ident_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(name) {
        let index = start + offset;
        let before_ok = index == 0 || !is_ident_byte(bytes[index - 1]);
        let after = index + name.len();
        let after_ok = after >= bytes.len() || !is_ident_byte(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = index + 1;
    }
    false
}

/// Reads a configuration file into the process environment. Exits with
/// a usage error on an unreadable file or a malformed line — a config
/// the operator pointed at explicitly must never be half-applied.
/// Returns the sha256 of the bytes it applied: the `--config` watch
/// seeds its change baseline with it (#942), so a rewrite landing
/// between this read and the watch's first tick is still a change.
///
/// Call this before the async runtime exists: applying the file means
/// `std::env::set_var`, which is only sound while the process is
/// single-threaded.
pub(crate) fn load_config(path: &Path) -> String {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => usage_error(&format!("cannot read config {}: {error}", path.display())),
    };
    let digest = crate::sha256::sha256_hex(text.as_bytes());
    let pairs = match parse_config(&text) {
        Ok(pairs) => pairs,
        Err(message) => usage_error(&format!("config {}: {message}", path.display())),
    };
    // Snapshotted before any file value is applied: a key repeated in
    // the file would otherwise see its own earlier `set_var` on the
    // second pass and be misreported as a real environment override,
    // when it was this same file that set it moments ago.
    let preexisting: std::collections::HashSet<&str> = pairs
        .iter()
        .map(|(key, _)| key.as_str())
        .filter(|key| std::env::var_os(key).is_some())
        .collect();
    let mut seen = std::collections::HashSet::new();
    for (key, value) in &pairs {
        if key.starts_with("TAGURU_") && !KNOWN_KEYS.contains(&key.as_str()) {
            eprintln!("taguru: config: {key} is not a variable taguru reads (typo?)");
        }
        // The real environment wins: a `docker run -e` or shell export
        // must override the file, exactly as it overrides an image's
        // baked-in defaults.
        if preexisting.contains(key.as_str()) {
            eprintln!("taguru: config: {key} set in the environment; the file value is ignored");
            continue;
        }
        if !seen.insert(key.as_str()) {
            eprintln!(
                "taguru: config: {key} appears more than once in the file; the last value wins"
            );
        }
        // SAFETY: the caller runs this before the tokio runtime (or
        // any other thread) starts, so no concurrent environment
        // access exists.
        unsafe { std::env::set_var(key, value) };
    }
    digest
}

pub(crate) fn strip_leading_bom(text: &str) -> &str {
    text.strip_prefix('\u{FEFF}').unwrap_or(text)
}

/// The `docker run --env-file` dialect: one KEY=VALUE per line, `#`
/// comments and blank lines ignored, values taken verbatim (no quoting
/// or expansion). Returned in file order — later duplicates win when
/// collected into a map, matching how [`load_config`] applies them.
/// `pub(crate)` for the keyring hot reload, which re-reads the same
/// file at runtime but must never touch the environment again
/// (`set_var` is only sound single-threaded, see [`load_config`]).
pub(crate) fn parse_config(text: &str) -> Result<Vec<(String, String)>, String> {
    // A leading BOM survives `str::trim` (U+FEFF is not `White_Space`),
    // so left in place it rides onto the first key of the file — e.g.
    // "\u{FEFF}TAGURU_ADDR" — which fails the `TAGURU_` typo check
    // silently (it doesn't start with "TAGURU_" either) and then just
    // vanishes as an unrecognized env var, no warning printed at all.
    let text = strip_leading_bom(text);
    let mut pairs = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!(
                "line {}: expected KEY=VALUE, got '{raw}'",
                index + 1
            ));
        };
        let key = key.trim();
        if key.is_empty() || key.contains(char::is_whitespace) {
            return Err(format!(
                "line {}: '{key}' is not a variable name",
                index + 1
            ));
        }
        // Only the whitespace `split_once` leaves stranded around the
        // `=` itself — `KEY = VALUE` or `KEY= VALUE` are both common
        // spellings. The line's own leading/trailing whitespace is
        // already gone from the `line.trim()` above; verbatim applies
        // to the value's content, not to accidental padding around
        // the separator.
        let value = value.trim();
        // `std::env::set_var` panics on a NUL in either half, which
        // turned a mis-encoded file (UTF-16 without a BOM puts a NUL
        // after every ASCII byte) into exit 101 instead of this usage
        // error. '=' cannot reach the key: the first one split it off.
        // Neither half is echoed — the value may be a token, and the
        // key is the garbled thing.
        if key.contains('\0') || value.contains('\0') {
            return Err(format!(
                "line {}: contains a NUL byte (is the file UTF-16? save it as UTF-8)",
                index + 1
            ));
        }
        pairs.push((key.to_string(), value.to_string()));
    }
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both vars are read by `registry/boot.rs` and documented in
    /// README/docs, but were missing from this list (issue #248 item 7)
    /// — a config file setting either earned a false "typo?" warning.
    #[test]
    fn known_keys_includes_the_cache_tuning_variables() {
        assert!(KNOWN_KEYS.contains(&"TAGURU_RETRIEVAL_CACHE_BYTES"));
        assert!(KNOWN_KEYS.contains(&"TAGURU_SEMANTIC_CACHE_THRESHOLD"));
    }

    #[test]
    fn config_lines_parse_the_env_file_dialect() {
        let text =
            "# comment\n\nTAGURU_ADDR=127.0.0.1:0\nTAGURU_API_TOKEN=a=b=c\n  TAGURU_WAL=1  \n";
        let pairs = parse_config(text).unwrap();
        assert_eq!(
            pairs,
            vec![
                ("TAGURU_ADDR".to_string(), "127.0.0.1:0".to_string()),
                // The first '=' splits; the value keeps the rest verbatim.
                ("TAGURU_API_TOKEN".to_string(), "a=b=c".to_string()),
                ("TAGURU_WAL".to_string(), "1".to_string()),
            ]
        );
    }

    /// A BOM survives `str::trim` (U+FEFF is not `White_Space`), so left
    /// in place it would ride onto the first key as "\u{FEFF}TAGURU_ADDR"
    /// — which is not `TAGURU_ADDR`, so the value never reaches the
    /// server, and it doesn't start with "TAGURU_" either, so not even
    /// the typo warning fires. Notepad and other Windows editors stamp a
    /// BOM onto every UTF-8 file they save, so this is not exotic input.
    #[test]
    fn a_leading_bom_does_not_mangle_the_first_key() {
        let text = "\u{FEFF}TAGURU_ADDR=127.0.0.1:0\nTAGURU_WAL=1\n";
        let pairs = parse_config(text).unwrap();
        assert_eq!(
            pairs,
            vec![
                ("TAGURU_ADDR".to_string(), "127.0.0.1:0".to_string()),
                ("TAGURU_WAL".to_string(), "1".to_string()),
            ]
        );
    }

    #[test]
    fn whitespace_padding_the_separator_is_trimmed_from_key_and_value() {
        let text = "TAGURU_ADDR = 127.0.0.1:0\nTAGURU_WAL= 1\n";
        let pairs = parse_config(text).unwrap();
        assert_eq!(
            pairs,
            vec![
                ("TAGURU_ADDR".to_string(), "127.0.0.1:0".to_string()),
                ("TAGURU_WAL".to_string(), "1".to_string()),
            ]
        );
    }

    #[test]
    fn config_lines_without_a_separator_are_refused_with_the_line_number() {
        let error = parse_config("TAGURU_WAL=1\nnot a pair\n").unwrap_err();
        assert!(error.contains("line 2"), "{error}");
    }

    #[test]
    fn config_keys_with_spaces_are_refused() {
        let error = parse_config("TAGURU WAL=1\n").unwrap_err();
        assert!(error.contains("line 1"), "{error}");
    }

    /// A NUL would reach `std::env::set_var`, which panics — a
    /// BOM-less UTF-16LE file is the realistic source. Refused as a
    /// usage error naming the line, in the key or the value.
    #[test]
    fn config_lines_carrying_a_nul_are_refused() {
        let utf16: String = "TAGURU_WAL=1\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .map(char::from)
            .collect();
        let error = parse_config(&utf16).unwrap_err();
        assert!(error.contains("line 1") && error.contains("NUL"), "{error}");
        let error = parse_config("TAGURU_ADDR=x\nTAGURU_WAL=1\0\n").unwrap_err();
        assert!(error.contains("line 2") && error.contains("NUL"), "{error}");
    }

    /// A key repeated in the file must not see its own earlier
    /// `set_var` and mistake it for a real environment override — that
    /// bug both applied the file's *first* occurrence instead of its
    /// last (env-file dialects agree the last wins) and printed a
    /// "set in the environment" message that named this same file as
    /// the culprit.
    #[test]
    fn load_config_lets_the_files_last_duplicate_key_win() {
        let path = std::env::temp_dir().join(format!(
            "taguru-cli-test-dup-key-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::write(
            &path,
            "TAGURU_CLI_TEST_DUP=first\nTAGURU_CLI_TEST_DUP=second\n",
        )
        .unwrap();
        // SAFETY: no other thread touches the environment during this test.
        unsafe { std::env::remove_var("TAGURU_CLI_TEST_DUP") };

        load_config(&path);

        assert_eq!(
            std::env::var("TAGURU_CLI_TEST_DUP").as_deref(),
            Ok("second"),
            "the file's last occurrence must win, not its first"
        );

        // SAFETY: no other thread touches the environment during this test.
        unsafe { std::env::remove_var("TAGURU_CLI_TEST_DUP") };
        let _ = std::fs::remove_file(&path);
    }

    /// A real pre-existing environment variable must still beat the
    /// file — the fix for the duplicate-key bug above must not widen
    /// which keys the file is allowed to override.
    #[test]
    fn load_config_still_defers_to_a_real_pre_existing_environment_variable() {
        let path = std::env::temp_dir().join(format!(
            "taguru-cli-test-real-env-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, "TAGURU_CLI_TEST_REAL=from_file\n").unwrap();
        // SAFETY: no other thread touches the environment during this test.
        unsafe { std::env::set_var("TAGURU_CLI_TEST_REAL", "from_shell") };

        load_config(&path);

        assert_eq!(
            std::env::var("TAGURU_CLI_TEST_REAL").as_deref(),
            Ok("from_shell"),
            "a real environment variable must still win over the file"
        );

        // SAFETY: no other thread touches the environment during this test.
        unsafe { std::env::remove_var("TAGURU_CLI_TEST_REAL") };
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fmt_bytes_never_prints_a_full_unit_in_the_smaller_unit() {
        // Straight cases keep their unit and precision.
        assert_eq!(fmt_bytes(1 << 30), "1.0 GiB");
        assert_eq!(fmt_bytes(900 * (1 << 20)), "900.0 MiB");
        assert_eq!(fmt_bytes(1023), "1023 B");
        // One byte under a unit rounds to that unit's own boundary —
        // "1024.0 MiB" is a GiB wearing the wrong spelling.
        assert_eq!(fmt_bytes((1 << 30) - 1), "1.0 GiB");
        assert_eq!(fmt_bytes((1 << 20) - 1), "1.0 MiB");
        // Just below the rounding boundary the smaller unit stays.
        assert_eq!(fmt_bytes(1073635738), "1023.9 MiB");
    }
}
