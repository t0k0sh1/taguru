"""A redirect in front of the server is refused, never followed."""

from __future__ import annotations

import http.server
import threading
from collections.abc import Iterator
from dataclasses import dataclass, field
from pathlib import Path

import httpx
import pytest

from taguru import AsyncTaguru, Taguru, UnexpectedStatusError, ValidationError
from taguru._shared import raise_for_response

from .conftest import async_client, ok_response, sync_client

REDIRECT_STATUSES = [301, 302, 303, 307, 308]
CONTEXT_ID = "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5"
ENVELOPE = b'{"status": "ok", "time": 0, "result": {"contexts": [], "next_after": null}}'


@dataclass
class Redirector:
    """A loopback proxy that answers every request with a redirect, and the
    server its ``Location`` names. ``base_url(status, origin)`` selects the
    status and whether the target is the proxy itself (``"same"``) or the
    second server (``"other"``); ``followed`` lists every request that
    arrived at a redirect's target."""

    proxy_port: int
    target_port: int
    followed: list[str] = field(default_factory=list)

    def base_url(self, status: int, origin: str) -> str:
        return f"http://127.0.0.1:{self.proxy_port}/{status}-{origin}"

    def location(self, origin: str, path: str) -> str:
        if origin == "same":
            return f"/followed{path}"
        return f"http://127.0.0.1:{self.target_port}/followed{path}"


@pytest.fixture(scope="module")
def running_redirector() -> Iterator[Redirector]:
    state = Redirector(0, 0)

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_args: object) -> None:
            pass

        def do_GET(self) -> None:
            self.rfile.read(int(self.headers.get("content-length") or 0))
            if self.path.startswith("/followed"):
                state.followed.append(f"{self.command} {self.path}")
                self._answer(200, ENVELOPE, {"content-type": "application/json"})
                return
            selector, _, rest = self.path.lstrip("/").partition("/")
            status, _, origin = selector.partition("-")
            self._answer(
                int(status),
                b"<html>login</html>",
                {"location": state.location(origin, "/" + rest), "content-type": "text/html"},
            )

        do_POST = do_GET

        def _answer(self, status: int, body: bytes, headers: dict[str, str]) -> None:
            self.send_response(status)
            for name, value in headers.items():
                self.send_header(name, value)
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    servers = [http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) for _ in range(2)]
    state.proxy_port, state.target_port = (server.server_port for server in servers)
    for server in servers:
        threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True).start()
    yield state
    for server in servers:
        server.shutdown()
        server.server_close()


@pytest.fixture
def redirector(running_redirector: Redirector) -> Redirector:
    running_redirector.followed.clear()
    return running_redirector


def refusal(status: int, location: str) -> str:
    return (
        f"HTTP {status}: a redirect to {location}; redirects are not followed, "
        "point base_url at the address the server itself answers on"
    )


@pytest.mark.parametrize("status", REDIRECT_STATUSES)
@pytest.mark.parametrize("origin", ["same", "other"])
@pytest.mark.parametrize("follow_redirects", [False, True])
def test_a_redirect_is_refused_for_reads_and_writes(
    redirector: Redirector, status: int, origin: str, follow_redirects: bool
) -> None:
    http_client = httpx.Client(follow_redirects=follow_redirects)
    client = Taguru(
        redirector.base_url(status, origin),
        "secret",
        headers={"x-extra": "1"},
        http_client=http_client,
    )
    with pytest.raises(UnexpectedStatusError) as read:
        client.contexts.list()
    with pytest.raises(UnexpectedStatusError) as write:
        client.context(CONTEXT_ID).store_passages({"a": "text"})
    http_client.close()

    assert read.value.status == status
    assert read.value.message == refusal(status, redirector.location(origin, "/contexts"))
    assert read.value.body == "<html>login</html>"
    assert write.value.message == refusal(
        status, redirector.location(origin, f"/contexts/{CONTEXT_ID}/sources")
    )
    assert redirector.followed == []


@pytest.mark.parametrize("status", REDIRECT_STATUSES)
@pytest.mark.parametrize("origin", ["same", "other"])
@pytest.mark.parametrize("follow_redirects", [False, True])
async def test_a_redirect_is_refused_for_reads_and_writes_async(
    redirector: Redirector, status: int, origin: str, follow_redirects: bool
) -> None:
    async with httpx.AsyncClient(follow_redirects=follow_redirects) as http_client:
        client = AsyncTaguru(
            redirector.base_url(status, origin),
            "secret",
            headers={"x-extra": "1"},
            http_client=http_client,
        )
        with pytest.raises(UnexpectedStatusError) as read:
            await client.contexts.list()
        with pytest.raises(UnexpectedStatusError) as write:
            await client.context(CONTEXT_ID).store_passages({"a": "text"})

    assert read.value.status == status
    assert read.value.message == refusal(status, redirector.location(origin, "/contexts"))
    assert write.value.message == refusal(
        status, redirector.location(origin, f"/contexts/{CONTEXT_ID}/sources")
    )
    assert redirector.followed == []


def test_raw_text_calls_refuse_a_redirect(redirector: Redirector, tmp_path: Path) -> None:
    backup = tmp_path / "backup.jsonl"
    backup.write_text("a good backup\n")
    with Taguru(redirector.base_url(302, "same")) as client:
        context = client.context(CONTEXT_ID)
        for call in (
            client.health,
            client.live,
            client.metrics,
            client.protocol,
            context.export,
            lambda: list(context.export_stream()),
            lambda: context.export_to_file(backup),
        ):
            with pytest.raises(UnexpectedStatusError) as refused:
                call()
            assert refused.value.status == 302

    assert backup.read_text() == "a good backup\n"
    assert list(tmp_path.iterdir()) == [backup]
    assert redirector.followed == []


async def test_raw_text_calls_refuse_a_redirect_async(
    redirector: Redirector, tmp_path: Path
) -> None:
    backup = tmp_path / "backup.jsonl"
    backup.write_text("a good backup\n")

    async with AsyncTaguru(redirector.base_url(302, "same")) as client:
        context = client.context(CONTEXT_ID)

        async def drain() -> None:
            async for _chunk in context.export_stream():
                pass

        for call in (
            client.health,
            client.live,
            client.metrics,
            client.protocol,
            context.export,
            drain,
            lambda: context.export_to_file(backup),
        ):
            with pytest.raises(UnexpectedStatusError) as refused:
                await call()
            assert refused.value.status == 302

    assert backup.read_text() == "a good backup\n"
    assert list(tmp_path.iterdir()) == [backup]
    assert redirector.followed == []


def test_an_export_stream_asks_the_bring_your_own_client_not_to_follow(
    redirector: Redirector,
) -> None:
    http_client = httpx.Client(follow_redirects=True)
    client = Taguru(redirector.base_url(307, "other"), http_client=http_client)
    with pytest.raises(UnexpectedStatusError):
        list(client.context(CONTEXT_ID).export_stream())
    http_client.close()
    assert redirector.followed == []


async def test_an_export_stream_asks_the_bring_your_own_client_not_to_follow_async(
    redirector: Redirector,
) -> None:
    async with httpx.AsyncClient(follow_redirects=True) as http_client:
        client = AsyncTaguru(redirector.base_url(307, "other"), http_client=http_client)
        with pytest.raises(UnexpectedStatusError):
            async for _chunk in client.context(CONTEXT_ID).export_stream():
                pass
    assert redirector.followed == []


@pytest.mark.parametrize("status", [300, 304, 399])
def test_a_3xx_without_a_location_is_refused(status: int) -> None:
    client = sync_client(lambda _request: httpx.Response(status, text="cached"))
    with pytest.raises(UnexpectedStatusError) as refused:
        client.contexts.list()
    assert refused.value.status == status
    assert refused.value.message == (
        f"HTTP {status}: not a taguru response; redirects are not followed, "
        "point base_url at the address the server itself answers on"
    )
    assert refused.value.body == "cached"


async def test_a_3xx_without_a_location_is_refused_async() -> None:
    client = async_client(lambda _request: httpx.Response(304))
    with pytest.raises(UnexpectedStatusError) as refused:
        await client.contexts.list()
    assert refused.value.status == 304


def test_a_redirect_is_not_retried() -> None:
    calls: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(request.url.path)
        return httpx.Response(302, headers={"location": "/login"})

    client = sync_client(handler, retries=3)
    with pytest.raises(UnexpectedStatusError):
        client.contexts.list()
    assert calls == ["/contexts"]


def test_a_2xx_other_than_200_is_still_a_success() -> None:
    client = sync_client(
        lambda _request: httpx.Response(
            299, json={"result": ["flushed"], "status": "ok", "time": 0.001}
        )
    )
    assert client.flush() == ["flushed"]


def test_a_400_that_names_a_location_keeps_its_own_error() -> None:
    response = httpx.Response(
        400, json={"status": "error", "error": "bad body"}, headers={"location": "/login"}
    )
    with pytest.raises(ValidationError) as refused:
        raise_for_response(response)
    assert refused.value.message == "bad body"


def test_a_served_answer_is_untouched_by_the_refusal() -> None:
    client = sync_client(lambda _request: ok_response(["flushed"]))
    assert client.flush() == ["flushed"]
