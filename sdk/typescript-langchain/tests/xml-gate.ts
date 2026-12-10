/**
 * Part rewrites for the shared XML gate's connector tests (issue #1171): one
 * per gate rule, applied to a part's UTF-8 text. The Python twin's
 * `tests/_xml_gate.py` applies the same rewrites.
 */
import { strToU8, unzipSync, zipSync } from "fflate";

function declared(xml: string, encoding: string): string {
  const body = xml.replace(/^<\?xml[^>]*\?>/, "");
  return `<?xml version="1.0" encoding="${encoding}" standalone="yes"?>${body}`;
}

function utf16le(text: string): Uint8Array {
  const bytes = new Uint8Array(text.length * 2);
  for (let index = 0; index < text.length; index += 1) {
    const unit = text.charCodeAt(index);
    bytes[index * 2] = unit & 0xff;
    bytes[index * 2 + 1] = unit >> 8;
  }
  return bytes;
}

function concat(...parts: Uint8Array[]): Uint8Array {
  const joined = new Uint8Array(parts.reduce((total, part) => total + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    joined.set(part, offset);
    offset += part.length;
  }
  return joined;
}

export const GATE_REWRITES: Readonly<Record<string, (xml: string) => Uint8Array>> = {
  dtd_entity: (xml) =>
    strToU8(
      xml
        .replace(/^(<\?xml[^>]*\?>)?/, '$1<!DOCTYPE x [<!ENTITY e "hello">]>')
        .replace(">hello<", ">&e;<"),
    ),
  shift_jis: (xml) => strToU8(declared(xml, "Shift_JIS")),
  utf8_name: (xml) => strToU8(declared(xml, "utf8")),
  control_char: (xml) => strToU8(`${xml}<!--${String.fromCharCode(1)}-->`),
  utf16_over_utf8: (xml) => strToU8(declared(xml, "UTF-16")),
  invalid_utf8: (xml) => concat(strToU8(xml), strToU8("<!--"), Uint8Array.of(0xe9), strToU8("-->")),
  utf16_without_bom: (xml) => utf16le(declared(xml, "UTF-16")),
};

/** `raw` with `part` rewritten by `GATE_REWRITES[rewrite]`. */
export function rewritten(raw: Uint8Array, part: string, rewrite: string): Uint8Array {
  const entries = unzipSync(raw);
  entries[part] = new Uint8Array(GATE_REWRITES[rewrite]!(new TextDecoder().decode(entries[part])));
  return zipSync(entries);
}

/** `raw` with one more member, written after every other. */
export function withMember(raw: Uint8Array, name: string, data: Uint8Array): Uint8Array {
  const entries = unzipSync(raw);
  entries[name] = new Uint8Array(data);
  return zipSync(entries);
}
