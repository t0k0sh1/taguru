#!/usr/bin/env bash
set -euo pipefail

scratch=$(mktemp -d)
trap 'rm -rf -- "${scratch:?}"' EXIT

TMPDIR=$scratch "$@"

left=$(find "$scratch" -mindepth 1 -maxdepth 1 | sed 's|.*/||' | sort)
if [ -n "$left" ]; then
  echo "the run left these in the temp directory; a test holds its scratch paths in ScratchPath (src/scratch.rs):" >&2
  echo "$left" >&2
  exit 1
fi
