"""
Discord gateway health for the /healthz endpoint (Kubernetes probes, Gatus).

The web UI keeps answering while the gateway is down, so an HTTP check on `/`
says nothing about the bot itself. The gateway listeners below track when the
connection dropped; /healthz turns unhealthy once it has been down for longer
than a grace period (short reconnects are routine and resolve themselves).
"""

import math
import os
import time

from src.core.init import bot
from src.core.version import COMMIT, VERSION

GRACE_SECONDS = float(os.environ.get("CORTANA_HEALTH_GRACE_SECONDS", "300"))

_disconnected_since = None


def mark_connected():
    global _disconnected_since
    _disconnected_since = None


def mark_disconnected():
    global _disconnected_since
    if _disconnected_since is None:
        _disconnected_since = time.monotonic()


@bot.listen("on_connect")
async def _on_connect():
    mark_connected()


@bot.listen("on_ready")
async def _on_ready():
    mark_connected()


@bot.listen("on_resumed")
async def _on_resumed():
    mark_connected()


@bot.listen("on_disconnect")
async def _on_disconnect():
    mark_disconnected()


def status():
    """(healthy, details) for the bot's Discord connection."""
    ready = bot.is_ready()
    closed = bot.is_closed()
    down_for = (
        time.monotonic() - _disconnected_since
        if _disconnected_since is not None
        else 0.0
    )
    connected = _disconnected_since is None
    healthy = ready and not closed and (connected or down_for <= GRACE_SECONDS)
    latency = bot.latency
    return healthy, {
        "version": VERSION,
        "commit": COMMIT,
        "ready": ready,
        "closed": closed,
        "disconnected_seconds": round(down_for, 1),
        "latency_ms": round(latency * 1000) if math.isfinite(latency) else None,
    }
