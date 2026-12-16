import pytest
from aiohttp.test_utils import TestClient, TestServer

from src.core import health
from src.web.server import build_app


@pytest.fixture
async def client(cfg, monkeypatch):
    monkeypatch.setenv("CORTANA_WEB_TOKEN", "secret")
    test_client = TestClient(TestServer(build_app()))
    await test_client.start_server()
    yield test_client
    await test_client.close()


@pytest.fixture
def fake_bot(monkeypatch):
    class FakeBot:
        ready = True
        closed = False
        latency = 0.05

        def is_ready(self):
            return self.ready

        def is_closed(self):
            return self.closed

    bot = FakeBot()
    monkeypatch.setattr(health, "bot", bot)
    health.mark_connected()
    yield bot
    health.mark_connected()


async def test_healthy_needs_no_token(client, fake_bot):
    resp = await client.get("/healthz")
    assert resp.status == 200
    body = await resp.json()
    assert body["ok"] is True and body["latency_ms"] == 50


async def test_not_ready_is_unhealthy(client, fake_bot):
    fake_bot.ready = False
    assert (await client.get("/healthz")).status == 503


async def test_short_disconnect_is_tolerated(client, fake_bot, monkeypatch):
    health.mark_disconnected()
    assert (await client.get("/healthz")).status == 200


async def test_long_disconnect_is_unhealthy(client, fake_bot, monkeypatch):
    health.mark_disconnected()
    monkeypatch.setattr(health, "GRACE_SECONDS", -1)
    resp = await client.get("/healthz")
    assert resp.status == 503
    assert (await resp.json())["ok"] is False


async def test_reconnect_clears_disconnect(client, fake_bot, monkeypatch):
    monkeypatch.setattr(health, "GRACE_SECONDS", -1)
    health.mark_disconnected()
    health.mark_connected()
    assert (await client.get("/healthz")).status == 200


async def test_infinite_latency_is_reported_as_none(fake_bot):
    fake_bot.latency = float("inf")
    assert health.status()[1]["latency_ms"] is None


async def test_healthz_reports_version(client, fake_bot):
    from src.core.version import COMMIT, VERSION

    body = await (await client.get("/healthz")).json()
    assert body["version"] == VERSION
    assert body["commit"] == COMMIT
