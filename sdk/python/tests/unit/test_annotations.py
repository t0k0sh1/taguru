"""Reader annotations (#1208): request shapes and the read-surface fields."""

from __future__ import annotations

import json

import httpx

from taguru._decode import decode
from taguru._models import Citation, PassageHit

from .conftest import ok_response, sync_client

NOTE = {
    "id": "a1",
    "source_id": "doc",
    "paragraph": None,
    "body": "note",
    "created_at": 1,
    "author": None,
    "stale": False,
}


class Recorder:
    def __init__(self, result: object) -> None:
        self.result = result
        self.requests: list[httpx.Request] = []

    def __call__(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        return ok_response(self.result)


def test_a_whole_source_note_sends_no_paragraph() -> None:
    recorder = Recorder(NOTE)
    note = sync_client(recorder).context("sake").annotate_passage("doc", "note")
    request = recorder.requests[0]
    assert (request.method, request.url.path) == ("POST", "/contexts/sake/annotations")
    assert json.loads(request.content) == {"source_id": "doc", "body": "note"}
    assert note.paragraph is None


def test_a_paragraph_note_sends_its_paragraph() -> None:
    recorder = Recorder({**NOTE, "paragraph": 0})
    note = sync_client(recorder).context("sake").annotate_passage("doc", "note", paragraph=0)
    assert json.loads(recorder.requests[0].content) == {
        "source_id": "doc",
        "paragraph": 0,
        "body": "note",
    }
    assert note.paragraph == 0


def test_listing_names_the_source_in_the_query() -> None:
    recorder = Recorder({"annotations": [NOTE]})
    listed = sync_client(recorder).context("sake").list_annotations("doc")
    request = recorder.requests[0]
    assert (request.method, request.url.path) == ("GET", "/contexts/sake/annotations")
    assert request.url.params["source_id"] == "doc"
    assert [note.id for note in listed.annotations] == ["a1"]


def test_delete_names_the_annotation() -> None:
    recorder = Recorder({"deleted": True, "source_id": "doc"})
    outcome = sync_client(recorder).context("sake").delete_annotation("a1")
    request = recorder.requests[0]
    assert (request.method, request.url.path) == ("POST", "/contexts/sake/annotations/delete")
    assert json.loads(request.content) == {"annotation_id": "a1"}
    assert (outcome.deleted, outcome.source_id) == (True, "doc")


def test_read_surfaces_without_notes_decode_empty() -> None:
    citation = decode(Citation, {"text": "t", "source_id": "doc", "section": None, "locator": None})
    assert (citation.annotations, citation.annotations_omitted) == ([], 0)


def test_read_surfaces_carry_the_omitted_count() -> None:
    hit = decode(
        PassageHit,
        {
            "source_id": "doc",
            "paragraph": 0,
            "score": 1.0,
            "text": "t",
            "lanes": {},
            "annotations": [NOTE],
            "annotations_omitted": 4,
        },
    )
    assert [note.id for note in hit.annotations] == ["a1"]
    assert hit.annotations_omitted == 4
