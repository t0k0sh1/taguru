"""Writes ``cases.json`` beside this script: XML part bytes (base64) and the
answer the shared XML gate gives them (issue #1171, ADR 0065), written by
hand rather than computed. Run ``python3 tests/fixtures/xml_text/generate.py``
after editing a case; ``test_xml_text.py`` and ``xml-text.test.ts`` both read
the output."""

import base64
import json
from pathlib import Path

D8 = '<?xml version="1.0" encoding="UTF-8"?>'
D16 = '<?xml version="1.0" encoding="utf-16"?>'
BOM8, BOM16LE, BOM16BE = b"\xef\xbb\xbf", b"\xff\xfe", b"\xfe\xff"


def le(s: str) -> bytes:
    return s.encode("utf-16-le")


def be(s: str) -> bytes:
    return s.encode("utf-16-be")


def u8(s: str) -> bytes:
    return s.encode("utf-8")


C = chr
cases = [
    ("utf8_with_declaration", u8(D8 + "<a>x</a>"), {"text": D8 + "<a>x</a>"}),
    ("utf8_without_declaration", u8("<a>月</a>"), {"text": "<a>月</a>"}),
    ("utf8_bom_is_not_part_of_the_text", BOM8 + u8(D8 + "<a/>"), {"text": D8 + "<a/>"}),
    ("utf16le_bom", BOM16LE + le(D16 + "<a>月</a>"), {"text": D16 + "<a>月</a>"}),
    ("utf16be_bom", BOM16BE + be(D16 + "<a>月</a>"), {"text": D16 + "<a>月</a>"}),
    ("utf16le_bom_without_declaration", BOM16LE + le("<a/>"), {"text": "<a/>"}),
    (
        "utf16le_without_bom_opening_with_a_declaration",
        le(D16 + "<a/>"),
        {"text": D16 + "<a/>"},
    ),
    (
        "utf16be_without_bom_opening_with_a_declaration",
        be(D16 + "<a/>"),
        {"text": D16 + "<a/>"},
    ),
    (
        "utf16_without_bom_declaring_no_encoding",
        le('<?xml version="1.0"?><a/>'),
        {"text": '<?xml version="1.0"?><a/>'},
    ),
    (
        "utf16le_without_bom_or_declaration_reads_as_utf8",
        le("<a/>"),
        {"error": "holds U+0000, which XML does not allow"},
    ),
    (
        "an_astral_character_is_allowed",
        u8("<a>" + C(0x1F600) + "</a>"),
        {"text": "<a>" + C(0x1F600) + "</a>"},
    ),
    (
        "tab_newline_and_carriage_return_are_allowed",
        u8("<a>\t\n\r</a>"),
        {"text": "<a>\t\n\r</a>"},
    ),
    (
        "a_control_character_in_text",
        u8("<a>a" + C(1) + "b</a>"),
        {"error": "holds U+0001, which XML does not allow"},
    ),
    (
        "a_control_character_in_an_attribute",
        u8('<a b="' + C(0x1F) + '"/>'),
        {"error": "holds U+001F, which XML does not allow"},
    ),
    (
        "a_control_character_in_a_comment",
        u8("<a/><!--" + C(0x0C) + "-->"),
        {"error": "holds U+000C, which XML does not allow"},
    ),
    (
        "u_fffe_in_text",
        u8("<a>" + C(0xFFFE) + "</a>"),
        {"error": "holds U+FFFE, which XML does not allow"},
    ),
    (
        "u_ffff_in_cdata",
        u8("<a><![CDATA[" + C(0xFFFF) + "]]></a>"),
        {"error": "holds U+FFFF, which XML does not allow"},
    ),
    ("invalid_utf8", b"<a>\xe9</a>", {"error": "holds bytes UTF-8 cannot decode"}),
    (
        "an_encoded_surrogate_in_utf8",
        b"<a>\xed\xa0\x80</a>",
        {"error": "holds bytes UTF-8 cannot decode"},
    ),
    (
        "a_lone_surrogate_in_utf16",
        BOM16LE + le("<a>") + b"\x00\xd8" + le("</a>"),
        {"error": "holds bytes UTF-16LE cannot decode"},
    ),
    (
        "an_odd_length_utf16be_part",
        BOM16BE + be("<a/>") + b"\x00",
        {"error": "holds bytes UTF-16BE cannot decode"},
    ),
    (
        "another_declared_encoding",
        u8('<?xml version="1.0" encoding="Shift_JIS"?><a/>'),
        {"error": 'declares encoding "Shift_JIS"'},
    ),
    (
        "utf8_without_its_hyphen",
        u8('<?xml version="1.0" encoding="utf8"?><a/>'),
        {"error": 'declares encoding "utf8"'},
    ),
    (
        "utf16le_by_name",
        BOM16LE + le('<?xml version="1.0" encoding="UTF-16LE"?><a/>'),
        {"error": 'declares encoding "UTF-16LE"'},
    ),
    (
        "utf16_declared_over_utf8_bytes",
        u8("<?xml version='1.0' encoding='UTF-16'?><a/>"),
        {"error": 'declares encoding "UTF-16" but is UTF-8'},
    ),
    (
        "utf8_declared_over_utf16_bytes",
        BOM16LE + le(D8 + "<a/>"),
        {"error": 'declares encoding "UTF-8" but is UTF-16LE'},
    ),
    (
        "a_dtd",
        u8(D8 + '<!DOCTYPE a [<!ENTITY e "x">]><a>&e;</a>'),
        {"error": "declares a DTD"},
    ),
    (
        "a_dtd_after_a_comment_and_a_processing_instruction",
        u8(D8 + "\n<!-- c --><?pi x?>\n<!doctype a><a/>"),
        {"error": "declares a DTD"},
    ),
    (
        "a_dtd_in_utf16_without_bom",
        le(D16 + "<!DOCTYPE a><a/>"),
        {"error": "declares a DTD"},
    ),
    (
        "doctype_words_in_a_comment_and_cdata_are_content",
        u8(D8 + "<!-- <!DOCTYPE a> --><a><![CDATA[<!DOCTYPE a>]]></a>"),
        {"text": D8 + "<!-- <!DOCTYPE a> --><a><![CDATA[<!DOCTYPE a>]]></a>"},
    ),
    (
        "a_stylesheet_instruction_is_not_the_declaration",
        u8('<?xml-stylesheet encoding="UTF-16"?><a/>'),
        {"text": '<?xml-stylesheet encoding="UTF-16"?><a/>'},
    ),
    (
        "a_second_utf8_bom_before_a_dtd",
        BOM8 + BOM8 + u8("<!DOCTYPE a><a/>"),
        {"error": "holds a second byte order mark"},
    ),
    (
        "a_second_utf8_bom",
        BOM8 + BOM8 + u8("<a/>"),
        {"error": "holds a second byte order mark"},
    ),
    (
        "a_second_utf16le_bom",
        BOM16LE + BOM16LE + le("<a/>"),
        {"error": "holds a second byte order mark"},
    ),
    (
        "u_feff_inside_the_document_is_allowed",
        u8("<a>" + C(0xFEFF) + "</a>"),
        {"text": "<a>" + C(0xFEFF) + "</a>"},
    ),
    ("an_empty_part", b"", {"text": ""}),
]
names = [c[0] for c in cases]
assert len(names) == len(set(names))
out = Path(__file__).with_name("cases.json")
out.write_text(
    json.dumps(
        [
            {"name": n, "bytes": base64.b64encode(b).decode(), "expected": e}
            for n, b, e in cases
        ],
        ensure_ascii=False,
        indent=1,
    ),
    encoding="utf-8",
)
