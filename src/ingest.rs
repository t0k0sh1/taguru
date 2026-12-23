//! `taguru import`: offline batch ingestion — the bulk/initial-load
//! path that the REST API is the wrong tool for. A batch file is JSON
//! Lines: one header naming the `context` and the source, then
//! association / alias / passage lines (the same shapes the HTTP
//! endpoints accept, minus per-line sources — the header's source is
//! stamped on every line, see below).
//!
//! One file states one source's COMPLETE truth: applying it first
//! retracts the source, then adds the file's facts, so re-importing a
//! file is idempotent and importing a revised one is the same
//! differential sync agents do live (`retract_source` → re-ingest).
//! That contract is why association lines may not carry their own
//! source: a source the header does not name would survive the
//! retraction and double on every re-import.
//!
//! Validation is a separate pass: every file parses completely (and
//! the set of files is checked for two files claiming one source)
//! before anything applies. Apply-stage failures cannot all be
//! pre-checked (capacity, disk); those are reported per file and the
//! remaining files still run — every file is one source, independent
//! by construction, and a partially applied one heals on re-import.
//! Until that re-import (or a retraction), the batch-open marker
//! written around every apply keeps the tear visible: boot and
//! `taguru inspect` name the source, however the batch stopped short
//! (see [`apply_batch`]).
//!
//! The writes go through the same registry every server write goes
//! through — WAL-staged, budget-enforced, flushed — and the data
//! directory lock makes the server/import conflict a refusal instead
//! of a corruption.
//!
//! The same contract is served live as `POST /import` (one request =
//! one batch file), so bulk loads reach a running server without a
//! downtime window; [`parse_batch`] and [`apply_batch`] are that
//! endpoint's core too, which is what keeps the two entrances from
//! drifting apart.
//!
//! Beside batches, a stream may carry GROUP records: one
//! `group` line states one `group`'s complete truth (name,
//! description, member `contexts`, child `groups`) the way one batch
//! states one source's. Applying one is a create-or-replace of the
//! whole record — never a delta — so re-importing stays idempotent.
//! `groups` apply AFTER every batch of the run (one CLI invocation, one
//! `POST /import` body), whatever file or position carried them, so a
//! `group` and the member `contexts` it names can travel together in any
//! order; a member that still does not exist at that point refuses
//! the whole `group` set, with every batch already durably landed.
//!
//! Split into submodules by concern: `local` runs the offline
//! (non-`--url`) apply path, `remote` runs `import --url`'s chunked
//! wire path, `model` is the batch/stream data model and JSONL line
//! parser, `legacy` reads the v0.9.7 release's export records and
//! settles their names on ids (ADR 0057), `rejection` predicts and applies pre-write refusals
//! ([`apply_batch`]/[`preview_batch`]), `schema_apply` installs a
//! parsed `schema` record, and `report` formats the CLI's
//! per-batch line and sets up logging. This hub keeps the `run`
//! dispatcher, the format-version constants, and the shared surface
//! `src/api/import.rs`, `extract.rs`, `compact.rs`, `export.rs`, and
//! the router consume via `crate::ingest::`, re-exported unchanged.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use taguru::context::{AliasError, Context};
use taguru::deadline::Deadline;

use crate::api::{
    MAX_ASSOCIATION_WEIGHT, MAX_ASSOCIATIONS_PER_REQUEST, MAX_CONTEXT_NAME_BYTES,
    MAX_DESCRIPTION_BYTES, MAX_NAME_BYTES,
};
use crate::env::DEFAULT_MAX_BODY_BYTES;
use crate::groups::{MAX_GROUP_MEMBERS, StoredGroup};
use crate::registry::{AccessError, AppState, AssocOp, ContextMeta, CreateError, QuotaGate};
use crate::remote::{Api, ImportFailure};
use crate::schema;

#[path = "ingest/legacy.rs"]
mod legacy;
#[path = "ingest/local.rs"]
mod local;
#[path = "ingest/model.rs"]
mod model;
#[path = "ingest/rejection.rs"]
mod rejection;
#[path = "ingest/remote.rs"]
mod remote;
#[path = "ingest/report.rs"]
mod report;
#[path = "ingest/schema_apply.rs"]
mod schema_apply;
#[path = "ingest/sensitive_gate.rs"]
mod sensitive_gate;
#[path = "ingest/tests.rs"]
#[cfg(test)]
mod tests;

use local::{
    duplicate_group_message, duplicate_schema_message, duplicate_source_message, run_local,
};
use remote::{expand, run_remote};
#[cfg(test)]
use remote::{never_sent_lines, refusal_issue_lines};
use report::report;
use sensitive_gate::{
    FailedGroup, masked, masked_if, refused_batch_message, refused_error, refused_group,
    sensitive_hits,
};

pub(crate) use legacy::{LegacyRefusal, is_legacy_stream, resolve_legacy};
pub(crate) use model::{
    Batch, ParsedStream, parse_any_stream, parse_batch, parse_stream, split_batches,
};
pub(crate) use rejection::{
    AliasRejection, Applied, ApplyRefusal, PreviewSeeds, apply_batch, preview_batch,
};
pub(crate) use report::init_logging;
pub(crate) use schema_apply::{SchemaApplyError, apply_schema_record};

// Test-only cross-submodule access: production code never names these
// at the hub level (each is private to the one submodule that both
// defines and calls it), but the unified test module (`tests.rs`,
// `use super::*;`) exercises them across the split the same way the
// single pre-split file's inline tests did.
#[cfg(test)]
use model::MAX_LINE_BYTES;
#[cfg(test)]
use rejection::AliasNamespace;
#[cfg(test)]
use remote::{Chunk, Unit, UnitKind, oversized_unit_message, pack_chunks};
#[cfg(test)]
use sensitive_gate::SensitiveHit;

const USAGE: &str = "\
usage: taguru import [--dry-run] [--no-embed] [--json] [--config FILE]
                      [--refuse-sensitive [--redact-rules FILE]] [--url URL]
                      FILE|DIR...

Applies JSONL source files to TAGURU_DATA_DIR offline (the server must
not be running — the directory lock enforces it), or to a RUNNING
server with --url. One source file = one source's complete truth:
import retracts the source, then applies its file, so re-importing
is idempotent. A file carries one source or a whole stream of them (each
header line, the one whose `type` is `source`, starts the next) —
`taguru export` writes such streams. A `schema` line states one
context's whole schema document (ADR 0009 §13); it installs AFTER every
source, BEFORE any group, so a schema record can name a context a source
of the same stream just created. A `group` line states one group's complete
truth the same way; groups restore AFTER every source and schema of
the run (create-or-replace of the whole record), so group files
re-apply in any order. A directory expands to its *.jsonl files,
sorted by name. Format: docs/import.html.

A v0.9.7 export (`taguru_batch` headers naming contexts, name-keyed
`taguru_schema`/`taguru_group` records) is read as migration input
(ADR 0057): its names settle on ids against TAGURU_DATA_DIR before
anything applies. A name one context (or group) carries reuses its id,
an absent one is minted, and a name several carry is refused. --url
does not read it. See docs/import.html#upgrading-from-0-9-7.

  --dry-run    validate every file and report; touch nothing (with
               --url, sends every request with ?dry_run=true instead)
  --no-embed   skip the embedding refresh TAGURU_EMBED_URL would enable
               (offline only — combined with --url this is a usage
               error, since the server's own configuration decides
               once the request lands there)
  --config F   read KEY=VALUE environment from F (same dialect as serve)
  --refuse-sensitive
               refuse any source file whose id, create name or
               description, passage, association subject/label/object,
               alias spelling, question text, section label, locator,
               tag, or annotation body matches the sensitive-content
               rules `extract --redact` masks with, and any group
               record whose name or description does
               (ADR 0038; every rule of both groups). The source file is
               named by path (batches[3].passage, batches[3]
               .associations[7].object) and rule — never by the matched
               text — and skipped; the rest of the file still applies,
               offline and with --url alike (nothing of a refused source file
               is sent). Import never rewrites content: the fix is to
               re-extract with --redact, or to edit the source file. Exit 1
               when any source file was refused
  --redact-rules FILE
               with --refuse-sensitive: your own rules on top of the
               built-ins, the same file extract --redact-rules takes
               (one `name<TAB>regex` per line); a bad line is a usage
               error naming it. Without --refuse-sensitive this is a
               usage error — a rules file that judges nothing is a
               misconfiguration, not a no-op

  --url URL    import into a RUNNING server instead of TAGURU_DATA_DIR
               directly: POST /import, one request per slice of the
               input. The input is split on source boundaries only —
               never mid-source — into requests under the server's body
               cap (TAGURU_MAX_BODY_BYTES, 8 MiB by default), starting at
               a 4 MiB budget and halved (never crossing a source
               boundary) and resent on a 413. A single source file that
               alone exceeds the cap is a hard error naming the
               source: raise TAGURU_MAX_BODY_BYTES on the server, or
               split that source's content upstream of import. A lost
               connection names which request landed and points at
               --dry-run to confirm before resuming — nothing past
               that is retried automatically (import's
               retract-then-apply contract makes any resend exact).
               Auth rides TAGURU_API_TOKEN (or the first name:token
               entry of TAGURU_API_TOKENS), the admin role the server
               requires. In CI, name the target per invocation:
                 taguru import --url \"$TAGURU_URL\" backups/
  --json       one JSON document instead of per-file lines: {dry_run,
               batches: [...], schemas: [...], groups: [...]} — the
               same shape POST /import answers with (schemas/groups
               omitted when empty). With --url, every field is exact
               (the server previews with the same code path a real
               apply runs). Offline, a real (non-dry-run) run is exact
               the same way; offline --dry-run cannot open the data
               directory without the lock a running import would need,
               so its source counts are read straight from each file
               (created/retracted, annotations_stored and the *_dropped
               fields all report 0/false) and its schemas/groups arrays
               are always empty — a preview, not the server's exact one. Every exit path
               prints exactly one document, failures included: validation
               refusing every file, the
               registry refusing to boot, and a remote transport error
               or a server-refused request each add a top-level 'error'
               string beside whatever sources/groups already landed; a
               source file refused mid-run (offline only) is named under a
               failed_batches array instead of batches, since there is
               no successful outcome to report for it; a group record
               --refuse-sensitive refused is named under failed_groups.
";

/// Passage cap, shared by every entrance that stores one: an import
/// line, `POST /contexts/{id}/sources` (which enforces it on top of
/// `TAGURU_MAX_BODY_BYTES`, 8 MiB by default — an operator who raises
/// the body cap must not thereby store a passage its own export →
/// import could not restore), and extract, which caps whole documents
/// here too — a document over it could not ride as a passage.
pub(crate) const MAX_PASSAGE_BYTES: usize = 8 * 1024 * 1024;

pub fn run(args: &[String]) -> i32 {
    let mut dry_run = false;
    let mut no_embed = false;
    let mut as_json = false;
    let mut refuse_sensitive = false;
    let mut redact_rules: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut url: Option<String> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print!("{USAGE}");
                return 0;
            }
            "--dry-run" => dry_run = true,
            "--no-embed" => no_embed = true,
            "--json" => as_json = true,
            "--refuse-sensitive" => refuse_sensitive = true,
            "--redact-rules" => match rest.next() {
                Some(path) if redact_rules.is_none() => redact_rules = Some(PathBuf::from(path)),
                // A second file would silently replace the first —
                // a weaker gate than the operator wrote, refused like
                // extract refuses it.
                Some(_) => {
                    return crate::config::subcommand_usage_error(
                        "import",
                        "--redact-rules given twice",
                    );
                }
                None => {
                    return crate::config::subcommand_usage_error(
                        "import",
                        "--redact-rules needs a file path",
                    );
                }
            },
            "--config" => match rest.next() {
                Some(path) => config = Some(PathBuf::from(path)),
                None => {
                    return crate::config::subcommand_usage_error(
                        "import",
                        "--config needs a file path",
                    );
                }
            },
            // Trailing '/' trimmed the same way export/compact/calibrate/
            // communities already do — a joined path segment must not
            // double up.
            "--url" => match rest.next() {
                Some(value) => url = Some(value.trim_end_matches('/').to_string()),
                None => {
                    return crate::config::subcommand_usage_error(
                        "import",
                        "--url needs a server URL",
                    );
                }
            },
            other if other.starts_with('-') => {
                return crate::config::subcommand_usage_error(
                    "import",
                    &format!("unknown flag '{other}'"),
                );
            }
            path => paths.push(path.to_string()),
        }
    }
    if paths.is_empty() {
        eprint!("{USAGE}");
        return 2;
    }
    // ADR 0002 §5: a flag that only makes sense offline, combined with
    // --url, is a usage error rather than a silent no-op — the
    // server's own embedding configuration decides once the request
    // lands there, so --no-embed has nothing left to control remotely.
    if no_embed && url.is_some() {
        return crate::config::subcommand_usage_error(
            "import",
            "--no-embed cannot be combined with --url — the server's own embedding \
             configuration decides",
        );
    }
    // TAGURU_CONFIG fallback (issue #248 item 2): --config wins, but a
    // deployment file baked in via the environment still applies when
    // it's absent — the same priority serve/health/calibrate/
    // communities/evaluate/restore already give it.
    let config = config.or_else(|| std::env::var("TAGURU_CONFIG").ok().map(PathBuf::from));
    // SAFETY (same contract as serve): applied while the process is
    // still single-threaded — import never starts a runtime at all.
    // Loaded before the --url dispatch below, too: a config file is
    // the usual place a deployment's TAGURU_API_TOKEN lives, and
    // Api::new reads the bearer from the environment at construction.
    if let Some(path) = &config {
        crate::config::load_config(path);
    }

    let files = match expand(&paths) {
        Ok(files) => files,
        Err(message) => return crate::config::subcommand_usage_error("import", &message),
    };

    // ADR 0038 §3.4: the gate's rules, built once — the built-ins of
    // both groups, the same set `extract --redact` (no group) masks
    // with.
    let sensitive_rules = match (refuse_sensitive, redact_rules) {
        (false, None) => None,
        (false, Some(_)) => {
            return crate::config::subcommand_usage_error(
                "import",
                "--redact-rules needs --refuse-sensitive — a rules file that judges nothing \
                 would be a silent no-op",
            );
        }
        (true, None) => Some(crate::sensitive::RuleSet::builtin(
            crate::sensitive::Groups::BOTH,
        )),
        // The user's rules join the built-ins the way `extract
        // --redact-rules` reads them (#884): the same file, the same
        // refusals, before any batch is read.
        (true, Some(path)) => {
            match crate::sensitive::RuleSet::builtin_with_file(
                crate::sensitive::Groups::BOTH,
                &path,
            ) {
                Ok(rules) => Some(rules),
                Err(message) => {
                    return crate::config::subcommand_usage_error("import", &message);
                }
            }
        }
    };
    match url {
        // ADR 0002 §5/§6: `--url` is the only way `import` goes
        // remote — no positional URL argument, no TAGURU_URL or
        // default_base_url() fallback the way `health`/`calibrate`/
        // `communities` have one. Absent, this is exactly the local
        // path that ran before this flag existed.
        Some(base) => run_remote(&base, &files, dry_run, as_json, sensitive_rules.as_ref()),
        None => run_local(&files, dry_run, no_embed, as_json, sensitive_rules.as_ref()),
    }
}
