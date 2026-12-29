"""The S3 (object-storage) connector (ADR 0007 §9, issue #351): lists a
bucket/prefix, dispatches each object to whichever installed format
connector (#347-#350, #352) its extension or content-type names, and syncs
the result into a :class:`~taguru_langchain.ingest.TaguruIngester` — with a
two-layer checkpoint (skip the fetch when listing metadata is unchanged;
skip the model call/import when the fetched-and-parsed content is
unchanged), a deletion policy that never retracts by default, and a
``dry_run`` that touches nothing.

Two independent pieces:

- :class:`S3Connector` — dispatch. Given one listed object, fetches its
  raw bytes, hands them (via a suffix-named temporary file — the existing
  format connectors' own contract is "read a local path," never changed
  here) to whichever of the installed connectors ``supports`` it, then
  re-stamps the result's identity (``source``, ``metadata.origin_uri``/
  ``display_name``, each diagnostic's ``source``) onto the S3 source id —
  the delegate's OWN ``fingerprint_inputs`` (``parser``/``parser_version``/
  the raw content hash/its own effective options) is kept untouched,
  exactly as ADR 0007 §5's own JSON example does (``"source":
  "s3://reports/2026/q1.pdf#p12"``, ``"parser": "taguru-pdf-connector"``).
- :func:`sync_object_storage` — orchestration. Enumerates a store/prefix,
  applies both checkpoint layers, calls
  :func:`~taguru_langchain.ingest_connectors.bridge.ingest_connector_document`
  for anything that needs it, detects deletions against a persisted prefix
  inventory, and returns a
  :class:`~taguru_langchain.ingest_connectors.observability.RunReport`
  (``S3SyncReport`` here is a deprecated alias of it — ADR 0007 §11.1).

Deliberately NOT a reimplementation of `src/ship.rs`'s Rust
``object_store``-backed path — see
:mod:`taguru_langchain.ingest_connectors.objectstore`'s own module
docstring for why the packaging boundary (ADR 0007 §3/§4) puts this here
instead.
"""

from __future__ import annotations

import hashlib
import json
import os
import tempfile
import threading
from collections.abc import Callable, Sequence
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Final, Literal, TextIO, cast, get_args

from ..checkpoints import CheckpointStore
from ..ingest import TaguruIngester, _normalize_stop, _take_applied_outcome
from ._failures import IngestFailures, failure_after_import, failure_message
from .bridge import ingest_connector_document
from .checkpoint import ConnectorCheckpoint
from .document import (
    MAX_TAG_BYTES,
    MAX_TAGS_PER_SOURCE,
    ConnectorDocument,
    ConnectorMetadata,
    Diagnostic,
    DiagnosticCode,
    FingerprintInputs,
    options_digest,
)
from .objectstore import (
    FetchedObject,
    FingerprintTier,
    IncompleteListingError,
    ObjectMeta,
    ObjectNotFoundError,
    ObjectStore,
    PermanentStoreError,
    TransientStoreError,
    object_fingerprint,
)
from .observability import Phase as Phase  # re-exported: issue #351/#352 published it from here
from .observability import RunRecorder, RunReport
from .observability import SourceEvent as SourceEvent  # re-exported, same reason
from .protocol import Connector
from .references import default_connectors
from .sources import SourceIdRegistry, check_source_id

PARSER_NAME: Final = "taguru-s3-connector"
PARSER_VERSION: Final = "1.0.0"

_DEFAULT_MAX_FILE_BYTES: Final = 64 * 1024 * 1024

_EMPTY_SHA256: Final = hashlib.sha256(b"").hexdigest()

# ADR 0007 §9: "extension first, MIME as fallback" — only consulted when a
# key's own extension does not already resolve to an installed connector.
_CONTENT_TYPE_SUFFIXES: Final[dict[str, str]] = {
    "application/pdf": ".pdf",
    "text/html": ".html",
    "application/xhtml+xml": ".xhtml",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document": ".docx",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation": ".pptx",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet": ".xlsx",
    # Looked up lowercased, so the registered `macroEnabled` is spelled lower.
    "application/vnd.ms-excel.sheet.macroenabled.12": ".xlsm",
    # Dispatched only when the caller passes an ImageConnector (ADR 0062 §2.6).
    "image/png": ".png",
    "image/jpeg": ".jpg",
    "text/markdown": ".md",
    "text/plain": ".txt",
}


def _suffix_from_key(key: str) -> str:
    return Path(key).suffix.lower()


def _suffix_from_content_type(content_type: str | None) -> str | None:
    if not content_type:
        return None
    base = content_type.split(";", 1)[0].strip().lower()
    return _CONTENT_TYPE_SUFFIXES.get(base)


def _connector_for_suffix(connectors: Sequence[Connector], suffix: str) -> Connector | None:
    # `supports()` on every connector this package ships checks only the
    # reference's own extension (HtmlConnector also accepts a URL scheme,
    # irrelevant to a synthetic reference with none) — a fabricated
    # `"object<suffix>"` name is enough to ask "would you read this,"
    # without needing each connector's private suffix set.
    probe = f"object{suffix}"
    for connector in connectors:
        if connector.supports(probe):
            return connector
    return None


def _failure_document(
    source: str,
    display_name: str,
    code: DiagnosticCode,
    message: str,
    raw_content_sha256: str = _EMPTY_SHA256,
    *,
    content_type: str | None = None,
) -> ConnectorDocument:
    """A document no delegate connector produced: one that never reached
    a connector (``source_id_too_long``/``content_too_large``/
    ``unsupported_format``), or whose connector raised (``unreadable``) —
    its ``fingerprint_inputs.parser`` is :class:`S3Connector`'s own
    identity, since no format connector returned a document to attribute
    it to."""
    return ConnectorDocument(
        source=source,
        text="",
        metadata=ConnectorMetadata(
            origin_uri=source, display_name=display_name, content_type=content_type
        ),
        fingerprint_inputs=FingerprintInputs(
            raw_content_sha256=raw_content_sha256,
            parser=PARSER_NAME,
            parser_version=PARSER_VERSION,
            parse_options_digest="",
        ),
        diagnostics=(Diagnostic(code=code, message=message, source=source),),
    )


def _reidentify(
    document: ConnectorDocument, *, source: str, display_name: str, content_type: str | None
) -> ConnectorDocument:
    """Replaces only the S3-identity-shaped fields — never
    ``fingerprint_inputs`` (the delegate's own parser/version/raw-hash/
    options stay exactly as it produced them, ADR 0007 §5's own example)."""
    metadata = replace(
        document.metadata,
        origin_uri=source,
        display_name=display_name,
        content_type=document.metadata.content_type or content_type,
    )
    diagnostics = tuple(replace(d, source=source) for d in document.diagnostics)
    return replace(document, source=source, metadata=metadata, diagnostics=diagnostics)


def _mapped_tags(store: ObjectStore, key: str) -> tuple[tuple[str, ...], int]:
    """Object tags → ``"k=v"`` (bare ``"k"`` for an empty value) strings,
    sorted for determinism, capped at ``MAX_TAGS_PER_SOURCE``/
    ``MAX_TAG_BYTES`` — dropped and counted, never truncated (ADR 0007
    §9, the same posture ``questions_dropped``/``sections_dropped``
    already take). Any failure reading tags at all (including the
    ``AccessDenied``-only-on-tagging degrade :meth:`ObjectStore.
    object_tags` itself already applies) yields no tags and no drops —
    never a failed object over a tags-only gap."""
    try:
        raw_tags = store.object_tags(key)
    except Exception:  # noqa: BLE001 - a tags-only gap must not fail the object
        return (), 0
    formatted = sorted(f"{name}={value}" if value else name for name, value in raw_tags.items())
    kept: list[str] = []
    dropped = 0
    for tag in formatted:
        if len(kept) >= MAX_TAGS_PER_SOURCE or len(tag.encode("utf-8")) > MAX_TAG_BYTES:
            dropped += 1
            continue
        kept.append(tag)
    return tuple(kept), dropped


@dataclass(slots=True, frozen=True, kw_only=True)
class ReadResult:
    document: ConnectorDocument
    tags_dropped: int = 0


class S3Connector:
    """Dispatches one object-storage object (S3, or a ``file://``-backed
    test/air-gapped bucket — issue #351's own "no minio/localstack, use
    file://" testing requirement) to whichever installed format connector
    handles it.

    ``connectors`` (default: every connector this package installed —
    :func:`~taguru_langchain.ingest_connectors.references.default_connectors`,
    shared with :func:`~taguru_langchain.ingest_connectors.references.
    sync_references`) is tried in order via each one's own ``supports()``;
    a caller may pass a customized subset/ordering (e.g. a
    ``PdfConnector(extract_outline=False)``). ``max_file_bytes`` (default
    64 MiB) caps the raw object size, checked against the LISTING's own
    size — before any fetch, mirroring every other connector's own
    pre-fetch size cap.
    """

    def __init__(
        self,
        store: ObjectStore,
        *,
        connectors: Sequence[Connector] | None = None,
        max_file_bytes: int = _DEFAULT_MAX_FILE_BYTES,
    ) -> None:
        self._store = store
        self._connectors = tuple(connectors) if connectors is not None else default_connectors()
        self._max_file_bytes = max_file_bytes

    @property
    def parser(self) -> str:
        return PARSER_NAME

    @property
    def parser_version(self) -> str:
        return PARSER_VERSION

    @property
    def parse_options_digest(self) -> str:
        return options_digest(
            {
                "max_file_bytes": self._max_file_bytes,
                "connectors": [f"{c.parser}:{c.parser_version}" for c in self._connectors],
            }
        )

    def _key_from_reference(self, reference: str) -> str | None:
        prefix = f"{self._store.base_uri}/"
        if not reference.startswith(prefix):
            return None
        return reference[len(prefix) :]

    def supports(self, reference: str) -> bool:
        key = self._key_from_reference(reference)
        if key is None:
            return False
        suffix = _suffix_from_key(key)
        return bool(suffix) and _connector_for_suffix(self._connectors, suffix) is not None

    def read(self, reference: str) -> ConnectorDocument:
        """Protocol-conformant single-string entry point: fetches the
        object's CURRENT (latest) version and dispatches it. The richer,
        version-pinned, tag-aware, drop-counting path
        (:meth:`read_object`/:meth:`read_object_result`) is what
        :func:`sync_object_storage` actually drives; this method exists so
        :class:`S3Connector` is itself usable anywhere a plain
        :class:`~taguru_langchain.ingest_connectors.protocol.Connector`
        is expected."""
        key = self._key_from_reference(reference)
        if key is None:
            raise ValueError(
                f"{reference!r} does not belong to this store ({self._store.base_uri}/...)"
            )
        return self.read_object(ObjectMeta(key=key, size=-1, last_modified=None))

    def read_object(self, meta: ObjectMeta) -> ConnectorDocument:
        """As :meth:`read`, but takes the full listing :class:`ObjectMeta`
        (so a versioned bucket fetches the exact listed version, and the
        listing's own size is checked before any fetch)."""
        return self.read_object_result(meta).document

    def read_object_result(self, meta: ObjectMeta) -> ReadResult:
        source = f"{self._store.base_uri}/{meta.key}"
        display_name = Path(meta.key).name

        source_diagnostic = check_source_id(source)
        if source_diagnostic is not None:
            return ReadResult(
                document=_failure_document(
                    source, display_name, source_diagnostic.code, source_diagnostic.message
                )
            )

        if meta.size >= 0 and meta.size > self._max_file_bytes:
            return ReadResult(
                document=_failure_document(
                    source,
                    display_name,
                    "content_too_large",
                    f"{meta.size} bytes exceeds the {self._max_file_bytes}-byte object cap",
                )
            )

        def oversized(candidate: FetchedObject) -> ReadResult | None:
            # The listing's own size is authoritative when it exists (the
            # pre-fetch check above) — but `read()` (the plain
            # `Connector`-protocol entry point) synthesizes `size=-1` (no
            # listing at all), which skips it entirely, and content-type
            # fallback (below) always fetches before a connector is even
            # chosen. Re-checking the FETCHED bytes here, at every call
            # site right after a fetch, is what makes the cap hold
            # regardless of which path reached it.
            if len(candidate.body) <= self._max_file_bytes:
                return None
            return ReadResult(
                document=_failure_document(
                    source,
                    display_name,
                    "content_too_large",
                    f"{len(candidate.body)} bytes exceeds the "
                    f"{self._max_file_bytes}-byte object cap",
                    content_type=candidate.content_type,
                )
            )

        suffix = _suffix_from_key(meta.key)
        connector = _connector_for_suffix(self._connectors, suffix) if suffix else None
        fetched: FetchedObject | None = None

        if connector is None:
            # Extension alone did not resolve to an installed connector —
            # fetch once and fall back to content-type (ADR 0007 §9:
            # "extension first, MIME as fallback"). A key whose extension
            # names a KNOWN but not-installed format (e.g. `.pdf` without
            # the `pdf` extra) still gets one content-type check here
            # rather than assuming the extension is authoritative.
            fetched = self._store.get(meta.key, version_id=meta.version_id)
            too_large = oversized(fetched)
            if too_large is not None:
                return too_large
            content_suffix = _suffix_from_content_type(fetched.content_type)
            if content_suffix is not None:
                candidate = _connector_for_suffix(self._connectors, content_suffix)
                if candidate is not None:
                    connector = candidate
                    suffix = content_suffix

        if connector is None:
            raw_sha = (
                hashlib.sha256(fetched.body).hexdigest() if fetched is not None else _EMPTY_SHA256
            )
            extension = Path(meta.key).suffix.lower() or "(none)"
            message = f"no connector for extension {extension!r}"
            if fetched is not None:
                message += f" or content-type {fetched.content_type!r}"
            return ReadResult(
                document=_failure_document(
                    source,
                    display_name,
                    "unsupported_format",
                    message,
                    raw_sha,
                    content_type=fetched.content_type if fetched is not None else None,
                )
            )

        if fetched is None:
            fetched = self._store.get(meta.key, version_id=meta.version_id)
            too_large = oversized(fetched)
            if too_large is not None:
                return too_large

        tags, tags_dropped = _mapped_tags(self._store, meta.key)
        document = self._delegate(source, display_name, connector, suffix, fetched, tags)
        return ReadResult(document=document, tags_dropped=tags_dropped)

    def _delegate(
        self,
        source: str,
        display_name: str,
        connector: Connector,
        suffix: str,
        fetched: FetchedObject,
        tags: tuple[str, ...],
    ) -> ConnectorDocument:
        fd, staged_name = tempfile.mkstemp(suffix=suffix)
        staged = Path(staged_name)
        try:
            with os.fdopen(fd, "wb") as handle:
                handle.write(fetched.body)
            document = connector.read(str(staged))
        except Exception as error:  # noqa: BLE001 - one object's connector must not abort the sync
            # A connector that raises (a bug, or an optional package it
            # cannot load) fails this object alone, as sync_references
            # records a raising connector for a local file (issue #1151).
            return _failure_document(
                source,
                display_name,
                "unreadable",
                str(error) or type(error).__name__,
                hashlib.sha256(fetched.body).hexdigest(),
                content_type=fetched.content_type,
            )
        finally:
            staged.unlink(missing_ok=True)
        document = _reidentify(
            document, source=source, display_name=display_name, content_type=fetched.content_type
        )
        if tags:
            document = replace(document, metadata=replace(document.metadata, tags=tags))
        return document


S3SyncReport = RunReport
"""Deprecated alias — see
:data:`~taguru_langchain.ingest_connectors.observability.S3SyncReport`
(the canonical definition; ADR 0007 §11.1) for why this is now an alias of
:class:`~taguru_langchain.ingest_connectors.observability.RunReport`
rather than its own dataclass. Kept here too since issue #351/#352
published this name from this module."""


_S3_OBJECT_CHECKPOINT_VERSION: Final = 1


class S3ObjectCheckpoint:
    """ADR 0007 §9's cheap gate: "does this object's LISTING metadata
    match what we saw last time" — answerable with no ``GET`` at all.
    Composes with (never replaces) :class:`~taguru_langchain.
    ingest_connectors.checkpoint.ConnectorCheckpoint` (§6.3): this layer
    only ever prevents an unnecessary FETCH; ``ConnectorCheckpoint`` still
    separately governs whether a fetched-and-parsed object's model
    call/import can be skipped. Degrades exactly like every other
    checkpoint in this SDK: a missing, corrupt, or store-failure entry
    means "treat as unseen," never a false hit."""

    def __init__(self, store: CheckpointStore, *, namespace: str = "s3-object") -> None:
        self._store = store
        self._namespace = namespace

    def _key(self, source: str) -> str:
        return f"{self._namespace}:{source}"

    def load(self, source: str) -> tuple[FingerprintTier, str] | None:
        try:
            data = self._store.load(self._key(source))
        except Exception:  # noqa: BLE001 - any store failure degrades to "uncached"
            return None
        if data is None:
            return None
        try:
            raw = json.loads(data)
        except (json.JSONDecodeError, UnicodeDecodeError):
            return None
        if (
            not isinstance(raw, dict)
            or raw.get("version") != _S3_OBJECT_CHECKPOINT_VERSION
            or raw.get("source") != source
        ):
            return None
        tier, value = raw.get("tier"), raw.get("value")
        if tier not in get_args(FingerprintTier) or not isinstance(value, str):
            return None
        return (cast(FingerprintTier, tier), value)

    def save(self, source: str, fingerprint: tuple[FingerprintTier, str]) -> None:
        tier, value = fingerprint
        payload = json.dumps(
            {
                "version": _S3_OBJECT_CHECKPOINT_VERSION,
                "source": source,
                "tier": tier,
                "value": value,
            },
            ensure_ascii=False,
        ).encode("utf-8")
        try:
            self._store.save(self._key(source), payload)
        except Exception:  # noqa: BLE001 - best-effort: re-fetched next pass instead
            pass

    def delete(self, source: str) -> None:
        try:
            self._store.delete(self._key(source))
        except Exception:  # noqa: BLE001 - nothing correctness-critical depends on cleanup
            pass


_INVENTORY_NAMESPACE: Final = "s3-inventory"
_INVENTORY_VERSION: Final = 1


def _inventory_key(store: ObjectStore, prefix: str) -> str:
    return f"{_INVENTORY_NAMESPACE}:{store.base_uri}/{prefix}"


def _load_inventory(
    checkpoints: CheckpointStore, store: ObjectStore, prefix: str
) -> frozenset[str] | None:
    """``None`` — "no prior run to compare against" — on anything but a
    clean, version-matching, well-typed prior inventory: a missing or
    corrupt inventory must never masquerade as "nothing was ever here,"
    which would silently manufacture false deletions (ADR 0007 §9)."""
    try:
        data = checkpoints.load(_inventory_key(store, prefix))
    except Exception:  # noqa: BLE001 - a store failure is "no prior inventory," not a crash
        return None
    if data is None:
        return None
    try:
        raw = json.loads(data)
    except (json.JSONDecodeError, UnicodeDecodeError):
        return None
    if not isinstance(raw, dict) or raw.get("version") != _INVENTORY_VERSION:
        return None
    sources = raw.get("sources")
    if not isinstance(sources, list) or not all(isinstance(item, str) for item in sources):
        return None
    return frozenset(sources)


def _save_inventory(
    checkpoints: CheckpointStore, store: ObjectStore, prefix: str, sources: frozenset[str]
) -> None:
    payload = json.dumps(
        {"version": _INVENTORY_VERSION, "sources": sorted(sources)}, ensure_ascii=False
    ).encode("utf-8")
    try:
        checkpoints.save(_inventory_key(store, prefix), payload)
    except Exception:  # noqa: BLE001 - best-effort: next pass just over-reports "discovered"
        pass


DeletionPolicy = Literal["report", "retract", "mirror"]

_DELETION_POLICIES: Final = frozenset(get_args(DeletionPolicy))


def _handle_deletions(
    *,
    store: ObjectStore,
    prefix: str,
    checkpoints: CheckpointStore,
    object_checkpoint: S3ObjectCheckpoint,
    connector_checkpoint: ConnectorCheckpoint,
    ingester: TaguruIngester,
    seen_sources: frozenset[str],
    listing_failed: bool,
    unlisted: tuple[str, ...],
    holds_documents: bool,
    deletion_policy: DeletionPolicy,
    dry_run: bool,
) -> tuple[int, int]:
    if dry_run:
        # --dry-run touches nothing at all, including the inventory itself
        # (ADR 0007 §11) — the NEXT real pass still compares against
        # whatever the last real pass left behind.
        return 0, 0

    if listing_failed:
        return 0, 0

    unlisted_sources = tuple(f"{store.base_uri}/{key_prefix}" for key_prefix in unlisted)
    prior = _load_inventory(checkpoints, store, prefix) or frozenset()
    unverified = frozenset(source for source in prior if source.startswith(unlisted_sources))
    deleted = prior - seen_sources - unverified

    def retract(source: str) -> None:
        context.retract_source(source)
        # Without this, an object deleted then recreated elsewhere with
        # the SAME (size, last_modified) — the fingerprint tier a
        # non-versioned bucket falls back to — would read as "unchanged"
        # on the very next pass (Layer 1) and never be re-ingested, even
        # though the server no longer has its passage at all.
        object_checkpoint.delete(source)
        connector_checkpoint.delete(source)

    retracted = 0
    if deletion_policy == "mirror" or (deletion_policy == "retract" and deleted):
        if ingester.client is None:
            raise ValueError(
                f"deletion_policy={deletion_policy!r} requires ingester.client "
                "(an async-only TaguruIngester has no synchronous Context to retract "
                "through)"
            )
        # A listing failure other than "no such context" propagates out of
        # context_id(), so the sweep reports the real cause (403, 503, …).
        context_id = ingester.context_id()
        if context_id is None and (deleted or holds_documents):
            raise ValueError(
                f"context {ingester.context!r} does not resolve to a context — nothing to "
                "retract from"
            )
        if context_id is not None:
            context = ingester.client.context(context_id)
            for source in deleted:
                retract(source)
                retracted += 1
            if deletion_policy == "mirror":
                # Beyond the inventory diff (which only sees what THIS
                # connector itself previously listed), reconcile against the
                # server's own source list under this prefix — so `mirror`
                # self-heals even on a first run with no prior inventory at
                # all (ADR 0007 §9).
                mirror_prefix = f"{store.base_uri}/{prefix}"
                for source in context.iter_sources(prefix=mirror_prefix):
                    if source in seen_sources or source in deleted:
                        continue
                    if source.startswith(unlisted_sources):
                        continue
                    retract(source)
                    retracted += 1

    _save_inventory(checkpoints, store, prefix, seen_sources | unverified)

    return len(deleted), retracted


def sync_object_storage(
    store: ObjectStore,
    prefix: str,
    *,
    ingester: TaguruIngester,
    checkpoints: CheckpointStore,
    connector: S3Connector | None = None,
    deletion_policy: DeletionPolicy = "report",
    dry_run: bool = False,
    should_stop: Callable[[], bool] | threading.Event | None = None,
    events_out: str | Path | TextIO | None = None,
) -> RunReport:
    """Enumerates ``store.list(prefix)`` and syncs every object into
    ``ingester``, applying both checkpoint layers, ADR 0007 §9's deletion
    policy, and ``dry_run``.

    The full listing is drained into memory and every object reported
    ``discovered`` BEFORE any object is fetched (ADR 0007 §11's
    "enumerate all discovered work before the first fetch," issue #353) —
    a behavior change from this function's original #351 implementation,
    which interleaved listing and fetching one object at a time and so
    could stop mid-listing on ``should_stop``. A useful side effect: since
    the listing itself now always finishes before ``should_stop`` is ever
    consulted, an interruption during fetch/import no longer needs to
    forfeit the run's own prefix inventory — ``listing_failed`` here
    tracks only whether ``store.list()`` itself failed, not whether
    processing finished, so the inventory (and therefore next run's
    deletion detection) stays accurate even after an interrupted run.

    ``deletion_policy`` (default ``"report"``, #217's explicit
    default-no-destructive-sync requirement): ``"report"`` never retracts
    — a deleted object only shows up in the returned report's
    ``deleted_detected`` count and its own events carry no special marker
    beyond simply no longer appearing as ``discovered`` this run.
    ``"retract"``/``"mirror"`` are both explicit opt-in and require
    ``ingester.client`` (a synchronous core-SDK client — an async-only
    ``TaguruIngester`` has none, and raises instead of guessing).
    ``"mirror"`` additionally reconciles against the server's actual
    source list under this prefix, self-healing even without a prior
    inventory.

    A listing that fails is reported as one ``failed`` event, and that run
    detects and retracts nothing under any policy. A listing that ends with
    :class:`~.objectstore.IncompleteListingError` is reported as one
    ``failed`` event for each prefix it could not list; sources below those
    prefixes are neither detected as deleted nor retracted, and everything
    else is synced as usual.

    One document that cannot be ingested costs only itself: it is reported
    as one ``failed`` event carrying the error's message, it is not
    recorded as done (so the next run tries it again), it is never taken
    for a deleted object, and the run goes on. That covers an object whose
    read fails (a read failure never stops a run), a document the model
    would not extract (its attempts ran out, a refusal, the passage cap)
    and an import the server rejects or times out on (400, 408, 409, 413,
    415, 422). An error no document can get past still raises at the first
    document: ``AuthenticationError``, ``PermissionDeniedError``,
    ``NotFoundError`` (the context is missing), ``IncompatibleServerError``,
    ``StorageFullError`` and ``UnexpectedStatusError``. Any other error
    from the ingest (a rate limit, a 5xx, a transport failure once the
    client's own retries are spent, an exception from the model provider)
    fails its document too, but the fifth in a row is raised instead: a
    server or provider that is down ends the run rather than failing every
    document left. The row counts only documents that reached the ingest
    and ends at a document that is imported; unchanged documents and the
    failures named above neither extend nor end it. A run that raises
    detects and retracts no deletions.

    A document whose import was applied before a later step raised (the
    embedding refresh, for example) is ``imported``, not ``failed``: it is
    recorded as done, it ends a row of failures, and its ``imported``
    event carries a diagnostic that names the failure, as it does when
    the embedding provider fails the refresh. An error no document can
    get past is raised after the document is recorded.

    Under ``"mirror"``, a context that does not exist yet holds nothing to
    reconcile against: nothing is retracted and the run returns its
    report. A context that does not resolve still raises when the run
    detected a deletion, or found a document unchanged or imported one,
    since the server should then hold documents.

    ``dry_run`` tallies every listed object as would-be-``parsed`` or
    ``unchanged`` — never ``discovered``, since the report's counts
    reflect each source's LAST phase only; the full ``discovered`` →
    ``parsed``/``unchanged`` transition is still visible in the returned
    events (and ``events_out``, if given). Nothing is fetched, parsed,
    ingested, or written to the checkpoint/inventory store. S3's own
    listing already carries ADR 0007 §9's fingerprint fields, so
    ``unchanged`` is exactly as reliable here as on a real run
    (ADR 0007 §11).

    Memory: because the full listing is drained into ``metas`` before the
    first fetch (the §11 ordering trade-off above), this function's own
    memory use scales linearly with the number of objects under ``prefix``
    — one ``ObjectMeta`` per object, for the whole run, regardless of how
    many have been fetched/imported so far. The ``RunRecorder`` this
    function constructs internally adds its own linear-in-source-count
    retention on top (``keep_events=True``, the default — see
    :class:`~.observability.RunRecorder`), since this function does not
    currently expose a way to override it. For a bucket/prefix with a very
    large object count, prefer partitioning the sync into multiple calls
    over narrower prefixes, each with its own bounded inventory and event
    list, rather than one call across the entire bucket.
    """
    if deletion_policy not in _DELETION_POLICIES:
        raise ValueError(f"deletion_policy must be one of {sorted(_DELETION_POLICIES)}")

    stop = _normalize_stop(should_stop)
    active_connector = connector if connector is not None else S3Connector(store)
    object_checkpoint = S3ObjectCheckpoint(checkpoints)
    connector_checkpoint = ConnectorCheckpoint(checkpoints)
    registry = SourceIdRegistry()
    failures = IngestFailures()

    # A `with` block, not a bare construct-then-close: `events_out`'s file
    # handle must close even when something below raises (a deletion-policy
    # `ValueError`, an `ingest_connector_document` failure that stops the
    # run) — `recorder.close()` at the end of a straight-line function body
    # never runs in that case.
    with RunRecorder(connector=PARSER_NAME, events_out=events_out) as recorder:
        listing_failed = False
        unlisted: tuple[str, ...] = ()
        metas: list[ObjectMeta] = []
        try:
            for meta in store.list(prefix):
                metas.append(meta)
        except IncompleteListingError as error:
            unlisted = error.unlisted
            for key_prefix in unlisted:
                unlisted_source = f"{store.base_uri}/{key_prefix}"
                recorder.discovered(unlisted_source)
                recorder.record(
                    unlisted_source,
                    "failed",
                    diagnostic=Diagnostic(
                        code="unreadable", message=str(error), source=unlisted_source
                    ),
                )
        except (TransientStoreError, PermanentStoreError) as error:
            listing_failed = True
            listing_source = f"{store.base_uri}/{prefix}"
            recorder.discovered(listing_source)
            recorder.record(
                listing_source,
                "failed",
                diagnostic=Diagnostic(code="unreadable", message=str(error), source=listing_source),
            )
            metas = []

        # Pass 1 (ADR 0007 §11): enumerate and report every object as
        # `discovered` before any of them is fetched.
        seen_sources: set[str] = set()
        work: list[tuple[str, ObjectMeta]] = []
        for meta in metas:
            source = f"{store.base_uri}/{meta.key}"
            if not registry.claim(source):
                # A duplicate key in the store's own listing.
                recorder.duplicate(source, of=source)
                continue
            seen_sources.add(source)
            recorder.discovered(source, source_bytes=max(meta.size, 0))
            work.append((source, meta))

        # Pass 2: fetch/parse/import (or, under dry_run, just the cheap
        # fingerprint comparison the listing already carries).
        interrupted = False
        holds_documents = False
        for source, meta in work:
            if stop():
                interrupted = True
                break

            fingerprint = object_fingerprint(meta)
            if fingerprint is not None and object_checkpoint.load(source) == fingerprint:
                recorder.record(source, "unchanged")
                holds_documents = True
                continue

            if dry_run:
                recorder.record(source, "parsed")
                continue

            try:
                result = active_connector.read_object_result(meta)
            except ObjectNotFoundError:
                recorder.record(
                    source,
                    "skipped",
                    diagnostic=Diagnostic(
                        code="unreadable", message="object no longer exists", source=source
                    ),
                )
                continue
            except Exception as error:  # noqa: BLE001 - one object's read must not abort the sync
                recorder.record(
                    source,
                    "failed",
                    diagnostic=Diagnostic(
                        code="unreadable", message=failure_message(error), source=source
                    ),
                )
                continue

            recorder.add_dropped(tags=result.tags_dropped)
            document = result.document

            if not document.text:
                diagnostic = document.diagnostics[0] if document.diagnostics else None
                recorder.record(source, "failed", diagnostic=diagnostic)
                continue

            recorder.record(
                source,
                "parsed",
                source_bytes=max(meta.size, 0),
                parser=document.fingerprint_inputs.parser,
            )

            # ADR 0007 §6.3: skip the model call/import entirely when this
            # exact fetched-and-parsed content was already ingested —
            # composes with, never replaces, `ingester`'s own per-chunk
            # checkpoint.
            if connector_checkpoint.load(source, document.fingerprint_inputs) is not None:
                if fingerprint is not None:
                    object_checkpoint.save(source, fingerprint)
                recorder.record(source, "unchanged")
                holds_documents = True
                continue

            raised_after_import: Exception | None = None
            try:
                with recorder.attached(ingester):
                    outcome = ingest_connector_document(ingester, document, should_stop=should_stop)
            except Exception as error:
                applied = _take_applied_outcome(ingester, error, source)
                if applied is None:
                    if not failures.costs_only_the_document(error):
                        raise
                    recorder.record(
                        source,
                        "failed",
                        diagnostic=Diagnostic(
                            code="unreadable", message=failure_message(error), source=source
                        ),
                    )
                    continue
                outcome, raised_after_import = applied, error

            recorder.add_dropped(
                locators=outcome.locators_dropped, sections=outcome.sections_dropped
            )

            if outcome.interrupted:
                recorder.record(source, "skipped")
                interrupted = True
                break
            if raised_after_import is None and not outcome.ok:
                recorder.record(
                    source,
                    "failed",
                    diagnostic=Diagnostic(
                        code="unreadable",
                        message=outcome.error or "ingest failed",
                        source=source,
                    ),
                )
                continue

            failures.imported()
            holds_documents = True
            connector_checkpoint.save(document)
            if fingerprint is not None:
                object_checkpoint.save(source, fingerprint)
            recorder.record(
                source,
                "imported",
                parser=document.fingerprint_inputs.parser,
                diagnostic=failure_after_import(source, outcome, raised_after_import),
            )
            if raised_after_import is not None and failures.stops_the_run(raised_after_import):
                raise raised_after_import

        deleted, retracted = _handle_deletions(
            store=store,
            prefix=prefix,
            checkpoints=checkpoints,
            object_checkpoint=object_checkpoint,
            connector_checkpoint=connector_checkpoint,
            ingester=ingester,
            seen_sources=frozenset(seen_sources),
            listing_failed=listing_failed,
            unlisted=unlisted,
            holds_documents=holds_documents,
            deletion_policy=deletion_policy,
            dry_run=dry_run,
        )
        recorder.add_deletions(detected=deleted, retracted=retracted)

        return recorder.finish(interrupted=interrupted)
