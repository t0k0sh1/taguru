#!/usr/bin/env bash
set -euo pipefail

scratch=$(mktemp -d)
trap 'rm -r -- "${scratch:?}"' EXIT

TMPDIR=$scratch "$@"

left=$(find "$scratch" -mindepth 1 -maxdepth 1 -name 'taguru-*' | sed 's|.*/||' | sort)
if [ -n "$left" ]; then
  echo "these tests' scratch paths outlived the run; hold them in ScratchPath (src/scratch.rs):" >&2
  echo "$left" >&2
  exit 1
fi
