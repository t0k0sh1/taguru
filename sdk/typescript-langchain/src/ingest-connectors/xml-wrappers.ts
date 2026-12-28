/**
 * Replaces wrapper elements by the content a reader of the file sees, in a
 * part parsed into `fast-xml-parser` `preserveOrder` nodes with
 * `canonicalNames` applied, so the connectors' own walks read it. The
 * Python twin is `_wrappers.py`.
 */

type XmlNode = Record<string, unknown>;

const MC = "{http://schemas.openxmlformats.org/markup-compatibility/2006}";
export const MC_ALTERNATE_CONTENT = `${MC}AlternateContent`;
const MC_CHOICE = `${MC}Choice`;
const MC_FALLBACK = `${MC}Fallback`;

function tagOf(node: XmlNode): string | null {
  for (const key of Object.keys(node)) {
    if (key !== ":@") {
      return key;
    }
  }
  return null;
}

function childrenOf(node: XmlNode): XmlNode[] {
  const tag = tagOf(node);
  const children = tag === null ? undefined : node[tag];
  return Array.isArray(children) ? (children as XmlNode[]) : [];
}

export const MC_ALTERNATIVE_TAGS: ReadonlySet<string> = new Set([MC_CHOICE, MC_FALLBACK]);

/** The one alternative Office shows: the first choice, or the fallback
 * when there is none (ADR 0064 §2.1). */
export function shownAlternative(alternateContent: XmlNode): XmlNode | null {
  const alternatives = childrenOf(alternateContent);
  return (
    alternatives.find((child) => tagOf(child) === MC_CHOICE) ??
    alternatives.find((child) => tagOf(child) === MC_FALLBACK) ??
    null
  );
}

export function shownAlternativeContent(alternateContent: XmlNode): XmlNode[] {
  const shown = shownAlternative(alternateContent);
  return shown === null ? [] : childrenOf(shown);
}

/** Puts, among the children of `root` and of every node below it that
 * `isEntered` accepts by its tag, the nodes `contentOf(node, parentTag)`
 * gives in the place of each node it gives any for, wrappers among that
 * content included; `null` leaves the node where it is. */
export function replaceWrappersByContent(
  root: XmlNode,
  contentOf: (node: XmlNode, parentTag: string) => XmlNode[] | null,
  isEntered: (tag: string) => boolean = () => true,
): void {
  const parents: XmlNode[] = [root];
  while (parents.length > 0) {
    const parent = parents.pop()!;
    const parentTag = tagOf(parent);
    const children = parentTag === null ? undefined : parent[parentTag];
    if (parentTag === null || !Array.isArray(children)) {
      continue;
    }
    const placed: XmlNode[] = [];
    const pending = (children as XmlNode[]).slice().reverse();
    let replaced = false;
    while (pending.length > 0) {
      const node = pending.pop()!;
      const inner = contentOf(node, parentTag);
      if (inner === null) {
        placed.push(node);
        if (isEntered(tagOf(node) ?? "")) {
          parents.push(node);
        }
        continue;
      }
      replaced = true;
      for (let index = inner.length - 1; index >= 0; index -= 1) {
        pending.push(inner[index]!);
      }
    }
    if (replaced) {
      parent[parentTag] = placed;
    }
  }
}
