use crate::support::{Run, fixed_id, run_until_exit_or_listening};

const PROVIDER: [(&str, &str); 2] = [
    ("TAGURU_EMBED_URL", "http://127.0.0.1:1/v1"),
    ("TAGURU_EMBED_MODEL", "m"),
];

fn start(args: &[&str], env: &[(&str, &str)]) -> Run {
    let args = [&["serve"], args].concat();
    let env: Vec<(&str, &[u8])> = env.iter().map(|(key, it)| (*key, it.as_bytes())).collect();
    let run = run_until_exit_or_listening(env!("CARGO_BIN_EXE_taguru"), &args, &env);
    assert_eq!(run.code, None, "{}", run.stderr);
    run
}

const LIMITS: [(&str, &str); 4] = [
    ("TAGURU_RATE_LIMIT_PER_MIN", "per-key rate limit enabled"),
    (
        "TAGURU_MAX_CONCURRENT_REQUESTS",
        "in-flight request ceiling enabled",
    ),
    (
        "TAGURU_MAX_CONCURRENT_HEAVY_OPS",
        "heavy-operation ceiling enabled",
    ),
    (
        "TAGURU_AUTH_FAIL_LIMIT_PER_MIN",
        "failed-auth throttle enabled",
    ),
];

#[test]
fn a_limit_is_announced_only_when_it_is_on() {
    let on = start(&[], &LIMITS.map(|(variable, _)| (variable, "1")));
    let off = start(&[], &LIMITS.map(|(variable, _)| (variable, "0")));
    for (variable, announcement) in LIMITS {
        assert!(
            on.stderr.contains(announcement),
            "{variable}: {}",
            on.stderr
        );
        assert!(
            !off.stderr.contains(announcement),
            "{variable}: {}",
            off.stderr
        );
    }
}

#[test]
fn context_quotas_are_announced_only_when_one_is_declared() {
    let announcement = "per-context quotas declared";
    let quotas = format!(r#"{{"{}": {{"storage_bytes": 1}}}}"#, fixed_id("quota"));
    let declared = start(&[], &[("TAGURU_CONTEXT_QUOTAS", &quotas)]);
    assert!(
        declared.stderr.contains(announcement),
        "{}",
        declared.stderr
    );
    let none = start(&[], &[]);
    assert!(!none.stderr.contains(announcement), "{}", none.stderr);
}

#[test]
fn a_request_budget_is_reported_only_when_it_is_under_the_embedding_timeout() {
    for (request_secs, is_under) in [("4", true), ("5", false), ("6", false)] {
        let budgets = [
            ("TAGURU_REQUEST_TIMEOUT_SECS", request_secs),
            ("TAGURU_EMBED_TIMEOUT_SECS", "5"),
        ];
        let run = start(&[], &[PROVIDER, budgets].concat());
        assert_eq!(
            run.stderr
                .contains("the request budget is under TAGURU_EMBED_TIMEOUT_SECS"),
            is_under,
            "{request_secs}: {}",
            run.stderr
        );
    }
}

#[test]
fn an_ignored_take_over_is_reported_only_when_one_was_asked_for() {
    let warning = "--take-over / TAGURU_TAKEOVER is ignored";
    let asked = start(&["--take-over"], &[]);
    assert!(asked.stderr.contains(warning), "{}", asked.stderr);
    let not_asked = start(&[], &[("TAGURU_TAKEOVER", "0")]);
    assert!(!not_asked.stderr.contains(warning), "{}", not_asked.stderr);
}

#[test]
fn a_blank_public_url_starts_without_oauth_and_says_so() {
    let run = start(&[], &[("TAGURU_PUBLIC_URL", " ")]);
    assert!(
        run.stderr.contains("TAGURU_PUBLIC_URL is set but empty"),
        "{}",
        run.stderr
    );
}

#[test]
fn an_unknown_log_format_is_reported_and_logs_stay_human_readable() {
    let run = start(&[], &[("TAGURU_LOG_FORMAT", "yaml")]);
    assert!(
        run.stderr.contains("ignoring TAGURU_LOG_FORMAT=yaml"),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.starts_with('{'), "{}", run.stderr);
}
