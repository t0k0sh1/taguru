//! Rendering an `Extraction` into the JSONL batch text, and the
//! chunking helpers `render_batch`'s callers share.

use super::*;
use std::borrow::Cow;

/// What the passage line and the lines tied to it carry: the segment's
/// text, the runbook's source metadata (ADR 0017), and the paragraphs
/// that are Markdown tables, in document order (ADR 0060 §2.5: the
/// `table` locator's value is the 1-based position). All of it is left
/// out with the passage (`--no-passage`).
pub(super) struct PassageLine<'a> {
    pub(super) text: &'a str,
    pub(super) date: Option<u64>,
    pub(super) tags: &'a [String],
    pub(super) tables: &'a [u32],
}

/// Serializes the batch: header, passage (the segment itself), its
/// questions and `table` locators, the facts, then aliases.
/// serde_json strings never contain raw newlines, so every
/// `to_string` is one line by construction.
pub(super) fn render_batch(
    context: &str,
    source: &str,
    create: Option<crate::format::HeaderCreate<'_>>,
    extraction: &Extraction,
    passage: Option<PassageLine<'_>>,
) -> String {
    let mut lines = vec![crate::format::source_header_line(source, context, create)];
    let has_passage = passage.is_some();
    if let Some(PassageLine {
        text,
        date,
        tags,
        tables,
    }) = passage
    {
        // #466 S1 (ADR 0017): the runbook's source metadata rides the
        // passage line, exactly where the import wire format carries it
        // (docs/import.html). Absent fields are omitted, keeping the
        // no-flags batch byte for byte today's.
        let mut line = serde_json::json!({ "passage": text });
        if let Some(date) = date {
            line["date"] = serde_json::json!(date);
        }
        if !tags.is_empty() {
            line["tags"] = serde_json::json!(tags);
        }
        lines.push(line.to_string());
        for (paragraph, question) in &extraction.questions {
            lines.push(
                serde_json::json!({ "paragraph": paragraph, "question": question }).to_string(),
            );
        }
        for (position, paragraph) in tables.iter().enumerate() {
            lines.push(
                serde_json::json!({
                    "paragraph": paragraph,
                    "locator": { "kind": "table", "value": (position + 1).to_string() },
                })
                .to_string(),
            );
        }
    }
    for fact in &extraction.associations {
        let mut line = serde_json::json!({
            "subject": fact.subject,
            "label": fact.label,
            "object": fact.object,
            "weight": fact.weight,
        });
        // A paragraph locator attaches to THIS batch's passage line;
        // with the passage stripped (--no-passage) there is nothing to
        // locate into, and import refuses the dangling reference — so
        // strip the locators with the text they pointed at.
        if has_passage && let Some(paragraph) = fact.paragraph {
            line["paragraph"] = serde_json::json!(paragraph);
        }
        lines.push(line.to_string());
    }
    for (alias, canonical) in &extraction.concepts {
        lines.push(
            serde_json::json!({"alias": alias, "canonical": canonical, "kind": "concept"})
                .to_string(),
        );
    }
    for (alias, canonical) in &extraction.labels {
        lines.push(
            serde_json::json!({"alias": alias, "canonical": canonical, "kind": "label"})
                .to_string(),
        );
    }
    lines.join("\n") + "\n"
}

/// Splits a segment at paragraph boundaries into chunks of at most
/// `cap` bytes (an oversized paragraph splits at line, then char
/// boundaries). Chunks are prompt input only — the passage stays the
/// verbatim segment — so exact reassembly does not matter; keeping
/// sentences whole does. A blank segment yields no chunks.
pub(super) fn chunk(text: &str, cap: usize) -> Vec<String> {
    chunk_preferring(text, cap, &|_| false)
}

/// [`chunk`] with ADR 0033 §3.4's one added preference: a block for
/// which `break_before` holds (a paragraph that opens an outermost
/// structural unit) ends the current chunk when that chunk is already
/// past half the cap — so boundaries fall on chapters when they can,
/// no chunk exceeds the cap, and a segment with no such block chunks
/// exactly as [`chunk`] does.
pub(super) fn chunk_preferring(
    text: &str,
    cap: usize,
    break_before: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for paragraph in text.split("\n\n") {
        for piece in split_oversized(paragraph, cap) {
            let overflows = current.len() + 2 + piece.len() > cap;
            let preferred = current.len() > cap / 2 && break_before(piece);
            if !current.is_empty() && (overflows || preferred) {
                chunks.push(std::mem::take(&mut current));
            }
            if !current.is_empty() {
                current.push_str("\n\n");
            }
            current.push_str(piece);
        }
    }
    chunks.push(current);
    chunks.retain(|chunk| !chunk.trim().is_empty());
    chunks
}

/// Re-chunks one already-labeled piece to a smaller cap for the
/// ladder's split rung. [`chunk`] alone would carry an oversized
/// block's continuation to the model unlabeled — exactly what
/// [`labeled_segment`] exists to prevent — so oversized blocks are
/// pre-split here with their `[N] ` label — and a table's header (ADR
/// 0060 §2.6) — repeated on every piece: the same discipline, at a
/// smaller cap.
pub(super) fn split_labeled_piece(piece: &str, cap: usize) -> Vec<String> {
    let mut blocks = Vec::new();
    for block in piece.split("\n\n") {
        if block.len() <= cap {
            blocks.push(block.to_string());
            continue;
        }
        let label_length = block
            .starts_with('[')
            .then(|| block.find("] ").map(|index| index + 2))
            .flatten()
            .unwrap_or(0);
        let (label, content) = block.split_at(label_length);
        let piece_cap = cap.saturating_sub(label.len()).max(1);
        for sub in split_oversized_with_header(content, piece_cap) {
            blocks.push(format!("{label}{}", sub.trim_end_matches('\n')));
        }
    }
    chunk(&blocks.join("\n\n"), cap)
}

/// [`split_oversized`] for a paragraph that may be a table: when
/// [`super::tables::table_header`] names its header and the header takes
/// less than half of `cap`, the paragraph's body is cut at `cap` less the
/// header, and every piece — the first included — opens with the header
/// (ADR 0060 §2.6), so a row cut off from the top of its table still
/// reads under its column names. Any other paragraph is cut exactly as
/// [`split_oversized`] cuts it. Prompt input only.
pub(super) fn split_oversized_with_header(paragraph: &str, cap: usize) -> Vec<Cow<'_, str>> {
    // A paragraph that fits needs no check of its own: its body fits
    // the room the header leaves, so it comes back as one piece, itself.
    let header = super::tables::table_header(paragraph).filter(|header| header.len() * 2 < cap);
    match header {
        Some(header) => split_oversized(&paragraph[header.len()..], cap - header.len())
            .into_iter()
            .map(|piece| Cow::Owned(format!("{header}{piece}")))
            .collect(),
        None => split_oversized(paragraph, cap)
            .into_iter()
            .map(Cow::Borrowed)
            .collect(),
    }
}

pub(super) fn split_oversized(paragraph: &str, cap: usize) -> Vec<&str> {
    if paragraph.len() <= cap {
        return vec![paragraph];
    }
    let mut pieces = Vec::new();
    let mut rest = paragraph;
    while rest.len() > cap {
        // Prefer the last line break inside the window; fall back to
        // the last char boundary, and always make progress.
        let window = &rest[..floor_char_boundary(rest, cap)];
        let mut cut = window
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(window.len());
        if cut == 0 {
            cut = rest
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(rest.len());
        }
        let (piece, after) = rest.split_at(cut);
        pieces.push(piece);
        rest = if piece.ends_with('\n') {
            after
        } else {
            without_leading_line_break(after)
        };
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    pieces
}

fn without_leading_line_break(text: &str) -> &str {
    text.strip_prefix("\r\n")
        .or_else(|| text.strip_prefix('\n'))
        .unwrap_or(text)
}

pub(super) fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}
