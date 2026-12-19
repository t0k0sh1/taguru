#!/bin/bash
# Claude Code SessionStart hook (setup: CLAUDE.md, Disk Hygiene): delete
# build artifacts untouched for 14 days from the repo's target/ and from
# every worktree's target/ under .claude/worktrees.
# Runs at most once a day, detached so session start is not delayed, and
# skips while any cargo/rustc process is running (deleting files under a
# live build can break it).
set -u

repo="$(cd "$(dirname "$0")/.." && pwd)"
stamp="$repo/.claude/.sweep-stamp"
log="$repo/.claude/sweep.log"

mkdir -p "$repo/.claude"
command -v cargo-sweep >/dev/null 2>&1 || exit 0

# Once a day.
if [ -f "$stamp" ] && [ -z "$(find "$stamp" -mtime +0 2>/dev/null)" ]; then
  exit 0
fi

if pgrep -x cargo >/dev/null || pgrep -x rustc >/dev/null || pgrep -f cargo-mutants >/dev/null; then
  echo "$(date '+%F %T') skipped: a cargo build is running" >>"$log"
  exit 0
fi

touch "$stamp"
targets=("$repo")
for wt in "$repo"/.claude/worktrees/*; do
  [ -d "$wt/target" ] && targets+=("$wt")
done

nohup bash -c '
  echo "$(date "+%F %T") sweep start"
  cargo sweep --time 14 "$@"; rc=$?
  echo "$(date "+%F %T") sweep end (exit $rc)"
' _ "${targets[@]}" >>"$log" 2>&1 </dev/null &
exit 0
