"""Async client — the source of truth.

The sync twin (``taguru._sync.client``) is GENERATED from this file by
``scripts/generate_sync.py`` (unasync). Never edit the sync file by hand;
edit this one and regenerate.

Note for the generator: ``asyncio.sleep`` becomes ``time.sleep`` via the
``asyncio`` → ``time`` token replacement, and duplicated ``import time``
lines are deduplicated as a post-processing step.
"""

from __future__ import annotations

import asyncio
import functools
import os
import tempfile
import time
from collections.abc import AsyncGenerator, AsyncIterator, Mapping, Sequence
from dataclasses import asdict
from pathlib import Path
from typing import Any

import httpx

from .. import _tracing
from .._contract import VERSION_PATH, incompatibility, parse_version_body
from .._decode import decode
from .._errors import (
    IncompatibleServerError,
    NotFoundError,
    ShardUnreachableError,
    TaguruError,
    TransportError,
)
from .._models import (
    Activation,
    ActivationPage,
    AddAssociationsResult,
    AliasEntry,
    AliasPage,
    Annotation,
    AnnotationList,
    Association,
    BatchApplyResult,
    ChangesPage,
    Citation,
    CommunityPage,
    CompactOutcome,
    ConceptDescription,
    ContextMeta,
    ContextPage,
    CrossMatchPage,
    CrossPassagePage,
    DeleteAnnotationOutcome,
    DirectoryEntry,
    DriftAudit,
    EmbeddingsStatus,
    EvidencePackage,
    ExplorePage,
    GroupEntry,
    GroupPage,
    ImportResult,
    Issue,
    LabelPage,
    MatchPage,
    PassageHit,
    PassageLookup,
    PassagePage,
    PathsPage,
    PromoteOutcome,
    RefreshOutcome,
    ResolveExplanation,
    RetractAssociationOutcome,
    RetractOutcome,
    RetrievalResult,
    SchemaAudit,
    SchemaDocument,
    SearchExplanation,
    SearchPlan,
    SourcePage,
    StoredPassages,
    TieredResolution,
    VocabularyAudit,
)
from .._retry import (
    DEFAULT_RETRIES,
    RetryClass,
    backoff_delay,
    parse_retry_after,
    should_retry_status,
    should_retry_transport,
)
from .._shared import (
    DEFAULT_BASE_URL,
    DEFAULT_TIMEOUT_SECS,
    ENV_TOKEN,
    ENV_URL,
    MAX_BATCH_BYTES,
    MAX_OPS_PER_REQUEST,
    ContractState,
    batch_associations,
    check_wait_options,
    drop_none,
    dumps_compact,
    encode_name,
    normalize_import_outcomes,
    raise_for_response,
    request_timeout,
    run_blocking,
    run_contract_probe,
    timer_secs,
    unwrap_envelope,
    unwrap_envelope_full,
    unwrap_envelope_partial,
    unwrap_envelope_unreached,
)
from .._types import (
    AssocOp,
    BudgetRequest,
    CrossMatchCursor,
    ExploreCursor,
    LocatorSpec,
    MatchCursor,
    QuestionSpec,
    RerankRequest,
    SectionSpec,
)

__all__ = ["AsyncTaguru", "AsyncContexts", "AsyncGroups", "AsyncContext"]


class AsyncTaguru:
    """Client for one Taguru server.

    Args:
        base_url: Server base URL; defaults to ``$TAGURU_URL`` then
            ``http://127.0.0.1:8248``.
        api_key: Bearer token; defaults to ``$TAGURU_API_TOKEN`` (unset means
            the server runs unauthenticated — dev mode).
        timeout: Per-request budget in seconds, applied to the default
            client this constructor builds. Matches the server's own
            default; raise both together when the server calls an embedding
            provider. Zero, a negative value and NaN raise ``ValueError``;
            a value above 2,147,483 seconds (about 24.8 days), ``inf``
            included, counts as 2,147,483. Ignored, and not checked, when
            ``http_client`` is supplied — a bring-your-own client carries
            its own timeout configuration.
        retries: Additional attempts after the first, for retry-safe failures.
        headers: Extra headers sent on every request.
        http_client: Bring your own configured ``httpx`` client (proxies,
            mTLS, ...); its lifecycle — and its own timeout configuration —
            stays yours, so the ``timeout`` argument above does not apply to
            it.
    """

    def __init__(
        self,
        base_url: str | None = None,
        api_key: str | None = None,
        *,
        timeout: float = DEFAULT_TIMEOUT_SECS,
        retries: int = DEFAULT_RETRIES,
        headers: Mapping[str, str] | None = None,
        http_client: httpx.AsyncClient | None = None,
    ) -> None:
        self._base_url = (base_url or os.environ.get(ENV_URL) or DEFAULT_BASE_URL).rstrip("/")
        self._api_key = api_key if api_key is not None else os.environ.get(ENV_TOKEN)
        self._retries = retries
        self._headers: dict[str, str] = dict(headers or {})
        if self._api_key:
            self._headers["authorization"] = f"Bearer {self._api_key}"
        self._http = (
            http_client
            if http_client is not None
            else httpx.AsyncClient(timeout=request_timeout(timeout))
        )
        self._owns_http = http_client is None
        # One-time compatibility preflight state (ADR 0005 §3.8, §6) — see
        # `_ensure_contract`/`_probe_contract`.
        self._contract_state = ContractState()
        self.contexts = AsyncContexts(self)
        self.groups = AsyncGroups(self)

    # -- transport ---------------------------------------------------------

    async def _ensure_contract(self) -> None:
        """Confirm, once per client, that the server speaks an
        ``http_contract`` version this SDK also speaks (ADR 0005 §3.8,
        §6) — before the first real request, not after a confusing
        decode failure. Every concurrent caller shares the same
        in-flight probe (`run_contract_probe`) rather than racing past
        it the moment one of them starts it.
        """
        await run_contract_probe(self._contract_state, self._probe_contract)

    async def _probe_contract(self) -> None:
        """The actual ``GET /version`` round trip `_ensure_contract`
        shares across every concurrent caller.

        Fails closed only on positive proof the two ranges share nothing
        (see ``_contract.incompatibility``). Every absence of
        information is fail-open: a 404 (any server predating this
        endpoint — pre-0.6 servers speak ``http_contract: 1`` in
        substance, and the first real request is where such a pairing
        fails), a non-JSON body, a missing/malformed
        ``http_contract`` key. ``GET /version`` is auth-exempt and
        outside the rate limiter and in-flight ceiling (`PROBE_EXEMPT`
        server-side), so this costs no permit — only one small request,
        once, over the client's whole lifetime.

        Calls ``_send_core`` directly, not ``_send``: ``_send`` calls
        ``_ensure_contract`` first, which would await this very probe's
        own in-flight `Task` — a self-await `asyncio` raises on.
        """
        try:
            response = await self._send_core("GET", VERSION_PATH, retries=0)
        except TransportError:
            # Nothing was learned; `state.checked` stays False so the
            # next call (once this in-flight probe clears) retries it.
            return
        except TaguruError:
            self._contract_state.checked = True
            return
        self._contract_state.checked = True
        try:
            payload = response.json()
        except ValueError:
            return
        seen = parse_version_body(payload)
        if seen is None:
            return
        error = incompatibility(seen, self._base_url)
        if error is not None:
            self._contract_state.error = error
            raise error

    async def _send(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any = None,
        content: bytes | None = None,
        content_type: str | None = None,
        retry: RetryClass = RetryClass.SAFE,
        retries: int | None = None,
    ) -> httpx.Response:
        await self._ensure_contract()
        return await self._send_core(
            method,
            path,
            params=params,
            json_body=json_body,
            content=content,
            content_type=content_type,
            retry=retry,
            retries=retries,
        )

    async def _send_core(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any = None,
        content: bytes | None = None,
        content_type: str | None = None,
        retry: RetryClass = RetryClass.SAFE,
        retries: int | None = None,
    ) -> httpx.Response:
        url = self._base_url + path
        headers = dict(self._headers)
        _tracing.inject_headers(headers)
        body: bytes | None = content
        if json_body is not None:
            body = dumps_compact(json_body)
            headers["content-type"] = "application/json"
        elif content is not None and content_type is not None:
            headers["content-type"] = content_type
        max_attempts = (self._retries if retries is None else retries) + 1
        attempt = 0
        while True:
            try:
                response = await self._http.request(
                    method,
                    url,
                    params=dict(params) if params else None,
                    content=body,
                    headers=headers,
                    follow_redirects=False,
                )
            except httpx.HTTPError as exc:
                # A pre-connect failure never reached the server; anything
                # after that is ambiguous (the request may have executed).
                ambiguous = not isinstance(exc, (httpx.ConnectError, httpx.ConnectTimeout))
                attempt += 1
                if attempt < max_attempts and should_retry_transport(ambiguous, retry):
                    await asyncio.sleep(backoff_delay(attempt - 1))
                    continue
                raise TransportError(str(exc) or type(exc).__name__) from exc
            if response.status_code >= 300:
                attempt += 1
                if attempt < max_attempts and should_retry_status(response.status_code, retry):
                    delay = parse_retry_after(response.headers.get("retry-after"))
                    await asyncio.sleep(
                        timer_secs(delay) if delay is not None else backoff_delay(attempt - 1)
                    )
                    continue
                raise_for_response(response)
            return response

    async def _request_json(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any = None,
        retry: RetryClass = RetryClass.SAFE,
    ) -> Any:
        response = await self._send(method, path, params=params, json_body=json_body, retry=retry)
        return unwrap_envelope(response)

    async def _request_json_full(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any = None,
        retry: RetryClass = RetryClass.SAFE,
    ) -> tuple[Any, list[Issue], int]:
        """``_request_json`` plus the envelope's warn-mode carrier —
        ``(result, issues, schema_violations)``, see ``unwrap_envelope_full``."""
        response = await self._send(method, path, params=params, json_body=json_body, retry=retry)
        return unwrap_envelope_full(response)

    async def _request_json_partial(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        json_body: Any = None,
    ) -> Any:
        """``_request_json`` for a fan-out read a ``taguru router`` may answer
        partially — the result carries the envelope's ``unreached``, see
        ``unwrap_envelope_partial``."""
        response = await self._send(method, path, params=params, json_body=json_body)
        return unwrap_envelope_partial(response)

    # -- server-level operations -------------------------------------------

    async def health(self) -> None:
        """Readiness probe: raises ``ServiceUnavailableError`` while degraded."""
        await self._send("GET", "/health", retries=0)

    async def live(self) -> None:
        """Liveness probe: succeeds as long as the process answers at all."""
        await self._send("GET", "/live", retries=0)

    async def metrics(self) -> str:
        """Prometheus exposition text (not the JSON envelope)."""
        response = await self._send("GET", "/metrics")
        return response.text

    async def protocol(self) -> str:
        """The client protocol document (markdown) this server ships."""
        response = await self._send("GET", "/protocol")
        return response.text

    async def flush(self) -> list[str]:
        """Persist every dirty ``context`` now; returns their names (admin role).

        Raises :class:`ShardUnreachableError` when a ``taguru router``
        answered 200 but could not reach some shards (the envelope's
        ``unreached``): those shards' contexts were not flushed, so the
        returned names would look like a complete flush. ``status`` is that
        200 and ``body`` the ``unreached`` entries as plain dicts.
        """
        response = await self._send("POST", "/flush")
        result, unreached = unwrap_envelope_unreached(response)
        if unreached:
            raise ShardUnreachableError(
                f"flush reached only part of the cluster: {len(unreached)} shard(s) unreachable",
                status=response.status_code,
                body=unreached,
            )
        return [str(name) for name in result]

    async def import_batches(self, data: str | bytes) -> ImportResult:
        """Apply an NDJSON source stream (the format ``export`` produces).

        Each record applies one source via retract-then-apply, so
        re-importing is idempotent. ``batches`` is normalized to a list
        even for a single source; ``groups`` carries one entry per
        ``group`` record the stream restored.
        """
        content = data.encode("utf-8") if isinstance(data, str) else data
        response = await self._send(
            "POST", "/import", content=content, content_type="application/x-ndjson"
        )
        result, issues, schema_violations = unwrap_envelope_full(response)
        return normalize_import_outcomes(result, issues, schema_violations)

    async def import_file(self, path: str | Path) -> ImportResult:
        """Apply an NDJSON source file (see ``import_batches``)."""
        data = await run_blocking(Path(path).read_bytes)
        return await self.import_batches(data)

    async def wait_until_ready(self, *, timeout: float = 30.0, interval: float = 0.5) -> None:
        """Poll ``live`` then ``health`` until both pass or ``timeout`` elapses.

        Both arguments are seconds. A ``timeout`` of zero or less probes
        once and ``inf`` waits without limit; ``interval`` is the pause
        between probes, cut to the time left, so the last probe starts once
        ``timeout`` has elapsed. A NaN ``timeout`` and a negative or NaN
        ``interval`` raise ``ValueError``.
        """
        check_wait_options(timeout, interval)
        deadline = time.monotonic() + timeout
        last_error: TaguruError | None = None
        while True:
            try:
                await self.live()
                await self.health()
                return
            except IncompatibleServerError:
                # Not a readiness fault waiting can fix — an SDK/server
                # pairing that shares no `http_contract` version stays
                # incompatible for as long as `timeout` gives it to
                # retry, so raise immediately instead of stalling every
                # caller of `wait_until_ready` (every integration
                # fixture and example) for the full budget.
                raise
            except TaguruError as exc:
                last_error = exc
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                if last_error is not None:
                    raise last_error
                raise TaguruError(f"server not ready after {timeout} seconds")
            await asyncio.sleep(timer_secs(min(interval, remaining)))

    def context(self, context_id: str) -> AsyncContext:
        """A handle bound to one ``context`` by its id — the ``id`` column of
        ``contexts.list()`` / ``contexts.create()`` (no network call)."""
        return AsyncContext(self, context_id)

    # -- cross-context search ------------------------------------------------

    async def recall(
        self,
        cue: str,
        *,
        context_ids: Sequence[str] | None = None,
        group_ids: Sequence[str] | None = None,
        limit: int | None = None,
        after: CrossMatchCursor | None = None,
    ) -> CrossMatchPage:
        """Recall across several ``contexts`` at once, every match tagged.

        ``context_ids`` takes context ids (the ``id`` column of the directory,
        never names — #965); each ``group_ids`` entry (a ``group`` id, #996)
        searches every ``context`` the ``group`` reaches (nested children
        included), overlaps deduped. At least one of the two must name something. Weights share
        one scale, so past the limit the strongest |weight| survives exactly
        as within one ``context``. ``after`` resumes past the previous page's
        last match; ``total`` stays constant across pages. Through a
        ``taguru router``, a non-empty ``unreached`` marks the page partial.
        """
        body = drop_none(
            {
                "context_ids": list(context_ids) if context_ids is not None else None,
                "group_ids": list(group_ids) if group_ids is not None else None,
                "cue": cue,
                "limit": limit,
                "after": after,
            }
        )
        result = await self._request_json_partial("POST", "/recall", json_body=body)
        return decode(CrossMatchPage, result)  # type: ignore[no-any-return]

    async def query(
        self,
        *,
        context_ids: Sequence[str] | None = None,
        group_ids: Sequence[str] | None = None,
        subject: str | Sequence[str] | None = None,
        label: str | Sequence[str] | None = None,
        object: str | Sequence[str] | None = None,
        subject_types: str | Sequence[str] | None = None,
        object_types: str | Sequence[str] | None = None,
        limit: int | None = None,
        after: CrossMatchCursor | None = None,
    ) -> CrossMatchPage:
        """Exact-position query across several ``contexts`` at once, matches
        tagged; the same target contract as :meth:`recall`. ``subject_types``/
        ``object_types`` further narrow by declared entity type (``is_a``-
        expanded) when a target has an installed schema; a schema-free
        target answers empty for a non-empty filter."""
        body = drop_none(
            {
                "context_ids": list(context_ids) if context_ids is not None else None,
                "group_ids": list(group_ids) if group_ids is not None else None,
                "subject": subject,
                "label": label,
                "object": object,
                "subject_types": subject_types,
                "object_types": object_types,
                "limit": limit,
                "after": after,
            }
        )
        result = await self._request_json_partial("POST", "/query", json_body=body)
        return decode(CrossMatchPage, result)  # type: ignore[no-any-return]

    async def search_passages(
        self,
        query: str,
        *,
        context_ids: Sequence[str] | None = None,
        group_ids: Sequence[str] | None = None,
        limit: int | None = None,
        semantic_floor: float | None = None,
        tags: Sequence[str] | None = None,
        since: int | None = None,
        until: int | None = None,
    ) -> CrossPassagePage:
        """Paragraph search across several ``contexts`` at once, hits tagged.

        Passage scores do NOT share a scale across ``contexts`` (BM25 statistics
        are corpus-local), so the merged order is rank interleaving — every
        ``context``'s best hit first; ``score`` compares within one ``context`` only.
        ``semantic_floor`` overrides every target's vector-lane cosine floor
        for this call (it floors only that lane; BM25-only hits still return).
        ``tags`` (any-of) and the half-open ``[since, until)`` epoch-second
        window over each source's ``date ?? stored_at`` pre-filter which
        sources may answer, before the lanes run and identically on every
        target; a source without the respective metadata never matches.
        The page's ``plan`` names every ``context`` actually searched and each
        lane's verdict there — see :class:`SearchPlan`; through a ``taguru
        router``, ``unreached`` names the shards that were not.
        """
        body = drop_none(
            {
                "context_ids": list(context_ids) if context_ids is not None else None,
                "group_ids": list(group_ids) if group_ids is not None else None,
                "query": query,
                "limit": limit,
                "semantic_floor": semantic_floor,
                "tags": list(tags) if tags is not None else None,
                "since": since,
                "until": until,
            }
        )
        result = await self._request_json_partial("POST", "/sources/search", json_body=body)
        return decode(CrossPassagePage, result)  # type: ignore[no-any-return]

    async def close(self) -> None:
        if self._owns_http:
            await self._http.aclose()

    async def __aenter__(self) -> AsyncTaguru:
        return self

    async def __aexit__(self, *exc_info: object) -> None:
        await self.close()


class AsyncContexts:
    """The ``context`` directory: directory-level CRUD."""

    def __init__(self, client: AsyncTaguru) -> None:
        self._client = client

    async def list(
        self,
        *,
        limit: int | None = None,
        after: str | None = None,
        after_id: str | None = None,
        pinned: bool | None = None,
    ) -> ContextPage:
        """One directory page, sorted by ``(name, id)``.

        The keyset cursor is the last row shown: ``after`` its ``name``
        and ``after_id`` its ``id`` (names are not unique, so the id
        breaks ties). ``pinned`` narrows to that pinned state; unlike
        the cursor, it counts toward ``total``.
        """
        result = await self._client._request_json_partial(
            "GET",
            "/contexts",
            params=drop_none(
                {"limit": limit, "after": after, "after_id": after_id, "pinned": pinned}
            ),
        )
        return decode(ContextPage, result)  # type: ignore[no-any-return]

    async def iter(
        self, *, limit: int | None = None, pinned: bool | None = None
    ) -> AsyncIterator[DirectoryEntry]:
        """Walk every directory page transparently."""
        after: str | None = None
        after_id: str | None = None
        while True:
            page = await self.list(limit=limit, after=after, after_id=after_id, pinned=pinned)
            if not page.contexts:
                return
            for entry in page.contexts:
                yield entry
            # A short page is not the last one: a concurrent delete can
            # shorten it while later rows remain, so page until an empty page.
            after = page.contexts[-1].name
            after_id = page.contexts[-1].id

    async def get(self, context_id: str) -> DirectoryEntry:
        result = await self._client._request_json("GET", f"/contexts/{encode_name(context_id)}")
        return decode(DirectoryEntry, result)  # type: ignore[no-any-return]

    async def exists(self, context_id: str) -> bool:
        try:
            await self.get(context_id)
        except NotFoundError:
            return False
        return True

    async def create(
        self,
        name: str,
        *,
        description: str = "",
        pinned: bool = False,
        dice_floor: float | None = None,
        semantic_floor: float | None = None,
    ) -> DirectoryEntry:
        """Create a ``context`` and return its directory row — ``id`` included,
        the value every other call addresses it by.

        ``name`` is a display string and NOT unique: creating a name again
        mints a second, distinct ``context``.
        """
        body = drop_none(
            {
                "name": name,
                "description": description,
                "pinned": pinned,
                "dice_floor": dice_floor,
                "semantic_floor": semantic_floor,
            }
        )
        result = await self._client._request_json(
            "POST",
            "/contexts",
            json_body=body,
            retry=RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return decode(DirectoryEntry, result)  # type: ignore[no-any-return]

    async def update(
        self,
        context_id: str,
        *,
        description: str | None = None,
        pinned: bool | None = None,
        dice_floor: float | None = None,
        semantic_floor: float | None = None,
    ) -> ContextMeta:
        """Update metadata; ``None`` leaves a field unchanged."""
        body = drop_none(
            {
                "description": description,
                "pinned": pinned,
                "dice_floor": dice_floor,
                "semantic_floor": semantic_floor,
            }
        )
        result = await self._client._request_json(
            "PATCH", f"/contexts/{encode_name(context_id)}", json_body=body
        )
        return decode(ContextMeta, result)  # type: ignore[no-any-return]

    async def delete(self, context_id: str) -> bool:
        """Delete a ``context``, files included (admin role)."""
        result = await self._client._request_json(
            "DELETE",
            f"/contexts/{encode_name(context_id)}",
            # A repeat delete 404s, so a phantom retry after an ambiguous
            # transport failure would surface as NotFoundError even though
            # the first delete already applied.
            retry=RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return bool(result)

    async def rename(self, context_id: str, to: str) -> bool:
        """Rename a ``context`` (admin role): a display-name change and nothing
        else — the id, the files, and every path stay put. Names are not
        unique, so ``to`` may already be in use."""
        result = await self._client._request_json(
            "POST",
            f"/contexts/{encode_name(context_id)}/rename",
            json_body={"to": to},
            retry=RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return bool(result)


class AsyncGroups:
    """The ``group`` directory: flat ``context`` bundles (many-to-many) that may nest
    child ``groups`` — a shallow DAG, at most 3 storeys, never cyclic — as the
    addressing unit cross-``context`` search builds on."""

    def __init__(self, client: AsyncTaguru) -> None:
        self._client = client

    async def list(
        self,
        *,
        limit: int | None = None,
        after: str | None = None,
        after_id: str | None = None,
    ) -> GroupPage:
        """One directory page, ordered by ``(name, id)``.

        The keyset cursor is the last row shown: ``after`` its ``name``
        and ``after_id`` its ``id`` (names are not unique, so the id
        breaks ties).
        """
        result = await self._client._request_json(
            "GET",
            "/groups",
            params=drop_none({"limit": limit, "after": after, "after_id": after_id}),
        )
        return decode(GroupPage, result)  # type: ignore[no-any-return]

    async def iter(self, *, limit: int | None = None) -> AsyncIterator[GroupEntry]:
        """Walk every directory page transparently."""
        after: str | None = None
        after_id: str | None = None
        while True:
            page = await self.list(limit=limit, after=after, after_id=after_id)
            if not page.groups:
                return
            for entry in page.groups:
                yield entry
            # A short page is not the last one: a concurrent delete can
            # shorten it while later rows remain, so page until an empty page.
            after = page.groups[-1].name
            after_id = page.groups[-1].id

    async def get(self, group_id: str) -> GroupEntry:
        result = await self._client._request_json("GET", f"/groups/{encode_name(group_id)}")
        return decode(GroupEntry, result)  # type: ignore[no-any-return]

    async def exists(self, group_id: str) -> bool:
        try:
            await self.get(group_id)
        except NotFoundError:
            return False
        return True

    async def create(
        self,
        name: str,
        *,
        group_id: str | None = None,
        description: str = "",
        context_ids: Sequence[str] | None = None,
        group_ids: Sequence[str] | None = None,
    ) -> GroupEntry:
        """Create a ``group`` and return its row — ``id`` included, which every
        other ``group`` call takes.

        ``name`` is a label, not unique: creating a name again makes a second
        ``group``. Every listed member — a ``context`` or a child ``group``, each by
        id — must already exist; a ``group`` and a
        ``context`` may share the same name without conflict.

        ``group_id`` creates the ``group`` under that id (a canonical UUID)
        instead of one the server mints. A create under an id that already
        stands answers that row when the record is identical and raises
        ``ConflictError`` when it differs — so the call converges on retry,
        and it is how a create a router stopped partway is finished.
        """
        body = drop_none(
            {
                "name": name,
                "id": group_id,
                "description": description,
                "context_ids": list(context_ids) if context_ids is not None else None,
                "group_ids": list(group_ids) if group_ids is not None else None,
            }
        )
        result = await self._client._request_json(
            "POST",
            "/groups",
            json_body=body,
            # Under a caller's id a repeat converges, so an ambiguous
            # failure is safe to retry; a minted id is not.
            retry=RetryClass.SAFE if group_id is not None else RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return decode(GroupEntry, result)  # type: ignore[no-any-return]

    async def update(
        self,
        group_id: str,
        *,
        description: str | None = None,
        add_context_ids: Sequence[str] | None = None,
        remove_context_ids: Sequence[str] | None = None,
        add_group_ids: Sequence[str] | None = None,
        remove_group_ids: Sequence[str] | None = None,
    ) -> GroupEntry:
        """Delta membership update (removals first); returns the updated row.

        Removing a non-member is an idempotent no-op; only additions demand
        the member exists. The result holds at most 1,000 member ``contexts`` and
        1,000 child ``groups`` — past that, split into nested child ``groups``.
        """
        body = drop_none(
            {
                "description": description,
                "add_context_ids": list(add_context_ids) if add_context_ids is not None else None,
                "remove_context_ids": (
                    list(remove_context_ids) if remove_context_ids is not None else None
                ),
                "add_group_ids": list(add_group_ids) if add_group_ids is not None else None,
                "remove_group_ids": (
                    list(remove_group_ids) if remove_group_ids is not None else None
                ),
            }
        )
        result = await self._client._request_json(
            "PATCH", f"/groups/{encode_name(group_id)}", json_body=body
        )
        return decode(GroupEntry, result)  # type: ignore[no-any-return]

    async def delete(self, group_id: str) -> bool:
        """Delete the bundling only — member ``contexts`` and child ``groups`` stay."""
        result = await self._client._request_json(
            "DELETE",
            f"/groups/{encode_name(group_id)}",
            # A repeat delete 404s, so a phantom retry after an ambiguous
            # transport failure would surface as NotFoundError even though
            # the first delete already applied.
            retry=RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return bool(result)

    async def rename(self, group_id: str, to: str) -> bool:
        """Rename a ``group`` (admin role): a display-name change and nothing
        else — the id and every parent nesting it stay put. Names are not
        unique, so ``to`` may already be in use."""
        result = await self._client._request_json(
            "POST",
            f"/groups/{encode_name(group_id)}/rename",
            json_body={"to": to},
            retry=RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return bool(result)

    async def export(self, group_id: str) -> str:
        """The ``group`` as one import-stream record (a ``group`` JSON
        line); ``import_batches`` restores it as a whole-record replace."""
        response = await self._client._send("GET", f"/groups/{encode_name(group_id)}/export")
        return response.text


class AsyncContext:
    """Operations bound to one ``context``, named after the server's own vocabulary.

    Method names mirror ``GET /protocol`` and the MCP tool names, so knowledge
    of one surface transfers to the others.
    """

    def __init__(self, client: AsyncTaguru, context_id: str) -> None:
        self._client = client
        self.context_id = context_id
        self._path = f"/contexts/{encode_name(context_id)}"

    async def _post(
        self, suffix: str, json_body: Any = None, retry: RetryClass = RetryClass.SAFE
    ) -> Any:
        return await self._client._request_json(
            "POST", self._path + suffix, json_body=json_body, retry=retry
        )

    async def _post_full(
        self, suffix: str, json_body: Any = None, retry: RetryClass = RetryClass.SAFE
    ) -> tuple[Any, list[Issue], int]:
        """``_post`` plus the envelope's warn-mode carrier — see
        ``unwrap_envelope_full``."""
        return await self._client._request_json_full(
            "POST", self._path + suffix, json_body=json_body, retry=retry
        )

    # -- entry resolution ---------------------------------------------------

    async def resolve(
        self,
        cue: str,
        *,
        dice_floor: float | None = None,
        semantic_floor: float | None = None,
        limit: int | None = None,
    ) -> list[TieredResolution]:
        """Concept candidates for a cue. Read ``gloss`` before adopting a
        containment/fuzzy hit — never adopt a lookalike on score alone."""
        body = drop_none(
            {
                "cue": cue,
                "dice_floor": dice_floor,
                "semantic_floor": semantic_floor,
                "limit": limit,
            }
        )
        result = await self._post("/resolve", body)
        return decode(list[TieredResolution], result)  # type: ignore[no-any-return]

    async def resolve_label(
        self,
        cue: str,
        *,
        dice_floor: float | None = None,
        semantic_floor: float | None = None,
        limit: int | None = None,
    ) -> list[TieredResolution]:
        """Relation-label candidates for a cue."""
        body = drop_none(
            {
                "cue": cue,
                "dice_floor": dice_floor,
                "semantic_floor": semantic_floor,
                "limit": limit,
            }
        )
        result = await self._post("/resolve_label", body)
        return decode(list[TieredResolution], result)  # type: ignore[no-any-return]

    async def explain_resolve(
        self,
        cue: str,
        expected: str,
        *,
        dice_floor: float | None = None,
        semantic_floor: float | None = None,
        limit: int | None = None,
    ) -> ResolveExplanation:
        """Why ``expected`` did (or didn't) resolve for ``cue`` — the same
        one-call overrides ``resolve`` takes, answered for that exact call.
        A diagnosed miss is a 200, not an error."""
        body = drop_none(
            {
                "cue": cue,
                "expected": expected,
                "dice_floor": dice_floor,
                "semantic_floor": semantic_floor,
                "limit": limit,
            }
        )
        result = await self._post("/resolve/explain", body)
        return decode(ResolveExplanation, result)  # type: ignore[no-any-return]

    async def explain_resolve_label(
        self,
        cue: str,
        expected: str,
        *,
        dice_floor: float | None = None,
        semantic_floor: float | None = None,
        limit: int | None = None,
    ) -> ResolveExplanation:
        """:meth:`explain_resolve` for relation labels."""
        body = drop_none(
            {
                "cue": cue,
                "expected": expected,
                "dice_floor": dice_floor,
                "semantic_floor": semantic_floor,
                "limit": limit,
            }
        )
        result = await self._post("/resolve_label/explain", body)
        return decode(ResolveExplanation, result)  # type: ignore[no-any-return]

    # -- graph reads ---------------------------------------------------------

    async def recall(
        self,
        cue: str,
        *,
        limit: int | None = None,
        after: MatchCursor | None = None,
        since: int | None = None,
        until: int | None = None,
    ) -> MatchPage:
        """Associations whose subject/object entry-matches the cue.

        ``after`` resumes past the previous page's last match; ``total``
        stays constant across pages.

        ``since``/``until`` (epoch seconds, half-open ``[since, until)``)
        window the graph by assertion time: only facts an in-window-dated
        source attests, weights re-derived from those attributions alone
        (ADR 0011). ``until`` alone reads as-of.
        """
        result = await self._post(
            "/recall",
            drop_none(
                {
                    "cue": cue,
                    "limit": limit,
                    "after": after,
                    "since": since,
                    "until": until,
                }
            ),
        )
        return decode(MatchPage, result)  # type: ignore[no-any-return]

    async def query(
        self,
        *,
        subject: str | Sequence[str] | None = None,
        label: str | Sequence[str] | None = None,
        object: str | Sequence[str] | None = None,
        subject_types: str | Sequence[str] | None = None,
        object_types: str | Sequence[str] | None = None,
        limit: int | None = None,
        after: MatchCursor | None = None,
        since: int | None = None,
        until: int | None = None,
    ) -> MatchPage:
        """Exact-position query; each position takes one name or an OR-set.
        ``subject_types``/``object_types`` further narrow by declared
        entity type (``is_a``-expanded) when this ``context`` has an
        installed schema; a schema-free ``context`` answers empty for a
        non-empty filter.

        ``since``/``until`` (epoch seconds, half-open ``[since, until)``)
        window the graph by assertion time: only facts an in-window-dated
        source attests, weights re-derived from those attributions alone
        (ADR 0011). ``until`` alone reads as-of.
        """
        body = drop_none(
            {
                "subject": subject,
                "label": label,
                "object": object,
                "subject_types": subject_types,
                "object_types": object_types,
                "limit": limit,
                "after": after,
                "since": since,
                "until": until,
            }
        )
        result = await self._post("/query", body)
        return decode(MatchPage, result)  # type: ignore[no-any-return]

    async def describe(self, concept: str) -> ConceptDescription | None:
        """Label outline (counts per role); ``None`` for an unknown concept."""
        result = await self._post("/describe", {"concept": concept})
        return decode(ConceptDescription | None, result)  # type: ignore[no-any-return]

    async def explore(
        self,
        origins: str | Sequence[str],
        *,
        max_depth: int | None = None,
        limit: int | None = None,
        after: ExploreCursor | None = None,
        since: int | None = None,
        until: int | None = None,
    ) -> ExplorePage:
        """Exhaustive hop-annotated walk (truncation keeps the nearest).

        ``after`` resumes past the previous page's last recollection;
        ``total`` stays constant across pages.

        ``since``/``until`` (epoch seconds, half-open ``[since, until)``)
        window the graph by assertion time: only facts an in-window-dated
        source attests, weights re-derived from those attributions alone
        (ADR 0011). ``until`` alone reads as-of.
        """
        body = drop_none(
            {
                "origins": [origins] if isinstance(origins, str) else list(origins),
                "max_depth": max_depth,
                "limit": limit,
                "after": after,
                "since": since,
                "until": until,
            }
        )
        result = await self._post("/explore", body)
        return decode(ExplorePage, result)  # type: ignore[no-any-return]

    async def paths(
        self,
        origins: str | Sequence[str],
        targets: str | Sequence[str],
        *,
        max_depth: int | None = None,
        limit: int | None = None,
    ) -> PathsPage:
        """Every simple path from an origin to a target, shortest first.

        Each trail carries the whole concept ``path`` plus its
        associations in walk order; ``capped`` means enumeration hit the
        server's budget, so ``total`` is a lower bound.
        """
        body = drop_none(
            {
                "origins": [origins] if isinstance(origins, str) else list(origins),
                "targets": [targets] if isinstance(targets, str) else list(targets),
                "max_depth": max_depth,
                "limit": limit,
            }
        )
        result = await self._post("/paths", body)
        return decode(PathsPage, result)  # type: ignore[no-any-return]

    async def activate(
        self,
        origins: str | Sequence[str],
        *,
        decay: float | None = None,
        limit: int | None = None,
        since: int | None = None,
        until: int | None = None,
    ) -> ActivationPage:
        """Spreading activation from origins, strongest first.

        ``since``/``until`` (epoch seconds, half-open ``[since, until)``)
        window the graph by assertion time: only facts an in-window-dated
        source attests, weights re-derived from those attributions alone
        (ADR 0011). ``until`` alone reads as-of.
        """
        body = drop_none(
            {
                "origins": [origins] if isinstance(origins, str) else list(origins),
                "decay": decay,
                "limit": limit,
                "since": since,
                "until": until,
            }
        )
        result = await self._post("/activate", body)
        return decode(ActivationPage, result)  # type: ignore[no-any-return]

    async def unreachable_from(
        self,
        origins: str | Sequence[str],
        *,
        limit: int | None = None,
        after: MatchCursor | None = None,
    ) -> MatchPage:
        """Coverage audit: associations not reachable from the origins.

        ``after`` resumes past the previous page's last match; ``total``
        stays constant across pages.
        """
        body = drop_none(
            {
                "origins": [origins] if isinstance(origins, str) else list(origins),
                "limit": limit,
                "after": after,
            }
        )
        result = await self._post("/unreachable_from", body)
        return decode(MatchPage, result)  # type: ignore[no-any-return]

    async def changes(
        self,
        *,
        since: str | None = None,
        limit: int | None = None,
    ) -> ChangesPage:
        """One page of the change feed: content-change events after the
        opaque cursor ``since``.

        Omit ``since`` to start tailing — an empty page whose ``next``
        is the position to poll from, the bootstrap right after a full
        sync. A lost position (server restart, delete-and-recreate, or
        falling further behind than the feed retains) raises the
        server's 410 ``stale_cursor`` refusal: run a full resync, then
        tail again from a fresh cursor.
        """
        result = await self._client._request_json(
            "GET",
            self._path + "/changes",
            params=drop_none({"since": since, "limit": limit}),
        )
        return decode(ChangesPage, result)  # type: ignore[no-any-return]

    async def list_labels(
        self,
        *,
        limit: int | None = None,
        after: str | None = None,
        prefix: str | None = None,
    ) -> LabelPage:
        """One page of the relation vocabulary (canonical labels only).

        ``prefix`` narrows to labels starting with that text; unlike
        ``after``, it counts toward ``total``.
        """
        result = await self._client._request_json(
            "GET",
            self._path + "/labels",
            params=drop_none({"limit": limit, "after": after, "prefix": prefix}),
        )
        return decode(LabelPage, result)  # type: ignore[no-any-return]

    async def iter_labels(
        self, *, limit: int | None = None, prefix: str | None = None
    ) -> AsyncIterator[str]:
        after: str | None = None
        while True:
            page = await self.list_labels(limit=limit, after=after, prefix=prefix)
            if not page.labels:
                return
            for label in page.labels:
                yield label
            # A short page is not the last one: a concurrent delete can
            # shorten it while later rows remain, so page until an empty page.
            after = page.labels[-1]

    async def get_schema(self) -> SchemaDocument:
        """The ``context``'s schema document (ADR 0009 §5) — the entity
        types and relation domain/range constraints
        `POST /contexts/{name}/schema/audit`, `taguru extract
        --schema`, and both LangChain ingesters read.

        Raises ``NotFoundError`` with ``code == "no_schema"`` when the
        ``context`` exists but has no schema installed, or ``code ==
        "no_context"`` when the ``context`` itself does not exist — inspect
        the error's ``code`` to tell the two apart without a second
        request.
        """
        result = await self._client._request_json("GET", self._path + "/schema")
        return decode(SchemaDocument, result)  # type: ignore[no-any-return]

    async def put_schema(self, document: SchemaDocument | Mapping[str, Any]) -> SchemaDocument:
        """Install (or replace) the ``context``'s schema document; returns it
        as installed (ADR 0009 §5).

        Refuses (400) a document whose ``relations`` declare the reserved
        ``schema:type`` label, and refuses to install over a persisted
        label alias resolving to it — rename the alias first (§6.3).
        Installing changes what ``strict`` refuses from this point on;
        dry-run a candidate with ``validate_schema`` before flipping.
        """
        # An unset ``version`` is omitted, never sent as null: absent means
        # the server's own revision, while null is refused.
        body = (
            drop_none(asdict(document)) if isinstance(document, SchemaDocument) else dict(document)
        )
        result = await self._client._request_json("PUT", self._path + "/schema", json_body=body)
        return decode(SchemaDocument, result)  # type: ignore[no-any-return]

    async def audit_schema(
        self, *, limit: int | None = None, after: MatchCursor | None = None
    ) -> SchemaAudit:
        """Judge every live association against the installed document
        (ADR 0009 §10) — the pre-existing violations ``strict`` can never
        surface on its own, since a write entrance only judges a write as
        it happens. Candidates for review, not verdicts; nothing is
        auto-fixed.

        ``after`` resumes past the previous page's last violation;
        ``total`` stays constant across pages. Raises ``NotFoundError``
        when the ``context`` has no schema installed (404 ``no_schema``).
        """
        body = drop_none({"limit": limit, "after": after})
        result = await self._post("/schema/audit", body)
        return decode(SchemaAudit, result)  # type: ignore[no-any-return]

    async def validate_schema(
        self,
        document: SchemaDocument | Mapping[str, Any],
        *,
        limit: int | None = None,
        after: MatchCursor | None = None,
    ) -> SchemaAudit:
        """The same judgment as ``audit_schema``, but over a PROPOSED
        document that is never persisted — the pre-flight to run before a
        ``strict`` flip (ADR 0009 §10). Works identically whether the
        ``context`` already has a schema or none at all.
        """
        doc = (
            drop_none(asdict(document)) if isinstance(document, SchemaDocument) else dict(document)
        )
        body = drop_none({"document": doc, "limit": limit, "after": after})
        result = await self._post("/schema/validate", body)
        return decode(SchemaAudit, result)  # type: ignore[no-any-return]

    # -- graph writes ---------------------------------------------------------

    async def add_associations(self, associations: Sequence[AssocOp]) -> AddAssociationsResult:
        """Assert a batch of associations.

        Returns the applied count plus, for a ``context`` whose schema runs in
        ``warn`` mode, the schema violations the write raised anyway
        (ADR 0009 §8.3) — check ``result.issues`` where a ``strict``
        ``context`` would have raised. Weight ACCUMULATES on re-assertion, so
        this call is never blindly retried after an ambiguous transport
        failure. Server cap: 10,000 per request (use
        ``add_associations_batched`` to send it in batches).
        """
        result, issues, schema_violations = await self._post_full(
            "/associations", list(associations), retry=RetryClass.UNSAFE_ON_AMBIGUOUS
        )
        return AddAssociationsResult(
            applied=int(result), issues=issues, schema_violations=schema_violations
        )

    async def add_associations_batched(
        self,
        associations: Sequence[AssocOp],
        *,
        batch_size: int = MAX_OPS_PER_REQUEST,
        max_batch_bytes: int = MAX_BATCH_BYTES,
    ) -> BatchApplyResult:
        """``add_associations`` in batches, for arbitrarily many associations.

        Batches are independent requests: a failure mid-way leaves earlier
        batches applied (that is why this is a separate, opt-in method).
        ``issues``/``schema_violations`` aggregate every batch's warn-mode
        carrier, in batch order.
        """
        applied = 0
        batches = 0
        issues: list[Issue] = []
        schema_violations = 0
        for batch in batch_associations(list(associations), batch_size, max_batch_bytes):
            outcome = await self.add_associations(batch)
            applied += outcome.applied
            issues.extend(outcome.issues)
            schema_violations += outcome.schema_violations
            batches += 1
        return BatchApplyResult(
            applied=applied,
            batches=batches,
            issues=issues,
            schema_violations=schema_violations,
        )

    async def retract_association(
        self, subject: str, label: str, object: str
    ) -> RetractAssociationOutcome:
        """Withdraw one (subject, label, object) association outright.

        Every source's contribution to that one edge goes — where
        ``retract_source`` withdraws a whole document's. Names resolve
        through aliases; ``retracted=False`` means the triple named no
        live edge and nothing changed. The surgical correction for a
        fact that should never have been asserted; a fact that is merely
        CONTESTED wants a negative-weight assertion instead.
        """
        body = {"subject": subject, "label": label, "object": object}
        # The edge row survives at weight 0, so a phantom retry after an
        # ambiguous transport failure answers ``retracted=False`` — "nothing
        # changed" — for a retraction the first attempt already applied.
        result = await self._post(
            "/associations/retract", body, retry=RetryClass.UNSAFE_ON_AMBIGUOUS
        )
        return decode(RetractAssociationOutcome, result)  # type: ignore[no-any-return]

    # -- passages / sources ----------------------------------------------------

    async def store_passages(
        self,
        passages: Mapping[str, str],
        *,
        questions: Mapping[str, Sequence[QuestionSpec]] | None = None,
        sections: Mapping[str, Sequence[SectionSpec]] | None = None,
        locators: Mapping[str, Sequence[LocatorSpec]] | None = None,
        tags: Mapping[str, Sequence[str]] | None = None,
        dates: Mapping[str, int] | None = None,
    ) -> StoredPassages:
        """Register source-id → full-text passages (replaces per source).

        Store the document as-is: the server splits paragraphs on blank
        lines. ``questions``/``sections`` attach per-paragraph doc2query
        questions and section labels. ``locators`` attaches typed
        citation locators (ADR 0007 §7 — a page/slide/sheet/table
        position), independent of ``sections``: unlike a section, a
        locator does not extend to the next paragraph. ``tags`` and
        ``dates`` (epoch seconds, the document's own time) attach
        per-source metadata that ``search_passages`` can then filter on;
        the server stamps ``stored_at`` itself. Storage replaces per
        source wholesale, metadata included.
        """
        body: dict[str, Any] = {"passages": dict(passages)}
        if questions is not None:
            body["questions"] = {key: list(value) for key, value in questions.items()}
        if sections is not None:
            body["sections"] = {key: list(value) for key, value in sections.items()}
        if locators is not None:
            body["locators"] = {key: list(value) for key, value in locators.items()}
        if tags is not None:
            body["tags"] = {key: list(value) for key, value in tags.items()}
        if dates is not None:
            body["dates"] = dict(dates)
        result = await self._post("/sources", body)
        return decode(StoredPassages, result)  # type: ignore[no-any-return]

    async def lookup_passages(self, source_ids: Sequence[str]) -> PassageLookup:
        """Fetch whole passages by source id."""
        result = await self._post("/sources/lookup", {"source_ids": list(source_ids)})
        return decode(PassageLookup, result)  # type: ignore[no-any-return]

    async def search_passages(
        self,
        query: str,
        *,
        limit: int | None = None,
        semantic_floor: float | None = None,
        tags: Sequence[str] | None = None,
        since: int | None = None,
        until: int | None = None,
    ) -> PassagePage:
        """Paragraph search (BM25 fused with embeddings where configured).

        Phrase the query as an answer, not a question — a plausible
        declarative sentence lands nearer the text you hope to find.
        ``semantic_floor`` overrides the vector lane's cosine floor for this
        call — over the ``context`` setting, over the server default (it floors
        only that lane; BM25-only hits still return). ``tags`` (any-of) and
        the half-open ``[since, until)`` epoch-second window over each
        source's ``date ?? stored_at`` pre-filter which sources may answer,
        before either lane runs — a source without the respective metadata
        never matches, and the plan's ``filter`` block reports how many
        sources were eligible. The page's ``plan`` says whether the
        semantic lane actually ran — and why not, when it did not — see
        :class:`SearchPlan`.
        """
        body = drop_none(
            {
                "query": query,
                "limit": limit,
                "semantic_floor": semantic_floor,
                "tags": list(tags) if tags is not None else None,
                "since": since,
                "until": until,
            }
        )
        result = await self._post("/sources/search", body)
        return decode(PassagePage, result)  # type: ignore[no-any-return]

    async def search_communities(
        self,
        query: str,
        *,
        limit: int | None = None,
        semantic_floor: float | None = None,
        derived_id: str | None = None,
    ) -> CommunityPage:
        """Global search over this ``context``'s community-summary artifact
        (built offline by ``taguru communities``) — corpus-overview
        questions passage search answers poorly. Hits are ranked LLM
        summaries of densely connected concept clusters, each with its
        hierarchy level, member concepts, and sizes; the page's ``stale``
        flag means the source graph moved since derivation. ``derived_id``
        is the artifact ``context``'s id when it was built with ``--into``
        (default: the id derived from this ``context``'s own). A missing artifact raises with
        the build command in the message — it is not an empty result.
        """
        body = drop_none(
            {
                "query": query,
                "limit": limit,
                "semantic_floor": semantic_floor,
                "derived_id": derived_id,
            }
        )
        result = await self._post("/communities/search", body)
        return decode(CommunityPage, result)  # type: ignore[no-any-return]

    async def analyze_communities(self) -> str:
        """Community detection on the live graph (NDJSON text: a header
        line, then one line per community, leaves first).

        Compute-heavy (heavy-ops gated) — most callers want
        :meth:`search_communities` instead, which serves a pre-built
        summary artifact. This is the derivation half ``taguru
        communities`` itself orchestrates.
        """
        response = await self._client._send("GET", self._path + "/communities")
        return response.text

    async def explain_search_passages(
        self,
        query: str,
        source_id: str,
        *,
        paragraph: int | None = None,
        limit: int | None = None,
        semantic_floor: float | None = None,
        tags: Sequence[str] | None = None,
        since: int | None = None,
        until: int | None = None,
    ) -> SearchExplanation:
        """Why ``source_id`` did (or didn't) appear for ``query``. ``paragraph``
        (0-based) picks which of the source's paragraphs to account for;
        omitted means its best showing. Pass the ``semantic_floor`` — and
        the ``tags``/``since``/``until`` filter — of the search call being
        explained, or the explanation accounts for a call nobody made (a
        source the filter excludes verdicts ``filtered_out``). A diagnosed
        miss is a 200, not an error."""
        body = drop_none(
            {
                "query": query,
                "source_id": source_id,
                "paragraph": paragraph,
                "limit": limit,
                "semantic_floor": semantic_floor,
                "tags": list(tags) if tags is not None else None,
                "since": since,
                "until": until,
            }
        )
        result = await self._post("/sources/search/explain", body)
        return decode(SearchExplanation, result)  # type: ignore[no-any-return]

    async def retract_source(self, source_id: str, *, dry_run: bool = False) -> RetractOutcome:
        """Withdraw one source's contributions (diff sync before re-ingest).

        ``dry_run=True`` previews the same ``{associations_touched,
        passage_removed}`` with nothing written. Full erasure — the
        withdrawn bytes physically off disk — is retract, then
        :meth:`compact`.
        """
        result = await self._client._request_json(
            "POST",
            self._path + "/sources/retract",
            params=drop_none({"dry_run": True if dry_run else None}),
            json_body={"source_id": source_id},
            # A phantom retry of an applied retraction reports
            # ``associations_touched=0`` — "nothing to withdraw" — so an
            # ambiguous failure is not retried; a dry run writes nothing,
            # so its repeat reports the same preview.
            retry=RetryClass.SAFE if dry_run else RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return decode(RetractOutcome, result)  # type: ignore[no-any-return]

    async def list_sources(
        self,
        *,
        limit: int | None = None,
        after: str | None = None,
        prefix: str | None = None,
    ) -> SourcePage:
        result = await self._client._request_json(
            "GET",
            self._path + "/sources",
            params=drop_none({"limit": limit, "after": after, "prefix": prefix}),
        )
        return decode(SourcePage, result)  # type: ignore[no-any-return]

    async def iter_sources(
        self, *, limit: int | None = None, prefix: str | None = None
    ) -> AsyncIterator[str]:
        after: str | None = None
        while True:
            page = await self.list_sources(limit=limit, after=after, prefix=prefix)
            if not page.entries:
                return
            for entry in page.entries:
                yield entry.id
            # A short page is not the last one: a concurrent delete can
            # shorten it while later rows remain, so page until an empty page.
            after = page.entries[-1].id

    async def cite_passage(self, source_id: str, paragraph: int) -> Citation:
        """One verbatim paragraph by source id and paragraph locator."""
        result = await self._post("/citations", {"source_id": source_id, "paragraph": paragraph})
        return decode(Citation, result)  # type: ignore[no-any-return]

    # -- annotations -------------------------------------------------------------

    async def annotate_passage(
        self, source_id: str, body: str, *, paragraph: int | None = None
    ) -> Annotation:
        """Leave a note on a stored source without changing it (#1208).

        ``paragraph`` (0-based) pins the note to one paragraph; without it
        the note covers the whole source. Citations, search hits,
        lookups, ``retrieve`` and ``assemble_evidence`` show the note
        beside the text, and it reads back ``stale=True`` once that text
        changes. Notes cannot be edited: delete one and write another.
        """
        # No idempotency key: a phantom retry after an ambiguous transport
        # failure would leave the same note twice.
        result = await self._post(
            "/annotations",
            drop_none({"source_id": source_id, "paragraph": paragraph, "body": body}),
            retry=RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return decode(Annotation, result)  # type: ignore[no-any-return]

    async def list_annotations(self, source_id: str) -> AnnotationList:
        """Every note on one source, paragraph and whole-source alike, oldest first."""
        result = await self._client._request_json(
            "GET", self._path + "/annotations", params={"source_id": source_id}
        )
        return decode(AnnotationList, result)  # type: ignore[no-any-return]

    async def delete_annotation(self, annotation_id: str) -> DeleteAnnotationOutcome:
        """Delete one note by id; ``deleted=False`` means no note had that id."""
        # A phantom retry of an applied delete answers ``deleted=False``, so
        # an ambiguous failure is not retried.
        result = await self._post(
            "/annotations/delete",
            {"annotation_id": annotation_id},
            retry=RetryClass.UNSAFE_ON_AMBIGUOUS,
        )
        return decode(DeleteAnnotationOutcome, result)  # type: ignore[no-any-return]

    # -- aliases -----------------------------------------------------------------

    async def get_aliases(
        self,
        *,
        limit: int | None = None,
        after: str | None = None,
        prefix: str | None = None,
    ) -> AliasPage:
        """One alias page; the cursor spans both namespaces (concepts first),
        so ``after`` takes ``"concept:<alias>"`` or ``"label:<alias>"``.

        ``prefix`` narrows to aliases (either namespace) starting with
        that text; unlike ``after``, it counts toward ``total``.
        """
        result = await self._client._request_json(
            "GET",
            self._path + "/aliases",
            params=drop_none({"limit": limit, "after": after, "prefix": prefix}),
        )
        return decode(AliasPage, result)  # type: ignore[no-any-return]

    async def iter_aliases(
        self, *, limit: int | None = None, prefix: str | None = None
    ) -> AsyncIterator[AliasEntry]:
        """Walk both alias namespaces as a flat stream of entries."""
        after: str | None = None
        while True:
            page = await self.get_aliases(limit=limit, after=after, prefix=prefix)
            count = len(page.concepts) + len(page.labels)
            if count == 0:
                return
            last = after
            for alias, canonical in page.concepts.items():
                yield AliasEntry(namespace="concept", alias=alias, canonical=canonical)
                last = f"concept:{alias}"
            for alias, canonical in page.labels.items():
                yield AliasEntry(namespace="label", alias=alias, canonical=canonical)
                last = f"label:{alias}"
            # A short page is not the last one: a concurrent delete can
            # shorten it while later rows remain, so page until an empty page.
            after = last

    async def add_aliases(
        self,
        *,
        concepts: Mapping[str, str] | None = None,
        labels: Mapping[str, str] | None = None,
    ) -> int:
        """Register alias → canonical spellings; returns the applied count.

        Aliases are entry-only: results always carry the canonical spelling.
        Re-registering an identical pair succeeds as a no-op (verified against
        the server), so this call is retry-safe.
        """
        body = {"concepts": dict(concepts or {}), "labels": dict(labels or {})}
        result = await self._post("/aliases", body)
        return int(result)

    async def remove_aliases(
        self,
        *,
        concepts: Sequence[str] | None = None,
        labels: Sequence[str] | None = None,
    ) -> int:
        """Withdraw alias spellings (canonical names are refused)."""
        body = {"concepts": list(concepts or []), "labels": list(labels or [])}
        result = await self._client._request_json("DELETE", self._path + "/aliases", json_body=body)
        return int(result)

    # -- maintenance ---------------------------------------------------------------

    async def audit_vocabulary(
        self, *, dice_floor: float | None = None, cosine_floor: float | None = None
    ) -> VocabularyAudit:
        """Spelling/synonym fork candidates — candidates, not verdicts."""
        body = drop_none({"dice_floor": dice_floor, "cosine_floor": cosine_floor})
        result = await self._post("/vocabulary/audit", body)
        return decode(VocabularyAudit, result)  # type: ignore[no-any-return]

    async def audit_drift(
        self,
        *,
        unsourced_floor: float | None = None,
        limit: int | None = None,
        after: MatchCursor | None = None,
        include_twins: bool = False,
        dice_floor: float | None = None,
        cosine_floor: float | None = None,
    ) -> DriftAudit:
        """Graph-vs-archive drift audit: unsourced weight (worst-first,
        paginated) and dead-canonical aliases, always; vocabulary fork
        candidates too when ``include_twins`` is set.

        ``after`` resumes past the previous page's last unsourced match;
        ``total`` stays constant across pages.
        """
        body = drop_none(
            {
                "unsourced_floor": unsourced_floor,
                "limit": limit,
                "after": after,
                "include_twins": include_twins,
                "dice_floor": dice_floor,
                "cosine_floor": cosine_floor,
            }
        )
        result = await self._post("/drift/audit", body)
        return decode(DriftAudit, result)  # type: ignore[no-any-return]

    async def audit_consolidation(
        self,
        checks: Sequence[str],
        *,
        limit: int | None = None,
        after: Mapping[str, str] | None = None,
        evidence_cap: int | None = None,
        dice_floor: float | None = None,
        cosine_floor: float | None = None,
        floor_secs: int | None = None,
    ) -> dict[str, Any]:
        """Merge / contradiction / staleness candidates (ADR 0012).

        ``checks`` (required, non-empty) selects which checks run; every
        candidate carries a ``fingerprint`` over its own evidence —
        judge once per fingerprint, reuse the judgment until it moves.
        Candidates, never verdicts: apply through ordinary writes.
        The response is served as parsed JSON in the endpoint's own
        shape.

        Each section is its ranked first ``limit`` candidates beside its
        exact ``total``. ``after`` walks EVERY candidate of a check
        instead: map the check's name to ``""`` to start, then to the
        ``fingerprint`` of the last candidate received, until ``total``
        candidates are held. A walked check answers in ascending
        fingerprint order, not ranked.
        """
        body = drop_none(
            {
                "checks": list(checks),
                "limit": limit,
                "after": dict(after) if after is not None else None,
                "evidence_cap": evidence_cap,
                "dice_floor": dice_floor,
                "cosine_floor": cosine_floor,
                "floor_secs": floor_secs,
            }
        )
        result = await self._post("/consolidation/audit", body)
        return result  # type: ignore[no-any-return]

    async def refresh_embeddings(self) -> RefreshOutcome:
        """Re-embed new/changed glosses (diff-only, idempotent).

        Raises ``EmbeddingUnavailableError`` (501) when the server has no
        provider configured.
        """
        result = await self._post("/embeddings/refresh")
        return decode(RefreshOutcome, result)  # type: ignore[no-any-return]

    async def embeddings_status(self) -> EmbeddingsStatus:
        """The embedding identity: the provider configured now beside
        the (model, width) each vector sidecar was actually built with.

        ``provider_model`` is ``None`` when embeddings are off; a
        missing lane means nothing of that kind has been embedded yet
        (the two models disagreeing means a refresh is needed).
        """
        result = await self._client._request_json("GET", self._path + "/embeddings")
        return decode(EmbeddingsStatus, result)  # type: ignore[no-any-return]

    async def compact(self) -> CompactOutcome:
        """Rebuild the image without dead records (admin role)."""
        result = await self._post("/compact")
        return decode(CompactOutcome, result)  # type: ignore[no-any-return]

    # -- promotion -----------------------------------------------------------------

    async def promote(
        self,
        into: str,
        source_ids: Sequence[str],
        *,
        audit: bool | None = None,
        dry_run: bool = False,
    ) -> PromoteOutcome:
        """Move named scratch sources whole into the established
        ``context`` ``into`` (ADR 0018) — the export/import round trip in
        one call, without re-extraction. ``into`` is the destination's
        id (the ``id`` of its directory row), not its name (#965).

        Each source moves whole (passage, date, tags, only its own
        share of every edge's weight); source ids survive, and
        applying is per-source retract-then-apply — re-promoting is
        idempotent. ``into`` must already exist (never created here).
        A named source missing from this (scratch) ``context`` refuses the
        WHOLE request. ``audit`` omitted means ``True``: after a real
        apply, the destination gets the default consolidation audit
        (all three checks) riding back as candidates, never applied.
        ``dry_run=True`` previews the same ``batches`` shape and
        writes nothing.
        """
        result = await self._client._request_json(
            "POST",
            self._path + "/promote",
            params=drop_none({"dry_run": True if dry_run else None}),
            json_body=drop_none({"into": into, "source_ids": list(source_ids), "audit": audit}),
        )
        return decode(PromoteOutcome, result)  # type: ignore[no-any-return]

    # -- export ------------------------------------------------------------------------

    async def export(self) -> str:
        """The ``context`` as an import source stream (NDJSON text)."""
        response = await self._client._send("GET", self._path + "/export")
        return response.text

    async def export_stream(self) -> AsyncGenerator[bytes, None]:
        """Stream the export body without buffering it whole (no retry)."""
        # The one call site that reaches the network without going
        # through `_send` (ADR 0005 §3.8) — a source-stream export can be a
        # client's only call, so the compatibility preflight has to run
        # here explicitly too.
        await self._client._ensure_contract()
        url = self._client._base_url + self._path + "/export"
        headers = dict(self._client._headers)
        _tracing.inject_headers(headers)
        try:
            async with self._client._http.stream(
                "GET", url, headers=headers, follow_redirects=False
            ) as response:
                if response.status_code >= 300:
                    await response.aread()
                    raise_for_response(response)
                async for chunk in response.aiter_bytes():
                    yield chunk
        except httpx.HTTPError as exc:
            # Bypasses `_send_core` (see above), so it must wrap connection
            # and mid-stream failures the same way that one does — otherwise
            # a raw httpx exception escapes `except TaguruError` here alone.
            raise TransportError(str(exc) or type(exc).__name__) from exc

    async def export_to_file(self, path: str | Path) -> None:
        """Stream the export straight to a file, atomically.

        Written to a sibling temp file and renamed into place, so a failed
        or interrupted export never leaves a truncated file at ``path``.
        """
        target = Path(path)
        # `mkstemp`, `unlink`, and `replace` are blocking filesystem calls
        # like `handle.write` below — route them the same way, or a slow
        # disk stalls the event loop even though writes look non-blocking.
        fd, tmp_name = await run_blocking(
            functools.partial(
                tempfile.mkstemp, dir=target.parent, prefix=f".{target.name}.", suffix=".tmp"
            )
        )
        tmp = Path(tmp_name)
        stream = self.export_stream()
        try:
            with os.fdopen(fd, "wb") as handle:
                async for chunk in stream:
                    await run_blocking(handle.write, chunk)
        except BaseException:
            await run_blocking(functools.partial(tmp.unlink, missing_ok=True))
            raise
        finally:
            await stream.aclose()
        await run_blocking(tmp.replace, target)

    # -- evidence assembly ---------------------------------------------------------------

    async def assemble_evidence(
        self,
        origins: str | Sequence[str],
        *,
        labels: str | Sequence[str] | None = None,
        dice_floor: float | None = None,
        semantic_floor: float | None = None,
        resolve_limit: int | None = None,
        activate_decay: float | None = None,
        activate_limit: int | None = None,
        text_fallback_query: str | None = None,
        search_limit: int | None = None,
        include_communities: bool | None = None,
        budget: BudgetRequest | None = None,
        rerank: RerankRequest | None = None,
    ) -> EvidencePackage:
        """Server-side evidence assembly (#216, ADR 0006): the same five
        lanes ``retrieve`` composes client-side — resolve, query (only
        when ``labels`` pins the facets), activate, search passages, and
        optionally search community summaries — fused, deduplicated, and
        selected within an explicit byte/token/item budget in one round
        trip.

        Unlike ``retrieve``, this is opt-in per call and never mutates
        default behavior: omitting ``budget``/``rerank`` still returns a
        deterministic package under the server's own defaults (40 items /
        65536 bytes / 4000 tokens), and a configured reranker that fails
        degrades to that same deterministic order rather than raising —
        see ``EvidencePackage.plan.reranker``.
        """
        body = drop_none(
            {
                "origins": [origins] if isinstance(origins, str) else list(origins),
                "labels": (
                    None
                    if labels is None
                    else ([labels] if isinstance(labels, str) else list(labels))
                ),
                "dice_floor": dice_floor,
                "semantic_floor": semantic_floor,
                "resolve_limit": resolve_limit,
                "activate_decay": activate_decay,
                "activate_limit": activate_limit,
                "text_fallback_query": text_fallback_query,
                "search_limit": search_limit,
                "include_communities": include_communities,
                "budget": budget,
                "rerank": rerank,
            }
        )
        result = await self._post("/evidence", body)
        return decode(EvidencePackage, result)  # type: ignore[no-any-return]

    # -- high-level retrieval loop -------------------------------------------------------

    async def retrieve(
        self,
        origins: str | Sequence[str],
        *,
        labels: str | Sequence[str] | None = None,
        dice_floor: float | None = None,
        semantic_floor: float | None = None,
        resolve_limit: int | None = None,
        auto_pick: bool = True,
        activate_decay: float | None = None,
        activate_limit: int | None = None,
        describe_first: bool = True,
        fetch_citations: bool = True,
        text_fallback_query: str | None = None,
        text_fallback_only_if_empty: bool = True,
        search_limit: int | None = None,
    ) -> RetrievalResult:
        """The documented retrieval loop as one call.

        resolve each cue → (describe) → activate (and ``query`` when
        ``labels`` pins the facets) → batch citations for every located
        attribution → optional text-lane fallback.

        The cues must already be extracted entity names — decomposing a
        question, judging lookalikes, and phrasing a declarative
        ``text_fallback_query`` are the calling LLM's job. Every resolve
        candidate (gloss included) is returned so an auto-picked anchor is
        never hidden.
        """
        cues = [origins] if isinstance(origins, str) else list(origins)
        with _tracing.span(_tracing.ROOT_SPAN) as root:
            root.count(_tracing.ATTR_ORIGIN_COUNT, len(cues))
            resolved: dict[str, list[TieredResolution]] = {}
            anchors: list[str] = []
            with _tracing.span(_tracing.SPAN_RESOLVE):
                for cue in cues:
                    candidates = await self.resolve(
                        cue,
                        dice_floor=dice_floor,
                        semantic_floor=semantic_floor,
                        limit=resolve_limit,
                    )
                    resolved[cue] = candidates
                    picked = (
                        candidates[0].name
                        if (auto_pick and candidates)
                        else (None if auto_pick else cue)
                    )
                    if picked is not None and picked not in anchors:
                        anchors.append(picked)
            root.count(_tracing.ATTR_ANCHOR_COUNT, len(anchors))

            outline: dict[str, ConceptDescription | None] = {}
            activations: list[Activation] = []
            associations: list[Association] = []
            seen_triples: set[tuple[str, str, str]] = set()
            if anchors:
                if describe_first:
                    with _tracing.span(_tracing.SPAN_DESCRIBE):
                        for anchor in anchors:
                            outline[anchor] = await self.describe(anchor)
                else:
                    root.skip("describe_disabled")

                if labels is not None:
                    with _tracing.span(_tracing.SPAN_QUERY):
                        matched = await self.query(subject=anchors, label=labels)
                        for match in matched.matches:
                            triple = (match.subject, match.label, match.object)
                            if triple not in seen_triples:
                                seen_triples.add(triple)
                                associations.append(match)
                else:
                    root.skip("labels_absent")

                with _tracing.span(_tracing.SPAN_ACTIVATE):
                    page = await self.activate(anchors, decay=activate_decay, limit=activate_limit)
                    activations = page.matches
                    for activation in activations:
                        triple = (
                            activation.association.subject,
                            activation.association.label,
                            activation.association.object,
                        )
                        if triple not in seen_triples:
                            seen_triples.add(triple)
                            associations.append(activation.association)
            else:
                root.skip("no_anchors")
            root.count(_tracing.ATTR_ASSOCIATION_COUNT, len(associations))
            root.count(_tracing.ATTR_ACTIVATION_COUNT, len(activations))

            citations: dict[tuple[str, int], Citation] = {}
            if fetch_citations:
                missing = 0
                with _tracing.span(_tracing.SPAN_CITATIONS) as citations_span:
                    wanted: list[tuple[str, int]] = []
                    for association in associations:
                        for attribution in association.attributions:
                            if attribution.paragraph is None:
                                continue
                            key = (attribution.source_id, attribution.paragraph)
                            if key not in citations and key not in wanted:
                                wanted.append(key)
                    for source, paragraph in wanted:
                        try:
                            citations[(source, paragraph)] = await self.cite_passage(
                                source, paragraph
                            )
                        except NotFoundError:
                            # The locator points at a passage that was never
                            # stored (or was retracted) — the graph fact
                            # itself still stands.
                            missing += 1
                            continue
                    citations_span.citation_missing(missing)
            else:
                root.skip("citations_disabled")
            root.count(_tracing.ATTR_CITATION_RETURNED, len(citations))

            passage_hits: list[PassageHit] = []
            search_plan: SearchPlan | None = None
            if text_fallback_query is not None and (
                not text_fallback_only_if_empty or not associations
            ):
                root.flag(_tracing.ATTR_FALLBACK_RAN, True)
                with _tracing.span(_tracing.SPAN_PASSAGE_FALLBACK):
                    fallback = await self.search_passages(text_fallback_query, limit=search_limit)
                    passage_hits = fallback.hits
                    search_plan = fallback.plan
            else:
                root.flag(_tracing.ATTR_FALLBACK_RAN, False)
                if text_fallback_query is None:
                    root.skip("fallback_not_requested")
                else:
                    root.skip("fallback_suppressed")
            root.count(_tracing.ATTR_PASSAGE_HIT_COUNT, len(passage_hits))

            return RetrievalResult(
                resolved=resolved,
                outline=outline,
                associations=associations,
                activations=activations,
                citations=citations,
                passage_hits=passage_hits,
                search_plan=search_plan,
            )
