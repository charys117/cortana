"""
Interaction state against a real PostgreSQL.

Runs only when TEST_DATABASE_URL points at a disposable database (CI starts
one as a service container); the schema is created with the real Alembic
migrations and every table is truncated between tests.
"""

import os
import subprocess
import sys
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock

import pytest
from sqlalchemy import text

from src.core import db, state
from src.func import views

TEST_URL = os.environ.get("TEST_DATABASE_URL")
pytestmark = pytest.mark.skipif(not TEST_URL, reason="TEST_DATABASE_URL not set")

TABLES = (
    "score_events, scores, bounties, badges, bot_state, reactions, attachments, "
    "message_versions, messages, users, sync_status, channels, bot_config"
)


@pytest.fixture(scope="session")
def migrated():
    env = {**os.environ, "DATABASE_URL": TEST_URL}
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    for args in (["downgrade", "base"], ["upgrade", "head"]):
        subprocess.run(
            [sys.executable, "-m", "alembic", *args], cwd=root, env=env, check=True
        )


@pytest.fixture
async def database(migrated, monkeypatch):
    monkeypatch.setenv("DATABASE_URL", TEST_URL)
    # engines are bound to the event loop that created them
    monkeypatch.setattr(db, "_engine", None)
    monkeypatch.setattr(db, "_session_factory", None)
    async with db.get_session() as session:
        await session.execute(text(f"TRUNCATE {TABLES} RESTART IDENTITY CASCADE"))
        await session.commit()
    yield
    await db.get_engine().dispose()


class TestScores:
    async def test_first_change_starts_from_zero_and_logs(self, database):
        assert await state.get_score("alice") is None
        assert await state.add_score("alice", 5, "洗碗", actor_id=1) == 5
        assert await state.add_score("alice", -2, "迟到") == 3
        assert await state.get_score("alice") == 3
        async with db.get_session() as session:
            rows = (
                await session.execute(
                    text("SELECT delta, amount_after FROM score_events ORDER BY id")
                )
            ).all()
        assert rows == [(5, 5), (-2, 3)]


class TestBounties:
    async def test_numbers_continue_after_the_highest(self, database):
        first = await state.create_bounty(kind="普通悬赏", content="a", reward=1)
        second = await state.create_bounty(kind="普通悬赏", content="b", reward=2)
        assert (first.number, second.number) == (1, 2)

    async def test_complete_pays_out_once(self, database):
        b = await state.create_bounty(kind="普通悬赏", content="a", reward=1)
        await state.set_bounty_message(b.number, 10, 20)
        done = await state.complete_bounty(b.number, completed_by=7)
        assert done.status == state.BOUNTY_DONE and done.message_id == 20
        assert await state.complete_bounty(b.number, completed_by=7) is None
        assert await state.complete_bounty(999, completed_by=7) is None


class TestBadgesAndKv:
    async def test_badges_listed_in_order(self, database):
        await state.add_badge(owner_id=5, label="a")
        await state.add_badge(owner_id=6, label="other")
        await state.add_badge(owner_id=5, label="b")
        assert [b.label for b in await state.list_badges(5)] == ["a", "b"]

    async def test_state_roundtrip(self, database):
        assert await state.get_state("k", []) == []
        await state.set_state("k", [1, 2])
        await state.set_state("k", [3])
        assert await state.get_state("k") == [3]


def history(messages):
    """channel.history(...) stand-in: async-iterable with .flatten()."""

    class History:
        def __aiter__(self):
            async def gen():
                for m in messages:
                    yield m

            return gen()

        async def flatten(self):
            return list(messages)

    return Mock(return_value=History())


class TestLegacyImport:
    @pytest.fixture
    def discord_env(self, cfg, monkeypatch):
        me = object()
        cfg["member"] = {"alice": 1, "bob": 2}
        cfg["channel"] = {"a-board": 100, "b-board": 101, "bonus": 102, "badge": 103}
        board_msg = SimpleNamespace(
            id=500, author=me, content="**CURRENT**:\n:heart:\n1"
        )
        foreign = SimpleNamespace(id=501, author=object(), content="**CURRENT**:\n-4")

        def embed(title, description, author="Alice"):
            return SimpleNamespace(
                title=title,
                description=description,
                author=SimpleNamespace(name=author),
            )

        open_bounty = SimpleNamespace(
            id=600,
            author=me,
            created_at=None,
            edited_at=None,
            embeds=[
                embed(
                    "**悬赏#4**",
                    "类型: 普通悬赏\n内容: 买菜\n奖励:\n:heart::heart:\n状态: 待完成",
                )
            ],
        )
        done_bounty = SimpleNamespace(
            id=601,
            author=me,
            created_at=None,
            edited_at=None,
            embeds=[
                embed(
                    "**悬赏#3**",
                    "~~类型: 普通悬赏\n内容: 洗碗\n奖励:\n:coin:\n~~状态: 已完成🎉",
                )
            ],
        )
        badge_dict = {
            "title": "<:rank1:9> **最佳金牌**",
            "footer": {
                "text": "好",
                "icon_url": "https://cdn.discordapp.com/avatars/2/h.png",
            },
        }
        badge_msg = SimpleNamespace(
            id=700, author=me, embeds=[SimpleNamespace(to_dict=lambda: badge_dict)]
        )
        channels = {
            100: SimpleNamespace(id=100, history=history([board_msg])),
            101: SimpleNamespace(id=101, history=history([foreign])),
            102: SimpleNamespace(id=102, history=history([open_bounty, done_bounty])),
            103: SimpleNamespace(id=103, history=history([badge_msg])),
        }
        fake_bot = SimpleNamespace(user=me, get_channel=channels.get)
        monkeypatch.setattr(views, "bot", fake_bot)
        return channels

    async def test_imports_once(self, database, discord_env):
        await views.ensure_state()
        assert await state.get_score("alice") == 1
        assert await state.get_score("bob") == -4
        assert await state.get_state("board_message:alice") == 500
        # a foreign board message is not ours to edit
        assert await state.get_state("board_message:bob") is None
        b4 = await state.get_bounty(4)
        assert (b4.owner, b4.reward, b4.status, b4.message_id) == (
            "alice",
            2,
            "open",
            600,
        )
        b3 = await state.get_bounty(3)
        assert (b3.owner, b3.status) == ("bob", "done")
        badges = await state.list_badges(2)
        assert [(b.label, b.emoji) for b in badges] == [("最佳金牌", "<:rank1:9>")]
        assert await state.get_state("badge_messages:2") == [700]
        summary = await state.get_state(state.LEGACY_IMPORT_KEY)
        assert (summary["scores"], summary["bounties"], summary["badges"]) == (2, 2, 1)

        # a second run (e.g. the next on_ready) changes nothing
        await state.add_score("alice", 1)
        await views.ensure_state()
        assert await state.get_score("alice") == 2
        assert len(await state.list_badges(2)) == 1
        # new bounties continue after the imported numbers
        assert (await state.create_bounty(kind="k", content="c")).number == 5


class TestRenderBoard:
    async def test_edits_remembered_message_then_falls_back_to_send(
        self, database, cfg, monkeypatch
    ):
        cfg["channel"] = {"a-board": 100}
        existing = SimpleNamespace(edit=AsyncMock())
        channel = SimpleNamespace(
            fetch_message=AsyncMock(return_value=existing),
            send=AsyncMock(return_value=SimpleNamespace(id=42)),
        )
        monkeypatch.setattr(
            views, "bot", SimpleNamespace(get_channel=lambda _id: channel)
        )

        await views.render_board("alice", 3)
        channel.send.assert_awaited_once()
        assert await state.get_state("board_message:alice") == 42

        await views.render_board("alice", 4)
        channel.fetch_message.assert_awaited_with(42)
        assert existing.edit.call_args.kwargs["content"].endswith("\n4")
        assert channel.send.await_count == 1
