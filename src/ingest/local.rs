//! The local/offline apply path: `taguru import` (no `--url`) writes
//! straight into `TAGURU_DATA_DIR`, validating every file up front
//! (Pass 1) before applying any of them (Pass 2) — see the hub's own
//! module doc for the two-pass contract this mirrors from `run_remote`.

use super::legacy::{LegacyGroup, LegacyStream, share_creates};
use super::model::Stream;
use super::*;

/// Ops applied between mid-run flushes. Import batches can dwarf any
/// live traffic; flushing every so often keeps each `context`'s WAL far
/// from `TAGURU_WAL_MAX_BYTES` (past which writes are refused).
const FLUSH_EVERY_OPS: usize = 100_000;

/// Pass 1's tally: every claim admitted so far, keyed by id, and the
/// sources the sensitive gate refused. A current-format file is
/// admitted as it is read; a v0.9.7 one once its names are settled on
/// ids, after the boot that settling needs (ADR 0057) — so its claims
/// are checked against every earlier file's by id all the same.
#[derive(Default)]
struct Admission<'a> {
    batches: Vec<(&'a PathBuf, Batch)>,
    schemas: Vec<(&'a PathBuf, String, schema::InstalledSchema)>,
    groups: Vec<(&'a PathBuf, StoredGroup)>,
    // ADR 0038 §3.4: batches the gate refused — named on stderr as
    // they are met, skipped (the rest of their file still applies),
    // and reported under `failed_batches` with the exit code.
    refused: Vec<FailedBatch>,
    refused_groups: Vec<FailedGroup>,
    // Keyed claims → the file that made them (#863): a later file's
    // duplicate is refused naming the earlier file, not just "an
    // earlier file".
    owners: HashMap<(String, String), PathBuf>,
    schema_owners: HashMap<String, PathBuf>,
    group_owners: HashMap<String, PathBuf>,
}

impl<'a> Admission<'a> {
    /// Admits one parsed file's batches, schemas and groups; `true`
    /// when the file conflicts with an earlier one (the run then
    /// refuses whole). A stream file can carry several batches,
    /// schemas, or groups, so it can trip several of the checks below;
    /// the caller counts files, not events.
    fn admit(
        &mut self,
        path: &'a PathBuf,
        stream: Stream,
        sensitive_rules: Option<&crate::sensitive::RuleSet>,
    ) -> bool {
        let mut file_broken = false;
        for (index, batch) in stream.batches.into_iter().enumerate() {
            if let Some(earlier) = self
                .owners
                .get(&(batch.context_id.clone(), batch.source.clone()))
            {
                eprintln!(
                    "taguru: import: {}: {}",
                    path.display(),
                    duplicate_source_message(
                        &masked_if(batch.label(), sensitive_rules),
                        &masked_if(&batch.source, sensitive_rules),
                        earlier
                    )
                );
                file_broken = true;
                continue;
            }
            self.owners.insert(
                (batch.context_id.clone(), batch.source.clone()),
                path.clone(),
            );
            if gate_refuses(
                path,
                index,
                batch.label(),
                &batch,
                sensitive_rules,
                &mut self.refused,
            ) {
                continue;
            }
            self.batches.push((path, batch));
        }
        for (context, installed) in stream.schemas {
            if let Some(earlier) = self.schema_owners.get(&context) {
                eprintln!(
                    "taguru: import: {}: {}",
                    path.display(),
                    duplicate_schema_message(&context, earlier)
                );
                file_broken = true;
                continue;
            }
            self.schema_owners.insert(context.clone(), path.clone());
            self.schemas.push((path, context, installed));
        }
        for (index, record) in stream.groups.into_iter().enumerate() {
            if let Some(earlier) = self.group_owners.get(&record.id) {
                eprintln!(
                    "taguru: import: {}: {}",
                    path.display(),
                    duplicate_group_message(&record.id, earlier)
                );
                file_broken = true;
                continue;
            }
            self.group_owners.insert(record.id.clone(), path.clone());
            if let Some(refused) = refused_group(
                path,
                index,
                &record.id,
                &record.name,
                &record.description,
                sensitive_rules,
            ) {
                self.refused_groups.push(refused);
                continue;
            }
            self.groups.push((path, record));
        }
        file_broken
    }
}

/// ADR 0038 §3.4's gate over one batch: `true` (and the refusal named
/// on stderr and recorded) when the batch carries sensitive content.
fn gate_refuses(
    path: &Path,
    index: usize,
    context: &str,
    batch: &Batch,
    sensitive_rules: Option<&crate::sensitive::RuleSet>,
    refused: &mut Vec<FailedBatch>,
) -> bool {
    let Some(rules) = sensitive_rules else {
        return false;
    };
    let hits = sensitive_hits(batch, index, rules);
    if hits.is_empty() {
        return false;
    }
    for hit in &hits {
        eprintln!("taguru: import: {}: {}", path.display(), hit.text());
    }
    eprintln!(
        "taguru: import: {}: {}",
        path.display(),
        refused_batch_message(index, context, batch, rules)
    );
    refused.push(FailedBatch {
        context_id: batch.context_id.clone(),
        source_id: masked(&batch.source, rules),
        error: refused_error(&hits),
    });
    true
}

/// The cross-file duplicate checks for v0.9.7 files (ADR 0057), keyed
/// by name the way those files address everything — run in Pass 1, so
/// a conflict among them refuses before the boot. Once their names
/// are settled, [`Admission::admit`] checks them by id again, against
/// the current-format files too.
#[derive(Default)]
struct LegacyClaims {
    owners: HashMap<(String, String), PathBuf>,
    schema_owners: HashMap<String, PathBuf>,
    group_owners: HashMap<String, PathBuf>,
}

impl LegacyClaims {
    fn conflicts(
        &mut self,
        path: &Path,
        stream: &LegacyStream,
        sensitive_rules: Option<&crate::sensitive::RuleSet>,
    ) -> bool {
        let mut file_broken = false;
        for (name, batch) in &stream.batches {
            let key = (name.clone(), batch.source.clone());
            if let Some(earlier) = self.owners.get(&key) {
                eprintln!(
                    "taguru: import: {}: {}",
                    path.display(),
                    duplicate_source_message(
                        &masked_if(name, sensitive_rules),
                        &masked_if(&batch.source, sensitive_rules),
                        earlier
                    )
                );
                file_broken = true;
            } else {
                self.owners.insert(key, path.to_path_buf());
            }
        }
        for (name, _) in &stream.schemas {
            if let Some(earlier) = self.schema_owners.get(name) {
                eprintln!(
                    "taguru: import: {}: {}",
                    path.display(),
                    duplicate_schema_message(&masked_if(name, sensitive_rules), earlier)
                );
                file_broken = true;
            } else {
                self.schema_owners.insert(name.clone(), path.to_path_buf());
            }
        }
        for record in &stream.groups {
            if let Some(earlier) = self.group_owners.get(&record.name) {
                eprintln!(
                    "taguru: import: {}: {}",
                    path.display(),
                    duplicate_group_message(&masked_if(&record.name, sensitive_rules), earlier)
                );
                file_broken = true;
            } else {
                self.group_owners
                    .insert(record.name.clone(), path.to_path_buf());
            }
        }
        file_broken
    }
}

pub(super) fn run_local(
    files: &[PathBuf],
    dry_run: bool,
    no_embed: bool,
    as_json: bool,
    sensitive_rules: Option<&crate::sensitive::RuleSet>,
) -> i32 {
    // Pass 1 — every file parses, or nothing applies. Apply-stage
    // refusals can strand a half-written source; a malformed line is
    // knowable up front, so it must never cost a write. A file may
    // carry one batch or a whole stream (`taguru export` output);
    // either way each batch stands alone from here on.
    let mut admission = Admission::default();
    // v0.9.7 files (ADR 0057), held until the boot settles their names.
    let mut legacy: Vec<(&PathBuf, LegacyStream)> = Vec::new();
    let mut legacy_claims = LegacyClaims::default();
    let mut broken = 0;
    for path in files {
        let parsed = fs::File::open(path)
            .map_err(|error| error.to_string())
            .and_then(|file| parse_any_stream(std::io::BufReader::new(file)));
        // `broken` counts files, not events: one file's several
        // conflicts still add only 1.
        let file_broken = match parsed {
            Ok(ParsedStream::Current(stream)) => admission.admit(path, stream, sensitive_rules),
            Ok(ParsedStream::Legacy(stream)) => {
                let conflicts = legacy_claims.conflicts(path, &stream, sensitive_rules);
                legacy.push((path, stream));
                conflicts
            }
            Err(message) => {
                eprintln!("taguru: import: {}: {message}", path.display());
                true
            }
        };
        if file_broken {
            broken += 1;
        }
    }
    if broken > 0 {
        let message = format!(
            "{broken} of {} file(s) refused during validation; nothing was applied",
            files.len()
        );
        eprintln!("taguru: import: {message}");
        if as_json {
            // The gate's refusals were judged before this failure and
            // stay in the document — a run that ends early still says
            // everything it learned (never silence).
            print_import_json(
                dry_run,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                admission.refused,
                admission.refused_groups,
                Some(message),
            );
        }
        return 1;
    }

    if dry_run {
        return dry_run_report(admission, legacy, as_json, sensitive_rules);
    }

    // Registry warnings (WAL replay notes, load errors) must reach the
    // operator; stdout stays reserved for the report lines.
    init_logging();
    let embedder = if no_embed {
        None
    } else {
        // A fresh, never-raised flag: the import runs one command to
        // completion, with no graceful drain to unblock.
        crate::embedding::provider_from_env(crate::embedding::ShutdownFlag::default())
    };
    // The same knobs serve boots with — one reading for both entrances
    // (cli.rs documents them once).
    let state = match crate::registry::BootConfig::from_env()
        .boot(embedder, None, None, None, None, None)
    {
        Ok(state) => state,
        Err(error) => {
            eprintln!("taguru: import: {error}");
            // ADR 0002 §5: the directory-lock refusal gains one added
            // sentence pointing at the way out — importing into a
            // RUNNING server is a different command, not a second
            // offline process racing the first for the same lock.
            if error.to_string().contains("held by another taguru process") {
                eprintln!(
                    "taguru: import: importing into a *running* server is `taguru import \
                     --url http://127.0.0.1:8248 FILE...`, not a second offline process \
                     racing the first"
                );
            }
            if as_json {
                print_import_json(
                    dry_run,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    admission.refused,
                    admission.refused_groups,
                    Some(error.to_string()),
                );
            }
            return 1;
        }
    };

    // ADR 0057: the v0.9.7 files' names settle on ids against the
    // directory just booted — all of them in one pass, so a create
    // block, a group's members and its child groups resolve across
    // files — and only then are their claims admitted. A refusal here
    // (an ambiguous name, a name nothing creates, a conflict by id)
    // stops the run before anything is written. They apply after the
    // current-format files of the same run; every batch is
    // independent, and schemas and groups apply after all of them.
    if !legacy.is_empty() {
        let (paths, streams): (Vec<&PathBuf>, Vec<LegacyStream>) = legacy.into_iter().unzip();
        let refusal = match resolve_legacy(&state, streams, None) {
            Ok(streams) => {
                let mut conflicting = 0;
                for (path, stream) in paths.into_iter().zip(streams) {
                    if admission.admit(path, stream, sensitive_rules) {
                        conflicting += 1;
                    }
                }
                (conflicting > 0).then(|| {
                    format!(
                        "{conflicting} of {} file(s) refused during validation; nothing was \
                         applied",
                        files.len()
                    )
                })
            }
            // A refusal quotes the stream's own names.
            Err(refusal) => Some(masked_if(&refusal.text(), sensitive_rules)),
        };
        if let Some(message) = refusal {
            eprintln!("taguru: import: {message}");
            if as_json {
                print_import_json(
                    false,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    admission.refused,
                    admission.refused_groups,
                    Some(message),
                );
            }
            return 1;
        }
    }
    let Admission {
        batches,
        schemas,
        groups,
        refused,
        refused_groups,
        ..
    } = admission;

    // Pass 2 — apply, one file at a time, in the order given.
    let mut failures = 0;
    let mut touched: BTreeSet<String> = BTreeSet::new();
    let mut ops_since_flush = 0usize;
    let mut json_batches: Vec<crate::api::ImportOutcome> = Vec::new();
    let refused_count = refused.len();
    let refused_group_count = refused_groups.len();
    let mut failed_batches: Vec<FailedBatch> = refused;
    for (path, batch) in &batches {
        // Unbounded on purpose: the offline CLI runs one command to
        // completion with no HTTP budget to honor.
        match apply_batch(&state, batch, Deadline::unbounded()) {
            Ok(applied) => {
                if as_json {
                    json_batches.push(crate::api::import_outcome(batch, &applied));
                } else {
                    println!("{}: {}", path.display(), report(batch, &applied));
                }
                touched.insert(batch.context_id.clone());
                ops_since_flush += batch.op_count();
            }
            Err(refusal) => {
                eprintln!("taguru: import: {}: {}", path.display(), refusal.text());
                // A refused batch is not necessarily a no-op batch:
                // everything up to the refusal (the retraction, the
                // passage, a partial prefix) landed durably, and this
                // process exits before any server-side tick could pick
                // the context up — skipping it here would leave those
                // writes' glosses unembedded for good.
                if refusal.wrote_anything() {
                    touched.insert(batch.context_id.clone());
                }
                ops_since_flush += refusal.ops_written();
                failures += 1;
                if as_json {
                    failed_batches.push(FailedBatch {
                        context_id: batch.context_id.clone(),
                        source_id: batch.source.clone(),
                        error: refusal.text(),
                    });
                }
                // Represented in `failed_batches`, not `json_batches`:
                // there is no `Applied` to build an `ImportOutcome`
                // from. The failure still reaches stderr above and counts
                // against the exit code the same as the human path.
            }
        }
        if ops_since_flush >= FLUSH_EVERY_OPS {
            state.flush_dirty();
            ops_since_flush = 0;
        }
    }

    // Schemas install after every batch, before groups restore (ADR
    // 0009 §13): a schema record's context may exist only because a
    // batch of THIS SAME run just created it. Unlike group restore,
    // each record is independent — one context's schema installing
    // does not gate another's — so failures are tallied per record
    // rather than judged as one whole set.
    let mut schema_failures = 0usize;
    let mut json_schemas: Vec<crate::api::SchemaImportOutcome> = Vec::new();
    for (path, context_id, installed) in &schemas {
        match apply_schema_record(&state, context_id, installed.clone()) {
            Ok(document) => {
                if as_json {
                    json_schemas.push(crate::api::schema_import_outcome(context_id, &document));
                } else {
                    println!(
                        "{}: context '{}' schema installed (mode: {})",
                        path.display(),
                        state.name_of_stem(context_id),
                        document.mode.as_str()
                    );
                }
            }
            Err(error) => {
                eprintln!(
                    "taguru: import: {}: context '{}': {error}",
                    path.display(),
                    state.name_of_stem(context_id)
                );
                schema_failures += 1;
            }
        }
    }

    // Groups restore LAST — after every batch, whatever file carried
    // them — so a record and the member contexts it names can travel
    // in one run in any order.
    let group_restore = restore_group_records(&state, &groups, as_json);
    let groups_refused = group_restore.error.is_some();

    state.flush_dirty();
    state.persist_usage();

    let mut embed_failures = 0;
    if state.embeddings_configured() {
        for id in &touched {
            // `touched` carries the headers' ids — what the refresh
            // calls are keyed on. The label in the lines below is the
            // display name, read once here; nothing else mutates the
            // registry in this single-process run, so a touched id
            // still resolves.
            let name = state.name_of_stem(id);
            match state.refresh_embeddings(id, Deadline::unbounded()) {
                None | Some(Ok((0, _))) => {}
                Some(Ok((embedded, _))) => {
                    if !as_json {
                        println!("{name}: embedded {embedded} glosses");
                    }
                }
                Some(Err(error)) => {
                    eprintln!(
                        "taguru: import: {name}: embedding refresh failed ({error}) — the \
                         graph is imported and durable; refresh later via POST \
                         /contexts/{id}/embeddings/refresh"
                    );
                    embed_failures += 1;
                }
            }
            // TAGURU_EMBED_PASSAGES=1 is the operator's consent to
            // spend on passage vectors too — skipping them here while
            // the glosses above embed automatically left the vector
            // lane silently absent until a manual refresh (#479).
            if state.passage_embedding_enabled() {
                match state.refresh_passage_embeddings(id, Deadline::unbounded()) {
                    None | Some(Ok(crate::registry::PassageRefreshOutcome { embedded: 0, .. })) => {
                    }
                    Some(Ok(outcome)) => {
                        if !as_json {
                            println!("{name}: embedded {} passages", outcome.embedded);
                        }
                    }
                    Some(Err(error)) => {
                        eprintln!(
                            "taguru: import: {name}: passage embedding refresh failed \
                             ({error}) — the passages are imported and durable; refresh \
                             later via POST /contexts/{id}/embeddings/refresh"
                        );
                        embed_failures += 1;
                    }
                }
            }
        }
    }

    if as_json {
        print_import_json(
            false,
            json_batches,
            json_schemas,
            group_restore.outcomes,
            failed_batches,
            refused_groups,
            group_restore.error,
        );
    } else {
        println!(
            "import: {} of {} source(s) applied across {} context(s)",
            batches.len() - failures,
            batches.len(),
            touched.len()
        );
        if refused_count > 0 {
            println!("import: {refused_count} source(s) refused (sensitive)");
        }
        if !schemas.is_empty() {
            println!(
                "import: {} of {} schema record(s) installed",
                schemas.len() - schema_failures,
                schemas.len()
            );
        }
        if !groups.is_empty() {
            println!(
                "import: {} of {} group record(s) restored",
                group_restore.restored,
                groups.len()
            );
        }
        if refused_group_count > 0 {
            println!("import: {refused_group_count} group record(s) refused (sensitive)");
        }
    }
    if failures > 0
        || embed_failures > 0
        || schema_failures > 0
        || groups_refused
        || refused_count > 0
        || refused_group_count > 0
    {
        1
    } else {
        0
    }
}

/// What [`restore_group_records`] did.
#[derive(Default)]
struct GroupRestore {
    /// Records standing as sent. Not a success signal: a record whose
    /// rename landed but whose directory fsync failed counts too, so
    /// this can equal the number sent beside an `error`.
    restored: usize,
    /// Per-record outcomes, collected for the --json document only.
    outcomes: Vec<crate::api::GroupImportOutcome>,
    /// The refusal, which fails the run whatever `restored` says, and is
    /// the --json document's `error` field — the whole group set was
    /// judged and refused as one (`restore_groups`'s own contract), so
    /// this is a whole-run-level error the same way a validation or boot
    /// failure is, not a per-batch one `FailedBatch` would fit.
    error: Option<String>,
}

/// Restores a run's `group` records and prints what became of them. One
/// set, validated whole: a member that still does not exist refuses
/// every group record, batches untouched (they landed before this;
/// re-importing is idempotent).
fn restore_group_records(
    state: &AppState,
    groups: &[(&PathBuf, StoredGroup)],
    as_json: bool,
) -> GroupRestore {
    let mut done = GroupRestore::default();
    if groups.is_empty() {
        return done;
    }
    let records: Vec<StoredGroup> = groups.iter().map(|(_, record)| record.clone()).collect();
    match state.restore_groups(&records, Deadline::unbounded()) {
        Ok(outcomes) => {
            done.restored = outcomes.len();
            for ((path, record), (_, outcome)) in groups.iter().zip(&outcomes) {
                if as_json {
                    done.outcomes
                        .push(crate::api::GroupImportOutcome::of(record, *outcome));
                } else {
                    println!(
                        "{}: {} — {}",
                        path.display(),
                        describe_group(record),
                        outcome.as_str()
                    );
                }
            }
        }
        Err(refusal) => {
            done.restored = refusal.applied();
            // The refusal names its group; the file that carried that
            // record is this run's to name (#863) — a refusal that names
            // no group (an empty name, the budget) stays run-level.
            match refusal
                .group()
                .and_then(|id| groups.iter().find(|(_, held)| held.id == id))
            {
                Some((path, _)) => {
                    eprintln!("taguru: import: {}: {}", path.display(), refusal.text());
                }
                None => eprintln!("taguru: import: {}", refusal.text()),
            }
            done.error = Some(refusal.text());
        }
    }
    done
}

/// Offline `--dry-run`: reports what Pass 1 parsed and touches nothing.
/// Offline never boots the registry for a dry run (that's the whole
/// point — a validate-only pass needs no directory lock), so nothing
/// here can know created/retracted, annotations_stored or any of the
/// *_dropped counts the way preview_batch (the server's own dry-run
/// path) can; they are reported as 0/false rather than guessed — see
/// the --help text.
/// Schemas and groups are listed as text but always empty under
/// --json, for the same reason POST /import's own dry run omits them:
/// they have no read-only twin to preview through. A v0.9.7 file's
/// batches are gated like any and named by the context name their
/// header carried, since no id is settled until the import runs —
/// under --json their `context_id` is empty (ADR 0057).
fn dry_run_report(
    admission: Admission<'_>,
    mut legacy: Vec<(&PathBuf, LegacyStream)>,
    as_json: bool,
    sensitive_rules: Option<&crate::sensitive::RuleSet>,
) -> i32 {
    let Admission {
        batches,
        schemas,
        groups,
        mut refused,
        mut refused_groups,
        ..
    } = admission;
    // Before the gate, as the import itself does: a source after the
    // first is refused for the create block it is given.
    share_creates(legacy.iter_mut().map(|(_, stream)| stream));
    let mut legacy_batches: Vec<(&PathBuf, &str, &Batch)> = Vec::new();
    let mut legacy_groups: Vec<(&PathBuf, &LegacyGroup)> = Vec::new();
    for (path, stream) in &legacy {
        for (index, (name, batch)) in stream.batches.iter().enumerate() {
            if !gate_refuses(path, index, name, batch, sensitive_rules, &mut refused) {
                legacy_batches.push((*path, name.as_str(), batch));
            }
        }
        for (index, record) in stream.groups.iter().enumerate() {
            match refused_group(
                path,
                index,
                "",
                &record.name,
                &record.description,
                sensitive_rules,
            ) {
                Some(refused) => refused_groups.push(refused),
                None => legacy_groups.push((*path, record)),
            }
        }
    }
    let exit = if refused.is_empty() && refused_groups.is_empty() {
        0
    } else {
        1
    };
    if as_json {
        let outcomes: Vec<crate::api::ImportOutcome> = batches
            .iter()
            .map(|(_, batch)| batch)
            .chain(legacy_batches.iter().map(|(_, _, batch)| *batch))
            .map(dry_run_outcome_of)
            .collect();
        print_import_json(
            true,
            outcomes,
            Vec::new(),
            Vec::new(),
            refused,
            refused_groups,
            None,
        );
        return exit;
    }
    for (path, batch) in &batches {
        println!("{}: {}", path.display(), batch.describe());
    }
    for (path, name, batch) in &legacy_batches {
        // Not judged when no create block of the run names the context:
        // it has to exist already, and nothing writes its name.
        let name = masked_if(name, sensitive_rules);
        println!("{}: {}", path.display(), batch.describe_as(&name));
    }
    // Schema records, like group records, have no read-only twin to
    // preview through (installing one can depend on a batch of this
    // same run having just created its context) — described
    // structurally from the parse alone, same as `describe_group`.
    let legacy_schemas = legacy
        .iter()
        .flat_map(|(path, stream)| stream.schemas.iter().map(move |schema| (*path, schema)));
    for (path, context, installed) in schemas
        .iter()
        .map(|(path, context, installed)| (*path, context, installed))
        .chain(legacy_schemas.map(|(path, (context, installed))| (path, context, installed)))
    {
        println!(
            "{}: {}",
            path.display(),
            describe_schema(&masked_if(context, sensitive_rules), installed)
        );
    }
    for (path, record) in &groups {
        println!("{}: {}", path.display(), describe_group(record));
    }
    for (path, record) in &legacy_groups {
        println!("{}: {}", path.display(), describe_legacy_group(record));
    }
    let schema_count = schemas.len()
        + legacy
            .iter()
            .map(|(_, stream)| stream.schemas.len())
            .sum::<usize>();
    let group_count = groups.len() + legacy_groups.len();
    let mut summary = format!(
        "dry run: {} source(s)",
        batches.len() + legacy_batches.len()
    );
    if schema_count > 0 {
        summary.push_str(&format!(", {schema_count} schema record(s)"));
    }
    if group_count > 0 {
        summary.push_str(&format!(" and {group_count} group record(s)"));
    }
    summary.push_str(" valid, nothing applied");
    println!("{summary}");
    if !refused.is_empty() {
        println!("import: {} source(s) refused (sensitive)", refused.len());
    }
    if !refused_groups.is_empty() {
        println!(
            "import: {} group record(s) refused (sensitive)",
            refused_groups.len()
        );
    }
    exit
}

/// The pre-application counts `--dry-run --json` reports offline: read
/// straight off the parsed [`Batch`] (the same numbers `Batch::describe`
/// already prints as text), never touching state. `created`/
/// `retracted`, `annotations_stored` (which leaves out ids the
/// `context` already holds) and every `*_dropped` field need a real
/// apply (or the server's `preview_batch`, which needs a boot this path
/// deliberately avoids) to know — reported as 0/false rather than
/// guessed.
fn dry_run_outcome_of(batch: &Batch) -> crate::api::ImportOutcome {
    crate::api::ImportOutcome {
        context_id: batch.context_id.clone(),
        source_id: batch.source.clone(),
        created: false,
        retracted: 0,
        associations: batch.associations.len(),
        aliases: batch.concepts.len() + batch.labels.len(),
        passage_stored: batch.passage.is_some(),
        passage_dropped: false,
        questions_stored: batch.questions.len(),
        questions_dropped: 0,
        sections_stored: batch.sections.len(),
        sections_dropped: 0,
        locators_stored: batch.locators.len(),
        locators_dropped: 0,
        annotations_stored: 0,
        association_paragraphs_dropped: 0,
        // Same rationale as every other field above: a real schema
        // judgment needs a booted state (`predicted_schema_rejection`
        // reads the live graph), which this parse-only path deliberately
        // avoids — reported as 0 rather than guessed.
        schema_violations: 0,
    }
}

/// One local batch [`apply_batch`] refused — `--json`'s only view of a
/// per-batch failure, since there is no `Applied` to build an
/// [`crate::api::ImportOutcome`] from. A remote refusal fails its
/// whole chunk (the server's own contract, `src/api/import.rs`), not
/// one batch at a time, so `run_remote` names no apply failure this
/// way — only the whole-chunk `error` text `print_import_json_values`
/// carries; the one per-batch failure both paths share is
/// `--refuse-sensitive`'s (ADR 0038 §3.4), judged before anything is
/// applied or sent.
#[derive(serde::Serialize)]
struct FailedBatch {
    context_id: String,
    source_id: String,
    error: String,
}

/// `import --json`'s single shared print path for the local, typed
/// entrance: `{dry_run, error, failed_batches, failed_groups, batches,
/// schemas, groups}` — the last three the same shape [`crate::api::
/// ImportStreamOutcome`] answers with. `error` is a whole-run failure
/// (validation refused every file, the registry wouldn't boot, `group`
/// restoration refused); `failed_batches` is the per-batch failures
/// the run continued past, `failed_groups` the `group` records
/// `--refuse-sensitive` refused. Every `--json` exit path calls this —
/// including failure ones — so stdout is always exactly one
/// parseable document, never silence.
fn print_import_json(
    dry_run: bool,
    batches: Vec<crate::api::ImportOutcome>,
    schemas: Vec<crate::api::SchemaImportOutcome>,
    groups: Vec<crate::api::GroupImportOutcome>,
    failed_batches: Vec<FailedBatch>,
    failed_groups: Vec<FailedGroup>,
    error: Option<String>,
) {
    #[derive(serde::Serialize)]
    struct Report {
        dry_run: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        failed_batches: Vec<FailedBatch>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        failed_groups: Vec<FailedGroup>,
        #[serde(flatten)]
        stream: crate::api::ImportStreamOutcome,
    }
    let report = Report {
        dry_run,
        error,
        failed_batches,
        failed_groups,
        stream: crate::api::ImportStreamOutcome {
            batches,
            schemas,
            groups,
        },
    };
    match serde_json::to_string_pretty(&report) {
        Ok(text) => println!("{text}"),
        Err(error) => eprintln!("taguru: import: report did not serialize: {error}"),
    }
}

/// The dry-run report line for one schema record — what the batch's
/// `describe` is to a batch. No outcome verb, unlike the applied
/// (non-dry-run) report line: whether install/replace/no-op applies
/// needs live state a dry run never loads.
fn describe_schema(context: &str, installed: &schema::InstalledSchema) -> String {
    let document = installed.document();
    format!(
        "context '{context}' schema (mode: {}): {} type(s), {} relation(s)",
        document.mode.as_str(),
        document.types.len(),
        document.relations.len()
    )
}

/// The dry-run and report line for one `group` record — what the batch's
/// `describe` is to a batch.
fn describe_group(record: &StoredGroup) -> String {
    format!(
        "group '{}' ({}): {} member context(s), {} child group(s)",
        record.name,
        record.id,
        record.context_ids.len(),
        record.group_ids.len()
    )
}

/// [`describe_group`] for a v0.9.7 record, whose id is settled only
/// when the import runs (ADR 0057).
fn describe_legacy_group(record: &LegacyGroup) -> String {
    format!(
        "group '{}' (v0.9.7 record, id settled at import): {} member context(s), {} child \
         group(s)",
        record.name,
        record.contexts.len(),
        record.groups.len()
    )
}

/// The cross-file "already claimed" refusal — shared by the local and
/// remote import passes' duplicate-source checks so the wording can
/// never drift between the two entrances.
pub(super) fn duplicate_source_message(context: &str, source: &str, earlier: &Path) -> String {
    format!(
        "source '{source}' in context '{context}' is already stated by an earlier file, {} \
         — one file owns one source's truth",
        earlier.display()
    )
}

/// [`duplicate_source_message`]'s schema-record twin.
pub(super) fn duplicate_schema_message(context: &str, earlier: &Path) -> String {
    format!(
        "context '{context}' schema is already stated by an earlier file, {} — one record \
         owns one context's schema",
        earlier.display()
    )
}

/// [`duplicate_source_message`]'s `group`-record twin.
pub(super) fn duplicate_group_message(id: &str, earlier: &Path) -> String {
    format!(
        "group '{id}' is already stated by an earlier file, {} — one record owns one \
         group's truth",
        earlier.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dry-run line counts members by id and child groups apart.
    #[test]
    fn describe_group_counts_member_contexts_and_child_groups() {
        let record = StoredGroup {
            id: "00000000-0000-4000-9000-000000000001".into(),
            name: "kura".into(),
            description: "d".into(),
            context_ids: [
                "cef2e28b-43f0-4b6c-8201-abab0785399f".to_string(),
                "ead6ef03-d61e-460c-933d-6d450c50a1e5".to_string(),
            ]
            .into(),
            group_ids: ["00000000-0000-4000-9000-000000000002".to_string()].into(),
        };
        assert_eq!(
            describe_group(&record),
            "group 'kura' (00000000-0000-4000-9000-000000000001): 2 member context(s), \
             1 child group(s)"
        );
    }

    /// The one record is renamed into place, then its directory fsync
    /// fails: the count alone reads as success, so the run's exit code
    /// has to come from the error.
    #[test]
    fn a_group_restore_that_fails_after_its_last_rename_is_still_an_error() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        let dir = crate::registry::test_support::scratch_dir("import-group-unsynced");
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();
        let path = PathBuf::from("g.jsonl");
        let groups = [(
            &path,
            StoredGroup::empty("00000000-0000-4000-9000-00000000000a", "g"),
        )];
        fail_publish_syncs_after(0);
        let done = restore_group_records(&state, &groups, true);
        assert!(!clear_publish_sync_fault(), "the sync must fail");
        assert_eq!(done.restored, groups.len());
        assert!(done.error.is_some());
        assert!(done.outcomes.is_empty());
        let _ = fs::remove_dir_all(dir);
    }
}
