## Top-Level Rules

- Only an explicit fix instruction authorizes fixing. Investigating never rolls into fixing on its own — not because the fix is small, not because a command or skill you ran also fixes. Asked to investigate: stop at findings, ask before changing anything.
- Once fixing is authorized, fix every problem you find by default — whatever its source (your own discovery, the user, a PR review, a review tool) and whatever its scope. Handle obvious ones silently; for anything large or out of scope, list them as checkboxes and have the user deselect what to defer. Default is fix, not defer. Every problem left unfixed gets a GitHub issue before you report the work as done; a note in a PR body or a report alone gets lost. A CodeRabbit finding declined under the temporary rule below needs none.
- A fix isn't complete until `cargo fmt`, `cargo clippy` (issues resolved), and `cargo test` (full suite passing) all succeed. Judge each by its exit code, not by output that was cut or filtered, which can hide a failure.

## Pre-PR Mutation Gate

- Before `gh pr create`, run the same diff-scoped mutation check CI runs (mutants-diff.yml), so missed mutants are resolved locally instead of surfacing as a CI round-trip. Fetch first so the diff matches the PR's actual base, and count before running — the full run only happens within CI's per-PR budget (10, the same value as `MUTANT_BUDGET` in mutants-diff.yml — keep the two in step, and see that comment for the measured per-mutant rate behind it):
  ```sh
  git fetch origin main &&
    diff=$(mktemp) && git diff origin/main...HEAD > "$diff" &&
    if [ "$(cargo mutants --in-diff "$diff" --list | wc -l)" -le 10 ]; then
      CARGO_INCREMENTAL=1 cargo mutants --profile=mutants --in-diff "$diff" --jobs 4
    else
      echo "over budget: skipped (no sweep during the bug-fix push)"
    fi
  ```
  Exit codes 2 (missed) and 3 (timeouts) are findings, not infrastructure failures. Resolve every missed mutant before the PR goes up: add a test that kills it, or mark it `#[mutants::skip]` with a reason comment.
- `CARGO_INCREMENTAL=1` and `--jobs 4` are load-bearing, not tuning trivia: the profile's `incremental = false` exists for CI sweep-runner disk and costs 4× per mutant rebuild locally (23s vs 5.6s, measured at 57ebae3), and the jobs default is serial. Scratch trees live under `$TMPDIR` and are deleted when the run ends — jobs never grow the project `target/`.
- The fix loop (issue #518): after adding a test to kill a missed mutant, re-run the same command with `--iterate` appended — previously caught/unviable mutants are skipped, so re-verification costs only the missed set (minutes), not the whole diff again.
- Shift left during implementation: when a module is finished, kick off `CARGO_INCREMENTAL=1 cargo mutants --profile=mutants --file <module> --jobs 4` in the background and keep working — misses then surface a few at a time while the code is still fresh, and the pre-PR gate becomes confirmation instead of a batch discovery.
- The budget, the skip for over-budget diffs, and the missing run before fix-commit pushes are temporary — see the next section.

## Temporary: bug-fix push (set 2026-12-28)

These loosen the rules above until the bug backlog is cleared. Each names what to put back.

- The mutation budget is 10, down from 25, and over-budget diffs are skipped outright: do not dispatch a module sweep (mutants-sweep.yml) for them and do not run them locally. CI skips them too, so such a diff merges without mutation coverage. Restore: set the budget back to 25 here and in mutants-diff.yml, and cover over-budget diffs with a dispatched module sweep again.
- The mutation gate runs only before `gh pr create`, not before pushing fix commits to an existing PR. CI's mutants-diff run on the push stands in for it: after the push, read its sticky comment or run summary and resolve every missed or timed-out mutant before merge. A push that takes the PR's whole diff over the budget is skipped by CI and gets no mutation check at all. Restore: run the gate before fix-commit pushes too.
- Diffs skipped in this window stay uncovered after the restore. Only a sweep of the modules touched by PRs merged since 2026-12-28 re-measures them.
- CodeRabbit findings: fix Critical and Major ones only. For a Minor or Trivial finding, reply on its thread with the reason and resolve the thread, without a fix commit — this overrides "fix every problem you find" for that source. Resolve a declined thread yourself instead of leaving it for the user. Do not ask for a re-review (`@coderabbitai review`) after fix commits. Restore: drop this bullet and the sentence about declined CodeRabbit findings in Top-Level Rules.
- CI no longer runs two jobs on pull requests. `msrv` (ci.yml) runs on pushes to main only, so an MSRV break surfaces after the merge. `callgrind-regression` (perf.yml) runs on a PR only when it carries the `perf` label; add the label to a PR that touches a hot path, otherwise nothing measures it. Restore: drop the `if:` on both jobs.

## Disk Hygiene

- At the start of a session, if free disk space is under 20 GiB or `target/` exceeds 30 GiB, run `cargo clean` — but only after confirming no other build is running (another session's `cargo test`, `cargo mutants`, etc.). Otherwise leave `target/` alone: an unconditional clean forces a full rebuild and costs more than it saves.
- Root cause of past 100+ GiB bloat and its fix (dev-profile `split-debuginfo`/dependency debuginfo) are documented in `Cargo.toml` above `[profile.dev]`.
