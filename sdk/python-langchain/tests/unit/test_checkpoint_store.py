"""FilesystemCheckpointStore and _DocumentCheckpoints: file naming,
atomicity, and the fingerprint/degradation contract in isolation from
TaguruIngester."""

from __future__ import annotations

import copy
import gc
import json
import os
import pickle
import subprocess
import sys
import threading
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

import pytest

from taguru_langchain import checkpoints as checkpoints_module
from taguru_langchain._extract import ModelOutput
from taguru_langchain.checkpoints import (
    CheckpointLockedError,
    FilesystemCheckpointStore,
    _checkpoint_file_name,
    _CheckpointFingerprint,
    _CheckpointPiece,
    _DocumentCheckpoints,
)


def test_filesystem_store_round_trips_pieces(tmp_path: Path) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    assert store.load("docs/aomine.md") is None
    store.save("docs/aomine.md", b'{"fingerprint": {}}\n')
    assert store.load("docs/aomine.md") == b'{"fingerprint": {}}\n'
    store.save("docs/aomine.md", b'{"fingerprint": {}}\n{"piece": "x"}\n')
    assert store.load("docs/aomine.md") == b'{"fingerprint": {}}\n{"piece": "x"}\n'


def test_checkpoint_file_name_flattens_path_separators() -> None:
    name = _checkpoint_file_name("docs/a:b\\c.md")
    assert name.startswith("docs__a__b__c.md-")
    assert name.endswith(".json")


def test_checkpoint_file_name_always_carries_a_hash_suffix() -> None:
    # Distinct short source ids that flatten to the same string must not
    # collide: "a/b", "a:b", and "a__b" all flatten to "a__b", so only an
    # unconditional hash suffix keeps them apart (issue #227).
    name_a = _checkpoint_file_name("a/b")
    name_b = _checkpoint_file_name("a:b")
    name_c = _checkpoint_file_name("a__b")
    assert len({name_a, name_b, name_c}) == 3
    for name in (name_a, name_b, name_c):
        assert name.startswith("a__b-")
        assert name.endswith(".json")


def test_checkpoint_file_name_truncates_long_sources_with_a_hash_suffix() -> None:
    # 50 Japanese characters * 3 bytes/char = 150 UTF-8 bytes, over the
    # 120-byte flatten threshold, and straddling the 96-byte truncation
    # point mid-codepoint (96 is not a multiple of 3) — exercises the
    # UTF-8 boundary backoff, not just byte-length truncation.
    source = "文書/" + "あ" * 50 + ".md"
    name = _checkpoint_file_name(source)
    assert name.endswith(".json")
    stem = name.removesuffix(".json")
    prefix, _, suffix = stem.rpartition("-")
    assert len(prefix.encode("utf-8")) <= 96
    assert len(suffix) == 16
    # The prefix is a clean, valid-UTF-8 truncation of the flattened
    # source (no split codepoint) — it must itself be a text prefix of
    # "文書__" + 50 "あ"s, never a mangled partial character.
    assert ("文書__" + "あ" * 50).startswith(prefix)


def test_checkpoint_file_name_truncation_keeps_distinct_sources_distinct() -> None:
    # Two sources sharing the same >120-byte prefix must still map to
    # different files — the hash suffix, not the truncated prefix alone,
    # provides uniqueness.
    base = "d" * 130
    name_a = _checkpoint_file_name(base + "-a")
    name_b = _checkpoint_file_name(base + "-b")
    assert name_a != name_b


def test_atomic_write_leaves_no_tmp_litter(tmp_path: Path) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    store.save("docs/aomine.md", b"{}")
    checkpoint_name = _checkpoint_file_name("docs/aomine.md")
    assert set(os.listdir(tmp_path)) == {checkpoint_name, ".checkpoints.lock"}


def test_a_failed_replace_keeps_the_old_file_and_cleans_up_staging(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    store.save("docs/aomine.md", b"original")

    def failing_replace(*args: object, **kwargs: object) -> None:
        raise OSError("simulated replace failure")

    monkeypatch.setattr(os, "replace", failing_replace)
    with pytest.raises(OSError):
        store.save("docs/aomine.md", b"replacement")

    assert store.load("docs/aomine.md") == b"original"
    checkpoint_name = _checkpoint_file_name("docs/aomine.md")
    assert set(os.listdir(tmp_path)) == {checkpoint_name, ".checkpoints.lock"}


def test_load_never_creates_the_directory_and_save_creates_it_on_demand(tmp_path: Path) -> None:
    directory = tmp_path / "checkpoints"
    store = FilesystemCheckpointStore(directory)
    assert store.load("docs/aomine.md") is None
    assert not directory.exists()
    store.save("docs/aomine.md", b"{}")
    assert directory.exists()


def test_delete_of_a_missing_file_is_a_no_op(tmp_path: Path) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    store.delete("docs/never-saved.md")  # must not raise


# -- _DocumentCheckpoints: the fingerprint gate and degrade-to-empty posture --


def _fingerprint(
    *,
    sha256: str = "deadbeef",
    model: str = "fake-model",
    prompt_version: int = 2,
    context: str = "sake",
    questions_n: int = 2,
    no_passage: bool = False,
    description: str = "",
    fact_budget: int = 0,
    structured_output: str = "",
    lossy: bool = False,
) -> _CheckpointFingerprint:
    return _CheckpointFingerprint(
        sha256=sha256,
        model=model,
        prompt_version=prompt_version,
        context=context,
        questions_n=questions_n,
        no_passage=no_passage,
        description=description,
        fact_budget=fact_budget,
        structured_output=structured_output,
        lossy=lossy,
    )


def test_document_checkpoints_round_trips_through_bytes() -> None:
    fingerprint = _fingerprint()
    piece = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="u", answer="a")
    checkpoints = _DocumentCheckpoints(fingerprint=fingerprint, pieces={"hash1": piece})
    restored = _DocumentCheckpoints.from_bytes(checkpoints.to_bytes(), fingerprint)
    assert restored.lookup("hash1") == piece


def test_document_checkpoints_degrades_to_empty_on_fingerprint_mismatch() -> None:
    fingerprint = _fingerprint()
    piece = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="u", answer="a")
    checkpoints = _DocumentCheckpoints(fingerprint=fingerprint, pieces={"hash1": piece})
    other = _fingerprint(model="a-different-model")
    restored = _DocumentCheckpoints.from_bytes(checkpoints.to_bytes(), other)
    assert restored.pieces == {}
    assert restored.fingerprint == other


def test_document_checkpoints_degrades_to_empty_on_missing_data() -> None:
    fingerprint = _fingerprint()
    assert _DocumentCheckpoints.from_bytes(None, fingerprint).pieces == {}


@pytest.mark.parametrize(
    "data",
    [b"not json at all\n", b"[1, 2, 3]\n", b"{}\n", b'{"fingerprint": {}}\n'],
    ids=["invalid_json", "wrong_top_level_type", "missing_fingerprint", "malformed_fingerprint"],
)
def test_document_checkpoints_degrades_to_empty_on_malformed_bytes(data: bytes) -> None:
    fingerprint = _fingerprint()
    assert _DocumentCheckpoints.from_bytes(data, fingerprint).pieces == {}


# -- _DocumentCheckpoints: JSON Lines format (issue #<O(N^2) checkpoint saves>) --


def test_document_checkpoints_round_trips_two_pieces_through_jsonl_bytes() -> None:
    fingerprint = _fingerprint()
    piece1 = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="u1", answer="a1")
    piece2 = _CheckpointPiece(chunk_index=1, output=ModelOutput(), user="u2", answer="a2")
    checkpoints = _DocumentCheckpoints(fingerprint=fingerprint, pieces={"h1": piece1, "h2": piece2})
    restored = _DocumentCheckpoints.from_bytes(checkpoints.to_bytes(), fingerprint)
    assert restored.lookup("h1") == piece1
    assert restored.lookup("h2") == piece2


def test_document_checkpoints_tolerates_a_torn_trailing_line_from_a_crash_mid_append() -> None:
    fingerprint = _fingerprint()
    piece1 = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="u1", answer="a1")
    piece2 = _CheckpointPiece(chunk_index=1, output=ModelOutput(), user="u2", answer="a2")
    checkpoints = _DocumentCheckpoints(fingerprint=fingerprint, pieces={"h1": piece1, "h2": piece2})
    data = checkpoints.to_bytes()
    # Simulate a crash mid-`append`: the last line's own trailing newline
    # (and a few bytes before it) never made it to disk.
    torn = data[:-6]
    assert not torn.endswith(b"\n")
    restored = _DocumentCheckpoints.from_bytes(torn, fingerprint)
    # The complete "h1" piece (and the header) survive; the torn "h2" line
    # is discarded rather than invalidating everything already durably
    # appended before it.
    assert restored.lookup("h1") == piece1
    assert restored.lookup("h2") is None


def test_document_checkpoints_jsonl_duplicate_piece_lines_let_the_last_one_win() -> None:
    fingerprint = _fingerprint()
    stale = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="stale", answer="stale")
    fresh = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="fresh", answer="fresh")
    header = json.dumps({"fingerprint": fingerprint.to_dict()}).encode("utf-8")
    stale_line = json.dumps({"piece": "h1", **stale.to_dict()}).encode("utf-8")
    fresh_line = json.dumps({"piece": "h1", **fresh.to_dict()}).encode("utf-8")
    data = header + b"\n" + stale_line + b"\n" + fresh_line + b"\n"
    restored = _DocumentCheckpoints.from_bytes(data, fingerprint)
    assert restored.lookup("h1") == fresh


def test_document_checkpoints_a_corrupt_middle_line_in_jsonl_invalidates_the_whole_file() -> None:
    fingerprint = _fingerprint()
    good = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="u", answer="a")
    header = json.dumps({"fingerprint": fingerprint.to_dict()}).encode("utf-8")
    bad_line = json.dumps({"piece": "bad", "chunk_index": 0}).encode(
        "utf-8"
    )  # no output/user/answer
    good_line = json.dumps({"piece": "good", **good.to_dict()}).encode("utf-8")
    # The bad line has a well-formed trailing newline AND a line after it
    # — genuine corruption, not the crash-mid-append tail the test above
    # tolerates.
    data = header + b"\n" + bad_line + b"\n" + good_line + b"\n"
    restored = _DocumentCheckpoints.from_bytes(data, fingerprint)
    # The whole file degrades to empty — the still-good "good" piece is NOT
    # salvaged, matching Rust's single-serde-parse posture.
    assert restored.pieces == {}


def test_document_checkpoints_a_line_without_a_piece_key_invalidates_the_whole_file() -> None:
    fingerprint = _fingerprint()
    good = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="u", answer="a")
    header = json.dumps({"fingerprint": fingerprint.to_dict()}).encode("utf-8")
    keyless_line = json.dumps(good.to_dict()).encode("utf-8")
    data = header + b"\n" + keyless_line + b"\n"
    assert _DocumentCheckpoints.from_bytes(data, fingerprint).pieces == {}


# -- FilesystemCheckpointStore: append() and the advisory per-source lock ------
# (issue #<O(N^2) checkpoint saves> / issue #<concurrent-run clobber>) ---------


def test_filesystem_store_append_adds_only_the_new_record_not_a_full_rewrite(
    tmp_path: Path,
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    fingerprint = _fingerprint()
    piece1 = _CheckpointPiece(chunk_index=0, output=ModelOutput(), user="u1", answer="a1")
    checkpoints = _DocumentCheckpoints(fingerprint=fingerprint, pieces={"h1": piece1})
    store.save("docs/aomine.md", checkpoints.to_bytes())
    size_after_save = store.path_for("docs/aomine.md").stat().st_size

    checkpoints.record(
        "h2", _CheckpointPiece(chunk_index=1, output=ModelOutput(), user="u2", answer="a2")
    )
    new_record = checkpoints.piece_bytes("h2")
    store.append("docs/aomine.md", new_record)
    size_after_append = store.path_for("docs/aomine.md").stat().st_size

    # The file grew by exactly the new record's own bytes — proof `append`
    # never touched (let alone rewrote) what `save` already wrote.
    assert size_after_append - size_after_save == len(new_record)
    restored = _DocumentCheckpoints.from_bytes(store.load("docs/aomine.md"), fingerprint)
    assert set(restored.pieces) == {"h1", "h2"}


_HOLD_SOURCES = """
import sys
from taguru_langchain.checkpoints import FilesystemCheckpointStore

store = FilesystemCheckpointStore(sys.argv[1])
for source in sys.argv[2:]:
    store.save(source, b"held by the other process")
print("holding", flush=True)
sys.stdin.read()
"""

_TRY_SAVE = """
import sys
from taguru_langchain.checkpoints import CheckpointLockedError, FilesystemCheckpointStore

store = FilesystemCheckpointStore(sys.argv[1])
for source in sys.argv[2:]:
    try:
        store.save(source, b"written by the other process")
        print("saved")
    except CheckpointLockedError:
        print("locked")
"""


@contextmanager
def _another_process_holding(directory: Path, *sources: str) -> Iterator[subprocess.Popen[str]]:
    holder = subprocess.Popen(
        [sys.executable, "-c", _HOLD_SOURCES, str(directory), *sources],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        assert holder.stdout is not None
        assert holder.stdout.readline() == "holding\n"
        yield holder
    finally:
        holder.kill()
        holder.wait()
        for stream in (holder.stdin, holder.stdout):
            if stream is not None:
                stream.close()


def _saves_from_another_process(directory: Path, *sources: str) -> list[str]:
    attempt = subprocess.run(
        [sys.executable, "-c", _TRY_SAVE, str(directory), *sources],
        capture_output=True,
        text=True,
        check=True,
        timeout=60,
    )
    return attempt.stdout.split()


def _open_descriptors() -> int:
    return len(os.listdir("/dev/fd"))


def test_filesystem_store_keeps_one_descriptor_however_many_sources_it_holds(
    tmp_path: Path,
) -> None:
    before = _open_descriptors()
    store = FilesystemCheckpointStore(tmp_path)

    for n in range(300):
        store.save(f"bucket/object-{n}", b"{}")
        store.append(f"bucket/object-{n}", b'{"piece": "h1"}\n')

    assert _open_descriptors() == before + 1
    assert _saves_from_another_process(tmp_path, "bucket/object-0", "bucket/object-299") == [
        "locked",
        "locked",
    ]
    store.close()
    assert _open_descriptors() == before


def test_filesystem_store_two_stores_on_one_directory_share_the_descriptor(
    tmp_path: Path,
) -> None:
    before = _open_descriptors()
    first = FilesystemCheckpointStore(tmp_path)
    second = FilesystemCheckpointStore(tmp_path)

    first.save("a.md", b"{}")
    second.save("b.md", b"{}")

    assert _open_descriptors() == before + 1
    first.close()
    assert _open_descriptors() == before + 1
    second.close()
    assert _open_descriptors() == before


def test_filesystem_store_save_raises_when_another_process_holds_the_source(
    tmp_path: Path,
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    with _another_process_holding(tmp_path, "docs/aomine.md"):
        with pytest.raises(CheckpointLockedError, match="docs/aomine.md"):
            store.save("docs/aomine.md", b"{}")
        store.save("docs/other.md", b"{}")

    assert store.load("docs/aomine.md") == b"held by the other process"


def test_filesystem_store_append_raises_when_another_process_holds_the_source(
    tmp_path: Path,
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    with _another_process_holding(tmp_path, "docs/aomine.md"):
        with pytest.raises(CheckpointLockedError, match="docs/aomine.md"):
            store.append("docs/aomine.md", b'{"piece": "h1"}\n')

    assert store.load("docs/aomine.md") == b"held by the other process"


def test_filesystem_store_a_killed_holder_never_wedges_the_next_run(tmp_path: Path) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    with _another_process_holding(tmp_path, "docs/aomine.md"):
        with pytest.raises(CheckpointLockedError):
            store.save("docs/aomine.md", b"{}")

    store.save("docs/aomine.md", b"mine now")

    assert store.load("docs/aomine.md") == b"mine now"


def test_filesystem_store_a_refused_save_or_append_leaves_no_descriptor_open(
    tmp_path: Path,
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    with _another_process_holding(tmp_path, "docs/aomine.md"):
        before = _open_descriptors()
        with pytest.raises(CheckpointLockedError):
            store.save("docs/aomine.md", b"{}")
        with pytest.raises(CheckpointLockedError):
            store.append("docs/aomine.md", b'{"piece": "h1"}\n')
        assert _open_descriptors() == before


def test_filesystem_store_a_refused_save_keeps_the_locks_it_already_holds(
    tmp_path: Path,
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    store.save("docs/mine.md", b"{}")
    with _another_process_holding(tmp_path, "docs/aomine.md"):
        with pytest.raises(CheckpointLockedError):
            store.save("docs/aomine.md", b"{}")

        assert _saves_from_another_process(tmp_path, "docs/mine.md") == ["locked"]


def test_filesystem_store_a_failed_write_closes_its_file_and_keeps_the_source_locked(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    other_run = FilesystemCheckpointStore(tmp_path)
    before = _open_descriptors()

    def failing_fsync(fd: int) -> None:
        raise OSError("simulated fsync failure")

    with monkeypatch.context() as patched:
        patched.setattr(os, "fsync", failing_fsync)
        with pytest.raises(OSError, match="simulated fsync failure"):
            store.save("docs/aomine.md", b"{}")
        with pytest.raises(OSError, match="simulated fsync failure"):
            store.append("docs/aomine.md", b'{"piece": "h1"}\n')

    assert _open_descriptors() == before + 1
    with pytest.raises(CheckpointLockedError):
        other_run.save("docs/aomine.md", b"{}")
    store.save("docs/aomine.md", b"{}")


def test_filesystem_store_save_and_append_raise_when_another_store_in_this_process_holds_the_source(
    tmp_path: Path,
) -> None:
    holder = FilesystemCheckpointStore(tmp_path)
    store = FilesystemCheckpointStore(tmp_path)
    holder.save("docs/aomine.md", b"held")

    with pytest.raises(CheckpointLockedError, match="docs/aomine.md"):
        store.save("docs/aomine.md", b"{}")
    with pytest.raises(CheckpointLockedError, match="docs/aomine.md"):
        store.append("docs/aomine.md", b'{"piece": "h1"}\n')

    assert holder.load("docs/aomine.md") == b"held"
    store.save("docs/other.md", b"{}")


def test_filesystem_store_a_store_reached_through_a_symlink_shares_the_directory_locks(
    tmp_path: Path,
) -> None:
    directory = tmp_path / "checkpoints"
    alias = tmp_path / "alias"
    alias.symlink_to(directory, target_is_directory=True)
    direct = FilesystemCheckpointStore(directory)
    through_alias = FilesystemCheckpointStore(alias)
    direct.save("a.md", b"{}")

    with pytest.raises(CheckpointLockedError):
        through_alias.save("a.md", b"{}")
    through_alias.save("b.md", b"{}")
    through_alias.close()

    assert _saves_from_another_process(directory, "a.md", "b.md") == ["locked", "saved"]


def test_filesystem_store_a_second_save_for_a_source_it_already_locked_is_not_a_re_acquisition(
    tmp_path: Path,
) -> None:
    """The common case — every write after a document's first goes through
    `_acquire_lock` again — must be a no-op against the SAME instance's own
    lock, never mistaken for contention."""
    store = FilesystemCheckpointStore(tmp_path)
    store.save("docs/aomine.md", b"{}")
    store.save("docs/aomine.md", b"{}")  # must not raise CheckpointLockedError
    store.append("docs/aomine.md", b'{"piece": "h1"}\n')


def test_filesystem_store_delete_releases_the_held_lock(tmp_path: Path) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    other_run = FilesystemCheckpointStore(tmp_path)
    store.save("docs/aomine.md", b"{}")
    store.save("docs/kept.md", b"{}")
    with pytest.raises(CheckpointLockedError):
        other_run.save("docs/aomine.md", b"{}")

    store.delete("docs/aomine.md")

    assert _saves_from_another_process(tmp_path, "docs/aomine.md", "docs/kept.md") == [
        "saved",
        "locked",
    ]
    other_run.save("docs/aomine.md", b"{}")


def test_filesystem_store_delete_of_a_source_another_store_holds_leaves_its_lock_alone(
    tmp_path: Path,
) -> None:
    holder = FilesystemCheckpointStore(tmp_path)
    store = FilesystemCheckpointStore(tmp_path)
    holder.save("docs/aomine.md", b"{}")

    store.delete("docs/aomine.md")

    assert _saves_from_another_process(tmp_path, "docs/aomine.md") == ["locked"]


def test_filesystem_store_close_releases_every_held_lock(tmp_path: Path) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    store.save("a.md", b"{}")
    store.save("b.md", b"{}")

    store.close()

    assert store.load("a.md") == b"{}"
    assert _saves_from_another_process(tmp_path, "a.md", "b.md") == ["saved", "saved"]
    store.save("a.md", b"again")


def test_filesystem_store_a_store_dropped_without_close_releases_its_locks(
    tmp_path: Path,
) -> None:
    before = _open_descriptors()
    store = FilesystemCheckpointStore(tmp_path)
    store.save("a.md", b"{}")

    del store
    gc.collect()

    assert _open_descriptors() == before
    FilesystemCheckpointStore(tmp_path).save("a.md", b"{}")


def test_filesystem_store_a_store_collected_while_the_lock_table_is_busy_still_releases(
    tmp_path: Path,
) -> None:
    before = _open_descriptors()
    store = FilesystemCheckpointStore(tmp_path)
    store.save("a.md", b"{}")

    with checkpoints_module._lock_files_guarded():
        del store
        gc.collect()
        assert _open_descriptors() == before + 1

    assert _open_descriptors() == before
    assert _saves_from_another_process(tmp_path, "a.md") == ["saved"]


def test_filesystem_store_holding_a_lock_refuses_to_be_copied_or_pickled(tmp_path: Path) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    store.save("a.md", b"{}")

    with pytest.raises(TypeError):
        copy.deepcopy(store)
    with pytest.raises(TypeError):
        copy.copy(store)
    with pytest.raises(TypeError):
        pickle.dumps(store)


def test_filesystem_store_a_copy_of_an_idle_store_takes_and_releases_its_own_locks(
    tmp_path: Path,
) -> None:
    before = _open_descriptors()
    store = FilesystemCheckpointStore(tmp_path)
    duplicate = pickle.loads(pickle.dumps(store))
    duplicate.save("a.md", b"{}")

    with pytest.raises(CheckpointLockedError):
        store.save("a.md", b"{}")
    del duplicate
    gc.collect()

    assert _open_descriptors() == before
    store.save("a.md", b"{}")


class _LabelledStore(FilesystemCheckpointStore):
    def __init__(self, *, root: Path, label: str) -> None:
        super().__init__(root)
        self.label = label


def test_filesystem_store_a_copy_of_an_idle_subclass_keeps_its_own_attributes(
    tmp_path: Path,
) -> None:
    store = _LabelledStore(root=tmp_path, label="nightly")
    store.save("a.md", b"{}")
    store.close()

    for duplicate in (copy.copy(store), copy.deepcopy(store), pickle.loads(pickle.dumps(store))):
        assert type(duplicate) is _LabelledStore
        assert duplicate.label == "nightly"
        assert duplicate.load("a.md") == b"{}"
        duplicate.save("a.md", b"{}")
        with pytest.raises(CheckpointLockedError):
            store.save("a.md", b"{}")
        duplicate.close()


def test_filesystem_store_a_lock_file_it_cannot_inspect_is_not_left_open(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    before = _open_descriptors()

    def failing_fstat(fd: int) -> os.stat_result:
        raise OSError("simulated fstat failure")

    with monkeypatch.context() as patched:
        patched.setattr(os, "fstat", failing_fstat)
        with pytest.raises(OSError, match="simulated fstat failure"):
            store.save("a.md", b"{}")

    assert _open_descriptors() == before
    store.save("a.md", b"{}")


def test_filesystem_store_threads_racing_for_one_source_let_exactly_one_store_win(
    tmp_path: Path,
) -> None:
    stores = [FilesystemCheckpointStore(tmp_path) for _ in range(8)]
    start = threading.Barrier(len(stores))
    outcomes: list[str] = []

    def contend(store: FilesystemCheckpointStore) -> None:
        start.wait()
        try:
            store.save("docs/aomine.md", b"{}")
            outcomes.append("saved")
        except CheckpointLockedError:
            outcomes.append("locked")

    threads = [threading.Thread(target=contend, args=(store,)) for store in stores]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    assert sorted(outcomes) == ["locked"] * 7 + ["saved"]


def test_filesystem_store_without_fcntl_skips_locking_and_still_stores(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(checkpoints_module, "fcntl", None)
    first = FilesystemCheckpointStore(tmp_path)
    second = FilesystemCheckpointStore(tmp_path)

    first.save("docs/aomine.md", b"first")
    second.save("docs/aomine.md", b"second")
    second.append("docs/aomine.md", b"+appended")

    assert first.load("docs/aomine.md") == b"second+appended"
    assert os.listdir(tmp_path) == [_checkpoint_file_name("docs/aomine.md")]
    first.delete("docs/aomine.md")
    first.close()
    second.close()
    assert os.listdir(tmp_path) == []


def test_filesystem_store_a_forked_child_still_conflicts_on_an_inherited_source(
    tmp_path: Path,
) -> None:
    """The store's `_locks` entry is inherited across `os.fork()`, the
    kernel lock it records is not. A child that trusted
    `source in self._locks` alone would think it held the parent's lock
    and clobber the parent's source with no conflict check. It must
    instead re-acquire and hit `CheckpointLockedError`, while a DIFFERENT
    source the parent never locked still succeeds."""
    store = FilesystemCheckpointStore(tmp_path)
    store.save("parent.md", b"{}")  # parent holds the lock on this source

    same_r, same_w = os.pipe()
    diff_r, diff_w = os.pipe()
    pid = os.fork()
    if pid == 0:  # pragma: no cover - runs only in the forked child
        os.close(same_r)
        os.close(diff_r)
        try:
            store.append("parent.md", b'{"piece": "h1"}\n')
            os.write(same_w, b"no-conflict")
        except CheckpointLockedError:
            os.write(same_w, b"conflict")
        except BaseException as error:  # noqa: BLE001 - relayed to the parent
            os.write(same_w, b"error:" + repr(error).encode())
        os.close(same_w)
        try:
            store.save("child.md", b"{}")
            os.write(diff_w, b"ok")
        except BaseException as error:  # noqa: BLE001 - relayed to the parent
            os.write(diff_w, b"error:" + repr(error).encode())
        os.close(diff_w)
        os._exit(0)

    os.close(same_w)
    os.close(diff_w)
    _pid, status = os.waitpid(pid, 0)
    same_outcome = os.read(same_r, 200).decode()
    diff_outcome = os.read(diff_r, 200).decode()
    os.close(same_r)
    os.close(diff_r)

    assert os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0
    assert same_outcome == "conflict"
    assert diff_outcome == "ok"
