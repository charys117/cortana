"""
Wait until PostgreSQL accepts connections.

After a node reboot the bot often starts before PostgreSQL is up; without a
wait the first connection is refused and the container exits (and restarts
with back-off). The Docker CMD runs `python -m src.core.waitdb` before the
Alembic migration, and the config bootstrap connects through
`connect_with_retry` too.
"""

import asyncio
import logging
import os
import sys
import time

import asyncpg

log = logging.getLogger("db")

# errors that mean "not up yet" rather than "misconfigured"
TRANSIENT_ERRORS = (
    OSError,  # connection refused, DNS not resolvable yet
    TimeoutError,
    asyncpg.CannotConnectNowError,  # "the database system is starting up"
    asyncpg.TooManyConnectionsError,
)


def _dsn(url):
    # SQLAlchemy-style URLs carry a driver suffix asyncpg does not understand
    return url.replace("postgresql+asyncpg://", "postgresql://", 1)


async def connect_with_retry(url, timeout=None, interval=5.0):
    """asyncpg.connect, retrying transient failures for up to `timeout` s."""
    if timeout is None:
        timeout = float(os.environ.get("CORTANA_DB_WAIT_SECONDS", "300"))
    deadline = time.monotonic() + timeout
    attempt = 0
    while True:
        attempt += 1
        try:
            return await asyncpg.connect(_dsn(url), timeout=10)
        except TRANSIENT_ERRORS as e:
            if time.monotonic() + interval > deadline:
                raise
            log.warning(
                f"database not reachable yet (attempt {attempt}: {e!r}), "
                f"retrying in {interval:.0f}s"
            )
            await asyncio.sleep(interval)


async def wait_for_db(url, timeout=None, interval=5.0):
    conn = await connect_with_retry(url, timeout=timeout, interval=interval)
    await conn.close()


def main():
    logging.basicConfig(
        level=logging.INFO, format="[%(levelname)s][%(name)s] %(message)s"
    )
    url = os.environ.get("DATABASE_URL")
    if not url:
        log.info("DATABASE_URL not set, nothing to wait for")
        return 0
    try:
        asyncio.run(wait_for_db(url))
    except Exception as e:
        log.error(f"database still unreachable, giving up: {e!r}")
        return 1
    log.info("database is accepting connections")
    return 0


if __name__ == "__main__":
    sys.exit(main())
