#!/usr/bin/env python3
"""Check that every `exclude_re` entry in .cargo/mutants.toml still
matches the mutants it was written for (#1261).

cargo-mutants says nothing about an exclusion that matches no mutant, so
a moved line or a renamed function silently turns one off, and a new
sibling in the same function can silently fall under one.

    python3 scripts/check_mutants_config.py

An entry must match exactly one mutant, unless a trailing comment on its
line says otherwise: `# matches 3` for that many, `# matches any` for
one or more. Files that the server binary compiles a second time (listed
as `src/bin/../x.rs`) count once, and an entry must match both copies.

Needs cargo-mutants on PATH; nothing is built. Exits 1 on a mismatch.
"""

import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CONFIG = ROOT / ".cargo" / "mutants.toml"
ENTRY = re.compile(r'^\s*"(?:[^"\\]|\\.)*",?\s*(?:#\s*(?P<note>.*?)\s*)?$')
NOTE = re.compile(r"matches (any|[1-9]\d*)$")
ANCHOR = re.compile(r":\d+:\d+:")


def entries(text):
    """`(line number, pattern, expected count or None for any)` per entry."""
    patterns = tomllib.loads(text)["exclude_re"]
    lines = text.splitlines()
    start = next(i for i, line in enumerate(lines) if line.startswith("exclude_re"))
    found = []
    for number, line in enumerate(lines[start + 1 :], start + 2):
        if line.startswith("]"):
            break
        if not line.lstrip().startswith('"'):
            continue
        entry = ENTRY.match(line)
        note = entry and entry["note"]
        count = NOTE.match(note) if note else None
        if entry is None or (note and count is None):
            sys.exit(
                f"{CONFIG.name}:{number}: expected one pattern, optionally "
                "followed by `# matches N` or `# matches any`"
            )
        expected = 1 if count is None else None if count[1] == "any" else int(count[1])
        found.append((number, expected))
    if len(found) != len(patterns):
        sys.exit(f"{CONFIG.name}: put each exclude_re entry on a line of its own")
    return [(number, p, expected) for (number, expected), p in zip(found, patterns)]


def list_mutants():
    listed = subprocess.run(
        # CI sets CARGO_TERM_COLOR=always, which would put escape codes
        # inside the names.
        ["cargo", "mutants", "--list", "--no-config", "--colors=never"],
        cwd=ROOT,
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    )
    return listed.stdout.splitlines()


def name(mutant):
    """The mutant's name, the same for both copies of a file."""
    return mutant.replace("src/bin/../", "src/")


def main():
    mutants = list_mutants()
    if not mutants:
        sys.exit("cargo mutants listed no mutants")
    checked = entries(CONFIG.read_text(encoding="utf-8"))
    failures = 0
    for number, pattern, expected in checked:

        def matching(regex):
            return sorted({name(m) for m in mutants if re.search(regex, m)})

        hits = matching(pattern)
        missed_copies = [
            m for m in mutants if name(m) in hits and not re.search(pattern, m)
        ]
        if hits and expected in (None, len(hits)) and not missed_copies:
            continue
        failures += 1
        wanted = "at least 1" if expected is None else expected
        if missed_copies:
            print(f"{CONFIG.name}:{number}: matches only one copy of a file compiled twice")
        else:
            print(f"{CONFIG.name}:{number}: matches {len(hits)} mutants, expected {wanted}")
        print(f"    {pattern}")
        for hit in hits:
            print(f"    matches: {hit}")
        for copy in missed_copies:
            print(f"    leaves out: {copy}")
        if not hits and ANCHOR.search(pattern):
            for hit in matching(ANCHOR.sub(lambda _: r":\d+:\d+:", pattern)):
                print(f"    same mutation elsewhere: {hit}")
    if failures:
        print(
            f"\n{failures} of {len(checked)} exclusions are off. Re-read the comment above "
            "each: if its reason still holds, point the pattern at that mutant again; "
            "if not, delete the entry and let the tests judge the mutant."
        )
        return 1
    print(f"all {len(checked)} exclusions match the mutants they were written for")
    return 0


if __name__ == "__main__":
    sys.exit(main())
