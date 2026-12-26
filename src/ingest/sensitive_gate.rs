//! ADR 0038 §3.4: `import --refuse-sensitive` — the same rule set
//! `extract --redact` masks with (every built-in of both groups) run
//! over each batch's header (`id`, `create.name`,
//! `create.description`), passage, association subject/label/object,
//! alias spellings, question text, section labels, locators, tags, and
//! annotation bodies before the batch is applied locally or packed for
//! `--url`, and over each `group` record's `name` and `description`. A hit refuses the BATCH — the unit import
//! already refuses on; a partial batch is never written — named by
//! path in `schema/check`'s shape (`batches[3].passage`,
//! `batches[3].associations[7].object`), by rule, and for a passage
//! hit by paragraph; never by the matched text. Import never rewrites
//! content: the fix is to re-extract with `--redact`, or to edit the
//! batch.

use super::*;

/// One sensitive match in a batch, addressed for the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SensitiveHit {
    /// `batches[{b}].id`, `batches[{b}].create.description`,
    /// `batches[{b}].passage`, `batches[{b}].associations[{a}].object`,
    /// `batches[{b}].aliases[{k}]` (concept aliases in spelling order,
    /// then label aliases), and `questions`, `sections`, `locators`,
    /// `tags`, `annotations` the same way, each in file order.
    pub(super) path: String,
    pub(super) rule: String,
    /// The passage paragraph the match is in — a passage hit only.
    pub(super) paragraph: Option<u32>,
}

impl SensitiveHit {
    /// `batches[3].passage: sensitive: email (paragraph 2)` — the
    /// stderr line's tail and the `--json` error's clause.
    pub(super) fn text(&self) -> String {
        match self.paragraph {
            Some(paragraph) => format!(
                "{}: sensitive: {} (paragraph {paragraph})",
                self.path, self.rule
            ),
            None => format!("{}: sensitive: {}", self.path, self.rule),
        }
    }
}

/// Every sensitive match in `batch` (the `batch_index`-th of its file),
/// path-first. A field is reported once per rule; the passage once per
/// match, with its paragraph. A placeholder already in the text
/// (`«redacted …»`) is what a redacted extract leaves and is not a hit.
pub(super) fn sensitive_hits(
    batch: &Batch,
    batch_index: usize,
    rules: &crate::sensitive::RuleSet,
) -> Vec<SensitiveHit> {
    let mut hits = Vec::new();
    let prefix = format!("batches[{batch_index}]");
    let mut header = vec![("id", &batch.source)];
    if let Some(create) = &batch.create {
        header.push(("create.name", &create.name));
        header.push(("create.description", &create.meta.description));
    }
    for (name, text) in header {
        field_hits(&mut hits, format!("{prefix}.{name}"), text, rules);
    }
    if let Some(passage) = &batch.passage {
        for found in crate::sensitive::scan(passage, rules) {
            if found.preexisting {
                continue;
            }
            hits.push(SensitiveHit {
                path: format!("{prefix}.passage"),
                rule: found.rule,
                paragraph: Some(found.paragraph),
            });
        }
    }
    let mut field = |path: String, text: &str| field_hits(&mut hits, path, text, rules);
    for (index, op) in batch.associations.iter().enumerate() {
        field(
            format!("{prefix}.associations[{index}].subject"),
            &op.subject,
        );
        field(format!("{prefix}.associations[{index}].label"), &op.label);
        field(format!("{prefix}.associations[{index}].object"), &op.object);
    }
    for (index, spelling) in batch.concepts.keys().chain(batch.labels.keys()).enumerate() {
        field(format!("{prefix}.aliases[{index}]"), spelling);
    }
    for (index, (_, question)) in batch.questions.iter().enumerate() {
        field(format!("{prefix}.questions[{index}]"), question);
    }
    for (index, (_, section)) in batch.sections.iter().enumerate() {
        field(format!("{prefix}.sections[{index}]"), section);
    }
    for (index, (_, locator)) in batch.locators.iter().enumerate() {
        field(format!("{prefix}.locators[{index}].kind"), &locator.kind);
        field(format!("{prefix}.locators[{index}].value"), &locator.value);
    }
    for (index, tag) in batch.tags.iter().enumerate() {
        field(format!("{prefix}.tags[{index}]"), tag);
    }
    for (index, annotation) in batch.annotations.iter().enumerate() {
        field(format!("{prefix}.annotations[{index}]"), &annotation.body);
    }
    hits
}

/// One hit per rule that matches `text`.
fn field_hits(
    hits: &mut Vec<SensitiveHit>,
    path: String,
    text: &str,
    rules: &crate::sensitive::RuleSet,
) {
    let mut seen: Vec<String> = Vec::new();
    for found in crate::sensitive::scan(text, rules) {
        if found.preexisting || seen.contains(&found.rule) {
            continue;
        }
        seen.push(found.rule.clone());
        hits.push(SensitiveHit {
            path: path.clone(),
            rule: found.rule,
            paragraph: None,
        });
    }
}

/// `text` as a refusal may print it: a header field that identifies the
/// batch can itself be what was refused.
pub(super) fn masked(text: &str, rules: &crate::sensitive::RuleSet) -> String {
    crate::sensitive::mask(text, &crate::sha256::sha256_hex(text.as_bytes()), rules).0
}

/// [`masked`] while the gate is on, the text as it is otherwise.
pub(super) fn masked_if(text: &str, rules: Option<&crate::sensitive::RuleSet>) -> String {
    rules.map_or_else(|| text.to_string(), |rules| masked(text, rules))
}

/// The batch-level stderr line after the hits: what was refused and
/// what to do about it — content never rewritten on the way in. A
/// refused create block is named: an export carries one per context, on
/// its first source, and the sources after it lean on it. `context` is
/// what the line calls the batch's `context`, masked here.
pub(super) fn refused_batch_message(
    batch_index: usize,
    context: &str,
    batch: &Batch,
    rules: &crate::sensitive::RuleSet,
) -> String {
    let create = if batch.create.is_some() {
        "; its create block is refused with it, so other records for this context apply only if \
         the context already exists"
    } else {
        ""
    };
    format!(
        "batches[{batch_index}] (context '{}', source '{}') refused: sensitive content — \
         re-extract with `taguru extract --redact`, or edit the source file; nothing of it was \
         applied{create}",
        masked(context, rules),
        masked(&batch.source, rules)
    )
}

/// One `group` record the gate refused — `--json`'s `failed_groups` row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct FailedGroup {
    /// Empty for a v0.9.7 record a dry run judged, whose id is settled
    /// only when the import runs (ADR 0057).
    pub(super) id: String,
    /// Masked: the name can itself be what was refused.
    pub(super) name: String,
    pub(super) error: String,
}

/// The gate over the `index`-th `group` record of a file: named on
/// stderr and returned when its name or description is sensitive. The
/// groups of one request (offline, of the run) restore as one set, so the line says what a refused
/// child does to the records that nest it.
pub(super) fn refused_group(
    file: &Path,
    index: usize,
    id: &str,
    name: &str,
    description: &str,
    rules: Option<&crate::sensitive::RuleSet>,
) -> Option<FailedGroup> {
    let rules = rules?;
    let mut hits = Vec::new();
    for (field, text) in [("name", name), ("description", description)] {
        field_hits(&mut hits, format!("groups[{index}].{field}"), text, rules);
    }
    if hits.is_empty() {
        return None;
    }
    let name = masked(name, rules);
    for hit in &hits {
        eprintln!("taguru: import: {}: {}", file.display(), hit.text());
    }
    eprintln!(
        "taguru: import: {}: groups[{index}] (group '{name}') refused: sensitive content — edit \
         the record; nothing of it was applied; if another group record nests it and it does not \
         exist yet, that record and the others restored with it (offline all of them, with \
         --url those of the same request) are refused too",
        file.display()
    );
    Some(FailedGroup {
        id: id.to_string(),
        name,
        error: refused_error(&hits),
    })
}

/// `--json`'s `error` for a refused record: `sensitive: ` and the hits.
pub(super) fn refused_error(hits: &[SensitiveHit]) -> String {
    let clauses: Vec<String> = hits.iter().map(SensitiveHit::text).collect();
    format!("sensitive: {}", clauses.join("; "))
}
