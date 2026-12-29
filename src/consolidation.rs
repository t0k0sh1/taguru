//! `taguru consolidation`: the judging client of the consolidation
//! audit (ADR 0012 §5) — the communities pattern one shelf over. The
//! SERVER detects candidates and fingerprints their evidence; this
//! verb judges each candidate with the extract LLM and writes the
//! judgments back through `POST /import` as an ordinary derived
//! `context` (`{name}::consolidation`), one source per candidate keyed
//! by its fingerprint. Judgment identity IS the fingerprint: a re-run
//! over an unchanged graph looks every candidate up, finds its stored
//! judgment, and makes zero LLM calls; a candidate whose evidence
//! moved has a new fingerprint and re-judges. Dismissals are
//! first-class judgments for exactly this reason — a candidate the
//! operator judged benign must not re-cost an LLM call every audit.
//!
//! Proposal-only end to end: nothing here applies anything. An
//! accepted judgment names its proposed action (an alias, a
//! retraction, a negative-weight assertion, a re-import), and the
//! operator applies it through the ordinary write APIs (ADR 0012 §6).

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::api::consolidation::{
    CONSOLIDATION_DETECTOR, ConsolidationAudit, ContradictionCandidate,
};
use crate::config::{load_config, subcommand_usage_error};
use crate::remote::default_base_url;
use crate::remote::{Api, ApiFailure};

const CONSOLIDATION_USAGE: &str =
    "usage: taguru consolidation --context ID [--checks LIST] [--into ID]
                             [--dry-run] [--config FILE] [--url URL] [URL]

Judges a RUNNING server's consolidation-audit candidates (merge /
contradiction / staleness — ADR 0012) with the extract LLM and stores
the judgments as an ordinary derived context, one source per
candidate keyed by its content fingerprint. The derived context's id
comes from the source's id (so renaming the source never detaches it);
its display name defaults to 'NAME::consolidation'. Incremental by that fingerprint: a candidate already
judged — accepted OR dismissed — is reused without an LLM call, until
its evidence changes and its fingerprint moves with it. Every
candidate a check reports is judged, however many: a check with more
than one page of them is listed page by page, and a listing whose
count does not come out at the check's total fails the run (exit 1)
before anything is judged.

Judgments are stored as the run goes, 99 to a request, so a run that is
interrupted keeps every request it finished. A candidate whose reply
is not the required JSON, or whose request the provider refuses for
its content (400, 413, 422), or whose model call fails in another
way, is reported on stderr by check and fingerprint, is not stored,
and is asked again on the next run; the other candidates are still
judged, and the run exits 1. Three candidates in a row whose call
fails in another way (wrong credentials, a provider that is down, a
timeout) stop the run there (exit 1): the next run judges the rest.

Judgments are proposals, never applications: an accepted judgment
names its suggested action (alias / retract / negative weight /
re-import) and the operator applies it through the ordinary write
APIs. --dry-run reports what would be judged without calling the LLM
or writing anything.

--checks LIST     comma-separated checks (default: merge,contradiction,staleness)
--into ID         the judgment context's id (default: derived from --context's id)

The LLM rides the extract provider: TAGURU_EXTRACT_URL,
TAGURU_EXTRACT_MODEL, TAGURU_EXTRACT_API_KEY (docs/extract.html) —
required only when something actually needs judging. Auth rides
TAGURU_API_TOKEN / TAGURU_API_TOKENS; --url and the positional URL are
aliases, defaulting to TAGURU_ADDR after --config applies.

exit codes: 0 judgments up to date (or dry-run report) · 1 failed, or
some candidates were not judged · 2 usage error
";

/// The `type` of the judgment artifact's manifest (ADR 0042). Judged
/// with the format `version` beside it — hand-written artifacts do not
/// exist, so another kind or another revision is a different program's
/// record.
const MANIFEST_TYPE: &str = "consolidation_manifest";

/// The manifest's reserved source id inside the judgment `context`.
const MANIFEST_SOURCE: &str = "consolidation:manifest";

/// One candidate's judgment source id: `judgment:{fingerprint}`.
fn judgment_source(fingerprint: &str) -> String {
    format!("judgment:{fingerprint}")
}

/// One candidate as the judge sees it, whatever section it came from.
struct Candidate {
    fingerprint: String,
    kind: &'static str,
    /// One line for the report ("merge: 青嶺酒造 ↔ 青嶺酒蔵").
    headline: String,
    /// The candidate's full wire shape — the evidence the prompt
    /// quotes verbatim, so the judge reads exactly what the audit
    /// reported.
    payload: Value,
}

pub fn run(args: &[String]) -> i32 {
    let usage = |message: &str| subcommand_usage_error("consolidation", message);
    let mut context: Option<String> = None;
    let mut into: Option<String> = None;
    let mut checks = "merge,contradiction,staleness".to_string();
    let mut config: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut explicit_url: Option<String> = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print!("{CONSOLIDATION_USAGE}");
                return 0;
            }
            "--context" => match rest.next() {
                Some(name) if context.is_none() && !name.starts_with('-') => {
                    context = Some(name.clone());
                }
                Some(name) if name.starts_with('-') => {
                    return usage("--context needs a context id");
                }
                Some(_) => return usage("--context given twice"),
                None => return usage("--context needs a context id"),
            },
            "--into" => match rest.next() {
                Some(name) if into.is_none() && !name.starts_with('-') => {
                    into = Some(name.clone());
                }
                Some(name) if name.starts_with('-') => return usage("--into needs a context id"),
                Some(_) => return usage("--into given twice"),
                None => return usage("--into needs a context id"),
            },
            "--checks" => match rest.next() {
                Some(list) if !list.starts_with('-') => checks = list.clone(),
                _ => return usage("--checks needs a comma-separated list"),
            },
            "--config" => match rest.next() {
                Some(path) if config.is_none() && !path.starts_with('-') => {
                    config = Some(PathBuf::from(path));
                }
                Some(path) if path.starts_with('-') => {
                    return usage("--config needs a file path");
                }
                Some(_) => return usage("--config given twice"),
                None => return usage("--config needs a file path"),
            },
            "--dry-run" => dry_run = true,
            "--url" => match rest.next() {
                Some(value) if explicit_url.is_none() && !value.starts_with('-') => {
                    explicit_url = Some(value.trim_end_matches('/').to_string());
                }
                Some(value) if value.starts_with('-') => {
                    return usage("--url needs a server URL");
                }
                Some(_) => return usage("--url given twice"),
                None => return usage("--url needs a server URL"),
            },
            other if other.starts_with('-') => {
                return usage(&format!("unknown flag '{other}'"));
            }
            url if explicit_url.is_none() => explicit_url = Some(url.trim_end_matches('/').into()),
            _ => return usage("the URL was already given"),
        }
    }
    let Some(context) = context else {
        return usage("--context is required");
    };
    if let Some(into) = &into
        && !crate::registry::is_context_id(into)
    {
        return usage(&format!(
            "--into '{into}' is not a context id: it takes a lowercase hyphenated UUID, \
             the id column of GET /contexts"
        ));
    }
    let config = config.or_else(|| std::env::var_os("TAGURU_CONFIG").map(PathBuf::from));
    // SAFETY (same contract as serve/communities): applied while the
    // process is still single-threaded.
    if let Some(path) = &config {
        load_config(path);
    }
    let base = match explicit_url.map(Ok).unwrap_or_else(default_base_url) {
        Ok(url) => url,
        Err(error) => {
            eprintln!("taguru: consolidation: {error}");
            return 2;
        }
    };
    // A base no request could leave on is a usage error (exit 2, issue
    // #751), caught before drive() prints its target line — the same
    // upfront refusal every other client verb gives it.
    if let Err(message) = crate::remote::reject_unusable_base(&base) {
        return usage(&message);
    }
    let mut report = String::new();
    let outcome = drive(
        &base,
        &context,
        into.as_deref(),
        &checks,
        dry_run,
        &mut report,
    );
    print!("{report}");
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("taguru: consolidation: {error}");
            1
        }
    }
}

fn drive(
    base: &str,
    context: &str,
    into: Option<&str>,
    checks: &str,
    dry_run: bool,
    report: &mut String,
) -> Result<(), String> {
    crate::remote::reject_userinfo(base)?;
    let api = Api::new(base.to_string());
    eprintln!("consolidation → {base}");
    api.warn_on_version_skew("consolidation");
    // `--context` takes the id (#964); the artifact's display name is
    // built from the source's display name, never from the id.
    let row = api.get(&["contexts", context])?;
    let source_name = row["name"]
        .as_str()
        .ok_or_else(|| format!("context '{context}': the row carries no name"))?
        .to_string();
    let artifact = format!("{source_name}::consolidation");
    // The artifact is addressed by id alone (#966): `--into`'s, or the
    // one derived from the source's id — no name lookup, so a rename of
    // either context, or a second context with the same display name,
    // cannot redirect the run. A first run registers it through the
    // create block under `artifact`.
    let artifact_id = into.map(str::to_string).unwrap_or_else(|| {
        crate::registry::derived_context_id(&format!("{context}::consolidation"))
    });

    let checks: Vec<&str> = checks
        .split(',')
        .map(str::trim)
        .filter(|check| !check.is_empty())
        .collect();
    let candidates = list_candidates(&api, context, &checks)?;

    // The stored judgments this run can reuse. A manifest whose
    // detector differs marks every stored judgment incomparable —
    // loudly, the communities behavior for a changed algorithm — and
    // so does one an earlier format revision wrote.
    let (manifest, judged) = stored_judgments(&api, &artifact_id, &candidates)?;
    let comparable = match &manifest {
        StoredManifest::Current(Some(detector)) if detector != CONSOLIDATION_DETECTOR => {
            eprintln!(
                "consolidation: detector changed ({detector} → {CONSOLIDATION_DETECTOR}); \
                 previous judgments are incomparable and every candidate re-judges"
            );
            false
        }
        StoredManifest::Earlier => {
            eprintln!(
                "consolidation: the stored manifest is from an earlier format revision; \
                 previous judgments are incomparable and every candidate re-judges"
            );
            false
        }
        StoredManifest::Absent | StoredManifest::Current(_) => true,
    };
    let (reusable, fresh): (Vec<&Candidate>, Vec<&Candidate>) =
        candidates.iter().partition(|candidate| {
            comparable && judged.contains(&judgment_source(&candidate.fingerprint))
        });

    let mut listing = String::new();
    for candidate in &fresh {
        listing.push_str(&format!(
            "{} {}: {}\n",
            if dry_run { "would judge" } else { "judging" },
            candidate.kind,
            candidate.headline
        ));
    }
    if dry_run {
        report.push_str(&listing);
        report.push_str(&format!(
            "dry run: {} to judge, {} reused, nothing written\n",
            fresh.len(),
            reusable.len()
        ));
        return Ok(());
    }
    if fresh.is_empty() {
        report.push_str(&format!(
            "judgments up to date ({} reused, no LLM calls)\n",
            reusable.len()
        ));
        return Ok(());
    }

    let chat = crate::extract::ChatClient::from_env()
        .map_err(|error| format!("{error} (only --dry-run works without it)"))?;
    // An incomparable manifest (another detector, an earlier format
    // revision) taints every judgment stored under it, not just this
    // run's checks: one left in place would be reused as comparable
    // once a CURRENT manifest lands, which the first import request
    // below already carries. Withdraw them all first — a crash after
    // this leaves fewer judgments (re-judged later), never a stale one
    // under a new stamp.
    let mut withdrawn = String::new();
    if !comparable {
        let asked: BTreeSet<String> = fresh
            .iter()
            .map(|candidate| judgment_source(&candidate.fingerprint))
            .collect();
        let incomparable = every_stored_judgment(&api, &artifact_id)?;
        for source in &incomparable {
            api.post_envelope(
                &["contexts", artifact_id.as_str(), "sources", "retract"],
                &json!({"source_id": source}),
            )
            .map_err(|failure| failure.into_message())?;
        }
        let unasked = incomparable
            .iter()
            .filter(|source| !asked.contains(*source))
            .count();
        if unasked > 0 {
            withdrawn = format!(
                "withdrew {unasked} incomparable judgment(s) of checks this run did not ask for\n"
            );
        }
    }
    report.push_str(&listing);
    report.push_str(&withdrawn);
    let source = format!("'{source_name}' ({context})");
    let mut stored = Tally::default();
    let mut failed = 0usize;
    let mut provider_failures_in_a_row = 0u32;
    let mut import_failure: Option<String> = None;
    for group in fresh.chunks(JUDGMENTS_PER_REQUEST) {
        let mut batches: Vec<String> = Vec::new();
        let mut judged = Tally::default();
        for candidate in group {
            match judge(&chat, candidate) {
                Ok(judgment) => {
                    provider_failures_in_a_row = 0;
                    if judgment["verdict"] == json!("apply") {
                        judged.applied += 1;
                    } else {
                        judged.dismissed += 1;
                    }
                    report.push_str(&format!(
                        "  → {} ({})\n",
                        judgment["verdict"].as_str().unwrap_or("?"),
                        judgment["action"].as_str().unwrap_or("-"),
                    ));
                    batches.push(judgment_batch(
                        &artifact_id,
                        &artifact,
                        &source,
                        candidate,
                        &judgment,
                        stored.total() == 0 && batches.is_empty(),
                    ));
                }
                Err(unjudged) => {
                    failed += 1;
                    let reason = match unjudged {
                        Unjudged::ModelAnswered(reason) => {
                            provider_failures_in_a_row = 0;
                            reason
                        }
                        Unjudged::RejectedThisInput(reason) => reason,
                        Unjudged::ProviderFailed(reason) => {
                            provider_failures_in_a_row += 1;
                            reason
                        }
                    };
                    eprintln!(
                        "consolidation: {} {} was not judged: {reason}",
                        candidate.kind, candidate.fingerprint
                    );
                    report.push_str("  → failed\n");
                    if provider_failures_in_a_row == crate::breaker::DEFAULT_THRESHOLD {
                        break;
                    }
                }
            }
        }
        if !batches.is_empty() {
            // The manifest closes every group: its presence at the
            // current stamp means the judgments before it landed, and
            // a group cut short leaves the stamp where it was.
            batches.push(manifest_batch(&artifact_id, context));
            match import_chunks(&batches)
                .iter()
                .try_for_each(|chunk| api.import(chunk))
            {
                Ok(()) => stored.add(&judged),
                Err(error) => import_failure = Some(error),
            }
        }
        if import_failure.is_some()
            || provider_failures_in_a_row == crate::breaker::DEFAULT_THRESHOLD
        {
            break;
        }
    }
    let left = fresh.len() - stored.total() - failed;
    let mut unfinished = String::new();
    if failed > 0 {
        unfinished.push_str(&format!(", {failed} failed"));
    }
    if left > 0 {
        unfinished.push_str(&format!(", {left} left unjudged"));
    }
    report.push_str(&format!(
        "judged {} ({} apply, {} dismiss), {} reused{unfinished} → '{artifact}' ({artifact_id})\n",
        stored.total(),
        stored.applied,
        stored.dismissed,
        reusable.len()
    ));
    match (import_failure, failed) {
        (Some(error), _) => Err(error),
        (None, 0) => Ok(()),
        (None, failed) if left > 0 => Err(format!(
            "stopped after the model call failed for {provider_failures_in_a_row} candidates \
             in a row; {failed} candidate(s) could not be judged and {left} were not asked \
             for — the next run asks for them again"
        )),
        (None, failed) => Err(format!(
            "{failed} candidate(s) could not be judged; the next run asks for them again"
        )),
    }
}

#[derive(Default)]
struct Tally {
    applied: usize,
    dismissed: usize,
}

impl Tally {
    fn total(&self) -> usize {
        self.applied + self.dismissed
    }

    fn add(&mut self, other: &Tally) {
        self.applied += other.applied;
        self.dismissed += other.dismissed;
    }
}

enum Unjudged {
    ModelAnswered(String),
    RejectedThisInput(String),
    ProviderFailed(String),
}

/// The server applies one `POST /import` inside a single request
/// budget (`TAGURU_REQUEST_TIMEOUT_SECS`), source file after source
/// file: 1,000 judgments in one request ran past the default 30 s
/// (issue #1326).
const IMPORT_BATCHES_PER_REQUEST: usize = 100;

const JUDGMENTS_PER_REQUEST: usize = IMPORT_BATCHES_PER_REQUEST - 1;

fn import_chunks(batches: &[String]) -> Vec<String> {
    batches
        .chunks(IMPORT_BATCHES_PER_REQUEST)
        .flat_map(crate::remote::pack_import_chunks)
        .collect()
}

fn audit_page(api: &Api, context: &str, body: &Value) -> Result<ConsolidationAudit, String> {
    let audit_value = api.post(&["contexts", context, "consolidation", "audit"], body)?;
    let audit: ConsolidationAudit = serde_json::from_value(audit_value)
        .map_err(|error| format!("unrecognized audit response: {error}"))?;
    if audit.detector != CONSOLIDATION_DETECTOR {
        return Err(format!(
            "the server's detector ({}) is not this build's ({CONSOLIDATION_DETECTOR}) — \
             fingerprints would be incomparable; upgrade whichever side is behind",
            audit.detector
        ));
    }
    Ok(audit)
}

fn list_candidates(api: &Api, context: &str, checks: &[&str]) -> Result<Vec<Candidate>, String> {
    let first = audit_page(
        api,
        context,
        &json!({"checks": checks, "limit": crate::api::MAX_MATCH_LIMIT}),
    )?;
    let mut candidates = Vec::new();
    for section in sections(&first) {
        if section.candidates.len() == section.total {
            candidates.extend(section.candidates);
        } else {
            candidates.extend(walk_section(api, context, section.kind)?);
        }
    }
    Ok(candidates)
}

fn walk_section(api: &Api, context: &str, kind: &'static str) -> Result<Vec<Candidate>, String> {
    let mut walked: Vec<Candidate> = Vec::new();
    let mut after = String::new();
    loop {
        let page = audit_page(
            api,
            context,
            &json!({
                "checks": [kind],
                "limit": crate::api::MAX_MATCH_LIMIT,
                "after": {kind: after},
            }),
        )?;
        let section = sections(&page)
            .into_iter()
            .find(|section| section.kind == kind)
            .ok_or_else(|| format!("the audit left out the {kind} check it was asked for"))?;
        let advances = section
            .candidates
            .iter()
            .try_fold(after.as_str(), |previous, candidate| {
                (candidate.fingerprint.as_str() > previous)
                    .then_some(candidate.fingerprint.as_str())
            })
            .is_some();
        if !advances {
            return Err(format!(
                "the server did not page its {kind} candidates past '{after}': {} of {} \
                 were listed and the rest cannot be reached, so nothing was judged — a \
                 server older than this client serves only a check's first page; upgrade it",
                walked.len(),
                section.total
            ));
        }
        let Some(last) = section.candidates.last() else {
            return listed_whole(kind, walked, section.total);
        };
        after = last.fingerprint.clone();
        walked.extend(section.candidates);
        if walked.len() > section.total {
            return listed_whole(kind, walked, section.total);
        }
    }
}

fn listed_whole(
    kind: &str,
    walked: Vec<Candidate>,
    total: usize,
) -> Result<Vec<Candidate>, String> {
    if walked.len() == total {
        return Ok(walked);
    }
    Err(format!(
        "the {kind} candidates changed while they were listed ({} listed, {total} \
         reported), so nothing was judged — run again",
        walked.len()
    ))
}

struct Section {
    kind: &'static str,
    total: usize,
    candidates: Vec<Candidate>,
}

/// Flattens every present section into the candidates the judge
/// walks — headline for the report, full wire shape for the prompt.
fn sections(audit: &ConsolidationAudit) -> Vec<Section> {
    let mut sections = Vec::new();
    if let Some(merge) = &audit.merge {
        let mut candidates = Vec::new();
        for pair in &merge.candidates {
            candidates.push(Candidate {
                fingerprint: pair.fingerprint.clone(),
                kind: "merge",
                headline: format!("{} ↔ {}", pair.a, pair.b),
                payload: serde_json::to_value(pair).unwrap_or_default(),
            });
        }
        sections.push(Section {
            kind: "merge",
            total: merge.total,
            candidates,
        });
    }
    if let Some(contradiction) = &audit.contradiction {
        let mut candidates = Vec::new();
        for candidate in &contradiction.candidates {
            let (fingerprint, headline) = match candidate {
                ContradictionCandidate::Objects {
                    subject,
                    label,
                    objects,
                    fingerprint,
                    ..
                } => (
                    fingerprint.clone(),
                    format!("({subject}, {label}) × {}", objects.len()),
                ),
                ContradictionCandidate::Contested {
                    subject,
                    label,
                    object,
                    fingerprint,
                    ..
                } => (fingerprint.clone(), format!("{subject} —{label}→ {object}")),
            };
            candidates.push(Candidate {
                fingerprint,
                kind: "contradiction",
                headline,
                payload: serde_json::to_value(candidate).unwrap_or_default(),
            });
        }
        sections.push(Section {
            kind: "contradiction",
            total: contradiction.total,
            candidates,
        });
    }
    if let Some(staleness) = &audit.staleness {
        let mut candidates = Vec::new();
        for stale in &staleness.candidates {
            candidates.push(Candidate {
                fingerprint: stale.fingerprint.clone(),
                kind: "staleness",
                headline: format!(
                    "{} —{}→ {} (gap {}s)",
                    stale.subject, stale.label, stale.object, stale.gap
                ),
                payload: serde_json::to_value(stale).unwrap_or_default(),
            });
        }
        sections.push(Section {
            kind: "staleness",
            total: staleness.total,
            candidates,
        });
    }
    sections
}

/// What the judgment artifact's stored manifest is to this run.
#[cfg_attr(test, derive(Debug, PartialEq))]
enum StoredManifest {
    /// No artifact, or no manifest in it yet: a first run.
    Absent,
    /// This build's manifest, with the detector it recorded.
    Current(Option<String>),
    /// A manifest an earlier format revision wrote: incomparable.
    Earlier,
}

/// Every `judgment:*` source stored in the artifact — keyset-walked
/// over `GET /contexts/{id}/sources`.
fn every_stored_judgment(api: &Api, artifact_id: &str) -> Result<Vec<String>, String> {
    let mut stored = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut query = vec![("limit", "1000")];
        if let Some(after) = &after {
            query.push(("after", after.as_str()));
        }
        let page = api.get_with_query(&["contexts", artifact_id, "sources"], &query)?;
        let ids: Vec<String> = page["entries"]
            .as_array()
            .ok_or_else(|| format!("{artifact_id}: not a taguru sources page"))?
            .iter()
            .filter_map(|entry| entry["id"].as_str().map(str::to_string))
            .collect();
        let Some(last) = ids.last().cloned() else {
            return Ok(stored);
        };
        stored.extend(ids.into_iter().filter(|id| id.starts_with("judgment:")));
        after = Some(last);
    }
}

/// The stored manifest and the set of judgment sources already stored.
fn stored_judgments(
    api: &Api,
    artifact_id: &str,
    candidates: &[Candidate],
) -> Result<(StoredManifest, BTreeSet<String>), String> {
    let mut wanted: Vec<String> = vec![MANIFEST_SOURCE.to_string()];
    wanted.extend(
        candidates
            .iter()
            .map(|candidate| judgment_source(&candidate.fingerprint)),
    );
    let mut passages = serde_json::Map::new();
    for source_ids in wanted.chunks(crate::api::MAX_INPUT_ITEMS) {
        let body = json!({ "source_ids": source_ids });
        // An id nothing answers to is a first run.
        let found = match api.post_envelope(&["contexts", artifact_id, "sources", "lookup"], &body)
        {
            Ok(result) => result,
            Err(ApiFailure::NotFound { .. }) => {
                return Ok((StoredManifest::Absent, BTreeSet::new()));
            }
            Err(ApiFailure::Other(error)) => return Err(error),
        };
        if let Some(found) = found["passages"].as_object() {
            passages.extend(found.clone());
        }
    }
    let manifest = match passages.get(MANIFEST_SOURCE).and_then(Value::as_str) {
        Some(text) => {
            let manifest: Value = serde_json::from_str(text)
                .map_err(|error| format!("the stored manifest did not parse: {error}"))?;
            match judge_manifest(&manifest).map_err(|error| {
                format!(
                    "the stored manifest is not one this build reads ({error}) — refusing \
                     to diff against it; delete the judgment context to start over"
                )
            })? {
                Stamp::Current => {
                    StoredManifest::Current(manifest["detector"].as_str().map(str::to_string))
                }
                Stamp::Earlier => StoredManifest::Earlier,
            }
        }
        None => StoredManifest::Absent,
    };
    let judged = passages
        .keys()
        .filter(|source| source.as_str() != MANIFEST_SOURCE)
        .cloned()
        .collect();
    Ok((manifest, judged))
}

/// One candidate through the LLM: strict-JSON verdict, leniently
/// unwrapped (models decorate), then re-serialized normalized so the
/// artifact stores one canonical shape.
fn judge(chat: &crate::extract::ChatClient, candidate: &Candidate) -> Result<Value, Unjudged> {
    let system = "You judge one consolidation candidate of a knowledge graph: is it a \
                  real problem worth acting on, or benign? Answer STRICT JSON only, no \
                  prose around it: {\"verdict\": \"apply\" | \"dismiss\", \"action\": \
                  \"<for apply: the concrete write to make — an alias, a retraction, a \
                  negative-weight assertion, or a re-import under one canonical \
                  spelling; for dismiss: why it is benign>\", \"rationale\": \"<one or \
                  two sentences, in the language of the evidence>\"}. Never propose \
                  automatic changes beyond those write kinds.";
    let user = format!(
        "Candidate kind: {}. Evidence, exactly as the audit reported it:\n{}",
        candidate.kind,
        serde_json::to_string_pretty(&candidate.payload).unwrap_or_default(),
    );
    let response = chat
        .complete(
            &[
                json!({"role": "system", "content": system}),
                json!({"role": "user", "content": user}),
            ],
            &crate::extract::RequestOptions::default(),
        )
        .map_err(|error| {
            if error
                .unretried_status
                .is_some_and(crate::breaker::rejects_this_input)
            {
                Unjudged::RejectedThisInput(error.into())
            } else {
                Unjudged::ProviderFailed(error.into())
            }
        })?;
    parse_judgment(&response.content).ok_or_else(|| {
        Unjudged::ModelAnswered(format!(
            "the model's judgment for {} was not the required JSON shape: {}",
            candidate.headline,
            response.content.trim()
        ))
    })
}

/// Pulls the judgment object out of a model reply that may decorate it
/// (code fences, prose): first `{` to last `}`, parsed, `verdict`
/// validated. `None` when nothing usable is inside.
fn parse_judgment(content: &str) -> Option<Value> {
    let start = content.find('{')?;
    let end = content.rfind('}')?;
    // A reply like "} judged {" finds both delimiters in the wrong
    // order; the LLM is outside the trust boundary, so this input is
    // real, and slicing it would panic.
    let body = content.get(start..=end)?;
    let parsed: Value = serde_json::from_str(body).ok()?;
    match parsed["verdict"].as_str() {
        Some("apply") | Some("dismiss") => Some(json!({
            "verdict": parsed["verdict"],
            "action": parsed["action"].as_str().unwrap_or(""),
            "rationale": parsed["rationale"].as_str().unwrap_or(""),
        })),
        _ => None,
    }
}

/// One judgment as one import batch: retract-then-apply idempotent,
/// the passage carrying the normalized judgment JSON, one association
/// recording the verdict so the artifact is queryable as a graph too.
/// Only the run's FIRST batch carries the create block (`create:
/// true`) — the `taguru communities` pattern: create is consumed only
/// when the artifact `context` does not exist yet, so repeating it on
/// every batch was pure payload (issue #752).
fn judgment_batch(
    artifact_id: &str,
    artifact_name: &str,
    context: &str,
    candidate: &Candidate,
    judgment: &Value,
    create: bool,
) -> String {
    let source = judgment_source(&candidate.fingerprint);
    let text = json!({
        "kind": candidate.kind,
        "candidate": candidate.headline,
        "judgment": judgment,
        "evidence": candidate.payload,
    });
    let description = create.then(|| {
        format!("Consolidation judgments for {context} (ADR 0012); derived, safe to delete")
    });
    let header = crate::format::source_header_line(
        &source,
        artifact_id,
        description
            .as_deref()
            .map(|description| crate::format::HeaderCreate {
                name: artifact_name,
                description,
            }),
    );
    let association = json!({
        "subject": judgment_subject(candidate),
        "label": judgment["verdict"],
        "object": candidate.kind,
        "weight": 1.0,
    });
    let passage = json!({"passage": text.to_string()});
    format!("{header}\n{association}\n{passage}")
}

/// The association subject for `candidate`: its headline, cut to the
/// import's name cap. A merge pair of two long names (or a long
/// contradiction triple) builds a headline past `MAX_NAME_BYTES`, and
/// the import refused the whole batch — after the LLM judgment was
/// already paid for. The cut lands on a char boundary and ends with
/// the candidate's fingerprint, so the subject stays stable across
/// reruns and distinct per candidate; the full headline still rides
/// in the passage's `candidate` field.
fn judgment_subject(candidate: &Candidate) -> String {
    let headline = &candidate.headline;
    if headline.len() <= crate::api::MAX_NAME_BYTES {
        return headline.clone();
    }
    let suffix = format!(" … #{}", candidate.fingerprint);
    let room = crate::api::MAX_NAME_BYTES.saturating_sub(suffix.len());
    format!(
        "{}{suffix}",
        &headline[..headline.floor_char_boundary(room)]
    )
}

/// What a stored manifest's stamp says it is.
#[cfg_attr(test, derive(Debug, PartialEq))]
enum Stamp {
    /// This build's revision (or no `version`, which reads as it).
    Current,
    /// Written by an earlier format revision: typed and stamped with
    /// one of [`crate::format::EARLIER_VERSIONS`], or the v0.9.7
    /// release's untyped `taguru_consolidation` record.
    Earlier,
}

/// Judges a stored manifest's `type` and `version` (ADR 0042). A
/// `version` that is present must be a string — `null` and numbers are
/// values, not the omission the column allows — and must be this
/// build's own or an earlier revision's; an absent one reads as this
/// build's. Anything else — another `type`, a newer revision, an
/// untyped record that is not v0.9.7's — is refused.
fn judge_manifest(manifest: &Value) -> Result<Stamp, String> {
    if manifest.get("type").is_none() && manifest.get("taguru_consolidation").is_some() {
        return Ok(Stamp::Earlier);
    }
    crate::format::check_type(manifest.get("type").and_then(Value::as_str), MANIFEST_TYPE)?;
    match manifest.get("version") {
        None => crate::format::check_version(None).map(|()| Stamp::Current),
        Some(Value::String(version)) if crate::format::is_earlier_version(version) => {
            Ok(Stamp::Earlier)
        }
        Some(Value::String(version)) => {
            crate::format::check_version(Some(version)).map(|()| Stamp::Current)
        }
        Some(other) => Err(format!("version {other} is not a string")),
    }
}

/// The manifest batch — written LAST in a group of judgments so its
/// stamp attests the judgments before it, never a torn group. No
/// create block: at least one judgment batch of the same group always
/// lands before it, so the artifact `context` exists by then.
fn manifest_batch(artifact_id: &str, context_id: &str) -> String {
    let header = crate::format::source_header_line(MANIFEST_SOURCE, artifact_id, None);
    let manifest = json!({
        "type": MANIFEST_TYPE,
        "version": crate::format::FORMAT_VERSION,
        "detector": CONSOLIDATION_DETECTOR,
        "context_id": context_id,
    });
    let passage = json!({"passage": manifest.to_string()});
    format!("{header}\n{passage}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_judgment_unwraps_decorated_replies_and_refuses_junk() {
        let fenced = "```json\n{\"verdict\": \"apply\", \"action\": \"alias b → a\", \
                      \"rationale\": \"同一の蔵\"}\n```";
        let parsed = parse_judgment(fenced).unwrap();
        assert_eq!(parsed["verdict"], "apply");
        assert_eq!(parsed["action"], "alias b → a");

        let dismissed = parse_judgment("{\"verdict\": \"dismiss\", \"action\": \"benign\"}");
        assert_eq!(dismissed.unwrap()["verdict"], "dismiss");

        assert!(parse_judgment("no json here").is_none());
        assert!(
            parse_judgment("} 判定できません {").is_none(),
            "reversed delimiters must answer None, never panic"
        );
        assert!(
            parse_judgment("{\"verdict\": \"maybe\"}").is_none(),
            "an unknown verdict is junk, not a judgment"
        );
    }

    /// SHOULD-FIX 3: a manifest an earlier format revision wrote is
    /// incomparable (every candidate re-judges), not a refusal; this
    /// build's reads as current; anything else still refuses.
    #[test]
    fn an_earlier_revisions_manifest_is_incomparable_not_refused() {
        for version in crate::format::EARLIER_VERSIONS {
            let manifest = json!({"type": MANIFEST_TYPE, "version": version,
                                  "detector": CONSOLIDATION_DETECTOR, "context_id": "c"});
            assert_eq!(judge_manifest(&manifest), Ok(Stamp::Earlier), "{version}");
        }
        let v097 = json!({"taguru_consolidation": 1, "detector": "consolidation/1",
                          "context": "sake"});
        assert_eq!(judge_manifest(&v097), Ok(Stamp::Earlier));
        let current = json!({"type": MANIFEST_TYPE, "version": crate::format::FORMAT_VERSION});
        assert_eq!(judge_manifest(&current), Ok(Stamp::Current));
        assert_eq!(
            judge_manifest(&json!({"type": MANIFEST_TYPE})),
            Ok(Stamp::Current)
        );
        assert!(judge_manifest(&json!({"type": MANIFEST_TYPE, "version": "2099-01-01"})).is_err());
        assert!(judge_manifest(&json!({"consolidation": 1})).is_err());
        assert!(
            judge_manifest(&json!({"type": "communities_manifest", "version": "2026-10-01"}))
                .is_err()
        );
    }

    /// A merge of two long multibyte names builds a headline past the
    /// import's name cap; the association subject must fit it (on a
    /// char boundary, fingerprint-suffixed) while the passage keeps
    /// the full headline. A short headline passes through untouched.
    #[test]
    fn an_overlong_headline_is_cut_to_the_name_cap_in_the_subject() {
        let name = "青嶺酒造".repeat(60); // 720 bytes
        let candidate = Candidate {
            fingerprint: "00ff".into(),
            kind: "merge",
            headline: format!("{name} ↔ {name}"),
            payload: json!({}),
        };
        assert!(candidate.headline.len() > crate::api::MAX_NAME_BYTES);
        let batch = judgment_batch(
            "a",
            "n",
            "c",
            &candidate,
            &json!({"verdict": "apply"}),
            false,
        );
        let lines: Vec<&str> = batch.lines().collect();
        let association: Value = serde_json::from_str(lines[1]).unwrap();
        let subject = association["subject"].as_str().unwrap();
        assert!(
            subject.len() <= crate::api::MAX_NAME_BYTES,
            "{} bytes",
            subject.len()
        );
        assert!(
            subject.starts_with("青嶺酒造") && subject.ends_with(" … #00ff"),
            "{subject}"
        );
        let passage: Value = serde_json::from_str(lines[2]).unwrap();
        let stored: Value = serde_json::from_str(passage["passage"].as_str().unwrap()).unwrap();
        assert_eq!(stored["candidate"], candidate.headline);

        let short = Candidate {
            headline: "a ↔ b".into(),
            ..candidate
        };
        assert_eq!(judgment_subject(&short), "a ↔ b");
    }

    #[test]
    fn import_requests_are_bounded_by_batch_count_and_keep_their_order() {
        let batches: Vec<String> = (0..250).map(|n| format!("batch-{n}")).collect();
        let chunks = import_chunks(&batches);
        let sizes: Vec<usize> = chunks.iter().map(|chunk| chunk.lines().count()).collect();
        assert_eq!(sizes, [100, 100, 50]);
        assert_eq!(chunks.join("\n"), batches.join("\n"));

        let exact: Vec<String> = (0..100).map(|n| format!("batch-{n}")).collect();
        assert_eq!(import_chunks(&exact).len(), 1);
        assert!(import_chunks(&[]).is_empty());
    }

    #[test]
    fn batches_are_import_streams_with_the_manifest_shape() {
        let candidate = Candidate {
            fingerprint: "00ff".into(),
            kind: "merge",
            headline: "a ↔ b".into(),
            payload: json!({"a": "a", "b": "b"}),
        };
        let batch = judgment_batch(
            "9f1d6a52-2b74-4c0e-a1c3-5e8b7d4f6a20",
            "sake::consolidation",
            "'sake' (3b1c6e0a-aaaa-4bbb-8ccc-0000000000aa)",
            &candidate,
            &json!({"verdict": "apply", "action": "alias", "rationale": "同一"}),
            true,
        );
        let lines: Vec<&str> = batch.lines().collect();
        assert_eq!(lines.len(), 3, "header + association + passage");
        let header: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(header["type"], "source");
        assert_eq!(header["id"], "judgment:00ff");
        assert!(
            header["create"]["description"].is_string(),
            "the run's first batch carries the create block: {header}"
        );

        let later = judgment_batch(
            "9f1d6a52-2b74-4c0e-a1c3-5e8b7d4f6a20",
            "sake::consolidation",
            "sake",
            &candidate,
            &json!({"verdict": "apply", "action": "alias", "rationale": "同一"}),
            false,
        );
        let header: Value = serde_json::from_str(later.lines().next().unwrap()).unwrap();
        assert!(
            header.get("create").is_none(),
            "create rides the first batch only (issue #752): {header}"
        );

        let manifest = manifest_batch("sake::consolidation", "sake");
        let header: Value = serde_json::from_str(manifest.lines().next().unwrap()).unwrap();
        assert!(
            header.get("create").is_none(),
            "a judgment batch always precedes the manifest: {header}"
        );
        let passage: Value = serde_json::from_str(manifest.lines().nth(1).unwrap()).unwrap();
        let stored: Value = serde_json::from_str(passage["passage"].as_str().unwrap()).unwrap();
        assert_eq!(stored["type"], "consolidation_manifest");
        assert_eq!(stored["version"], crate::format::FORMAT_VERSION);
        assert_eq!(stored["detector"], CONSOLIDATION_DETECTOR);
    }
}
