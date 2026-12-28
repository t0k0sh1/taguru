"""Every duration a caller or the server hands the clients: the request
timeout, the Retry-After wait, and ``wait_until_ready``'s options."""

from __future__ import annotations

import httpx
import pytest

from taguru import AsyncTaguru, Taguru, TransportError
from taguru._shared import MAX_TIMER_SECS, check_wait_options, request_timeout, timer_secs

from .conftest import async_client, err_response, ok_response, sync_client

NAN = float("nan")
INF = float("inf")


def test_the_longest_wait_fits_the_typescript_sdk_timers() -> None:
    assert MAX_TIMER_SECS == 2_147_483
    assert MAX_TIMER_SECS * 1000 <= 2**31 - 1 < (MAX_TIMER_SECS + 1) * 1000


@pytest.mark.parametrize("timeout", [16.1, 2.01, 0.0001, 1, 30.0, MAX_TIMER_SECS - 0.5])
def test_request_timeout_keeps_a_positive_value(timeout: float) -> None:
    assert request_timeout(timeout) == timeout


@pytest.mark.parametrize("timeout", [MAX_TIMER_SECS, MAX_TIMER_SECS + 0.5, 1e12, 1e300, INF])
def test_request_timeout_holds_a_value_too_long_for_a_timer_at_the_longest(
    timeout: float,
) -> None:
    assert request_timeout(timeout) == MAX_TIMER_SECS


@pytest.mark.parametrize("timeout", [0, 0.0, -0.0, -1, -0.5, NAN, -INF])
def test_request_timeout_refuses_what_is_not_positive(timeout: float) -> None:
    with pytest.raises(ValueError) as raised:
        request_timeout(timeout)
    assert str(raised.value) == f"timeout must be a positive number of seconds, got {timeout!r}"


@pytest.mark.parametrize("timeout", [None, httpx.Timeout(10, connect=2), (5, 5, 5, 5), "5"])
def test_request_timeout_leaves_what_is_not_a_number_to_httpx(timeout: object) -> None:
    assert request_timeout(timeout) is timeout  # type: ignore[arg-type]


def test_a_client_still_takes_an_httpx_timeout() -> None:
    with Taguru("http://test", timeout=httpx.Timeout(10, connect=2)) as client:  # type: ignore[arg-type]
        assert client._http.timeout == httpx.Timeout(10, connect=2)


@pytest.mark.parametrize(
    ("seconds", "expected"),
    [
        (0, 0),
        (0.0105, 0.0105),
        (8.0, 8.0),
        (MAX_TIMER_SECS - 0.5, MAX_TIMER_SECS - 0.5),
        (MAX_TIMER_SECS + 0.5, MAX_TIMER_SECS),
        (1e12, MAX_TIMER_SECS),
        (INF, MAX_TIMER_SECS),
    ],
)
def test_timer_secs_caps_a_wait(seconds: float, expected: float) -> None:
    assert timer_secs(seconds) == expected


@pytest.mark.parametrize(
    ("timeout", "interval"),
    [(30.0, 0.5), (16.1, 0.0105), (0, 0), (-1, 0.0), (INF, INF), (-INF, 1e12)],
)
def test_check_wait_options_accepts(timeout: float, interval: float) -> None:
    check_wait_options(timeout, interval)


def test_check_wait_options_refuses_a_nan_timeout() -> None:
    with pytest.raises(ValueError) as raised:
        check_wait_options(NAN, 0.5)
    assert str(raised.value) == "timeout must be a number of seconds, got nan"


@pytest.mark.parametrize("interval", [NAN, -1, -0.001, -INF])
def test_check_wait_options_refuses_an_interval_no_sleep_takes(interval: float) -> None:
    with pytest.raises(ValueError) as raised:
        check_wait_options(30.0, interval)
    assert (
        str(raised.value) == f"interval must be a non-negative number of seconds, got {interval!r}"
    )


@pytest.mark.parametrize("timeout", [0, -1, NAN])
def test_clients_refuse_a_timeout_when_built(timeout: float) -> None:
    with pytest.raises(ValueError, match="timeout must be a positive number of seconds"):
        Taguru("http://test", timeout=timeout)
    with pytest.raises(ValueError, match="timeout must be a positive number of seconds"):
        AsyncTaguru("http://test", timeout=timeout)


@pytest.mark.parametrize(
    ("timeout", "applied"),
    [(16.1, 16.1), (INF, MAX_TIMER_SECS), (1e12, MAX_TIMER_SECS)],
)
async def test_clients_build_their_http_client_with_the_checked_timeout(
    timeout: float, applied: float
) -> None:
    with Taguru("http://test", timeout=timeout) as client:
        assert client._http.timeout == httpx.Timeout(applied)
    async with AsyncTaguru("http://test", timeout=timeout) as aclient:
        assert aclient._http.timeout == httpx.Timeout(applied)


def test_a_supplied_http_client_keeps_its_own_timeout_unchecked() -> None:
    client = sync_client(lambda request: ok_response({}), timeout=0)
    assert client._http.timeout == httpx.Timeout(5.0)


def _rate_limited_once(retry_after: str):  # type: ignore[no-untyped-def]
    calls = {"n": 0}

    def handler(request: httpx.Request) -> httpx.Response:
        calls["n"] += 1
        if calls["n"] == 1:
            return err_response(429, "slow down", headers={"retry-after": retry_after})
        return ok_response({})

    return handler


def test_a_retry_after_too_long_for_a_sleep_is_capped(monkeypatch: pytest.MonkeyPatch) -> None:
    slept: list[float] = []
    monkeypatch.setattr("taguru._sync.client.time.sleep", slept.append)
    sync_client(_rate_limited_once("1e12")).flush()
    assert slept == [MAX_TIMER_SECS]


async def test_a_retry_after_too_long_for_a_sleep_is_capped_async(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    slept: list[float] = []

    async def record(delay: float) -> None:
        slept.append(delay)

    monkeypatch.setattr("taguru._async.client.asyncio.sleep", record)
    await async_client(_rate_limited_once("1e12")).flush()
    assert slept == [MAX_TIMER_SECS]


def test_a_fractional_retry_after_is_slept_as_sent(monkeypatch: pytest.MonkeyPatch) -> None:
    slept: list[float] = []
    monkeypatch.setattr("taguru._sync.client.time.sleep", slept.append)
    sync_client(_rate_limited_once("0.25")).flush()
    assert slept == [0.25]


def _down_then_up():  # type: ignore[no-untyped-def]
    calls = {"n": 0}

    def handler(request: httpx.Request) -> httpx.Response:
        calls["n"] += 1
        if calls["n"] == 1:
            raise httpx.ConnectError("refused")
        return httpx.Response(200)

    return handler


@pytest.mark.parametrize(("interval", "slept_for"), [(0.0105, 0.0105), (8.0, 8.0)])
def test_wait_until_ready_sleeps_the_interval(
    monkeypatch: pytest.MonkeyPatch, interval: float, slept_for: float
) -> None:
    slept: list[float] = []
    monkeypatch.setattr("taguru._sync.client.time.sleep", slept.append)
    sync_client(_down_then_up()).wait_until_ready(timeout=16.1, interval=interval)
    assert slept == [slept_for]


@pytest.mark.parametrize(("interval", "slept_for"), [(0.0105, 0.0105), (8.0, 8.0)])
async def test_wait_until_ready_sleeps_the_interval_async(
    monkeypatch: pytest.MonkeyPatch, interval: float, slept_for: float
) -> None:
    slept: list[float] = []

    async def record(delay: float) -> None:
        slept.append(delay)

    monkeypatch.setattr("taguru._async.client.asyncio.sleep", record)
    await async_client(_down_then_up()).wait_until_ready(timeout=16.1, interval=interval)
    assert slept == [slept_for]


class _Clock:
    """Stands in for ``time`` in a client module: a sleep moves the clock."""

    def __init__(self) -> None:
        self.now = 1000.0
        self.slept: list[float] = []

    def monotonic(self) -> float:
        return self.now

    def sleep(self, delay: float) -> None:
        self.slept.append(delay)
        self.now += delay

    async def async_sleep(self, delay: float) -> None:
        self.sleep(delay)


def _down_until(up_after: float):  # type: ignore[no-untyped-def]
    probes = {"n": 0}

    def handler(request: httpx.Request) -> httpx.Response:
        probes["n"] += 1
        if probes["n"] <= up_after:
            raise httpx.ConnectError("refused")
        return httpx.Response(200)

    return handler, probes


DEADLINE_CASES = [
    (30, 1e12, [30], 2),
    (30, INF, [30], 2),
    (5, 10, [5], 2),
    (5, 2, [2, 2, 1], 4),
    (16.5, 16.5, [16.5], 2),
]


@pytest.mark.parametrize(("timeout", "interval", "slept", "probes"), DEADLINE_CASES)
def test_wait_until_ready_gives_up_at_the_deadline(
    monkeypatch: pytest.MonkeyPatch,
    timeout: float,
    interval: float,
    slept: list[float],
    probes: int,
) -> None:
    clock = _Clock()
    monkeypatch.setattr("taguru._sync.client.time", clock)
    handler, seen = _down_until(INF)
    with pytest.raises(TransportError):
        sync_client(handler).wait_until_ready(timeout=timeout, interval=interval)
    assert clock.slept == slept
    assert clock.now == 1000.0 + timeout
    assert seen["n"] == probes


@pytest.mark.parametrize(("timeout", "interval", "slept", "probes"), DEADLINE_CASES)
async def test_wait_until_ready_gives_up_at_the_deadline_async(
    monkeypatch: pytest.MonkeyPatch,
    timeout: float,
    interval: float,
    slept: list[float],
    probes: int,
) -> None:
    clock = _Clock()
    monkeypatch.setattr("taguru._async.client.time", clock)
    monkeypatch.setattr("taguru._async.client.asyncio.sleep", clock.async_sleep)
    handler, seen = _down_until(INF)
    with pytest.raises(TransportError):
        await async_client(handler).wait_until_ready(timeout=timeout, interval=interval)
    assert clock.slept == slept
    assert clock.now == 1000.0 + timeout
    assert seen["n"] == probes


def test_wait_until_ready_probes_once_more_at_the_deadline(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = _Clock()
    monkeypatch.setattr("taguru._sync.client.time", clock)
    handler, _ = _down_until(1)
    sync_client(handler).wait_until_ready(timeout=5, interval=10)
    assert clock.slept == [5]


def test_wait_until_ready_keeps_the_interval_while_the_timeout_is_unlimited(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = _Clock()
    monkeypatch.setattr("taguru._sync.client.time", clock)
    handler, _ = _down_until(2)
    sync_client(handler).wait_until_ready(timeout=INF, interval=1e12)
    assert clock.slept == [MAX_TIMER_SECS, MAX_TIMER_SECS]


async def test_wait_until_ready_keeps_the_interval_while_the_timeout_is_unlimited_async(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clock = _Clock()
    monkeypatch.setattr("taguru._async.client.time", clock)
    monkeypatch.setattr("taguru._async.client.asyncio.sleep", clock.async_sleep)
    handler, _ = _down_until(2)
    await async_client(handler).wait_until_ready(timeout=INF, interval=INF)
    assert clock.slept == [MAX_TIMER_SECS, MAX_TIMER_SECS]


def _never_called(request: httpx.Request) -> httpx.Response:
    raise AssertionError("the options are refused before the first probe")


@pytest.mark.parametrize(
    ("timeout", "interval"), [(NAN, 0.5), (30.0, NAN), (30.0, -1), (30.0, -0.001)]
)
async def test_wait_until_ready_refuses_options_before_probing(
    timeout: float, interval: float
) -> None:
    with pytest.raises(ValueError, match="must be a"):
        sync_client(_never_called).wait_until_ready(timeout=timeout, interval=interval)
    with pytest.raises(ValueError, match="must be a"):
        await async_client(_never_called).wait_until_ready(timeout=timeout, interval=interval)


def test_wait_until_ready_probes_once_when_the_timeout_is_zero() -> None:
    calls = {"n": 0}

    def handler(request: httpx.Request) -> httpx.Response:
        calls["n"] += 1
        raise httpx.ConnectError("refused")

    with pytest.raises(TransportError):
        sync_client(handler).wait_until_ready(timeout=0)
    assert calls["n"] == 1
