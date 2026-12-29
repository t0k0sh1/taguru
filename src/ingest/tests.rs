use super::*;

#[test]
fn every_usage_variable_is_a_known_key() {
    // This command's own USAGE is invisible to cli.rs's
    // consistency tests: a variable documented here but missing
    // from KNOWN_KEYS would make --config warn "typo?" on a
    // perfectly valid setting.
    crate::config::assert_usage_vars_are_known_keys(USAGE);
}

fn parse(text: &str) -> Result<Batch, String> {
    parse_batch(std::io::Cursor::new(text))
}

const HEADER: &str =
    r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-1"}"#;

#[test]
fn split_batches_slices_exactly_the_bytes_between_stream_level_records() {
    let body = concat!(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"s1\"}\n",
        "{\"assoc\": [\"a\", \"likes\", \"b\"]}\n",
        "\n",
        "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}\n",
        "{\"type\": \"source\", \"context_id\": \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\", \"id\": \"s2\"}\n",
        "{\"assoc\": [\"c\", \"likes\", \"d\"]}",
    )
    .as_bytes();
    let ranges = split_batches(body);
    assert_eq!(ranges.len(), 2);
    let first = std::str::from_utf8(&body[ranges[0].clone()]).unwrap();
    assert!(first.starts_with(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\""
    ));
    // The batch's ops (and the blank line) ride along; the group
    // record between the batches belongs to neither.
    assert!(first.contains("likes"));
    assert!(!first.contains("\"group\""));
    let second = std::str::from_utf8(&body[ranges[1].clone()]).unwrap();
    assert!(second.starts_with(
        "{\"type\": \"source\", \"context_id\": \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\""
    ));
    assert!(second.ends_with("\"d\"]}"), "EOF closes the last batch");
}

/// [`split_batches_slices_exactly_the_bytes_between_stream_level_records`]'s
/// `schema` case: a schema record between two batches
/// belongs to neither, the same as a `group` record.
#[test]
fn split_batches_excludes_a_schema_record_from_either_adjacent_batch() {
    let body = format!(
        "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"s1\"}}\n\
         {{\"assoc\": [\"a\", \"likes\", \"b\"]}}\n\
         {SCHEMA_LINE}\n\
         {{\"type\": \"source\", \"context_id\": \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\", \"id\": \"s2\"}}\n\
         {{\"assoc\": [\"c\", \"likes\", \"d\"]}}"
    );
    let body = body.as_bytes();
    let ranges = split_batches(body);
    assert_eq!(ranges.len(), 2);
    let first = std::str::from_utf8(&body[ranges[0].clone()]).unwrap();
    assert!(first.contains("likes"));
    assert!(!first.contains("\"schema\""));
    let second = std::str::from_utf8(&body[ranges[1].clone()]).unwrap();
    assert!(second.starts_with(
        "{\"type\": \"source\", \"context_id\": \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\""
    ));
}

#[test]
fn a_batch_parses_and_the_header_source_stamps_every_association() {
    let batch = parse(&format!(
        "{HEADER}\n\
         {{\"subject\": \"青嶺酒造\", \"label\": \"創業年\", \"object\": \"1907年\", \"weight\": 2.0}}\n\
         \n\
         {{\"alias\": \"Aomine\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}}\n\
         {{\"alias\": \"設立年\", \"canonical\": \"創業年\", \"kind\": \"label\"}}\n\
         {{\"passage\": \"青嶺酒造は1907年創業。\"}}\n"
    ))
    .unwrap();
    assert_eq!(batch.context_id, "cef2e28b-43f0-4b6c-8201-abab0785399f");
    assert_eq!(batch.associations.len(), 1);
    assert_eq!(batch.associations[0].source.as_deref(), Some("doc-1"));
    assert_eq!(batch.concepts.len(), 1);
    assert_eq!(batch.labels.len(), 1);
    assert_eq!(batch.passage.as_deref(), Some("青嶺酒造は1907年創業。"));
    assert_eq!(batch.op_count(), 3);
}

#[test]
fn an_association_carrying_its_own_source_is_refused_by_line_number() {
    let error = parse(&format!(
        "{HEADER}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0, \
          \"source\": \"rogue\"}}\n"
    ))
    .unwrap_err();
    assert!(error.contains("line 2"), "{error}");
    assert!(error.contains("source"), "{error}");
}

#[test]
fn the_first_line_must_be_a_header_of_a_readable_version() {
    let error =
        parse("{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}\n")
            .unwrap_err();
    assert!(error.contains("not a source file header"), "{error}");

    let error = parse(
        "{\"type\": \"source\", \"version\": \"2008-10-17\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s\"}\n",
    )
    .unwrap_err();
    assert!(
        error.contains("source file header: version '2008-10-17' is not a format"),
        "{error}"
    );
    // The current date, and no date at all, both read.
    parse(&format!(
        "{{\"type\": \"source\", \"version\": \"{}\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s\"}}\n",
        crate::format::FORMAT_VERSION
    ))
    .unwrap();
    parse("{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s\"}\n").unwrap();

    assert!(parse("\n\n").unwrap_err().contains("empty file"));
}

/// Notepad and other Windows editors stamp a UTF-8 BOM onto every
/// file they save; left in place it rides onto '{' as the first
/// byte of the header line and fails to parse as JSON at all, with
/// nothing in the error pointing at what actually went wrong.
#[test]
fn a_leading_bom_does_not_break_the_first_line() {
    let batch = parse(&format!("\u{FEFF}{HEADER}\n")).unwrap();
    assert_eq!(batch.context_id, "cef2e28b-43f0-4b6c-8201-abab0785399f");
    assert_eq!(batch.source, "doc-1");
}

#[test]
fn a_stream_of_batches_parses_with_per_batch_state() {
    let batches = parse_stream(std::io::Cursor::new(format!(
        "{HEADER}\n\
         {{\"passage\": \"第1段落。\"}}\n\
         {{\"paragraph\": 0, \"question\": \"何?\"}}\n\
         {{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}}\n"
    )))
    .unwrap()
    .batches;
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].source, "doc-1");
    assert_eq!(batches[0].questions.len(), 1);
    assert_eq!(batches[1].source, "doc-2");
    // Per-batch validation still applies at each boundary: the
    // second batch carries no passage, so its questions would have
    // refused — and doc-1's question must not leak into doc-2.
    assert!(batches[1].questions.is_empty());
    assert_eq!(batches[1].associations[0].source.as_deref(), Some("doc-2"));
}

#[test]
fn a_stream_restating_one_source_is_refused() {
    let error = parse_stream(std::io::Cursor::new(format!(
        "{HEADER}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}}\n\
         {HEADER}\n"
    )))
    .unwrap_err();
    assert!(
        error.contains("line 3") && error.contains("a source's truth is stated once, by one file"),
        "{error}"
    );
}

#[test]
fn a_batch_boundary_runs_the_finish_validations() {
    // The FIRST batch is the broken one (a question with no
    // passage); the boundary — not the end of the stream — must
    // catch it.
    let error = parse_stream(std::io::Cursor::new(format!(
        "{HEADER}\n\
         {{\"paragraph\": 0, \"question\": \"何?\"}}\n\
         {{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}}\n\
         {{\"passage\": \"本文。\"}}\n"
    )))
    .unwrap_err();
    assert!(error.contains("question"), "{error}");
}

#[test]
fn parse_batch_refuses_a_multi_batch_stream() {
    let error = parse(&format!(
        "{HEADER}\n\
         {{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}}\n"
    ))
    .unwrap_err();
    assert!(error.contains("exactly one"), "{error}");
}

#[test]
fn duplicate_aliases_and_second_passages_are_refused() {
    let error = parse(&format!(
        "{HEADER}\n\
         {{\"alias\": \"a\", \"canonical\": \"x\", \"kind\": \"concept\"}}\n\
         {{\"alias\": \"a\", \"canonical\": \"y\", \"kind\": \"concept\"}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("line 3") && error.contains("twice"),
        "{error}"
    );

    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"one\"}}\n{{\"passage\": \"two\"}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("line 3") && error.contains("passage"),
        "{error}"
    );
}

/// The ids export reserves keep their round-trip uses — a header-only
/// `export:empty` batch, and `export:unsourced` association lines (the
/// residual export renders) — but a passage under either, or an
/// association under `export:empty`, would land a context its next
/// export refuses, so the line is refused by number.
#[test]
fn the_ids_export_reserves_keep_only_their_round_trip_shapes() {
    let header = |id: &str| {
        format!(
            "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \
             \"id\": \"{id}\"}}\n"
        )
    };
    let association =
        "{\"subject\": \"a\", \"label\": \"b\", \"object\": \"c\", \"weight\": 1.0}\n";
    let passage = "{\"passage\": \"本文。\"}\n";

    parse(&header(crate::export::EMPTY_SOURCE)).expect("the header-only empty batch");
    let unsourced = parse(&format!(
        "{}{association}",
        header(taguru::context::UNSOURCED_SOURCE)
    ))
    .expect("the sourceless residual export renders");
    assert_eq!(unsourced.associations.len(), 1);

    for (text, what) in [
        (
            format!("{}{association}", header(crate::export::EMPTY_SOURCE)),
            "an association",
        ),
        (
            format!("{}{passage}", header(crate::export::EMPTY_SOURCE)),
            "a passage",
        ),
        (
            format!("{}{passage}", header(taguru::context::UNSOURCED_SOURCE)),
            "a passage",
        ),
    ] {
        let error = parse(&text).unwrap_err();
        assert!(
            error.starts_with("line 2: ") && error.contains(what) && error.contains("reserves"),
            "{error}"
        );
    }
}

/// An empty alias spelling would containment-match every future
/// cue (`str::contains("")` is always true) — the import surface
/// must refuse it just like the HTTP one does.
#[test]
fn empty_alias_spellings_are_refused() {
    for line in [
        "{\"alias\": \"\", \"canonical\": \"x\", \"kind\": \"concept\"}",
        "{\"alias\": \"a\", \"canonical\": \"\", \"kind\": \"label\"}",
    ] {
        let error = parse(&format!("{HEADER}\n{line}\n")).unwrap_err();
        assert!(
            error.contains("line 2") && error.contains("must not be empty"),
            "{error}"
        );
    }
}

/// Empty question or section text is refused like empty names: a
/// question row is embedded verbatim on the next refresh, and
/// providers refuse zero-length input — one empty row would fail
/// its whole chunk (and abandon the pass) on every refresh.
#[test]
fn empty_question_and_section_text_is_refused() {
    for line in [
        "{\"paragraph\": 0, \"question\": \"\"}",
        "{\"paragraph\": 0, \"section\": \"\"}",
    ] {
        let error = parse(&format!("{HEADER}\n{{\"passage\": \"本文。\"}}\n{line}\n")).unwrap_err();
        assert!(
            error.contains("line 3") && error.contains("must not be empty"),
            "{error}"
        );
    }
}

/// An empty source `id` has no identity to retract a re-import
/// against, and an empty create name would render every listing row
/// blank: both are refused at the header, each naming its own field.
#[test]
fn an_empty_source_id_or_create_name_in_the_header_is_refused() {
    for (field, header) in [
        (
            "id",
            r#"{"type": "source", "context_id": "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5", "id": ""}"#,
        ),
        (
            "create.name",
            r#"{"type": "source", "context_id": "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5", "id": "s", "create": {"name": ""}}"#,
        ),
        // A create block without a name is the same refusal: the name
        // is what the context would be created under.
        (
            "create.name",
            r#"{"type": "source", "context_id": "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5", "id": "s", "create": {}}"#,
        ),
    ] {
        let error = parse(header).unwrap_err();
        assert!(
            error.contains(field) && error.contains("must not be empty"),
            "{field}: {error}"
        );
    }
}

/// `context_id` takes a canonical UUID and nothing else (#965
/// decision 2): a name, an empty string, and every alternate spelling
/// of a UUID (`uuid` parses them all) are refused with the same
/// message, naming the line and echoing the offending value — and the
/// schema record's column is judged by the same rule.
#[test]
fn a_context_id_that_is_not_a_canonical_uuid_is_refused() {
    for value in [
        "sake",
        "",
        "CEF2E28B-43F0-4B6C-8201-ABAB0785399F",
        "cef2e28b43f04b6c8201abab0785399f",
        "{cef2e28b-43f0-4b6c-8201-abab0785399f}",
        "urn:uuid:cef2e28b-43f0-4b6c-8201-abab0785399f",
    ] {
        let header = format!(r#"{{"type": "source", "context_id": "{value}", "id": "s"}}"#);
        let error = parse(&header).unwrap_err();
        assert_eq!(
            error,
            format!(
                "line 1: '{value}' is not a context id: context_id takes a lowercase \
                 hyphenated UUID — the id column of GET /contexts, or a fresh one (e.g. from \
                 uuidgen) alongside create — not the context's name"
            )
        );
        let schema = format!(
            r#"{{"type": "schema", "context_id": "{value}", "mode": "off", "closed_labels": false, "types": {{}}, "relations": {{}}}}"#
        );
        let error = parse_stream(std::io::Cursor::new(schema)).unwrap_err();
        assert!(error.contains("is not a context id"), "{value}: {error}");
    }
    // The pre-#965 column is refused by name rather than half-read.
    let error = parse(r#"{"type": "source", "context": "sake", "id": "s"}"#).unwrap_err();
    assert!(error.contains("unknown field `context`"), "{error}");
    // An absurd value is refused by size, not echoed back whole.
    let long = "x".repeat(MAX_CONTEXT_NAME_BYTES + 1);
    let error = parse(&format!(
        r#"{{"type": "source", "context_id": "{long}", "id": "s"}}"#
    ))
    .unwrap_err();
    assert!(error.contains("exceeds the"), "{error}");
}

#[test]
fn group_records_ride_a_stream_and_stand_alone() {
    let stream = parse_stream(std::io::Cursor::new(format!(
        "{HEADER}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000b\", \"name\": \"kura\", \"description\": \"蔵\", \
           \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"cef2e28b-43f0-4b6c-8201-abab0785399f\"], \"group_ids\": [\"00000000-0000-4000-9000-00000000000c\", \"00000000-0000-4000-9000-00000000000c\"]}}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000c\", \"name\": \"kid\"}}\n"
    )))
    .unwrap();
    assert_eq!(stream.batches.len(), 1);
    assert_eq!(stream.groups.len(), 2);
    let record = &stream.groups[0];
    assert_eq!(
        (record.id.as_str(), record.name.as_str()),
        ("00000000-0000-4000-9000-00000000000b", "kura")
    );
    assert_eq!(record.description, "蔵");
    // List duplicates fold into the set — membership IS a set,
    // exactly as over the API.
    assert_eq!(record.context_ids.len(), 1);
    assert_eq!(record.group_ids.len(), 1);
    // Absent fields read as empty, the shape export omits.
    assert_eq!(
        stream.groups[1],
        crate::groups::StoredGroup::empty("00000000-0000-4000-9000-00000000000c", "kid")
    );

    // A group record closes the batch before it: an op line after
    // one has no batch to join.
    let error = parse_stream(std::io::Cursor::new(format!(
        "{HEADER}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000b\", \"name\": \"kura\"}}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}}\n"
    )))
    .unwrap_err();
    assert!(
        error.contains("line 3") && error.contains("not a source file header"),
        "{error}"
    );

    // A groups-only stream is a legitimate restore; an empty one is
    // still a mistake.
    let alone = parse_stream(std::io::Cursor::new(
        "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000b\", \"name\": \"kura\"}\n",
    ))
    .unwrap();
    assert!(alone.batches.is_empty());
    assert_eq!(alone.groups.len(), 1);
    assert!(
        parse_stream(std::io::Cursor::new("\n"))
            .unwrap_err()
            .contains("group record")
    );
}

#[test]
fn group_records_validate_their_shape_with_line_numbers() {
    let case = |line: &str| parse_stream(std::io::Cursor::new(format!("{line}\n"))).unwrap_err();
    assert!(
        case("{\"type\": \"group\", \"version\": \"2008-10-17\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\"}")
            .contains("group record: version '2008-10-17' is not a format")
    );
    assert!(
        case("{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"\"}")
            .contains("name must not be empty")
    );
    // The record names its `group` by id, and its children too (#996):
    // a name in either column, and the retired `groups` column, are
    // refused by name.
    let by_name = case("{\"type\": \"group\", \"id\": \"g\", \"name\": \"g\"}");
    assert!(
        by_name.contains("line 1: 'g' is not a group id: id takes"),
        "{by_name}"
    );
    let child = case(
        "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \
         \"group_ids\": [\"kid\"]}",
    );
    assert!(
        child.contains("line 1: 'kid' is not a group id: group_ids takes"),
        "{child}"
    );
    assert!(
        case(
            "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \
             \"groups\": []}"
        )
        .contains("unknown field `groups`")
    );
    assert!(
        case("{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\"}")
            .contains("missing field `name`")
    );
    assert!(case("{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"nope\": 1}").contains("unknown field"));
    // The member list names contexts by id (#965): a name, a spelling
    // `Uuid` parses but the server never mints, and the retired
    // `contexts` column are each refused by name.
    let named = case(
        "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"context_ids\": [\"sake\"]}",
    );
    assert!(
        named.contains("line 1: 'sake' is not a context id: context_ids takes"),
        "{named}"
    );
    let upper = case(&format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"context_ids\": [\"{}\"]}}",
        "CEF2E28B-43F0-4B6C-8201-ABAB0785399F"
    ));
    assert!(upper.contains("is not a context id"), "{upper}");
    assert!(
        case("{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"contexts\": []}").contains("unknown field")
    );
    let long = "x".repeat(65);
    assert!(
        case(&format!(
            "{{\"type\": \"group\", \"id\": \"{long}\", \"name\": \"g\"}}"
        ))
        .contains("65 bytes")
    );
    assert!(
        case(&format!(
            "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \
             \"name\": \"{long}\"}}"
        ))
        .contains("65 bytes")
    );
    assert!(
        case(&format!(
            "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"context_ids\": [\"{long}\"]}}"
        ))
        .contains("65 bytes")
    );

    // Restating one group refuses the whole stream, by line.
    let error = parse_stream(std::io::Cursor::new(
        "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\"}\n{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\"}\n",
    ))
    .unwrap_err();
    assert!(
        error.contains("line 2") && error.contains("one record owns one group's truth"),
        "{error}"
    );

    // The member cap judges the SET: one name past it refuses.
    let over_set: String = (0..=MAX_GROUP_MEMBERS)
        .map(|i| format!("\"00000000-0000-4000-8000-{i:012x}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let error = case(&format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"context_ids\": [{over_set}]}}"
    ));
    assert!(error.contains("split into nested child groups"), "{error}");
}

/// The single-batch entrance (`taguru extract` re-validating its
/// own output) never carries `group` records.
#[test]
fn parse_batch_refuses_group_records() {
    let error = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\"}\n\
         {\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000b\", \"name\": \"kura\"}\n",
    )
    .unwrap_err();
    assert!(error.contains("exactly one source was expected"), "{error}");
}

const SCHEMA_LINE: &str = r#"{"type": "schema", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "mode": "warn", "closed_labels": false, "types": {}, "relations": {}}"#;

/// `schema` records ride a stream and stand alone — the
/// schema twin of [`group_records_ride_a_stream_and_stand_alone`]
/// (ADR 0009 §13). A schema record closes the batch before it, an
/// op line after one has no batch to join, a schema-only stream is
/// a legitimate restore, and the empty-stream message now names
/// all three record kinds.
#[test]
fn schema_records_ride_a_stream_and_stand_alone() {
    let stream = parse_stream(std::io::Cursor::new(format!(
        "{HEADER}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}}\n\
         {SCHEMA_LINE}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000c\", \"name\": \"kid\"}}\n"
    )))
    .unwrap();
    assert_eq!(stream.batches.len(), 1);
    assert_eq!(stream.schemas.len(), 1);
    assert_eq!(stream.groups.len(), 1);
    let (context, installed) = &stream.schemas[0];
    assert_eq!(context, "cef2e28b-43f0-4b6c-8201-abab0785399f");
    assert_eq!(installed.document().mode, crate::schema::SchemaMode::Warn);

    // A schema record closes the batch before it: an op line after
    // one has no batch to join.
    let error = parse_stream(std::io::Cursor::new(format!(
        "{HEADER}\n\
         {SCHEMA_LINE}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}}\n"
    )))
    .unwrap_err();
    assert!(
        error.contains("line 3") && error.contains("not a source file header"),
        "{error}"
    );

    // A schemas-only stream is a legitimate restore.
    let alone = parse_stream(std::io::Cursor::new(format!("{SCHEMA_LINE}\n"))).unwrap();
    assert!(alone.batches.is_empty());
    assert_eq!(alone.schemas.len(), 1);

    // The empty-stream message now names every record kind.
    let error = parse_stream(std::io::Cursor::new("\n")).unwrap_err();
    assert!(error.contains("schema record"), "{error}");
    assert!(error.contains("group record"), "{error}");
}

/// The version-refusal wording, `deny_unknown_fields`, a missing
/// field, an empty `context`, a cross-record duplicate, and a
/// `schema::install`-level violation — the schema twin of
/// [`group_records_validate_their_shape_with_line_numbers`].
#[test]
fn schema_records_validate_their_shape_with_line_numbers() {
    let case = |line: &str| parse_stream(std::io::Cursor::new(format!("{line}\n"))).unwrap_err();

    // parse_group's exact wording shape (ADR 0009 §13 bullet 4).
    assert!(
        case(
            r#"{"type": "schema", "version": "2008-10-17", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "mode": "off", "closed_labels": false, "types": {}, "relations": {}}"#
        )
        .contains("schema record: version '2008-10-17' is not a format")
    );

    assert!(
        case(
            r#"{"type": "schema", "context_id": "", "mode": "off", "closed_labels": false, "types": {}, "relations": {}}"#
        )
        .contains("is not a context id")
    );

    // The id column's own byte cap — mirrors
    // `group_records_validate_their_shape_with_line_numbers`'s
    // `long` case for a group's `name`.
    let long = "x".repeat(65);
    assert!(
        case(&format!(
            r#"{{"type": "schema", "context_id": "{long}", "mode": "off", "closed_labels": false, "types": {{}}, "relations": {{}}}}"#
        ))
        .contains("65 bytes")
    );

    // Every field is required — no struct-level default, matching
    // SchemaDocument's own at-rest posture.
    assert!(
        case(r#"{"type": "schema", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "mode": "off"}"#).contains("missing field")
    );

    assert!(
        case(
            r#"{"type": "schema", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "mode": "off", "closed_labels": false, "types": {}, "relations": {}, "nope": 1}"#
        )
        .contains("unknown field")
    );

    // A structural violation `schema::install` itself catches
    // (here: the relation named the reserved type label) surfaces
    // with the line number, not just the bare violation text.
    let error = case(
        r#"{"type": "schema", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "mode": "off", "closed_labels": false, "types": {}, "relations": {"schema:type": {}}}"#,
    );
    assert!(
        error.contains("line 1") && error.contains("reserved"),
        "{error}"
    );

    // Restating one context's schema refuses the whole stream, by
    // line — mirrors a group record's own duplicate refusal.
    let error = parse_stream(std::io::Cursor::new(format!(
        "{SCHEMA_LINE}\n{SCHEMA_LINE}\n"
    )))
    .unwrap_err();
    assert!(
        error.contains("line 2") && error.contains("one record owns one context's schema"),
        "{error}"
    );
}

/// The single-batch entrance (`taguru extract` re-validating its
/// own output) never carries schema records either.
#[test]
fn parse_batch_refuses_schema_records() {
    let error = parse(&format!("{HEADER}\n{SCHEMA_LINE}\n")).unwrap_err();
    assert!(
        error.contains("schema record for context 'cef2e28b-43f0-4b6c-8201-abab0785399f'")
            && error.contains("exactly one source was expected"),
        "{error}"
    );
}

/// [`apply_schema_record`]'s own failure path, not just
/// `parse_schema`'s validation: a schema record naming a `context`
/// neither an earlier batch of the same stream nor a previous
/// request ever created returns [`SchemaApplyError::NoContext`] —
/// the CLI-specific arm `run_local`'s Pass 2 counts into
/// `schema_failures` (exit 1), and the server twin
/// `schema_import_refusal` maps to 404 `no_context`.
#[test]
fn apply_schema_record_refuses_a_context_that_does_not_exist() {
    let dir = std::env::temp_dir().join(format!(
        "taguru-ingest-schema-no-context-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

    let installed = schema::install(schema::SchemaDocument {
        record_type: schema::SchemaType::Schema,
        version: Some(crate::format::FORMAT_VERSION.to_string()),
        mode: schema::SchemaMode::Off,
        closed_labels: false,
        types: BTreeMap::new(),
        relations: BTreeMap::new(),
    })
    .unwrap();
    let error = apply_schema_record(&state, "ghost", installed).unwrap_err();
    assert!(matches!(error, SchemaApplyError::NoContext), "{error:?}");

    let _ = fs::remove_dir_all(&dir);
}

/// A line longer than the cap is refused at the cap, not buffered
/// whole first: the bounded reader stops one byte past the ceiling,
/// so a malicious 100 MiB line cannot force a 100 MiB allocation
/// before the length check runs.
#[test]
fn a_line_past_the_byte_cap_is_refused_without_buffering_it_whole() {
    let giant = "x".repeat(MAX_LINE_BYTES + 1);
    let error = parse(&format!("{HEADER}\n{giant}")).unwrap_err();
    assert!(error.contains("line cap"), "{error}");
}

/// The cap is inclusive: a line of exactly `MAX_LINE_BYTES` bytes
/// parses — only the byte past it (the sibling test above) refuses.
/// Padded with trailing whitespace (trimmed after the cap check) so
/// the line sits ON the byte cap without any field crossing its own
/// smaller cap (a passage caps at `MAX_PASSAGE_BYTES`, half this).
#[test]
fn a_line_exactly_at_the_byte_cap_is_accepted() {
    let json = "{\"passage\": \"本文。\"}";
    let line = format!("{json}{}", " ".repeat(MAX_LINE_BYTES - json.len()));
    assert_eq!(
        line.len(),
        MAX_LINE_BYTES,
        "the fixture must sit ON the cap"
    );
    let batch = parse(&format!("{HEADER}\n{line}\n")).unwrap();
    assert_eq!(batch.passage.as_deref(), Some("本文。"));
}

/// A line `split_batches` cannot parse as JSON is skipped for BOUNDARY
/// detection only — its bytes stay inside the enclosing batch's range,
/// so the owning shard (or wire chunk) still receives them verbatim
/// and answers the parse refusal itself.
#[test]
fn split_batches_keeps_unparseable_lines_inside_the_enclosing_range() {
    let body = concat!(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"s1\"}\n",
        "not json at all\n",
        "{\"type\": \"source\", \"context_id\": \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\", \"id\": \"s2\"}\n",
        "{\"assoc\": 1\n",
    )
    .as_bytes();
    let ranges = split_batches(body);
    assert_eq!(ranges.len(), 2, "{ranges:?}");
    assert!(
        body[ranges[0].clone()].ends_with(b"not json at all\n"),
        "the garbage line belongs to the batch it interrupted"
    );
    assert!(
        body[ranges[1].clone()].ends_with(b"{\"assoc\": 1\n"),
        "a truncated trailing line still rides its own batch"
    );
}

/// `apply_batch` threads its caller's deadline into the association
/// writes (issue #728): a budget already spent refuses inside the
/// batch (`deadline_exceeded`, marker left in place, retry exact)
/// instead of writing unbounded between the HTTP loop's own
/// checkpoints.
#[test]
fn apply_batch_threads_the_deadline_into_association_writes() {
    let dir = std::env::temp_dir().join(format!(
        "taguru-ingest-apply-deadline-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
    let batch = parse(&format!(
        "{}\n{}\n",
        r#"{"type": "source", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "id": "doc-1", "create": {"name": "sake", "description": "d"}}"#,
        r#"{"subject": "a", "label": "b", "object": "c", "weight": 1.0}"#,
    ))
    .unwrap();

    let refused = apply_batch(&state, &batch, Deadline::after(std::time::Duration::ZERO))
        .expect_err("a spent budget must refuse the association write");
    assert!(
        matches!(
            refused,
            ApplyRefusal::AccessPartway {
                passage_stored: false,
                applied: 0,
                error: crate::registry::AccessError::DeadlineExceeded,
            }
        ),
        "{refused:?}"
    );
    // The refusal came AFTER the marker opened (the retraction and any
    // passage already ran) — the marker must survive it, saying the
    // source may be half-applied until the documented repair runs.
    assert_eq!(
        crate::registry::import_marker_paths(&dir, &state.stem_of("sake").unwrap()).len(),
        1,
        "a deadline refusal mid-batch keeps its import marker"
    );

    // The same batch under no budget applies — the refusal above came
    // from the deadline alone — and the completed retry clears the
    // marker, exactly the retry-is-exact contract.
    let applied = apply_batch(&state, &batch, Deadline::unbounded()).unwrap();
    assert_eq!(applied.associations, 1);
    assert!(
        crate::registry::import_marker_paths(&dir, &state.stem_of("sake").unwrap()).is_empty(),
        "the completed retry clears the marker"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Source metadata (#167) rides the passage line; a pre-metadata
/// line still parses (all three fields default), and the tag
/// vocabulary is the same one the HTTP store enforces.
#[test]
fn passage_line_metadata_parses_validates_and_defaults() {
    let batch = parse(&format!(
        "{HEADER}\n\
         {{\"passage\": \"本文。\", \"stored_at\": 1700000000, \"date\": 1000, \
          \"tags\": [\"酒\", \"蔵\"]}}\n"
    ))
    .unwrap();
    assert_eq!(batch.stored_at, Some(1_700_000_000));
    assert_eq!(batch.date, Some(1_000));
    assert_eq!(batch.tags, vec!["酒".to_string(), "蔵".to_string()]);

    let bare = parse(&format!("{HEADER}\n{{\"passage\": \"本文。\"}}\n")).unwrap();
    assert_eq!(
        (bare.stored_at, bare.date, bare.tags.len()),
        (None, None, 0)
    );

    let empty = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\", \"tags\": [\"\"]}}\n"
    ))
    .unwrap_err();
    assert!(empty.contains("tag"), "{empty}");
    let oversized = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\", \"tags\": [\"{}\"]}}\n",
        "t".repeat(crate::api::MAX_TAG_BYTES + 1)
    ))
    .unwrap_err();
    assert!(oversized.contains("exceeds"), "{oversized}");
    let too_many = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\", \"tags\": [{}]}}\n",
        (0..=crate::api::MAX_TAGS_PER_SOURCE)
            .map(|i| format!("\"t{i}\""))
            .collect::<Vec<_>>()
            .join(", ")
    ))
    .unwrap_err();
    assert!(too_many.contains("at most"), "{too_many}");
}

#[test]
fn a_question_line_rides_the_batch_and_needs_a_passage_to_attach_to() {
    let batch = parse(&format!(
        "{HEADER}\n\
         {{\"passage\": \"一つ目。\\n\\n二つ目。\"}}\n\
         {{\"paragraph\": 1, \"question\": \"二つ目は何?\"}}\n"
    ))
    .unwrap();
    assert_eq!(batch.questions, vec![(1, "二つ目は何?".to_string())]);
    assert!(
        batch.describe().contains("1 question(s)"),
        "{}",
        batch.describe()
    );

    // The same question line without a passage has nothing to name.
    let error = parse(&format!(
        "{HEADER}\n{{\"paragraph\": 1, \"question\": \"二つ目は何?\"}}\n"
    ))
    .unwrap_err();
    assert!(error.contains("no passage line"), "{error}");
}

#[test]
fn more_than_the_per_paragraph_question_cap_in_one_file_is_refused() {
    let questions: String = (0..=crate::api::MAX_QUESTIONS_PER_PARAGRAPH)
        .map(|i| format!("{{\"paragraph\": 0, \"question\": \"言い換え{i}?\"}}\n"))
        .collect();
    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n{questions}"
    ))
    .unwrap_err();
    assert!(
        error.contains("already carries") && error.contains("the cap"),
        "{error}"
    );

    let long = "q".repeat(crate::api::MAX_QUESTION_BYTES + 1);
    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n{{\"paragraph\": 0, \"question\": \"{long}\"}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("question") && error.contains("cap"),
        "{error}"
    );
}

/// A doc2query generator repeating itself, or a batch author pasting
/// the same line twice, must not burn two of the paragraph's capped
/// slots on text that says nothing new — it folds into one entry,
/// matching the `group`-list dedup elsewhere in this file.
#[test]
fn a_repeated_question_on_the_same_paragraph_folds_into_one_entry() {
    let batch = parse(&format!(
        "{HEADER}\n\
         {{\"passage\": \"本文。\"}}\n\
         {{\"paragraph\": 0, \"question\": \"何?\"}}\n\
         {{\"paragraph\": 0, \"question\": \"何?\"}}\n"
    ))
    .unwrap();
    assert_eq!(batch.questions, vec![(0, "何?".to_string())]);

    // The repeat must not spend one of the paragraph's capped slots
    // either: MAX_QUESTIONS_PER_PARAGRAPH distinct questions plus one
    // repeat of the first must still fit under the cap.
    let distinct: String = (0..crate::api::MAX_QUESTIONS_PER_PARAGRAPH)
        .map(|i| format!("{{\"paragraph\": 0, \"question\": \"言い換え{i}?\"}}\n"))
        .collect();
    let batch = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n{distinct}\
         {{\"paragraph\": 0, \"question\": \"言い換え0?\"}}\n"
    ))
    .unwrap();
    assert_eq!(
        batch.questions.len(),
        crate::api::MAX_QUESTIONS_PER_PARAGRAPH
    );
}

#[test]
fn a_section_line_rides_the_batch_and_needs_a_passage_to_attach_to() {
    let batch = parse(&format!(
        "{HEADER}\n\
         {{\"passage\": \"導入。\\n\\n本編。\"}}\n\
         {{\"paragraph\": 1, \"section\": \"本編\"}}\n"
    ))
    .unwrap();
    assert_eq!(batch.sections, vec![(1, "本編".to_string())]);
    assert!(
        batch.describe().contains("1 section(s)"),
        "{}",
        batch.describe()
    );

    // The same section line without a passage has nothing to name.
    let error = parse(&format!(
        "{HEADER}\n{{\"paragraph\": 1, \"section\": \"本編\"}}\n"
    ))
    .unwrap_err();
    assert!(error.contains("no passage line"), "{error}");
}

#[test]
fn a_locator_line_rides_the_batch_and_needs_a_passage_to_attach_to() {
    let batch = parse(&format!(
        "{HEADER}\n\
         {{\"passage\": \"導入。\\n\\n本編。\"}}\n\
         {{\"paragraph\": 1, \"locator\": {{\"kind\": \"page\", \"value\": \"12\"}}}}\n"
    ))
    .unwrap();
    assert_eq!(
        batch.locators,
        vec![(
            1,
            crate::passages::Locator {
                kind: "page".to_string(),
                value: "12".to_string(),
            }
        )]
    );
    assert!(
        batch.describe().contains("1 locator(s)"),
        "{}",
        batch.describe()
    );

    // The same locator line without a passage has nothing to name.
    let error = parse(&format!(
        "{HEADER}\n{{\"paragraph\": 1, \"locator\": {{\"kind\": \"page\", \"value\": \"12\"}}}}\n"
    ))
    .unwrap_err();
    assert!(error.contains("no passage line"), "{error}");
}

#[test]
fn an_association_with_a_paragraph_needs_a_passage_to_attach_to() {
    // A paragraph locator on an association resolves against THIS
    // batch's passage, so it parses fine when the passage is present.
    let batch = parse(&format!(
        "{HEADER}\n\
         {{\"passage\": \"導入。\\n\\n本編。\"}}\n\
         {{\"subject\": \"青嶺酒造\", \"label\": \"創業年\", \"object\": \"1907年\", \"weight\": 1.0, \"paragraph\": 1}}\n"
    ))
    .unwrap();
    assert_eq!(batch.associations[0].paragraph, Some(1));

    // The same locator with no passage line has nothing to name, and
    // apply retracts the source first — so it must be refused rather
    // than persisted into a passage that will not exist.
    let error = parse(&format!(
        "{HEADER}\n\
         {{\"subject\": \"青嶺酒造\", \"label\": \"創業年\", \"object\": \"1907年\", \"weight\": 1.0, \"paragraph\": 1}}\n"
    ))
    .unwrap_err();
    assert!(error.contains("no passage line"), "{error}");

    // A plain association (no locator) still stands on its own.
    parse(&format!(
        "{HEADER}\n\
         {{\"subject\": \"青嶺酒造\", \"label\": \"創業年\", \"object\": \"1907年\", \"weight\": 1.0}}\n"
    ))
    .unwrap();
}

#[test]
fn report_surfaces_a_dropped_passage_that_was_not_replaced() {
    let batch = parse(HEADER).unwrap();

    // A passage was retracted and the batch brought no replacement:
    // the loss must show in the report, never vanish silently.
    let dropped = Applied {
        created: false,
        retracted: 3,
        associations: 0,
        aliases: 0,
        passage_stored: false,
        passage_dropped: true,
        questions_stored: 0,
        questions_dropped: 0,
        sections_stored: 0,
        sections_dropped: 0,
        locators_stored: 0,
        locators_dropped: 0,
        annotations_stored: 0,
        association_paragraphs_dropped: 0,
        schema_violations: 0,
        schema_issues: Vec::new(),
    };
    let line = report(&batch, &dropped);
    assert!(line.contains("previous passage dropped"), "{line}");

    // A batch that carries a replacement reads as a store, not a
    // drop, even though the prior passage was removed to make room.
    let replaced = Applied {
        passage_stored: true,
        ..dropped
    };
    let line = report(&batch, &replaced);
    assert!(line.contains("passage stored"), "{line}");
    assert!(!line.contains("dropped"), "{line}");
    assert!(!line.contains("annotation"), "{line}");

    let restored = Applied {
        annotations_stored: 2,
        ..replaced
    };
    let line = report(&batch, &restored);
    assert!(line.contains(", +2 annotation(s)"), "{line}");
}

#[test]
fn a_section_beyond_the_byte_cap_is_refused() {
    let long = "s".repeat(crate::api::MAX_SECTION_BYTES + 1);
    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n{{\"paragraph\": 0, \"section\": \"{long}\"}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("section") && error.contains("cap"),
        "{error}"
    );
}

#[test]
fn a_malformed_section_line_is_refused_by_line_number() {
    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n{{\"paragraph\": \"zero\", \"section\": \"見出し\"}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("line 3") && error.contains("section"),
        "{error}"
    );
}

#[test]
fn a_locator_value_beyond_the_byte_cap_is_refused() {
    let long = "s".repeat(crate::api::MAX_LOCATOR_VALUE_BYTES + 1);
    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n\
         {{\"paragraph\": 0, \"locator\": {{\"kind\": \"page\", \"value\": \"{long}\"}}}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("locator.value") && error.contains("cap"),
        "{error}"
    );
}

#[test]
fn a_locator_kind_beyond_the_byte_cap_is_refused() {
    let long = "k".repeat(crate::api::MAX_LOCATOR_KIND_BYTES + 1);
    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n\
         {{\"paragraph\": 0, \"locator\": {{\"kind\": \"{long}\", \"value\": \"1\"}}}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("locator.kind") && error.contains("cap"),
        "{error}"
    );
}

#[test]
fn an_empty_locator_kind_or_value_is_refused() {
    for locator in [
        r#"{"kind": "", "value": "1"}"#,
        r#"{"kind": "page", "value": ""}"#,
    ] {
        let error = parse(&format!(
            "{HEADER}\n{{\"passage\": \"本文。\"}}\n\
             {{\"paragraph\": 0, \"locator\": {locator}}}\n"
        ))
        .unwrap_err();
        assert!(
            error.contains("line 3") && error.contains("must not be empty"),
            "{error}"
        );
    }
}

#[test]
fn a_malformed_locator_line_is_refused_by_line_number() {
    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n\
         {{\"paragraph\": \"zero\", \"locator\": {{\"kind\": \"page\", \"value\": \"1\"}}}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("line 3") && error.contains("locator"),
        "{error}"
    );
}

#[test]
fn a_locator_line_with_an_unknown_field_is_refused() {
    let error = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n\
         {{\"paragraph\": 0, \"locator\": {{\"kind\": \"page\", \"value\": \"1\", \"page\": 1}}}}\n"
    ))
    .unwrap_err();
    assert!(error.contains("line 3"), "{error}");
}

#[test]
fn weights_and_name_sizes_are_capped_like_the_api() {
    let error = parse(&format!(
        "{HEADER}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1e300}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("line 2") && error.contains("weight"),
        "{error}"
    );

    let long = "x".repeat(MAX_NAME_BYTES + 1);
    let error = parse(&format!(
        "{HEADER}\n\
         {{\"subject\": \"{long}\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}}\n"
    ))
    .unwrap_err();
    assert!(
        error.contains("line 2") && error.contains("subject"),
        "{error}"
    );

    let error = parse(&format!(
        "{{\"type\": \"source\", \"context\": \"{}\", \"id\": \"s\"}}\n",
        "c".repeat(MAX_CONTEXT_NAME_BYTES + 1)
    ))
    .unwrap_err();
    assert!(error.contains("context"), "{error}");
}

#[test]
fn empty_subject_label_or_object_is_refused() {
    for (field, line) in [
        (
            "subject",
            r#"{"subject": "", "label": "l", "object": "b", "weight": 1.0}"#,
        ),
        (
            "label",
            r#"{"subject": "a", "label": "", "object": "b", "weight": 1.0}"#,
        ),
        (
            "object",
            r#"{"subject": "a", "label": "l", "object": "", "weight": 1.0}"#,
        ),
    ] {
        let error = parse(&format!("{HEADER}\n{line}\n")).unwrap_err();
        assert!(
            error.contains("line 2") && error.contains(field) && error.contains("empty"),
            "{field}: {error}"
        );
    }

    // Every field non-empty still parses fine.
    let batch = parse(&format!(
        "{HEADER}\n{{\"subject\": \"a\", \"label\": \"l\", \"object\": \"b\", \"weight\": 1.0}}\n"
    ))
    .unwrap();
    assert_eq!(batch.associations.len(), 1);
}

/// `strip_create` is what lets promote guarantee "never mints the
/// destination" (ADR 0018): the stripped batch must refuse a missing
/// `context` outright where the unstripped one would create it.
#[test]
fn a_stripped_create_block_downgrades_creation_to_a_no_context_refusal() {
    let dir = std::env::temp_dir().join(format!("taguru-ingest-strip-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

    let mut batch = parse(
        "{\"type\": \"source\", \"context_id\": \"017a80b6-80ac-4531-b4ca-a82c4659f007\", \"id\": \"doc-1\", \"create\": {\"name\": \"perm\"}}\n\
         {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n",
    )
    .unwrap();
    batch.strip_create();
    assert!(batch.create.is_none());
    let refusal = apply_batch(&state, &batch, Deadline::unbounded()).unwrap_err();
    assert!(
        matches!(refusal, ApplyRefusal::NoContext(ref context) if context == "017a80b6-80ac-4531-b4ca-a82c4659f007"),
        "{refusal:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_line_that_is_no_known_shape_names_the_known_shapes() {
    let error = parse(&format!("{HEADER}\n{{\"foo\": 1}}\n")).unwrap_err();
    assert!(
        error.contains("line 2") && error.contains("association"),
        "{error}"
    );
}

/// The batch-open marker around `apply_batch`'s four mutations:
/// absent after success, never opened at all for a batch whose
/// alias step is predicted to fail before anything runs, gone
/// again once the documented repair — re-importing the source —
/// completes. A marker surviving a genuine mid-batch refusal (one
/// prediction cannot catch, e.g. a disk fault) is covered
/// separately by
/// [`apply_batch_refuses_when_an_unreplaced_passage_cannot_be_retracted`].
#[test]
fn apply_batch_brackets_its_steps_with_the_import_marker() {
    let dir = std::env::temp_dir().join(format!("taguru-ingest-marker-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

    // A completed batch leaves no marker: its truth is fully on disk.
    let happy = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \"create\": {\"name\": \"sake\"}}\n\
         {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n",
    )
    .unwrap();
    apply_batch(&state, &happy, Deadline::unbounded()).unwrap();
    let stem = state.stem_of("sake").unwrap();
    assert!(
        crate::registry::import_marker_paths(&dir, &stem).is_empty(),
        "a completed batch clears its marker"
    );

    // A batch whose alias step is predicted to fail is refused
    // before anything runs: no marker opens for it to keep. (An
    // alias to a canonical nothing interned — the same rejection
    // `add_alias` would raise for real, just caught here first.)
    let torn = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}\n\
         {\"alias\": \"Aomine\", \"canonical\": \"存在しない\", \"kind\": \"concept\"}\n",
    )
    .unwrap();
    let refusal = apply_batch(&state, &torn, Deadline::unbounded()).unwrap_err();
    assert!(matches!(refusal, ApplyRefusal::Rejected(_)));
    assert_eq!(
        crate::registry::import_marker_paths(&dir, &stem).len(),
        0,
        "a predicted rejection opens no marker"
    );

    // A corrected batch for the same source applies cleanly —
    // there was never a tear to repair, just a rejected batch
    // that nothing depended on.
    let fixed = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-2\"}\n\
         {\"subject\": \"青嶺酒造\", \"label\": \"銘柄\", \"object\": \"青嶺\", \"weight\": 1.0}\n\
         {\"alias\": \"Aomine\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}\n",
    )
    .unwrap();
    apply_batch(&state, &fixed, Deadline::unbounded()).unwrap();
    assert!(
        crate::registry::import_marker_paths(&dir, &stem).is_empty(),
        "a normal import leaves no marker"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// The idempotent-importer opt-out (issue #443 item 2): with
/// `import_markers_enabled: false` the durable batch-open marker is
/// never written — its fsyncs were the point of opting out — while
/// `clear_import_marker` stays active, so a completed batch still
/// heals a stale marker left behind by a marker-enabled run that
/// crashed mid-batch (re-importing the source IS that marker's
/// documented repair).
#[test]
fn disabled_import_markers_write_nothing_but_still_heal_stale_ones() {
    let dir = std::env::temp_dir().join(format!(
        "taguru-ingest-marker-optout-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot_with(
        dir.clone(),
        usize::MAX,
        None,
        crate::registry::BootOptions {
            import_markers_enabled: false,
            ..Default::default()
        },
    )
    .unwrap();

    // The context first (markers disabled, so this leaves no marker
    // of its own) — the stale marker below must sit at ITS stem, the
    // same file family an earlier marker-enabled run of this same
    // context would have written into.
    state
        .create_if_absent(
            "cef2e28b-43f0-4b6c-8201-abab0785399f",
            "sake",
            crate::registry::ContextMeta::default(),
        )
        .map_err(|_| "create")
        .unwrap();
    let stem = state.stem_of("sake").unwrap();

    // The open is the gated half: an explicit call lands no file.
    state
        .open_import_marker(&state.id_of("sake"), "doc-1")
        .unwrap();
    assert!(
        crate::registry::import_marker_paths(&dir, &stem).is_empty(),
        "a disabled marker must not touch the disk"
    );

    // A stale marker from an earlier marker-enabled run: the batch
    // that re-imports its source must still clear it.
    let stale = crate::registry::import_marker_path(&dir, &stem, "doc-1");
    fs::write(&stale, "{\"context\": \"sake\", \"source\": \"doc-1\"}").unwrap();
    let batch = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \"create\": {\"name\": \"sake\"}}\n\
         {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n",
    )
    .unwrap();
    apply_batch(&state, &batch, Deadline::unbounded()).unwrap();
    assert!(
        !stale.exists(),
        "a completed batch still heals a stale marker"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// An associations-only re-import (no passage line in this batch)
/// for a source that already has one on disk: the differential
/// sync still retracts that old passage first, same as any other
/// batch. If the retraction genuinely fails to remove it — not
/// "there was nothing to remove" — nothing later in this batch
/// will ever overwrite the stale copy, so the batch must refuse
/// and keep its marker rather than clear it over a source whose
/// truth is now half-applied.
#[test]
fn apply_batch_refuses_when_an_unreplaced_passage_cannot_be_retracted() {
    let mut exhausted = false;
    let mut saw_the_refusal = false;
    for failure in 0..24 {
        let dir = std::env::temp_dir().join(format!(
            "taguru-ingest-marker-passage-fault-{failure}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

        let seeded = parse(
            "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \"create\": {\"name\": \"sake\"}}\n\
             {\"passage\": \"杜氏は高瀬。\"}\n\
             {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n",
        )
        .unwrap();
        apply_batch(&state, &seeded, Deadline::unbounded()).unwrap();

        let reimport = parse(
            "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\"}\n\
             {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬2\", \"weight\": 1.0}\n",
        )
        .unwrap();

        crate::storage::fail_persistence_ops_after(failure);
        let result = apply_batch(&state, &reimport, Deadline::unbounded());
        let past_end = crate::storage::clear_persistence_fault();

        if let Err(ApplyRefusal::Io(message)) = &result
            && message.contains("could not be retracted")
        {
            saw_the_refusal = true;
            assert_eq!(
                crate::registry::import_marker_paths(&dir, &state.stem_of("sake").unwrap()).len(),
                1,
                "step {failure}: refusing to retract an unreplaced passage still \
                 cleared the marker"
            );
            // The documented repair still converges: retrying the
            // same associations-only batch re-attempts the
            // retraction (idempotent per-source) with the fault
            // now cleared.
            apply_batch(&state, &reimport, Deadline::unbounded()).unwrap();
            assert!(
                crate::registry::import_marker_paths(&dir, &state.stem_of("sake").unwrap())
                    .is_empty(),
                "step {failure}: repair did not clear the marker"
            );
        }

        drop(state);
        let _ = fs::remove_dir_all(&dir);

        if past_end {
            exhausted = true;
            break;
        }
    }
    assert!(
        exhausted,
        "sweep bound too small to reach past every persistence step"
    );
    assert!(
        saw_the_refusal,
        "the sweep never reached the passage-retract fault point"
    );
}

/// `Applied::passage_dropped` is documented as "retracted AND no
/// replacement carried" — `preview_batch` implements exactly that
/// AND, so a routine re-import that supplies a replacement passage
/// must report `passage_dropped: false` from both entrances alike.
#[test]
fn a_preview_lets_a_later_batch_ride_the_create_of_an_earlier_one_in_the_stream() {
    let dir = std::env::temp_dir().join(format!(
        "taguru-ingest-preview-seeded-create-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

    let first = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \"create\": {\"name\": \"sake\"}}\n\
         {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n",
    )
    .unwrap();
    let later = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"b.md\"}\n\
         {\"subject\": \"蔵\", \"label\": \"産地\", \"object\": \"灘\", \"weight\": 1.0}\n",
    )
    .unwrap();

    // Alone, the later batch names a context that does not exist and
    // carries no create block: refused.
    assert!(matches!(
        preview_batch(&state, &later, &PreviewSeeds::default()),
        Err(ApplyRefusal::NoContext(_))
    ));

    // After the first batch previews clean and is absorbed, the real
    // import's first batch would have created the context — the later
    // one previews clean, and the context itself is still never made.
    let mut seeds = PreviewSeeds::default();
    let created = preview_batch(&state, &first, &seeds).unwrap();
    assert!(created.created);
    seeds.absorb(&state, &first);
    let followed = preview_batch(&state, &later, &seeds).unwrap();
    assert!(!followed.created, "the earlier batch's create stands in");
    assert!(
        !state.context_id_exists("cef2e28b-43f0-4b6c-8201-abab0785399f"),
        "a preview creates nothing"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn apply_and_preview_agree_that_a_replaced_passage_is_not_dropped() {
    let dir = std::env::temp_dir().join(format!(
        "taguru-ingest-passage-replace-parity-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

    let seeded = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \"create\": {\"name\": \"sake\"}}\n\
         {\"passage\": \"杜氏は高瀬。\"}\n",
    )
    .unwrap();
    apply_batch(&state, &seeded, Deadline::unbounded()).unwrap();

    let reimport = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\"}\n\
         {\"passage\": \"杜氏は高瀬二代目。\"}\n",
    )
    .unwrap();

    let previewed = preview_batch(&state, &reimport, &PreviewSeeds::default()).unwrap();
    assert!(
        !previewed.passage_dropped,
        "preview: a replacement passage was carried, so nothing was dropped"
    );

    let applied = apply_batch(&state, &reimport, Deadline::unbounded()).unwrap();
    assert!(
        !applied.passage_dropped,
        "apply: a replacement passage was carried, so nothing was dropped, \
         matching preview_batch's own report for the identical batch"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// A batch that pairs a valid association with a conflicting
/// alias, aimed at a `context` that does not exist yet, is refused
/// before the association ever lands: predicting the alias step's
/// outcome up front means a batch that would otherwise write the
/// association and only then fail on its alias no longer gets to
/// write anything at all — not even the `context` it would have
/// created.
#[test]
fn a_predicted_alias_rejection_creates_nothing_and_applies_nothing() {
    let dir = std::env::temp_dir().join(format!(
        "taguru-ingest-predicted-rejection-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();

    let torn = parse(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \"create\": {\"name\": \"sake\"}}\n\
         {\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
         {\"alias\": \"Aomine\", \"canonical\": \"存在しない\", \"kind\": \"concept\"}\n",
    )
    .unwrap();
    let refusal = apply_batch(&state, &torn, Deadline::unbounded()).unwrap_err();
    assert!(
        matches!(refusal, ApplyRefusal::Rejected(_)),
        "expected a predicted rejection, got {refusal:?}"
    );
    assert!(!refusal.wrote_anything());
    assert_eq!(refusal.ops_written(), 0);
    assert!(
        state.directory_entry("sake").is_none(),
        "a predicted rejection must not create the context the batch named"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ops_written_counts_what_landed_before_the_refusal() {
    assert_eq!(ApplyRefusal::NoContext("sake".to_string()).ops_written(), 0);
    assert_eq!(ApplyRefusal::Io("boom".to_string()).ops_written(), 0);
    assert_eq!(ApplyRefusal::Access(AccessError::NotFound).ops_written(), 0);
    assert_eq!(
        ApplyRefusal::Partial {
            applied: 5,
            message: "boom".to_string(),
            full: false,
        }
        .ops_written(),
        5
    );
    assert_eq!(
        ApplyRefusal::AccessPartway {
            passage_stored: false,
            applied: 6,
            error: AccessError::DeadlineExceeded,
        }
        .ops_written(),
        6
    );
    assert_eq!(
        ApplyRefusal::AnnotationsUnpersisted {
            applied: 7,
            message: "boom".to_string(),
        }
        .ops_written(),
        7
    );
    assert_eq!(
        ApplyRefusal::Rejected(AliasRejection {
            namespace: AliasNamespace::Concept,
            alias: "a".to_string(),
            canonical: "c".to_string(),
            error: AliasError::UnknownCanonical,
        })
        .ops_written(),
        0
    );
    let schema_refusal = ApplyRefusal::Schema(super::rejection::SchemaRejection {
        issues: Vec::new(),
        total: 0,
        reserved: false,
    });
    assert_eq!(schema_refusal.ops_written(), 0);
    assert!(!schema_refusal.wrote_anything());
}

/// Move one deterministic filesystem failure through the complete
/// import: marker, source retraction, passage store, associations,
/// aliases, and marker unlink. A stopped batch keeps its marker;
/// a failure before the marker applies nothing; and any swallowed
/// best-effort failure must still leave a complete, retryable truth.
#[test]
fn every_import_persistence_failure_is_detected_or_fully_repaired() {
    let mut exhausted = false;
    for failure in 0..24 {
        let dir = std::env::temp_dir().join(format!(
            "taguru-ingest-fault-{failure}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create_if_absent(
                "cef2e28b-43f0-4b6c-8201-abab0785399f",
                "sake",
                ContextMeta::default(),
            )
            .unwrap();
        let batch = parse(
            "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\"}\n\
             {\"passage\": \"青嶺酒造の杜氏は高瀬。\"}\n\
             {\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
             {\"alias\": \"青嶺\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}\n",
        )
        .unwrap();

        crate::storage::fail_persistence_ops_after(failure);
        let first = apply_batch(&state, &batch, Deadline::unbounded());
        let past_end = crate::storage::clear_persistence_fault();
        // The marker sits in the context's id-stem family; a failure
        // early enough that no context registered also means no
        // marker could have been opened.
        let marker = state
            .stem_of("sake")
            .map(|stem| crate::registry::import_marker_path(&dir, &stem, "doc-1"));
        let marker_exists = marker.as_ref().is_some_and(|marker| marker.exists());

        if past_end {
            assert!(
                first.is_ok(),
                "the past-end attempt must complete: {first:?}"
            );
            assert!(!marker_exists);
        } else {
            if let Err(refusal) = &first {
                let before_marker = refusal.text().contains("marker not persisted");
                assert_eq!(
                    marker_exists, !before_marker,
                    "a stopped batch at step {failure} lost its tear witness: {refusal:?}"
                );
                if let ApplyRefusal::Partial { applied, .. } = refusal {
                    assert_eq!(
                        refusal.ops_written(),
                        *applied,
                        "step {failure}: ops_written must mirror the partial \
                         refusal's own running total"
                    );
                }
            }
            // Re-import is the documented repair and is exact even
            // when the injected error was swallowed after a fully
            // superseding write or only prevented marker cleanup.
            apply_batch(&state, &batch, Deadline::unbounded()).unwrap();
            let marker =
                crate::registry::import_marker_path(&dir, &state.stem_of("sake").unwrap(), "doc-1");
            assert!(
                !marker.exists(),
                "repair did not clear failure step {failure}"
            );
        }

        assert_eq!(
            state
                .read_context(&state.id_of("sake"), |context| context.association_count())
                .unwrap(),
            1,
            "retry at step {failure} was not idempotent"
        );
        assert_eq!(
            state
                .read_context(&state.id_of("sake"), |context| context.resolve("青嶺")[0]
                    .name
                    .clone())
                .unwrap(),
            "青嶺酒造",
            "alias step {failure} did not land"
        );
        assert_eq!(
            state
                .lookup_passages(&state.id_of("sake"), &["doc-1".to_string()])
                .unwrap()
                .unwrap()
                .0["doc-1"],
            "青嶺酒造の杜氏は高瀬。"
        );
        drop(state);
        let _ = fs::remove_dir_all(&dir);
        if past_end {
            exhausted = true;
            break;
        }
    }
    assert!(exhausted, "import exceeded the persistence sweep bound");
}

#[test]
fn directories_expand_to_their_sorted_jsonl_files() {
    let dir = std::env::temp_dir().join(format!("taguru-ingest-expand-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("b.jsonl"), "x").unwrap();
    fs::write(dir.join("a.jsonl"), "x").unwrap();
    fs::write(dir.join("ignored.txt"), "x").unwrap();
    // A subdirectory that happens to be named like a batch file
    // must never ride along: `fs::File::open` on it would fail
    // with a confusing "Is a directory" error far from here,
    // instead of `expand` just not collecting it in the first
    // place.
    fs::create_dir_all(dir.join("c.jsonl")).unwrap();
    let files = expand(&[dir.to_string_lossy().into_owned()]).unwrap();
    let names: Vec<_> = files
        .iter()
        .map(|p| p.file_name().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(names, ["a.jsonl", "b.jsonl"]);

    let empty = dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let error = expand(&[empty.to_string_lossy().into_owned()]).unwrap_err();
    assert!(error.contains("no .jsonl files"), "{error}");
    let _ = fs::remove_dir_all(&dir);
}

fn unit(label: &str, bytes: usize) -> Unit {
    Unit {
        text: "x".repeat(bytes),
        label: label.to_string(),
        kind: UnitKind::Batch,
    }
}

#[test]
fn pack_chunks_fills_each_chunk_up_to_the_budget_without_splitting_a_unit() {
    let units = vec![unit("a", 40), unit("b", 40), unit("c", 40), unit("d", 5)];
    let queue = pack_chunks(units, 100);
    // a+b = 80 (fits); +c = 120 (over 100) → c starts the next
    // chunk; c+d = 45 (fits, and nothing follows).
    let sizes: Vec<usize> = queue.iter().map(Chunk::size).collect();
    assert_eq!(sizes, vec![80, 45], "{sizes:?}");
    assert_eq!(queue[0].units.len(), 2);
    assert_eq!(queue[1].units.len(), 2);
}

#[test]
fn pack_chunks_never_splits_a_single_oversized_unit_across_two_chunks() {
    // A unit alone over budget still rides whole in its own chunk
    // — pack_chunks never refuses; the caller checks this case
    // before packing (run_remote's pre-send hard-error).
    let units = vec![unit("small", 10), unit("huge", 500)];
    let queue = pack_chunks(units, 100);
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].units.len(), 1);
    assert_eq!(queue[1].units.len(), 1);
    assert_eq!(queue[1].units[0].label, "huge");
}

#[test]
fn pack_chunks_on_an_empty_input_is_an_empty_queue() {
    assert!(pack_chunks(Vec::new(), 100).is_empty());
}

#[test]
fn chunk_halve_splits_at_the_unit_boundary_closest_to_half_the_bytes() {
    let chunk = Chunk {
        units: vec![unit("one", 10), unit("two", 10), unit("three", 80)],
    };
    let (first, second) = chunk.halve();
    assert_eq!(
        first.units.len(),
        2,
        "{:?}",
        first.units.iter().map(|u| &u.label).collect::<Vec<_>>()
    );
    assert_eq!(second.units.len(), 1);
    assert_eq!(second.units[0].label, "three");
}

#[test]
fn chunk_halve_never_produces_an_empty_half_on_two_units() {
    // Even a lopsided two-unit chunk (one unit far bigger than the
    // other) must still split into one unit per half — the split
    // point is clamped to 1..len-1, never 0 or len.
    let chunk = Chunk {
        units: vec![unit("big", 90), unit("small", 10)],
    };
    let (first, second) = chunk.halve();
    assert_eq!(first.units.len(), 1);
    assert_eq!(second.units.len(), 1);
    assert_eq!(first.units[0].label, "big");
    assert_eq!(second.units[0].label, "small");
}

/// A unit that brings the pending chunk to exactly the budget still
/// rides in it — the budget is inclusive.
#[test]
fn pack_chunks_keeps_a_unit_that_lands_exactly_on_the_budget() {
    let queue = pack_chunks(vec![unit("a", 50), unit("b", 50), unit("c", 1)], 100);
    let sizes: Vec<usize> = queue.iter().map(Chunk::size).collect();
    assert_eq!(sizes, vec![100, 1], "{sizes:?}");
}

/// The split lands at the first unit whose running total reaches half
/// the bytes — not later, even when the remaining units are small.
#[test]
fn chunk_halve_splits_where_the_running_total_first_reaches_half() {
    let chunk = Chunk {
        units: vec![unit("a", 30), unit("b", 30), unit("c", 30), unit("d", 10)],
    };
    let (first, second) = chunk.halve();
    assert_eq!(first.size(), 60);
    assert_eq!(second.size(), 40);
    assert_eq!(second.units[0].label, "c");
}

fn group_unit(id: &str, children: &[&str]) -> Unit {
    Unit {
        text: crate::export::render_group(&crate::groups::StoredGroup {
            id: id.to_string(),
            name: format!("name of {id}"),
            description: String::new(),
            context_ids: BTreeSet::new(),
            group_ids: children.iter().map(|child| child.to_string()).collect(),
        }),
        label: id.to_string(),
        kind: UnitKind::Group,
    }
}

fn sized(mut unit: Unit, bytes: usize) -> Unit {
    let padding = bytes
        .checked_sub(unit.text.len())
        .expect("the unit is already longer than the requested size");
    unit.text.push_str(&" ".repeat(padding));
    unit
}

fn labels(chunk: &Chunk) -> Vec<&str> {
    chunk.units.iter().map(|unit| unit.label.as_str()).collect()
}

fn labels_of_each(queue: &VecDeque<Chunk>) -> Vec<Vec<&str>> {
    queue.iter().map(labels).collect()
}

fn halved_down_to(chunk: Chunk, budget: usize) -> Vec<Chunk> {
    if chunk.size() <= budget || chunk.units.len() == 1 {
        return vec![chunk];
    }
    let (first, second) = chunk.halve();
    let mut pieces = halved_down_to(first, budget);
    pieces.extend(halved_down_to(second, budget));
    pieces
}

fn assert_no_piece_names_a_later_child(pieces: &[Chunk], nesting: &[(&str, &[&str])]) {
    let mut sent: BTreeSet<&str> = BTreeSet::new();
    for piece in pieces {
        let riding: BTreeSet<&str> = labels(piece).into_iter().collect();
        for label in labels(piece) {
            let (_, children) = nesting
                .iter()
                .find(|(id, _)| *id == label)
                .expect("every unit is one of the nested groups");
            for child in *children {
                assert!(
                    sent.contains(child) || riding.contains(child),
                    "{label} is sent before its child {child}: {:?}",
                    pieces.iter().map(labels).collect::<Vec<_>>()
                );
            }
        }
        sent.extend(riding);
    }
}

#[test]
fn pack_chunks_keeps_the_group_units_in_the_last_chunk_when_they_fit_beside_it() {
    let units = vec![
        unit("a", 600),
        unit("b", 600),
        sized(group_unit("parent", &["child"]), 200),
        sized(group_unit("child", &[]), 200),
    ];
    let queue = pack_chunks(units, 1000);
    assert_eq!(
        labels_of_each(&queue),
        vec![vec!["a"], vec!["b", "parent", "child"]]
    );
}

#[test]
fn pack_chunks_moves_every_group_unit_to_a_chunk_of_its_own_when_one_would_not_fit() {
    let units = vec![
        unit("a", 600),
        sized(group_unit("parent", &["child"]), 300),
        sized(group_unit("child", &[]), 300),
    ];
    let queue = pack_chunks(units, 1000);
    assert_eq!(
        labels_of_each(&queue),
        vec![vec!["a"], vec!["parent", "child"]]
    );

    let exactly_full = vec![
        unit("a", 400),
        sized(group_unit("parent", &["child"]), 300),
        sized(group_unit("child", &[]), 300),
    ];
    assert_eq!(
        labels_of_each(&pack_chunks(exactly_full, 1000)),
        vec![vec!["a", "parent", "child"]]
    );
}

#[test]
fn pack_chunks_leaves_group_units_over_the_budget_in_one_chunk_for_the_halving() {
    let units = vec![
        unit("a", 100),
        sized(group_unit("parent", &["child"]), 800),
        sized(group_unit("child", &[]), 800),
    ];
    let queue = pack_chunks(units, 1000);
    assert_eq!(
        labels_of_each(&queue),
        vec![vec!["a"], vec!["parent", "child"]]
    );
    assert_eq!(queue[1].size(), 1600);
}

#[test]
fn pack_chunks_of_group_units_alone_is_one_chunk() {
    let units = vec![group_unit("parent", &["child"]), group_unit("child", &[])];
    assert_eq!(
        labels_of_each(&pack_chunks(units, 10)),
        vec![vec!["parent", "child"]]
    );
}

#[test]
fn pack_chunks_without_group_units_sends_the_bodies_it_always_sent() {
    let texts = ["{\"a\":1}\n", "{\"b\":2}", "{\"c\":3}\n", "{\"d\":4}\n"];
    let units = |kinds: [UnitKind; 4]| -> Vec<Unit> {
        texts
            .iter()
            .zip(kinds)
            .map(|(text, kind)| Unit {
                text: text.to_string(),
                label: text.to_string(),
                kind,
            })
            .collect()
    };
    let bodies =
        |queue: VecDeque<Chunk>| -> Vec<String> { queue.iter().map(Chunk::body).collect() };
    let batch = UnitKind::Batch;
    assert_eq!(
        bodies(pack_chunks(
            units([batch, batch, batch, UnitKind::Schema]),
            16
        )),
        vec!["{\"a\":1}\n{\"b\":2}\n", "{\"c\":3}\n{\"d\":4}\n"]
    );
    assert_eq!(
        bodies(pack_chunks(units([batch; 4]), 15)),
        vec!["{\"a\":1}\n{\"b\":2}\n", "{\"c\":3}\n", "{\"d\":4}\n"]
    );
    assert_eq!(
        bodies(pack_chunks(units([batch; 4]), 1000)),
        vec!["{\"a\":1}\n{\"b\":2}\n{\"c\":3}\n{\"d\":4}\n"]
    );
}

#[test]
fn chunk_halve_cuts_in_front_of_the_group_units_rather_than_between_them() {
    let chunk = Chunk {
        units: vec![
            unit("a", 100),
            labeled_sized("schema", UnitKind::Schema, 100),
            sized(group_unit("parent", &["child"]), 1000),
            sized(group_unit("child", &[]), 1000),
        ],
    };
    let (first, second) = chunk.halve();
    assert_eq!(labels(&first), vec!["a", "schema"]);
    assert_eq!(labels(&second), vec!["parent", "child"]);
}

#[test]
fn chunk_halve_still_cuts_at_half_the_bytes_when_that_is_in_front_of_the_group_units() {
    let chunk = Chunk {
        units: vec![
            unit("a", 1000),
            unit("b", 1000),
            unit("c", 1000),
            sized(group_unit("parent", &["child"]), 500),
            sized(group_unit("child", &[]), 500),
        ],
    };
    let (first, second) = chunk.halve();
    assert_eq!(labels(&first), vec!["a", "b"]);
    assert_eq!(labels(&second), vec!["c", "parent", "child"]);
}

#[test]
fn chunk_halve_of_group_units_alone_sends_a_child_before_its_parent() {
    let chunk = Chunk {
        units: vec![
            sized(group_unit("parent", &["child"]), 100),
            sized(group_unit("child", &[]), 100),
        ],
    };
    let (first, second) = chunk.halve();
    assert_eq!(labels(&first), vec!["child"]);
    assert_eq!(labels(&second), vec!["parent"]);
}

#[test]
fn chunk_halve_cuts_group_units_at_half_the_bytes_of_their_new_order() {
    let chunk = Chunk {
        units: vec![
            sized(group_unit("parent", &["child"]), 300),
            sized(group_unit("other", &[]), 100),
            sized(group_unit("child", &[]), 100),
        ],
    };
    let (first, second) = chunk.halve();
    assert_eq!(labels(&first), vec!["child", "parent"]);
    assert_eq!(labels(&second), vec!["other"]);
}

#[test]
fn chunk_halve_keeps_the_stream_order_of_group_units_that_are_already_children_first() {
    let chunk = Chunk {
        units: vec![
            group_unit("leaf-2", &[]),
            group_unit("leaf-1", &["outside-the-stream"]),
            group_unit("top-2", &["leaf-1"]),
            group_unit("top-1", &["leaf-2", "leaf-1"]),
        ],
    };
    let pieces = halved_down_to(chunk, 1);
    assert_eq!(
        pieces.iter().map(labels).collect::<Vec<_>>(),
        vec![vec!["leaf-2"], vec!["leaf-1"], vec!["top-2"], vec!["top-1"]]
    );
}

#[test]
fn chunk_halve_keeps_the_stream_order_of_independent_chains_that_are_children_first() {
    let chunk = Chunk {
        units: vec![
            group_unit("z", &[]),
            group_unit("y", &["z"]),
            group_unit("a", &["y"]),
            group_unit("d", &[]),
            group_unit("c", &["d"]),
        ],
    };
    let pieces = halved_down_to(chunk, 1);
    assert_eq!(
        pieces.iter().flat_map(labels).collect::<Vec<_>>(),
        vec!["z", "y", "a", "d", "c"]
    );
}

#[test]
fn chunk_halve_moves_only_the_children_a_group_comes_before() {
    let chunk = Chunk {
        units: vec![
            group_unit("first", &[]),
            group_unit("parent", &["late-b", "late-a"]),
            group_unit("between", &[]),
            group_unit("late-a", &["later"]),
            group_unit("late-b", &[]),
            group_unit("later", &[]),
        ],
    };
    let (first, second) = chunk.halve();
    assert_eq!(
        [labels(&first), labels(&second)].concat(),
        vec!["first", "later", "late-a", "late-b", "parent", "between"]
    );
}

#[test]
fn halving_group_units_never_sends_a_group_before_a_child_of_the_same_stream() {
    let shapes: [&[(&str, &[&str])]; 4] = [
        &[("top", &["middle"]), ("middle", &["leaf"]), ("leaf", &[])],
        &[
            ("top", &["left", "right"]),
            ("left", &["bottom"]),
            ("right", &["bottom"]),
            ("bottom", &[]),
        ],
        &[
            ("a-top", &["a-leaf", "shared"]),
            ("b-top", &["b-middle"]),
            ("a-leaf", &[]),
            ("b-middle", &["shared", "b-leaf"]),
            ("shared", &[]),
            ("b-leaf", &[]),
        ],
        &[
            ("deep-4", &["deep-3"]),
            ("deep-3", &["deep-2"]),
            ("deep-2", &["deep-1"]),
            ("deep-1", &["deep-0"]),
            ("deep-0", &[]),
        ],
    ];
    for nesting in shapes {
        let largest = nesting
            .iter()
            .map(|(id, children)| group_unit(id, children).text.len())
            .max()
            .unwrap();
        for budget in [1, largest, largest * 2, largest * 3] {
            let chunk = Chunk {
                units: nesting
                    .iter()
                    .map(|(id, children)| group_unit(id, children))
                    .collect(),
            };
            let pieces = halved_down_to(chunk, budget);
            assert_eq!(
                pieces.iter().map(|piece| piece.units.len()).sum::<usize>(),
                nesting.len()
            );
            assert_no_piece_names_a_later_child(&pieces, nesting);
        }
    }
}

#[test]
fn chunk_halve_sends_every_group_of_a_nesting_loop_once() {
    let chunk = Chunk {
        units: vec![
            group_unit("above-the-loop", &["loop-a"]),
            group_unit("loop-a", &["loop-b"]),
            group_unit("own-child", &["own-child"]),
            group_unit("loop-b", &["loop-a"]),
            group_unit("parent", &["child"]),
            group_unit("child", &[]),
        ],
    };
    let (first, second) = chunk.halve();
    assert_eq!(
        [labels(&first), labels(&second)].concat(),
        vec![
            "loop-b",
            "loop-a",
            "above-the-loop",
            "own-child",
            "child",
            "parent"
        ]
    );
}

fn labeled_sized(label: &str, kind: UnitKind, bytes: usize) -> Unit {
    Unit {
        text: "x".repeat(bytes),
        label: label.to_string(),
        kind,
    }
}

#[test]
fn chunk_body_guarantees_a_trailing_newline_per_unit() {
    let chunk = Chunk {
        units: vec![
            Unit {
                text: "{\"a\":1}".to_string(),
                label: "no-newline".to_string(),
                kind: UnitKind::Batch,
            },
            Unit {
                text: "{\"b\":2}\n".to_string(),
                label: "has-newline".to_string(),
                kind: UnitKind::Batch,
            },
        ],
    };
    assert_eq!(chunk.body(), "{\"a\":1}\n{\"b\":2}\n");
}

/// [`run_remote`]'s Pass 1 strips a leading BOM before
/// `split_batches` runs — proven here at the byte level, matching
/// the local path's own `a_leading_bom_does_not_break_the_first_line`
/// pin. Without the strip, the BOM's three bytes would ride inside
/// `split_batches`' very first range and be sent to the server as
/// part of the wire chunk.
#[test]
fn a_leading_bom_is_stripped_before_split_batches_runs() {
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(b"{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"id\": \"s\"}\n");
    assert!(bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
    bytes.drain(0..3);
    let ranges = split_batches(&bytes);
    assert_eq!(ranges.len(), 1);
    let first = std::str::from_utf8(&bytes[ranges[0].clone()]).unwrap();
    assert!(first.starts_with("{\"type\": \"source\""), "{first}");
    assert!(!first.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]));
}

// ---- #863: refusals that name their file, line, and item ----

fn labeled(label: &str, kind: UnitKind) -> Unit {
    Unit {
        text: String::new(),
        label: label.to_string(),
        kind,
    }
}

/// The server's `issues[]` come back request-relative; the CLI
/// re-addresses `batches[N]` to the N-th BATCH unit's label (schema and
/// `group` units do not count), keeps the in-batch remainder, passes an
/// unprefixed path through as sent, and names the remainder the
/// server capped off.
#[test]
fn refusal_issue_lines_readdress_batch_paths_to_unit_labels() {
    let units = [
        labeled("a.jsonl: context 'a' source 'a.md'", UnitKind::Batch),
        labeled("a.jsonl: context 'a' schema", UnitKind::Schema),
        labeled("b.jsonl: context 'a' source 'b.md'", UnitKind::Batch),
        labeled("b.jsonl: group 'g'", UnitKind::Group),
    ];
    let body = serde_json::json!({
        "error": "refused",
        "issues": [
            {"path": "batches[1].associations[7].subject", "kind": "value",
             "expected": "a Brewery", "actual": "Person"},
            {"path": "batches[0]", "kind": "missing", "expected": "a passage", "actual": "absent"},
            {"path": "batches[5].passage", "kind": "size", "expected": "≤ 1 MiB", "actual": "2 MiB"},
            {"path": "schemas[0].types", "kind": "type", "expected": "an object", "actual": "array"},
        ],
        "issues_total": 6
    });
    assert_eq!(
        refusal_issue_lines(&body, &units),
        vec![
            "b.jsonl: context 'a' source 'b.md': associations[7].subject: expected a Brewery, got Person"
                .to_string(),
            "a.jsonl: context 'a' source 'a.md': expected a passage, got absent".to_string(),
            "batches[5].passage: expected ≤ 1 MiB, got 2 MiB".to_string(),
            "schemas[0].types: expected an object, got array".to_string(),
            "… and 2 more issue(s) the server did not list — fix the listed ones and resend; \
             the rest are named on the next refusal"
                .to_string(),
        ]
    );
}

/// No `issues[]` (a 404, a 401) → no lines; a list the server did not
/// cap → no remainder line; a missing `issues_total` reads as "all
/// listed".
#[test]
fn refusal_issue_lines_are_empty_without_issues_and_add_no_remainder_when_complete() {
    let units = [labeled(
        "a.jsonl: context 'a' source 'a.md'",
        UnitKind::Batch,
    )];
    assert!(
        refusal_issue_lines(&serde_json::json!({"error": "no such context"}), &units).is_empty()
    );
    let complete = serde_json::json!({
        "issues": [{"path": "batches[0].passage", "kind": "size", "expected": "x", "actual": "y"}],
        "issues_total": 1
    });
    assert_eq!(
        refusal_issue_lines(&complete, &units),
        vec!["a.jsonl: context 'a' source 'a.md': passage: expected x, got y".to_string()]
    );
    let uncounted = serde_json::json!({
        "issues": [{"path": "batches[0].passage", "kind": "size", "expected": "x", "actual": "y"}]
    });
    assert_eq!(refusal_issue_lines(&uncounted, &units).len(), 1);
}

/// A chunk names what it carries by its first and last unit, or the
/// one unit, so a refused or unconfirmed chunk maps to files.
#[test]
fn chunk_carried_names_the_one_unit_or_the_first_and_last() {
    let one = Chunk {
        units: vec![labeled(
            "a.jsonl: context 'a' source 'a.md'",
            UnitKind::Batch,
        )],
    };
    assert_eq!(
        one.carried(),
        "1 record: a.jsonl: context 'a' source 'a.md'"
    );
    let three = Chunk {
        units: vec![
            labeled("a.jsonl: context 'a' source 'a.md'", UnitKind::Batch),
            labeled("a.jsonl: context 'a' source 'b.md'", UnitKind::Batch),
            labeled("c.jsonl: group 'g'", UnitKind::Group),
        ],
    };
    assert_eq!(
        three.carried(),
        "3 records, from a.jsonl: context 'a' source 'a.md' through c.jsonl: group 'g'"
    );
    assert_eq!(Chunk { units: Vec::new() }.carried(), "no record");
}

/// Every "needs a passage" refusal names the first offending line and
/// the header's line (#863) — the number a person opens the file at,
/// not a count.
#[test]
fn no_passage_refusals_name_the_first_line_and_the_batch_header_line() {
    let question = parse(&format!(
        "{HEADER}\n{{\"paragraph\": 1, \"question\": \"一つ目?\"}}\n\
         {{\"paragraph\": 1, \"question\": \"二つ目?\"}}\n"
    ))
    .unwrap_err();
    assert_eq!(
        question,
        "line 2: 2 question line(s) but no passage line — questions attach to the passage \
         of the source headed at line 1"
    );
    let section = parse(&format!(
        "{HEADER}\n{{\"subject\": \"a\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}}\n\
         {{\"paragraph\": 0, \"section\": \"序\"}}\n"
    ))
    .unwrap_err();
    assert_eq!(
        section,
        "line 3: 1 section line(s) but no passage line — sections attach to the passage of \
         the source headed at line 1"
    );
    let locator = parse(&format!(
        "{HEADER}\n{{\"paragraph\": 0, \"locator\": {{\"kind\": \"page\", \"value\": \"3\"}}}}\n"
    ))
    .unwrap_err();
    assert_eq!(
        locator,
        "line 2: 1 locator line(s) but no passage line — locators attach to the passage of \
         the source headed at line 1"
    );
    let paragraph = parse(&format!(
        "{HEADER}\n{{\"subject\": \"a\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}}\n\
         {{\"subject\": \"a\", \"label\": \"l\", \"object\": \"p\", \"weight\": 1.0, \
         \"paragraph\": 2}}\n"
    ))
    .unwrap_err();
    assert_eq!(
        paragraph,
        "line 3: an association names paragraph 2 but the source headed at line 1 has no \
         passage line — a paragraph locator attaches to that passage"
    );
}

/// An in-stream duplicate names the line of the earlier claim, for
/// batches, schema records, and `group` records alike.
#[test]
fn in_stream_duplicates_name_the_earlier_line() {
    let batches = parse_stream(
        format!("{HEADER}\n{{\"passage\": \"本文。\"}}\n{HEADER}\n{{\"passage\": \"本文。\"}}\n")
            .as_bytes(),
    )
    .unwrap_err();
    assert!(
        batches.starts_with(
            "line 3: source 'doc-1' in context 'cef2e28b-43f0-4b6c-8201-abab0785399f' is already stated by an \
                             earlier source of this stream, at line 1"
        ),
        "{batches}"
    );
    let schema = "{\"type\": \"schema\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"mode\": \"warn\", \
                  \"closed_labels\": false, \"types\": {}, \"relations\": {}}";
    let schemas = parse_stream(format!("{schema}\n{schema}\n").as_bytes()).unwrap_err();
    assert!(
        schemas.starts_with(
            "line 2: context 'cef2e28b-43f0-4b6c-8201-abab0785399f' schema is already stated by an earlier \
                             record of this stream, at line 1"
        ),
        "{schemas}"
    );
    let group = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}";
    let groups = parse_stream(format!("{group}\n{group}\n").as_bytes()).unwrap_err();
    assert!(
        groups.starts_with(
            "line 2: group '00000000-0000-4000-9000-00000000000a' is already stated by an \
             earlier record of this stream, at line 1"
        ),
        "{groups}"
    );
}

/// The offline entrance lists every schema issue (#863): the rejection
/// carries the complete set and its text cuts nothing, so a batch with
/// more violations than the wire cap still names each one — the wire
/// cap is the HTTP entrance's own (`src/api/import.rs`).
#[test]
fn a_schema_rejection_lists_every_issue_offline() {
    let count = crate::api::MAX_LISTED_ISSUES + 5;
    let issues: Vec<crate::api::Issue> = (0..count)
        .map(|index| crate::api::Issue::empty(format!("associations[{index}].subject")))
        .collect();
    let rejection = super::rejection::SchemaRejection {
        total: issues.len(),
        issues,
        reserved: false,
    };
    let text = rejection.text();
    assert!(text.starts_with(&format!(
        "this source file's associations refused {count} issue(s):"
    )));
    for index in 0..count {
        assert!(
            text.contains(&format!("\n- associations[{index}].subject: ")),
            "{text}"
        );
    }
    assert!(!text.contains("more issue(s)"), "{text}");
    assert_eq!(
        super::rejection::SchemaRejection {
            issues: Vec::new(),
            total: 0,
            reserved: true,
        }
        .what(),
        "this source file's label aliases"
    );
}

/// `RestoreGroupsError::group` names the `group` for every arm that is
/// about one and none for the two that are not — the CLI prefixes the
/// file path exactly when it can.
#[test]
fn restore_groups_error_names_its_group_when_it_has_one() {
    use crate::registry::RestoreGroupsError as E;
    assert_eq!(E::Duplicate("g".to_string()).group(), Some("g"));
    assert_eq!(
        E::NoSuchContext {
            group: "g".to_string(),
            context: "c".to_string()
        }
        .group(),
        Some("g")
    );
    assert_eq!(
        E::NoSuchChild {
            group: "g".to_string(),
            child: "h".to_string()
        }
        .group(),
        Some("g")
    );
    assert_eq!(
        E::OverCap {
            group: "g".to_string(),
            field: "contexts"
        }
        .group(),
        Some("g")
    );
    assert_eq!(
        E::Io {
            group: "g".to_string(),
            applied: 0,
            trimmed: 0,
            error: std::io::Error::other("disk")
        }
        .group(),
        Some("g")
    );
    assert_eq!(
        E::Nesting(crate::groups::NestingViolation::Cycle("g".to_string())).group(),
        Some("g")
    );
    assert_eq!(
        E::Nesting(crate::groups::NestingViolation::TooDeep("g".to_string())).group(),
        Some("g")
    );
    assert_eq!(E::InvalidName.group(), None);
    assert_eq!(
        E::Timeout {
            applied: 1,
            trimmed: 0
        }
        .group(),
        None
    );
}

/// The refusal sentence names the trimmed records only when there are
/// any (#1170), and both counts reach it.
#[test]
fn restore_groups_error_text_counts_trimmed_records_only_when_there_are_some() {
    use crate::registry::RestoreGroupsError as E;
    let timeout = |applied, trimmed| E::Timeout { applied, trimmed }.text();
    assert_eq!(
        timeout(2, 0),
        "the request budget ran out after 2 group record(s) landed; \
         re-importing the stream is exact"
    );
    assert_eq!(
        timeout(2, 1),
        "the request budget ran out after 2 group record(s) landed and 1 more \
         had only the child groups the restore removes taken out; re-importing \
         the stream is exact"
    );
    let io = E::Io {
        group: "g".to_string(),
        applied: 0,
        trimmed: 3,
        error: std::io::Error::other("disk"),
    };
    assert_eq!(
        io.text(),
        "group 'g' could not be persisted after 0 group record(s) landed and 3 \
         more had only the child groups the restore removes taken out: disk — \
         re-importing the stream is exact"
    );
    assert_eq!((io.applied(), io.trimmed()), (0, 3));
}

/// The never-sent tally counts every queued unit of each kind across
/// every queued chunk and names the first of each kind; a kind with
/// nothing queued gets no line, and an empty queue none at all.
#[test]
fn never_sent_lines_count_each_kind_across_the_queue_and_name_the_first() {
    let mut queue: VecDeque<Chunk> = VecDeque::new();
    queue.push_back(Chunk {
        units: vec![
            labeled("a.jsonl: context 'a' source 'c.md'", UnitKind::Batch),
            labeled("a.jsonl: context 'a' source 'd.md'", UnitKind::Batch),
        ],
    });
    queue.push_back(Chunk {
        units: vec![
            labeled("a.jsonl: context 'a' source 'e.md'", UnitKind::Batch),
            labeled("b.jsonl: group 'g'", UnitKind::Group),
        ],
    });
    assert_eq!(
        never_sent_lines(&queue),
        vec![
            "3 source(s) after this request were never sent, from a.jsonl: context 'a' source 'c.md'"
                .to_string(),
            "1 group record(s) after this request were never sent, from b.jsonl: group 'g'"
                .to_string(),
        ]
    );
    assert!(never_sent_lines(&VecDeque::new()).is_empty());
}

/// ADR 0038 §3.4: the gate names path, rule, and (for a passage) the
/// paragraph — never the matched text — over every field it reads;
/// a placeholder a redacted extract left is not a hit.
#[test]
fn sensitive_hits_name_path_rule_and_paragraph_never_content() {
    let rules = crate::sensitive::RuleSet::builtin(crate::sensitive::Groups::BOTH);
    let key = "AKIAIOSFODNN7EXAMPLE";
    let mail = "takase@example.com";
    let text = format!(
        "{HEADER}\n\
         {{\"subject\": \"青嶺酒造\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}}\n\
         {{\"subject\": \"高瀬\", \"label\": \"鍵\", \"object\": \"{key}\", \"weight\": 1.0}}\n\
         {{\"subject\": \"高瀬\", \"label\": \"旧鍵\", \"object\": \"«redacted aws_access_key 9f3a»\", \"weight\": 1.0}}\n\
         {{\"subject\": \"高瀬\", \"label\": \"連絡先\", \"object\": \"{mail} / a.b@example.org\", \"weight\": 1.0}}\n\
         {{\"alias\": \"{mail}\", \"canonical\": \"高瀬\", \"kind\": \"concept\"}}\n\
         {{\"alias\": \"Aomine\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}}\n\
         {{\"passage\": \"青嶺酒造の紹介。\\n\\n連絡先は {mail}、鍵は «redacted aws_access_key 9f3a»。\", \"tags\": [\"酒\", \"{mail}\"]}}\n\
         {{\"paragraph\": 1, \"question\": \"担当の電話番号 03-1234-5678 は?\"}}\n\
         {{\"paragraph\": 0, \"section\": \"概要\"}}\n\
         {{\"paragraph\": 1, \"section\": \"担当 {mail}\"}}\n\
         {{\"paragraph\": 0, \"locator\": {{\"kind\": \"page\", \"value\": \"12\"}}}}\n\
         {{\"paragraph\": 1, \"locator\": {{\"kind\": \"{key}\", \"value\": \"{mail}\"}}}}\n\
         {{\"annotation\": \"この段落は古い。\", \"id\": \"n1\", \"text_sha256\": \"{sha}\", \"created_at\": 1}}\n\
         {{\"annotation\": \"正しい鍵は {key}。\", \"id\": \"n2\", \"text_sha256\": \"{sha}\", \"created_at\": 1}}\n",
        sha = "0".repeat(64),
    );
    let batch = parse(&text).unwrap();
    let hits = sensitive_hits(&batch, 3, &rules);
    let addressed: Vec<(String, String, Option<u32>)> = hits
        .iter()
        .map(|hit| (hit.path.clone(), hit.rule.clone(), hit.paragraph))
        .collect();
    assert_eq!(
        addressed,
        vec![
            (
                "batches[3].passage".to_string(),
                "email".to_string(),
                Some(1)
            ),
            (
                "batches[3].associations[1].object".to_string(),
                "aws_access_key".to_string(),
                None
            ),
            // associations[2] holds a placeholder: not a hit. Two
            // addresses in associations[3]: one hit for the rule.
            (
                "batches[3].associations[3].object".to_string(),
                "email".to_string(),
                None
            ),
            (
                "batches[3].aliases[1]".to_string(),
                "email".to_string(),
                None
            ),
            (
                "batches[3].questions[0]".to_string(),
                "phone".to_string(),
                None
            ),
            (
                "batches[3].sections[1]".to_string(),
                "email".to_string(),
                None
            ),
            (
                "batches[3].locators[1].kind".to_string(),
                "aws_access_key".to_string(),
                None
            ),
            (
                "batches[3].locators[1].value".to_string(),
                "email".to_string(),
                None
            ),
            ("batches[3].tags[1]".to_string(), "email".to_string(), None),
            (
                "batches[3].annotations[1]".to_string(),
                "aws_access_key".to_string(),
                None
            ),
        ],
        "{hits:?}"
    );
    for line in hits.iter().map(SensitiveHit::text).chain([
        refused_error(&hits),
        refused_batch_message(3, batch.label(), &batch, &rules),
    ]) {
        assert!(
            !line.contains(key) && !line.contains(mail) && !line.contains("1234"),
            "{line}"
        );
    }
    assert_eq!(
        hits[0].text(),
        "batches[3].passage: sensitive: email (paragraph 1)"
    );
    assert_eq!(
        hits[1].text(),
        "batches[3].associations[1].object: sensitive: aws_access_key"
    );
    assert!(
        refused_error(&hits)
            .starts_with("sensitive: batches[3].passage: sensitive: email (paragraph 1); ")
    );
    assert!(refused_batch_message(3, batch.label(), &batch, &rules).contains("--redact"));
    // Clean, and placeholder-only: nothing.
    let clean = parse(&format!(
        "{HEADER}\n{{\"passage\": \"鍵は «redacted aws_access_key 9f3a»。\"}}\n"
    ))
    .unwrap();
    assert!(sensitive_hits(&clean, 0, &rules).is_empty());
}

/// The header is stored and served like the rest, and its `id` and
/// name are what a refusal prints: a hit there must not echo the match.
#[test]
fn sensitive_hits_read_the_header_and_the_refusal_masks_it() {
    let rules = crate::sensitive::RuleSet::builtin(crate::sensitive::Groups::BOTH);
    let key = "AKIAIOSFODNN7EXAMPLE";
    let mail = "takase@example.com";
    let batch = parse(&format!(
        "{{\"type\": \"source\", \"context_id\": \"{SAKE_ID}\", \"id\": \"mail/{mail}.md\", \
         \"create\": {{\"name\": \"sake {mail}\", \"description\": \"鍵は {key}\"}}}}\n\
         {{\"passage\": \"青嶺酒造の紹介。\"}}\n"
    ))
    .unwrap();
    let hits = sensitive_hits(&batch, 0, &rules);
    assert_eq!(
        hits.iter().map(SensitiveHit::text).collect::<Vec<_>>(),
        [
            "batches[0].id: sensitive: email",
            "batches[0].create.name: sensitive: email",
            "batches[0].create.description: sensitive: aws_access_key",
        ]
    );
    let message = refused_batch_message(0, batch.label(), &batch, &rules);
    assert!(!message.contains(mail), "{message}");
    assert!(
        message.contains("source 'mail/«redacted email "),
        "{message}"
    );
    assert!(
        message.contains("only if the context already exists"),
        "{message}"
    );
    assert_eq!(masked("notes/2026-12-23.md", &rules), "notes/2026-12-23.md");
    let createless = parse(&format!("{HEADER}\n{{\"passage\": \"鍵は {key}\"}}\n")).unwrap();
    let message = refused_batch_message(0, createless.label(), &createless, &rules);
    assert!(message.ends_with("nothing of it was applied"), "{message}");
}

/// The client-side oversized-unit refusal names the unit, its size,
/// and the budget — and says which knob will NOT help.
#[test]
fn the_oversized_unit_message_names_unit_size_and_budget() {
    let message = oversized_unit_message("a.jsonl: context 'c' source 's'", 5_000_001, 4_194_304);
    assert!(message.starts_with("a.jsonl: context 'c' source 's' alone is 5000001 byte(s), over the 4194304-byte request budget"), "{message}");
    assert!(
        message.contains("TAGURU_MAX_BODY_BYTES alone will not help"),
        "{message}"
    );
}

/// ADR 0042 §3.5: the spellings earlier releases wrote are not read as
/// the current format — no alias, no fallback. The v0.9.7 release's
/// `taguru_batch` / `taguru_group` records are migration input only
/// (ADR 0057), so `parse_stream` refuses them by what they are, naming
/// the entrances that read them; the bare `group` / `schema` version
/// keys name no record type at all, so with no source open they are
/// refused as "not a header" rather than applied as something else.
#[test]
fn the_pre_adr_0042_spellings_are_refused_not_read() {
    for old in [
        r#"{"taguru_batch": 1, "context": "c", "source": "s"}"#,
        r#"{"taguru_group": 1, "name": "kura"}"#,
    ] {
        let error = parse_stream(std::io::Cursor::new(format!("{old}\n"))).unwrap_err();
        assert!(
            error.contains("v0.9.7 export stream") && error.contains("#upgrading-from-0-9-7"),
            "{old}: {error}"
        );
    }
    for old in [
        r#"{"group": 1, "name": "kura"}"#,
        r#"{"schema": 1, "context": "c", "mode": "off", "closed_labels": false, "types": {}, "relations": {}}"#,
    ] {
        let error = parse_stream(std::io::Cursor::new(format!("{old}\n"))).unwrap_err();
        assert!(
            error.contains("line 1") && error.contains("not a source file header"),
            "{old}: {error}"
        );
    }

    // A header that names its type but keeps the old identity column is
    // refused by the unknown column, not quietly read.
    let error = parse_stream(std::io::Cursor::new(
        "{\"type\": \"source\", \"context_id\": \"2e7d2c03-a950-4ae2-a5ec-f5b5356885a5\", \"source\": \"s\"}\n",
    ))
    .unwrap_err();
    assert!(error.contains("unknown field `source`"), "{error}");
    let error = parse_stream(std::io::Cursor::new(
        "{\"type\": \"group\", \"name\": \"kura\"}\n",
    ))
    .unwrap_err();
    assert!(error.contains("missing field `id`"), "{error}");
}

/// The `version` column is optional on every stream-level record, and
/// when present must be this build's own date — on the header, the
/// `group` record, and the `schema` record alike.
#[test]
fn every_stream_level_record_accepts_the_current_version_and_its_absence() {
    let version = crate::format::FORMAT_VERSION;
    let stream = parse_stream(std::io::Cursor::new(format!(
        "{{\"type\": \"schema\", \"version\": \"{version}\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"mode\": \"warn\", \
           \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n\
         {{\"type\": \"source\", \"version\": \"{version}\", \"id\": \"a.md\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\"}}\n\
         {{\"type\": \"source\", \"id\": \"b.md\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\"}}\n\
         {{\"type\": \"group\", \"version\": \"{version}\", \"id\": \"00000000-0000-4000-9000-00000000000b\", \"name\": \"kura\"}}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000c\", \"name\": \"kid\"}}\n"
    )))
    .unwrap();
    assert_eq!(stream.schemas.len(), 1);
    assert_eq!(stream.batches.len(), 2);
    assert_eq!(stream.batches[0].source, "a.md");
    assert_eq!(stream.batches[1].source, "b.md");
    assert_eq!(stream.groups.len(), 2);
}

/// An explicit `"version": null` is not the omission ADR 0042 §3.2
/// allows: it is refused on every stream-level record, where a bare
/// `Option` would have read it as "the running build's own".
#[test]
fn an_explicit_null_version_is_refused_not_read_as_absent() {
    for line in [
        r#"{"type": "source", "version": null, "id": "s", "context_id": "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5"}"#,
        r#"{"type": "group", "version": null, "id": "00000000-0000-4000-9000-00000000000b", "name": "kura"}"#,
        r#"{"type": "schema", "version": null, "context_id": "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5", "mode": "off", "closed_labels": false, "types": {}, "relations": {}}"#,
    ] {
        let error = parse_stream(std::io::Cursor::new(format!("{line}\n"))).unwrap_err();
        assert!(
            error.contains("line 1") && error.contains("null"),
            "{line}: {error}"
        );
    }
}

#[test]
fn every_refusal_after_the_first_write_says_it_wrote_something() {
    assert!(
        ApplyRefusal::Partial {
            applied: 2,
            message: "boom".to_string(),
            full: true,
        }
        .wrote_anything()
    );
    assert!(ApplyRefusal::Io("boom".to_string()).wrote_anything());
    assert!(ApplyRefusal::Access(AccessError::DeadlineExceeded).wrote_anything());
    assert!(
        ApplyRefusal::AccessPartway {
            passage_stored: false,
            applied: 0,
            error: AccessError::DeadlineExceeded,
        }
        .wrote_anything(),
        "the retraction landed even when no op did"
    );
    assert!(
        ApplyRefusal::AnnotationsUnpersisted {
            applied: 0,
            message: "boom".to_string(),
        }
        .wrote_anything()
    );
    assert!(!ApplyRefusal::NoContext("sake".to_string()).wrote_anything());
    assert!(!ApplyRefusal::IoBeforeWrite("boom".to_string()).wrote_anything());
}

fn booted(tag: &str) -> (std::path::PathBuf, AppState) {
    let dir = std::env::temp_dir().join(format!("taguru-ingest-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
    (dir, state)
}

const CREATING_HEADER: &str = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\", \"create\": {\"name\": \"sake\"}}";

const THREE_ASSOCIATIONS: &str = "{\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}\n\
     {\"subject\": \"蔵\", \"label\": \"産地\", \"object\": \"灘\", \"weight\": 1.0}\n\
     {\"subject\": \"蔵\", \"label\": \"銘柄\", \"object\": \"青嶺\", \"weight\": 1.0}\n";

#[test]
fn a_partial_association_write_reports_the_ops_that_landed() {
    let (dir, state) = booted("partial-associations");
    let batch = parse(&format!("{CREATING_HEADER}\n{THREE_ASSOCIATIONS}")).unwrap();

    crate::registry::force_write_rejection_at_op(false, 2);
    let refusal = apply_batch(&state, &batch, Deadline::unbounded()).unwrap_err();

    assert!(
        matches!(
            refusal,
            ApplyRefusal::Partial {
                applied: 2,
                full: true,
                ..
            }
        ),
        "{refusal:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Applies `body` to a fresh `sake` once per persistence step, failing
/// that step, and returns every refusal.
fn refusals_at_every_persistence_step(tag: &str, body: &str) -> Vec<ApplyRefusal> {
    let batch = parse(&format!("{CREATING_HEADER}\n{body}")).unwrap();
    let mut refusals = Vec::new();
    for step in 0..32 {
        let (dir, state) = booted(&format!("{tag}-{step}"));
        state
            .create_if_absent(SAKE_ID, "sake", ContextMeta::default())
            .unwrap();
        crate::storage::fail_persistence_ops_after(step);
        let outcome = apply_batch(&state, &batch, Deadline::unbounded());
        let past_end = crate::storage::clear_persistence_fault();
        drop(state);
        let _ = fs::remove_dir_all(&dir);
        refusals.extend(outcome.err());
        if past_end {
            return refusals;
        }
    }
    panic!("32 steps did not reach the end of the import");
}

#[test]
fn a_refused_alias_write_reports_the_associations_that_landed() {
    let refusals = refusals_at_every_persistence_step(
        "refused-aliases",
        &format!(
            "{{\"passage\": \"蔵の記録。\"}}\n{THREE_ASSOCIATIONS}\
             {{\"alias\": \"酒蔵\", \"canonical\": \"蔵\", \"kind\": \"concept\"}}\n"
        ),
    );
    let applied: std::collections::BTreeSet<usize> = refusals
        .iter()
        .filter_map(|refusal| match refusal {
            ApplyRefusal::AccessPartway {
                passage_stored: true,
                applied,
                error: AccessError::Unpersisted(_),
            } => Some(*applied),
            _ => None,
        })
        .collect();
    assert_eq!(
        applied.into_iter().collect::<Vec<_>>(),
        [0, 3],
        "the association write refused, then the alias write: {refusals:?}"
    );
}

#[test]
fn a_refused_later_chunk_reports_the_chunks_that_landed() {
    let body: String = (0..=MAX_ASSOCIATIONS_PER_REQUEST)
        .map(|index| {
            format!(
                "{{\"subject\": \"蔵\", \"label\": \"番号\", \"object\": \"{index}\", \
                 \"weight\": 1.0}}\n"
            )
        })
        .collect();
    let refusals = refusals_at_every_persistence_step("refused-chunk", &body);
    assert!(
        refusals
            .iter()
            .any(|refusal| refusal.ops_written() == MAX_ASSOCIATIONS_PER_REQUEST),
        "{refusals:?}"
    );
}

#[test]
fn refused_annotations_report_the_associations_and_aliases_that_landed() {
    let sha = "0".repeat(64);
    let refusals = refusals_at_every_persistence_step(
        "refused-annotations",
        &format!(
            "{{\"passage\": \"蔵の記録。\"}}\n{THREE_ASSOCIATIONS}\
             {{\"alias\": \"酒蔵\", \"canonical\": \"蔵\", \"kind\": \"concept\"}}\n\
             {{\"annotation\": \"古い。\", \"id\": \"n1\", \"text_sha256\": \"{sha}\", \
             \"created_at\": 1}}\n"
        ),
    );
    assert!(
        refusals.iter().any(|refusal| matches!(
            refusal,
            ApplyRefusal::AnnotationsUnpersisted { applied: 4, message }
                if message.contains("passage and 4 operation(s) are applied, but the annotations")
        )),
        "{refusals:?}"
    );
}

#[test]
fn a_partial_alias_write_reports_the_associations_and_aliases_that_landed() {
    let (dir, state) = booted("partial-aliases");
    let batch = parse(&format!(
        "{CREATING_HEADER}\n{THREE_ASSOCIATIONS}\
         {{\"alias\": \"酒蔵\", \"canonical\": \"蔵\", \"kind\": \"concept\"}}\n\
         {{\"alias\": \"高瀬杜氏\", \"canonical\": \"高瀬\", \"kind\": \"concept\"}}\n\
         {{\"alias\": \"蔵人頭\", \"canonical\": \"杜氏\", \"kind\": \"label\"}}\n"
    ))
    .unwrap();

    crate::registry::force_write_rejection_at_op(true, 1);
    let refusal = apply_batch(&state, &batch, Deadline::unbounded()).unwrap_err();

    assert!(
        matches!(
            refusal,
            ApplyRefusal::Partial {
                applied: 4,
                full: true,
                ..
            }
        ),
        "{refusal:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_batch_with_only_concept_or_only_label_aliases_applies_them() {
    let (dir, state) = booted("one-sided-aliases");
    let concepts = parse(&format!(
        "{CREATING_HEADER}\n{THREE_ASSOCIATIONS}\
         {{\"alias\": \"酒蔵\", \"canonical\": \"蔵\", \"kind\": \"concept\"}}\n"
    ))
    .unwrap();
    assert_eq!(
        apply_batch(&state, &concepts, Deadline::unbounded())
            .unwrap()
            .aliases,
        1
    );

    let labels = parse(&format!(
        "{CREATING_HEADER}\n{THREE_ASSOCIATIONS}\
         {{\"alias\": \"蔵人頭\", \"canonical\": \"杜氏\", \"kind\": \"label\"}}\n\
         {{\"alias\": \"生産地\", \"canonical\": \"産地\", \"kind\": \"label\"}}\n"
    ))
    .unwrap();
    assert_eq!(
        apply_batch(&state, &labels, Deadline::unbounded())
            .unwrap()
            .aliases,
        2
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_preview_counts_what_the_batch_would_store_and_drop() {
    let (dir, state) = booted("preview-counts");
    let batch = parse(&format!(
        "{CREATING_HEADER}\n{THREE_ASSOCIATIONS}\
         {{\"passage\": \"一。\\n\\n二。\\n\\n三。\"}}\n\
         {{\"paragraph\": 0, \"question\": \"一?\"}}\n\
         {{\"paragraph\": 1, \"question\": \"二?\"}}\n\
         {{\"paragraph\": 7, \"question\": \"七?\"}}\n\
         {{\"paragraph\": 0, \"section\": \"序\"}}\n\
         {{\"paragraph\": 1, \"section\": \"本編\"}}\n\
         {{\"paragraph\": 2, \"section\": \"結\"}}\n\
         {{\"paragraph\": 8, \"section\": \"付録\"}}\n\
         {{\"paragraph\": 0, \"locator\": {{\"kind\": \"page\", \"value\": \"1\"}}}}\n\
         {{\"paragraph\": 1, \"locator\": {{\"kind\": \"page\", \"value\": \"2\"}}}}\n\
         {{\"paragraph\": 2, \"locator\": {{\"kind\": \"page\", \"value\": \"3\"}}}}\n\
         {{\"paragraph\": 8, \"locator\": {{\"kind\": \"page\", \"value\": \"8\"}}}}\n\
         {{\"paragraph\": 9, \"locator\": {{\"kind\": \"page\", \"value\": \"9\"}}}}\n\
         {{\"alias\": \"酒蔵\", \"canonical\": \"蔵\", \"kind\": \"concept\"}}\n\
         {{\"alias\": \"高瀬杜氏\", \"canonical\": \"高瀬\", \"kind\": \"concept\"}}\n\
         {{\"alias\": \"蔵人頭\", \"canonical\": \"杜氏\", \"kind\": \"label\"}}\n\
         {{\"alias\": \"生産地\", \"canonical\": \"産地\", \"kind\": \"label\"}}\n\
         {{\"alias\": \"ブランド\", \"canonical\": \"銘柄\", \"kind\": \"label\"}}\n"
    ))
    .unwrap();

    let previewed = preview_batch(&state, &batch, &PreviewSeeds::default()).unwrap();

    assert_eq!(previewed.aliases, 5);
    assert_eq!(
        (previewed.questions_stored, previewed.questions_dropped),
        (2, 1)
    );
    assert_eq!(
        (previewed.sections_stored, previewed.sections_dropped),
        (3, 1)
    );
    assert_eq!(
        (previewed.locators_stored, previewed.locators_dropped),
        (3, 2)
    );
    let _ = fs::remove_dir_all(&dir);
}

const SAKE_ID: &str = "cef2e28b-43f0-4b6c-8201-abab0785399f";

fn capped(tag: &str) -> (std::path::PathBuf, AppState) {
    let dir = std::env::temp_dir().join(format!("taguru-ingest-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot_with(
        dir.clone(),
        usize::MAX,
        None,
        crate::registry::BootOptions {
            context_quotas: std::collections::HashMap::from([(
                SAKE_ID.to_string(),
                crate::registry::ContextQuota {
                    storage_bytes: Some(1),
                    cache_bytes: None,
                },
            )]),
            ..crate::registry::BootOptions::default()
        },
    )
    .unwrap();
    (dir, state)
}

fn stored_passages(state: &AppState) -> Vec<String> {
    let (found, _, _) = state
        .lookup_passages(SAKE_ID, &["doc-1".to_string()])
        .unwrap()
        .unwrap();
    found.into_values().collect()
}

#[test]
fn a_batch_admitted_under_the_ceiling_lands_whole_though_its_passage_crosses_it() {
    let (dir, state) = capped("admitted-whole");
    let batch = parse(&format!(
        "{CREATING_HEADER}\n{{\"passage\": \"蔵の記録。\"}}\n{THREE_ASSOCIATIONS}\
         {{\"alias\": \"酒蔵\", \"canonical\": \"蔵\", \"kind\": \"concept\"}}\n"
    ))
    .unwrap();

    let applied = apply_batch(&state, &batch, Deadline::unbounded()).unwrap();

    assert!(applied.passage_stored);
    assert_eq!(applied.associations, 3);
    assert_eq!(applied.aliases, 1);
    assert!(
        state.storage_quota_refusal(SAKE_ID).is_some(),
        "the batch's own growth crossed the 1-byte ceiling"
    );
    assert!(crate::registry::import_marker_paths(&dir, SAKE_ID).is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_batch_over_the_ceiling_is_refused_before_its_first_write() {
    let (dir, state) = capped("refused-at-admission");
    let first = parse(&format!(
        "{CREATING_HEADER}\n{{\"passage\": \"蔵の記録。\"}}\n{THREE_ASSOCIATIONS}"
    ))
    .unwrap();
    apply_batch(&state, &first, Deadline::unbounded()).unwrap();

    let replacement = parse(&format!(
        "{CREATING_HEADER}\n{{\"passage\": \"差し替え。\"}}\n{THREE_ASSOCIATIONS}"
    ))
    .unwrap();
    let refusal = apply_batch(&state, &replacement, Deadline::unbounded()).unwrap_err();

    assert!(
        matches!(
            &refusal,
            ApplyRefusal::Access(AccessError::QuotaExceeded(message))
                if message.contains("storage quota")
        ),
        "{refusal:?}"
    );
    assert!(!refusal.wrote_anything());
    assert_eq!(
        stored_passages(&state),
        ["蔵の記録。"],
        "the refused batch neither retracted nor replaced the source"
    );
    assert!(crate::registry::import_marker_paths(&dir, SAKE_ID).is_empty());

    let retraction = parse(CREATING_HEADER).unwrap();
    let retracted = apply_batch(&state, &retraction, Deadline::unbounded()).unwrap();
    assert_eq!(
        retracted.retracted, 3,
        "a header-only batch passes at the ceiling"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn annotation_line(id: &str, extra: &str) -> String {
    format!(
        "{{\"annotation\": \"note\", \"id\": \"{id}\", \"text_sha256\": \"{}\", \
         \"created_at\": 1{extra}}}",
        "a".repeat(64)
    )
}

#[test]
fn an_annotation_line_parses_whole() {
    let batch = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\"}}\n{}\n{}\n",
        annotation_line("n1", ", \"paragraph\": 0, \"author\": \"ci\""),
        annotation_line("n2", "")
    ))
    .unwrap();
    assert_eq!(
        batch.annotations,
        [
            crate::passages::Annotation {
                id: "n1".into(),
                paragraph: Some(0),
                body: "note".into(),
                text_sha256: "a".repeat(64),
                created_at: 1,
                author: Some("ci".into()),
            },
            crate::passages::Annotation {
                id: "n2".into(),
                paragraph: None,
                body: "note".into(),
                text_sha256: "a".repeat(64),
                created_at: 1,
                author: None,
            },
        ]
    );
    assert!(
        batch.describe().ends_with(", 2 annotation(s)"),
        "{}",
        batch.describe()
    );
}

#[test]
fn annotation_lines_are_refused_by_name() {
    let passage = "{\"passage\": \"本文。\"}";
    let refusal = |lines: &str| parse(&format!("{HEADER}\n{lines}\n")).unwrap_err();
    assert_eq!(
        refusal(&annotation_line("n1", "")),
        "line 2: 1 annotation line(s) but no passage line — annotations attach to the passage \
         of the source headed at line 1"
    );
    assert_eq!(
        refusal(&format!(
            "{passage}\n{}\n{}",
            annotation_line("n1", ""),
            annotation_line("n1", "")
        )),
        "line 4: annotation 'n1' appears twice in this source file"
    );
    let bad_hash = format!(
        "{passage}\n{{\"annotation\": \"note\", \"id\": \"n1\", \"text_sha256\": \"{}\", \
         \"created_at\": 1}}",
        "A".repeat(64)
    );
    assert!(refusal(&bad_hash).starts_with("line 3: text_sha256 must be 64 lowercase hex"));
    let short_hash = "{\"annotation\": \"note\", \"id\": \"n1\", \"text_sha256\": \"ab\", \
                      \"created_at\": 1}";
    assert!(refusal(&format!("{passage}\n{short_hash}")).starts_with("line 3: text_sha256"));
    assert!(
        refusal(&format!(
            "{passage}\n{}",
            annotation_line("n1", ", \"stale\": true")
        ))
        .starts_with("line 3: annotation: unknown field `stale`")
    );
    let empty = format!(
        "{passage}\n{{\"annotation\": \"\", \"id\": \"n1\", \"text_sha256\": \"{}\", \
         \"created_at\": 1}}",
        "a".repeat(64)
    );
    assert!(
        refusal(&empty).starts_with("line 3: annotation"),
        "{}",
        refusal(&empty)
    );
    let oversized = format!(
        "{passage}\n{{\"annotation\": \"{}\", \"id\": \"n1\", \"text_sha256\": \"{}\", \
         \"created_at\": 1}}",
        "x".repeat(crate::api::MAX_ANNOTATION_BYTES + 1),
        "a".repeat(64)
    );
    assert!(refusal(&oversized).contains("exceeds the 4096-byte cap"));
    let author = annotation_line("n1", &format!(", \"author\": \"{}\"", "k".repeat(1025)));
    assert!(refusal(&format!("{passage}\n{author}")).contains("author of 1025 bytes"));
    let id = annotation_line(&"i".repeat(1025), "");
    assert!(refusal(&format!("{passage}\n{id}")).contains("id of 1025 bytes"));
    assert!(refusal(&format!("{passage}\n{}", annotation_line("", ""))).starts_with("line 3: id"));
}

#[test]
fn preview_counts_the_annotations_a_restore_would_add() {
    let dir = std::env::temp_dir().join(format!(
        "taguru-ingest-preview-annotations-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let batch = |source: &str, create: &str, ids: &[&str]| {
        let notes: Vec<String> = ids.iter().map(|id| annotation_line(id, "")).collect();
        parse(&format!(
            "{{\"type\": \"source\", \"context_id\": \"{context}\", \"id\": \"{source}\"{create}}}\n\
             {{\"passage\": \"本文。\"}}\n{}\n",
            notes.join("\n")
        ))
        .unwrap()
    };
    let first = batch("a.md", ", \"create\": {\"name\": \"sake\"}", &["n1", "n2"]);
    let second = batch("b.md", "", &["n2", "n3", "n4"]);

    let mut seeds = PreviewSeeds::default();
    assert_eq!(
        preview_batch(&state, &first, &seeds)
            .unwrap()
            .annotations_stored,
        2,
        "a context about to be created holds none"
    );
    seeds.absorb(&state, &first);
    assert_eq!(
        preview_batch(&state, &second, &seeds)
            .unwrap()
            .annotations_stored,
        2,
        "an earlier batch of the stream already brings n2"
    );

    assert_eq!(
        apply_batch(&state, &first, Deadline::unbounded())
            .unwrap()
            .annotations_stored,
        2
    );
    assert_eq!(
        preview_batch(&state, &second, &PreviewSeeds::default())
            .unwrap()
            .annotations_stored,
        2,
        "the context holds n2 now"
    );
    assert_eq!(
        apply_batch(&state, &second, Deadline::unbounded())
            .unwrap()
            .annotations_stored,
        2
    );
    assert_eq!(
        preview_batch(&state, &first, &PreviewSeeds::default())
            .unwrap()
            .annotations_stored,
        0
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A batch that leaves its source with no passage drops that source's
/// annotations, so a later batch of the same stream that brings one of
/// those ids adds it again — the preview counts it as the apply does,
/// whether the id stood in the `context` or an earlier batch brought it.
#[test]
fn preview_counts_an_annotation_an_earlier_batch_drops() {
    let dir = std::env::temp_dir().join(format!(
        "taguru-ingest-preview-dropped-annotations-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
    let context = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    let header = |create: &str| {
        format!("{{\"type\": \"source\", \"context_id\": \"{context}\", \"id\": \"a.md\"{create}}}")
    };
    let with_passage = |create: &str, id: &str| {
        parse(&format!(
            "{}\n{{\"passage\": \"本文。\"}}\n{}\n",
            header(create),
            annotation_line(id, "")
        ))
        .unwrap()
    };
    let without_passage = parse(&format!(
        "{}\n{{\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}}\n",
        header("")
    ))
    .unwrap();
    apply_batch(
        &state,
        &with_passage(", \"create\": {\"name\": \"sake\"}", "x"),
        Deadline::unbounded(),
    )
    .unwrap();

    let restore_x = with_passage("", "x");
    let mut seeds = PreviewSeeds::default();
    preview_batch(&state, &without_passage, &seeds).unwrap();
    seeds.absorb(&state, &without_passage);
    assert_eq!(
        preview_batch(&state, &restore_x, &seeds)
            .unwrap()
            .annotations_stored,
        1,
        "x stood on a source the earlier batch empties"
    );

    let bring_y = with_passage("", "y");
    let restore_y = with_passage("", "y");
    let mut seeds = PreviewSeeds::default();
    seeds.absorb(&state, &bring_y);
    seeds.absorb(&state, &without_passage);
    assert_eq!(
        preview_batch(&state, &restore_y, &seeds)
            .unwrap()
            .annotations_stored,
        1,
        "y came from an earlier batch whose source a later one empties"
    );

    for batch in [&without_passage, &restore_x] {
        apply_batch(&state, batch, Deadline::unbounded()).unwrap();
    }
    assert_eq!(
        state.annotations(context, "a.md").unwrap().unwrap().len(),
        1,
        "the apply the preview predicts"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Each per-line cap in the import parser is inclusive: the limit
/// itself parses, and only the value past it (pinned by the refusal
/// tests above) is refused. Without the at-the-limit half, a `>`
/// turned `>=` refuses the limit itself and every test still passes.
#[test]
fn every_per_line_cap_accepts_the_limit_itself() {
    // A final line with no trailing newline sits exactly on the line
    // cap: `read_until` stops at EOF, not at a newline, so only the
    // length decides. (The sibling at-the-cap test ends its line with
    // a newline, which short-circuits the length check.)
    let json = "{\"passage\": \"本文。\"}";
    let line = format!("{json}{}", " ".repeat(MAX_LINE_BYTES - json.len()));
    assert_eq!(
        line.len(),
        MAX_LINE_BYTES,
        "the fixture must sit ON the cap"
    );
    let batch = parse(&format!("{HEADER}\n{line}")).unwrap();
    assert_eq!(batch.passage.as_deref(), Some("本文。"));

    // A passage of exactly MAX_PASSAGE_BYTES.
    let passage = "x".repeat(crate::ingest::MAX_PASSAGE_BYTES);
    let batch = parse(&format!("{HEADER}\n{{\"passage\": \"{passage}\"}}\n")).unwrap();
    assert_eq!(
        batch.passage.as_deref().map(str::len),
        Some(crate::ingest::MAX_PASSAGE_BYTES)
    );

    // Exactly MAX_TAGS_PER_SOURCE tags.
    let tags = (0..crate::api::MAX_TAGS_PER_SOURCE)
        .map(|i| format!("\"t{i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let batch = parse(&format!(
        "{HEADER}\n{{\"passage\": \"本文。\", \"tags\": [{tags}]}}\n"
    ))
    .unwrap();
    assert_eq!(batch.tags.len(), crate::api::MAX_TAGS_PER_SOURCE);

    // An association weight of exactly ±MAX_ASSOCIATION_WEIGHT.
    for weight in [MAX_ASSOCIATION_WEIGHT, -MAX_ASSOCIATION_WEIGHT] {
        let batch = parse(&format!(
            "{HEADER}\n{{\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": {weight:?}}}\n"
        ))
        .unwrap();
        assert_eq!(batch.associations().len(), 1, "weight {weight}");
    }
    let past = parse(&format!(
        "{HEADER}\n{{\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": {:?}}}\n",
        MAX_ASSOCIATION_WEIGHT * 1.5
    ))
    .unwrap_err();
    assert!(past.contains("line 2"), "{past}");

    // A group of exactly MAX_GROUP_MEMBERS members.
    let members: String = (0..MAX_GROUP_MEMBERS)
        .map(|i| format!("\"00000000-0000-4000-8000-{i:012x}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let stream = parse_stream(std::io::Cursor::new(format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-00000000000a\", \"name\": \"g\", \"context_ids\": [{members}]}}\n"
    )))
    .unwrap();
    assert_eq!(stream.groups.len(), 1);
    assert_eq!(stream.groups[0].context_ids.len(), MAX_GROUP_MEMBERS);
}

/// `split_batches` strips a UTF-8 BOM from the first line only, the
/// same rule the parser applies: a BOM-stamped first header still
/// opens the first range at byte 0, and a later line that starts with
/// a BOM is not JSON, so it stays inside the batch it sits in instead
/// of opening a new one.
#[test]
fn split_batches_strips_a_bom_from_the_first_line_only() {
    let first = format!("\u{feff}{HEADER}\n");
    let later = "\u{feff}{\"type\": \"source\", \"context_id\": \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\", \"id\": \"s2\"}\n";
    let last = "{\"type\": \"source\", \"context_id\": \"1d8b4cf8-54cd-42f4-8688-49c4ce329da7\", \"id\": \"s3\"}\n";
    let body = format!("{first}{later}{last}");
    let split = first.len() + later.len();
    assert_eq!(
        split_batches(body.as_bytes()),
        vec![0..split, split..body.len()]
    );
}

/// Any graph payload alone makes a batch grow its `context`, so the
/// storage-quota admission judges it: an alias-only batch (concept or
/// label) counts, and only a header-only batch (a pure retraction)
/// does not.
#[test]
fn carries_growth_counts_each_payload_kind_alone() {
    let header_only = parse(&format!("{HEADER}\n")).unwrap();
    assert!(!header_only.carries_growth());
    for line in [
        "{\"passage\": \"本文。\"}",
        "{\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}",
        "{\"alias\": \"Aomine\", \"canonical\": \"青嶺酒造\", \"kind\": \"concept\"}",
        "{\"alias\": \"設立年\", \"canonical\": \"創業年\", \"kind\": \"label\"}",
    ] {
        let batch = parse(&format!("{HEADER}\n{line}\n")).unwrap();
        assert!(batch.carries_growth(), "{line}");
    }
}

/// `display_name` is what a quota or schema message calls the batch's
/// `context`: the registered name when the id exists, the create
/// block's name when the batch is about to mint it, and the bare id
/// otherwise.
#[test]
fn display_name_picks_the_registered_name_then_the_create_name_then_the_id() {
    let dir = crate::registry::test_support::scratch_dir("ingest-display-name");
    let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
    let existing = "cef2e28b-43f0-4b6c-8201-abab0785399f";
    state
        .create_if_absent(existing, "sake", crate::registry::ContextMeta::default())
        .unwrap();

    let registered = parse(&format!(
        "{{\"type\": \"source\", \"context_id\": \"{existing}\", \"id\": \"doc-1\", \"create\": {{\"name\": \"other\"}}}}\n"
    ))
    .unwrap();
    assert_eq!(registered.display_name(&state), "sake");

    let unknown = "1d8b4cf8-54cd-42f4-8688-49c4ce329da7";
    let minting = parse(&format!(
        "{{\"type\": \"source\", \"context_id\": \"{unknown}\", \"id\": \"doc-1\", \"create\": {{\"name\": \"kura\"}}}}\n"
    ))
    .unwrap();
    assert_eq!(minting.display_name(&state), "kura");

    let bare = parse(&format!(
        "{{\"type\": \"source\", \"context_id\": \"{unknown}\", \"id\": \"doc-1\"}}\n"
    ))
    .unwrap();
    assert_eq!(bare.display_name(&state), unknown);

    let _ = fs::remove_dir_all(&dir);
}

/// Every pair of sources judged by a dry run of the stream and by the
/// import of it: the preview refuses the second source exactly where
/// the apply does, with the same words.
#[test]
fn preview_judges_aliases_against_the_aliases_of_earlier_batches() {
    let fact = |subject: &str, object: &str| {
        format!(
            "{{\"subject\": \"{subject}\", \"label\": \"l-{subject}\", \"object\": \"{object}\", \
             \"weight\": 1.0}}\n"
        )
    };
    let alias = |kind: &str, alias: &str, canonical: &str| {
        format!(
            "{{\"alias\": \"{alias}\", \"canonical\": \"{canonical}\", \"kind\": \"{kind}\"}}\n"
        )
    };
    let concept = |spelling: &str, canonical: &str| alias("concept", spelling, canonical);
    let label = |spelling: &str, canonical: &str| alias("label", spelling, canonical);
    let refused = Some(AliasError::Conflict);
    let unknown = Some(AliasError::UnknownCanonical);
    let cases = [
        (
            "one alias for two names",
            fact("X", "Y") + &concept("a", "X"),
            fact("Z", "W") + &concept("a", "Z"),
            refused.clone(),
        ),
        (
            "an alias onto an earlier alias",
            fact("X", "Y") + &concept("a", "X"),
            concept("b", "a"),
            None,
        ),
        (
            "an alias onto the end of an earlier chain, declared again",
            fact("X", "Y") + &concept("a", "X") + &concept("b", "a"),
            concept("b", "X") + &concept("c", "b"),
            None,
        ),
        (
            "an earlier alias declared again",
            fact("X", "Y") + &concept("a", "X"),
            concept("a", "X"),
            None,
        ),
        (
            "a fact that spells an earlier alias names its canonical",
            fact("X", "Y") + &concept("a", "X"),
            fact("a", "W") + &concept("a", "X"),
            None,
        ),
        (
            "a name an earlier fact uses, as an alias",
            fact("X", "Y"),
            fact("Z", "W") + &concept("X", "Z"),
            refused.clone(),
        ),
        (
            "an earlier alias of a stored name",
            concept("a", "stored"),
            fact("Z", "W") + &concept("a", "Z"),
            refused.clone(),
        ),
        (
            "an earlier alias of a stored name, reached through the stored alias",
            concept("a", "stored alias"),
            concept("a", "stored") + &concept("b", "a"),
            None,
        ),
        (
            "one label alias for two labels",
            fact("X", "Y") + &label("a", "l-X"),
            fact("Z", "W") + &label("a", "l-Z"),
            refused,
        ),
        (
            "a label alias onto an earlier label alias",
            fact("X", "Y") + &label("a", "l-X"),
            label("b", "a"),
            None,
        ),
        (
            "a label alias onto an earlier concept alias",
            fact("X", "Y") + &concept("a", "X"),
            label("b", "a"),
            unknown,
        ),
    ];
    for (index, (what, first, second, expected)) in cases.into_iter().enumerate() {
        let dir = std::env::temp_dir().join(format!(
            "taguru-ingest-preview-earlier-aliases-{index}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let batch = |source: &str, records: &str| {
            parse(&format!(
                "{{\"type\": \"source\", \"context_id\": \
                 \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"{source}\", \
                 \"create\": {{\"name\": \"sake\"}}}}\n{records}"
            ))
            .unwrap()
        };
        let stored = fact("stored", "S") + &concept("stored alias", "stored");
        apply_batch(&state, &batch("stored.md", &stored), Deadline::unbounded()).unwrap();
        let (first, second) = (batch("a.md", &first), batch("b.md", &second));

        let mut seeds = PreviewSeeds::default();
        preview_batch(&state, &first, &seeds).unwrap();
        seeds.absorb(&state, &first);
        let refusal_of = |outcome: Result<Applied, ApplyRefusal>| match outcome {
            Ok(_) => None,
            Err(ApplyRefusal::Rejected(rejection)) => Some((rejection.text(), rejection.error)),
            Err(other) => panic!("{what}: {other:?}"),
        };
        let previewed = refusal_of(preview_batch(&state, &second, &seeds));
        apply_batch(&state, &first, Deadline::unbounded()).unwrap();
        let applied = refusal_of(apply_batch(&state, &second, Deadline::unbounded()));

        assert_eq!(previewed, applied, "{what}");
        assert_eq!(applied.map(|(_, error)| error), expected, "{what}");
        let _ = fs::remove_dir_all(&dir);
    }
}
