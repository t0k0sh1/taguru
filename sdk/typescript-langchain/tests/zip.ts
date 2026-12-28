/**
 * A zip writer for the package reader's tests (issue #1306): archives
 * `fflate`'s `zipSync` does not write, such as one whose directory
 * disagrees with its members. The Python twin's `tests/_zip.py` writes the
 * same layout.
 */
import { crc32, deflateRawSync } from "node:zlib";

import { unzipSync } from "fflate";

export const STORED = 0;
export const DEFLATED = 8;
export const DATA_DESCRIPTOR_FLAG = 0x0008;
export const UTF8_NAME_FLAG = 0x0800;

/**
 * One member. `streamed` writes its sizes and CRC-32 after its data, as a
 * writer that cannot seek does. The optional fields from `compressed` on
 * replace what the writer would work out itself: `compressed` the bytes
 * stored as data, `localName` and `localFlags` the local header's, the
 * others what the central directory entry declares.
 */
export interface Member {
  name: string | Uint8Array;
  data?: Uint8Array;
  method?: number;
  streamed?: boolean;
  flags?: number;
  versionNeeded?: number;
  extra?: Uint8Array;
  compressed?: Uint8Array;
  localName?: Uint8Array;
  localFlags?: number;
  crc?: number;
  size?: number;
  compressedSize?: number;
  headerOffset?: number;
}

export interface ZipOptions {
  comment?: Uint8Array;
  zip64?: boolean;
  prefix?: Uint8Array;
  suffix?: Uint8Array;
}

export function deflated(data: Uint8Array): Uint8Array {
  return deflateRawSync(data, { level: 9 });
}

function joined(parts: readonly Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((total, part) => total + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.length;
  }
  return out;
}

export function bytes(...parts: (Uint8Array | string)[]): Uint8Array {
  return joined(
    parts.map((part) => (typeof part === "string" ? new TextEncoder().encode(part) : part)),
  );
}

type Field = [width: 2 | 4 | 8, value: number];

export function packed(...fields: Field[]): Uint8Array {
  const out = new Uint8Array(fields.reduce((total, [width]) => total + width, 0));
  const view = new DataView(out.buffer);
  let offset = 0;
  for (const [width, value] of fields) {
    if (width === 2) {
      view.setUint16(offset, value, true);
    } else if (width === 4) {
      view.setUint32(offset, value, true);
    } else {
      view.setBigUint64(offset, BigInt(value), true);
    }
    offset += width;
  }
  return out;
}

/**
 * The archive holding `members` in order, after `prefix` and before
 * `suffix`. `zip64` writes the zip64 end record and its locator, and leaves
 * the plain end record's counts, size and offset at their maximum.
 */
export function zipBytes(members: readonly Member[], options: ZipOptions = {}): Uint8Array {
  const comment = options.comment ?? new Uint8Array();
  const body: Uint8Array[] = [];
  const directory: Uint8Array[] = [];
  let bodyBytes = 0;
  for (const member of members) {
    const name = typeof member.name === "string" ? bytes(member.name) : member.name;
    const data = member.data ?? new Uint8Array();
    const method = member.method ?? DEFLATED;
    const flags =
      member.flags ??
      (name.every((byte) => byte < 0x80) ? 0 : UTF8_NAME_FLAG) |
        (member.streamed ? DATA_DESCRIPTOR_FLAG : 0);
    const compressed = member.compressed ?? (method === DEFLATED ? deflated(data) : data);
    const crc = member.crc ?? crc32(data);
    const size = member.size ?? data.length;
    const compressedSize = member.compressedSize ?? compressed.length;
    const versionNeeded = member.versionNeeded ?? 20;
    const localName = member.localName ?? name;
    const inHeader = member.streamed ? [0, 0, 0] : [crc, compressedSize, size];
    const local = bytes(
      packed(
        [4, 0x04034b50],
        [2, versionNeeded],
        [2, member.localFlags ?? flags],
        [2, method],
        [2, 0],
        [2, 0x21],
        [4, inHeader[0]!],
        [4, inHeader[1]!],
        [4, inHeader[2]!],
        [2, localName.length],
        [2, 0],
      ),
      localName,
      compressed,
      member.streamed
        ? packed([4, 0x08074b50], [4, crc], [4, compressedSize], [4, size])
        : new Uint8Array(),
    );
    const extra = member.extra ?? new Uint8Array();
    directory.push(
      packed(
        [4, 0x02014b50],
        [2, 20],
        [2, versionNeeded],
        [2, flags],
        [2, method],
        [2, 0],
        [2, 0x21],
        [4, crc],
        [4, compressedSize],
        [4, size],
        [2, name.length],
        [2, extra.length],
        [2, 0],
        [2, 0],
        [2, 0],
        [4, 0],
        [4, member.headerOffset ?? bodyBytes],
      ),
      name,
      extra,
    );
    body.push(local);
    bodyBytes += local.length;
  }
  const directoryBytes = directory.reduce((total, part) => total + part.length, 0);
  const end: Uint8Array[] = [];
  if (options.zip64) {
    end.push(
      packed(
        [4, 0x06064b50],
        [8, 44],
        [2, 45],
        [2, 45],
        [4, 0],
        [4, 0],
        [8, members.length],
        [8, members.length],
        [8, directoryBytes],
        [8, bodyBytes],
      ),
      packed([4, 0x07064b50], [4, 0], [8, bodyBytes + directoryBytes], [4, 1]),
      packed(
        [4, 0x06054b50],
        [2, 0],
        [2, 0],
        [2, 0xffff],
        [2, 0xffff],
        [4, 0xffffffff],
        [4, 0xffffffff],
        [2, comment.length],
      ),
    );
  } else {
    const count = Math.min(members.length, 0xffff);
    end.push(
      packed(
        [4, 0x06054b50],
        [2, 0],
        [2, 0],
        [2, count],
        [2, count],
        [4, directoryBytes],
        [4, bodyBytes],
        [2, comment.length],
      ),
    );
  }
  return joined([
    options.prefix ?? new Uint8Array(),
    ...body,
    ...directory,
    ...end,
    comment,
    options.suffix ?? new Uint8Array(),
  ]);
}

export function membersOf(raw: Uint8Array): Member[] {
  return Object.entries(unzipSync(raw)).map(([name, data]) => ({ name, data }));
}

export function signatureOffset(raw: Uint8Array, signature: number): number {
  const view = new DataView(raw.buffer, raw.byteOffset, raw.byteLength);
  for (let at = 0; at + 4 <= raw.length; at += 1) {
    if (view.getUint32(at, true) === signature) {
      return at;
    }
  }
  throw new Error(`no record tagged ${signature.toString(16)}`);
}

export function patched(raw: Uint8Array, offset: number, field: Uint8Array): Uint8Array {
  const out = new Uint8Array(raw);
  out.set(field, offset);
  return out;
}
