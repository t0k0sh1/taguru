"""Transport-independent pieces shared by the sync and async clients."""

from __future__ import annotations

import asyncio
import json
import math
from collections.abc import Awaitable, Callable, Iterator, Mapping
from dataclasses import dataclass
from typing import Any, NoReturn

import httpx

from ._decode import decode
from ._errors import TaguruError, error_for_status
from ._models import (
    GroupImportOutcome,
    ImportOutcome,
    ImportResult,
    Issue,
    SchemaImportOutcome,
)
from ._retry import parse_retry_after
from ._types import AssocOp

DEFAULT_BASE_URL = "http://127.0.0.1:8248"
ENV_URL = "TAGURU_URL"
ENV_TOKEN = "TAGURU_API_TOKEN"
# Matches the server's own TAGURU_REQUEST_TIMEOUT_SECS default; raise both
# together when the server has an embedding provider configured.
DEFAULT_TIMEOUT_SECS = 30.0
# The longest wait both SDKs hold. The limit is the TypeScript SDK's: Node's
# timers take at most 2^31 - 1 milliseconds. It also keeps a wait below the
# 2^63 nanoseconds past which ``time.sleep`` and a socket timeout raise
# ``OverflowError``.
MAX_TIMER_SECS = 2_147_483
# Server-enforced caps mirrored client-side by add_associations_batched.
MAX_OPS_PER_REQUEST = 10_000
MAX_BATCH_BYTES = 8 * 1024 * 1024


def request_timeout(timeout: float | None) -> float | None:
    """The per-request budget the default ``httpx`` client is built with.

    Zero, a negative value and NaN raise ``ValueError``; a value above
    ``MAX_TIMER_SECS``, ``inf`` included, counts as ``MAX_TIMER_SECS``.
    Anything but an ``int`` or a ``float`` (``None``, an ``httpx.Timeout``)
    is outside the declared type and reaches ``httpx`` unchanged.
    """
    if not isinstance(timeout, (int, float)):
        return timeout
    if not timeout > 0:
        raise ValueError(f"timeout must be a positive number of seconds, got {timeout!r}")
    return min(timeout, MAX_TIMER_SECS)


def timer_secs(seconds: float) -> float:
    """``seconds`` as a wait both clients can sleep: at most ``MAX_TIMER_SECS``."""
    return min(seconds, MAX_TIMER_SECS)


def check_wait_options(timeout: float, interval: float) -> None:
    """Refuse the ``wait_until_ready`` options that could never end the wait
    (a NaN ``timeout``) or that no sleep takes (a negative or NaN ``interval``)."""
    if math.isnan(timeout):
        raise ValueError(f"timeout must be a number of seconds, got {timeout!r}")
    if not interval >= 0:
        raise ValueError(f"interval must be a non-negative number of seconds, got {interval!r}")


def encode_name(name: str) -> str:
    """Percent-encode one path segment (``context`` names may be any UTF-8)."""
    from urllib.parse import quote

    return quote(name, safe="")


def citation_key(source: str, paragraph: int) -> tuple[str, int]:
    """The key ``RetrievalResult.citations`` is indexed by."""
    return (source, paragraph)


def drop_none(mapping: Mapping[str, Any]) -> dict[str, Any]:
    """Omit absent optional fields instead of sending nulls."""
    return {key: value for key, value in mapping.items() if value is not None}


def dumps_compact(obj: Any) -> bytes:
    """Serialize a JSON body compactly (UTF-8, no ASCII escaping).

    Used for every JSON request so that ``batch_associations``'s byte
    accounting is exact for what actually goes on the wire.
    """
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def batch_associations(
    ops: list[AssocOp], batch_size: int, max_batch_bytes: int
) -> Iterator[list[AssocOp]]:
    """Split associations into batches by both element count and serialized body size."""
    batch: list[AssocOp] = []
    batch_bytes = 2  # "[" + "]"
    for op in ops:
        op_bytes = len(dumps_compact(op))
        added = op_bytes + (1 if batch else 0)  # separating comma
        if batch and (len(batch) >= batch_size or batch_bytes + added > max_batch_bytes):
            yield batch
            batch = []
            batch_bytes = 2
            added = op_bytes
        batch.append(op)
        batch_bytes += added
    if batch:
        yield batch


def raise_for_response(response: httpx.Response) -> NoReturn:
    """Raise the mapped error for a non-2xx response.

    The body is normally the JSON error shape (whose ``code`` rides onto the
    error); a plain-text body (e.g. a pre-JSON-413 server) still maps by
    status alone. A 3xx is refused as a redirect, its body left unparsed.
    """
    status = response.status_code
    if status < 400:
        raise refused_redirect(status, response.headers.get("location"), response.text)
    retry_after = parse_retry_after(response.headers.get("retry-after"))
    time: float | None = None
    body: object
    try:
        data = response.json()
    except ValueError:
        text = response.text
        body = text
        message = text.strip() or f"HTTP {status}"
    else:
        body = data
        code = None
        if isinstance(data, dict) and isinstance(data.get("error"), str):
            message = data["error"]
            reported = data.get("time")
            if isinstance(reported, (int, float)):
                time = float(reported)
            if isinstance(data.get("code"), str):
                code = data["code"]
        else:
            message = f"HTTP {status}"
        raise error_for_status(
            status, message, code=code, time=time, body=body, retry_after=retry_after
        )
    raise error_for_status(status, message, time=time, body=body, retry_after=retry_after)


def refused_redirect(status: int, location: str | None, body: str) -> TaguruError:
    target = f"a redirect to {location}" if location else "not a taguru response"
    return error_for_status(
        status,
        f"HTTP {status}: {target}; redirects are not followed, "
        "point base_url at the address the server itself answers on",
        body=body,
    )


def unwrap_envelope(response: httpx.Response) -> Any:
    """Extract ``result`` from the ``{"result", "status": "ok", "time"}`` envelope."""
    return unwrap_envelope_full(response)[0]


def unwrap_envelope_full(response: httpx.Response) -> tuple[Any, list[Issue], int]:
    """``unwrap_envelope`` plus the envelope's warn-mode carrier.

    Returns ``(result, issues, schema_violations)`` — the latter two are
    ADR 0009 §8.3's fields, riding *beside* ``result`` on a ``warn``-mode
    write whose associations violated the ``context``'s schema. Both are
    empty/zero on every other response (and on servers predating the
    fields), so result-only callers go through ``unwrap_envelope``.
    """
    data = _envelope(response)
    raw_issues = data.get("issues")
    issues = [decode(Issue, issue) for issue in raw_issues] if isinstance(raw_issues, list) else []
    raw_violations = data.get("schema_violations")
    violations = raw_violations if isinstance(raw_violations, int) else 0
    return data["result"], issues, violations


def unwrap_envelope_partial(response: httpx.Response) -> Any:
    """``unwrap_envelope`` for the fan-out reads a ``taguru router`` may
    answer partially (``GET /contexts``, ``/recall``, ``/query``,
    ``/sources/search``): the envelope's top-level ``unreached`` — which
    rides BESIDE ``result``, absent whenever every shard answered — is
    folded into the returned result object as its ``unreached`` key, so
    the decoded page carries it. Dropping it would make a page missing a
    dead shard's rows indistinguishable from a complete one."""
    result, unreached = unwrap_envelope_unreached(response)
    if isinstance(result, dict) and unreached:
        return {**result, "unreached": unreached}
    return result


def unwrap_envelope_unreached(response: httpx.Response) -> tuple[Any, list[Any]]:
    """``(result, unreached)`` — the envelope's ``result`` and its top-level
    ``unreached`` entries (plain dicts), ``[]`` when every shard answered or
    the server predates the field. ``unwrap_envelope_partial`` folds them
    into a result object; ``flush`` (whose result is a bare list) raises on
    them instead."""
    data = _envelope(response)
    unreached = data.get("unreached")
    return data["result"], unreached if isinstance(unreached, list) else []


def _envelope(response: httpx.Response) -> dict[str, Any]:
    """The parsed ``{"result", "status": "ok", "time", ...}`` envelope,
    or the error naming why the body is not one."""
    try:
        data = response.json()
    except ValueError as exc:
        raise TaguruError(
            "expected a JSON envelope, got a non-JSON body",
            status=response.status_code,
            body=response.text,
        ) from exc
    if isinstance(data, dict) and data.get("status") == "ok" and "result" in data:
        return data
    raise TaguruError(
        "response is not the taguru envelope shape",
        status=response.status_code,
        body=data,
    )


def normalize_import_outcomes(
    result: Any, issues: list[Issue] | None = None, schema_violations: int = 0
) -> ImportResult:
    """Normalize /import's response to :class:`ImportResult`.

    Current servers always answer ``{batches: [...], groups: [...],
    schemas: [...]}`` (``groups``/``schemas`` omitted entirely when the
    stream carried none); servers predating that change answered a bare
    outcome for a single source — both parse here, so callers never branch
    on response shape. ``issues``/``schema_violations`` are the response
    envelope's warn-mode carrier, passed through by ``import_batches``.
    """
    issues = issues if issues is not None else []
    if isinstance(result, dict) and isinstance(result.get("batches"), list):
        batches = [decode(ImportOutcome, outcome) for outcome in result["batches"]]
        groups = [decode(GroupImportOutcome, group) for group in result.get("groups", [])]
        schemas = [decode(SchemaImportOutcome, schema) for schema in result.get("schemas", [])]
        return ImportResult(
            batches=batches,
            groups=groups,
            schemas=schemas,
            issues=issues,
            schema_violations=schema_violations,
        )
    return ImportResult(
        batches=[decode(ImportOutcome, result)],
        groups=[],
        issues=issues,
        schema_violations=schema_violations,
    )


async def run_blocking(fn: Any, *args: Any) -> Any:
    """Run a blocking callable off the event loop (async client only).

    ``generate_sync.py`` rewrites this call to ``call_blocking`` for the
    sync client, which runs ``fn`` inline — it's already on a blocking
    call stack, so there's no event loop to protect.
    """
    return await asyncio.to_thread(fn, *args)


def call_blocking(fn: Any, *args: Any) -> Any:
    """Run a blocking callable inline (the sync client's half of ``run_blocking``)."""
    return fn(*args)


@dataclass
class ContractState:
    """The one-time compatibility-preflight state a client instance owns
    (ADR 0005 §3.8, §6) — shared between the sync and async clients since
    only ``run_contract_probe``'s async half needs the ``task`` field.

    ``error`` is set only when the probe confirms a disjoint
    ``http_contract`` range. A confirmed incompatibility must keep
    blocking every later call, not just the ones racing the original
    probe — ``checked`` alone can't distinguish "confirmed fine" from
    "confirmed broken," so ``error`` is what gets re-raised on every
    call after the first.
    """

    checked: bool = False
    task: asyncio.Task[None] | None = None
    error: TaguruError | None = None


async def run_contract_probe(state: ContractState, probe: Callable[[], Awaitable[None]]) -> None:
    """Run ``probe()`` at most once, sharing the in-flight call among every
    concurrent awaiter (async client only).

    A merely synchronous ``state.checked`` flag set before the first
    ``await`` is not enough: a ``gather()`` of several calls on a fresh
    client would let every caller but the first see ``checked`` already
    (falsely) settled and race straight past an unfinished compatibility
    check — reordering which request actually reaches the network first,
    and letting a real incompatibility surface on only one of them instead
    of all. Wrapping the probe in a ``Task`` lets every awaiter share the
    same pending result.

    Each awaiter waits through ``asyncio.shield``: the ``Task`` is shared,
    so a bare ``await`` would let ONE cancelled caller (an
    ``asyncio.wait_for`` timeout, say) cancel the probe out from under
    every other awaiter, failing them with a ``CancelledError`` nobody
    asked for. For the same reason the slot is cleared by the ``Task``'s
    own completion, not by whichever awaiter leaves first: a cancelled
    awaiter leaving early must not let the next caller start a second
    probe beside the one still running.

    ``generate_sync.py`` rewrites this call to ``run_contract_probe_once``
    for the sync client, which has no concurrent callers to share a probe
    with, so it just calls ``probe()`` once, synchronously, in-line.
    """
    if state.checked:
        if state.error is not None:
            raise state.error
        return
    task = state.task
    if task is None:
        task = asyncio.ensure_future(probe())
        state.task = task

        def release(_: asyncio.Future[None]) -> None:
            state.task = None

        # Registered before any awaiter's own wake-up, so the slot is
        # already clear when they resume — a TransportError-ended probe
        # (``checked`` still False) is re-run by the next call. Nothing
        # can replace the slot while it is set, so this clears its own.
        task.add_done_callback(release)
    await asyncio.shield(task)


def run_contract_probe_once(state: ContractState, probe: Callable[[], None]) -> None:
    """Sync twin of ``run_contract_probe`` — see its docstring."""
    if state.checked:
        if state.error is not None:
            raise state.error
        return
    probe()
