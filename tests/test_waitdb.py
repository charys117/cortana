import pytest

from src.core import waitdb


class FakeConn:
    async def close(self):
        pass


async def test_retries_transient_errors(monkeypatch):
    calls = []

    async def connect(dsn, timeout):
        calls.append(dsn)
        if len(calls) < 3:
            raise ConnectionRefusedError("refused")
        return FakeConn()

    monkeypatch.setattr(waitdb.asyncpg, "connect", connect)
    conn = await waitdb.connect_with_retry(
        "postgresql+asyncpg://u@h/db", timeout=5, interval=0.01
    )
    assert isinstance(conn, FakeConn)
    assert len(calls) == 3
    # the SQLAlchemy driver suffix is stripped for asyncpg
    assert calls[0] == "postgresql://u@h/db"


async def test_gives_up_after_timeout(monkeypatch):
    async def connect(dsn, timeout):
        raise OSError("unreachable")

    monkeypatch.setattr(waitdb.asyncpg, "connect", connect)
    with pytest.raises(OSError):
        await waitdb.connect_with_retry(
            "postgresql://h/db", timeout=0.05, interval=0.02
        )


async def test_misconfiguration_is_not_retried(monkeypatch):
    calls = []

    async def connect(dsn, timeout):
        calls.append(dsn)
        raise waitdb.asyncpg.InvalidPasswordError("bad password")

    monkeypatch.setattr(waitdb.asyncpg, "connect", connect)
    with pytest.raises(waitdb.asyncpg.InvalidPasswordError):
        await waitdb.connect_with_retry("postgresql://h/db", timeout=5, interval=0.01)
    assert len(calls) == 1


def test_main_without_database_url(monkeypatch):
    monkeypatch.delenv("DATABASE_URL", raising=False)
    assert waitdb.main() == 0
