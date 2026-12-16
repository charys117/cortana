"""Slash commands must acknowledge the interaction before slow work.

Discord drops an interaction that gets no response within 3 s; Bark pushes
and Discord REST round trips (board edit, avatar upload) can take that long.
"""

from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from src.core.init import intents
from src.func import commands
from src.func.commands import Cmd


def make_ctx(author_id, calls):
    async def defer():
        calls.append("defer")

    async def respond(*args, **kwargs):
        calls.append("respond")

    return SimpleNamespace(
        author=SimpleNamespace(
            id=author_id,
            display_name="alice",
            color=0x123456,
            display_avatar=SimpleNamespace(url="https://cdn.test/alice.png"),
        ),
        defer=defer,
        respond=respond,
    )


@pytest.fixture
def paired(cfg):
    cfg["member"] = {"alice": 1, "bob": 2}
    return cfg


async def test_record_defers_before_board_and_log(paired, monkeypatch):
    calls = []
    ctx = make_ctx(1, calls)
    monkeypatch.setattr(commands, "ensure_state", AsyncMock())

    async def add_score(*args, **kwargs):
        calls.append("add_score")
        return 7

    async def render_board(owner, amount):
        calls.append("render_board")

    monkeypatch.setattr(commands.state, "add_score", add_score)
    monkeypatch.setattr(commands, "render_board", render_board)
    monkeypatch.setattr(commands, "channel_named", lambda name: None)

    await Cmd.record(ctx, "洗碗", 2)

    assert calls == ["defer", "add_score", "render_board", "respond"]


async def test_awake_defers_before_bark(paired, monkeypatch):
    calls = []
    ctx = make_ctx(1, calls)

    async def post(**kwargs):
        calls.append("bark")

    monkeypatch.setattr(commands.httpx_client, "post", post)

    await Cmd.awake(ctx)

    assert calls == ["defer", "bark", "respond"]


async def test_chuo_from_unpaired_member_warns_without_push(paired, monkeypatch):
    calls = []
    ctx = make_ctx(99, calls)
    post = AsyncMock()
    monkeypatch.setattr(commands.httpx_client, "post", post)

    await Cmd.chuo(ctx)

    post.assert_not_awaited()
    assert calls == ["respond"]


def test_chatty_unused_intents_are_off():
    assert not intents.presences
    assert not intents.typing
    assert intents.members and intents.message_content
