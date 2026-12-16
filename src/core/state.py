"""
Interaction state (scores, bounties, badges) stored in PostgreSQL.

These used to live only in Discord messages: the score was regex-parsed from
the last message of a board channel, bounty numbers from #bonus history and
badges were found by scanning #badge for the owner's avatar URL. The tables in
src/core/models.py are now the source of truth and the Discord messages are
rendered from them.

`import_legacy_state()` runs once (guarded by a bot_state marker) and copies
the existing state out of the Discord channels with the parsers below.
"""

import re
from datetime import UTC, datetime

from sqlalchemy import func, select, update
from sqlalchemy.dialects.postgresql import insert as pg_insert

from src.core.db import get_session
from src.core.models import Badge, BotState, Bounty, Score, ScoreEvent

LEGACY_IMPORT_KEY = "legacy_import_v1"

BOUNTY_OPEN = "open"
BOUNTY_DONE = "done"


def utcnow():
    return datetime.now(UTC)


# -- key/value -------------------------------------------------------------


async def get_state(key, default=None):
    async with get_session() as session:
        row = await session.get(BotState, key)
        return default if row is None else row.value


async def set_state(key, value):
    async with get_session() as session:
        stmt = pg_insert(BotState).values(key=key, value=value)
        stmt = stmt.on_conflict_do_update(
            index_elements=["key"],
            set_={"value": stmt.excluded.value, "updated_at": func.now()},
        )
        await session.execute(stmt)
        await session.commit()


# -- scores ----------------------------------------------------------------


async def get_score(owner):
    async with get_session() as session:
        row = await session.get(Score, owner)
        return None if row is None else row.amount


async def add_score(
    owner, delta, description=None, source="record", actor_id=None, bounty_number=None
):
    """
    Atomically add `delta` to a board's score and log the change.
    A board with no row yet starts from 0. Returns the new amount.
    """
    async with get_session() as session:
        stmt = pg_insert(Score).values(owner=owner, amount=delta)
        stmt = stmt.on_conflict_do_update(
            index_elements=["owner"],
            set_={"amount": Score.amount + delta, "updated_at": func.now()},
        ).returning(Score.amount)
        amount = (await session.execute(stmt)).scalar_one()
        session.add(
            ScoreEvent(
                owner=owner,
                delta=delta,
                amount_after=amount,
                description=description,
                source=source,
                actor_id=actor_id,
                bounty_number=bounty_number,
            )
        )
        await session.commit()
        return amount


# -- bounties --------------------------------------------------------------


async def create_bounty(**fields):
    """
    Insert a bounty under the next free number (max + 1) and return it.
    Two concurrent /bonus runs racing for one number retry once.
    """
    for attempt in range(2):
        async with get_session() as session:
            number = (
                await session.execute(select(func.coalesce(func.max(Bounty.number), 0)))
            ).scalar_one() + 1
            stmt = (
                pg_insert(Bounty)
                .values(number=number, status=BOUNTY_OPEN, **fields)
                .on_conflict_do_nothing(index_elements=["number"])
                .returning(Bounty)
            )
            bounty = (await session.execute(stmt)).scalar_one_or_none()
            await session.commit()
            if bounty is not None:
                return bounty
    raise RuntimeError("could not allocate a bounty number")


async def get_bounty(number):
    async with get_session() as session:
        return await session.get(Bounty, number)


async def set_bounty_message(number, channel_id, message_id):
    async with get_session() as session:
        await session.execute(
            update(Bounty)
            .where(Bounty.number == number)
            .values(channel_id=channel_id, message_id=message_id)
        )
        await session.commit()


async def complete_bounty(number, completed_by):
    """
    Mark an open bounty done. Returns the updated row, or None when it does
    not exist or was already completed (so a double /done pays out once).
    """
    async with get_session() as session:
        stmt = (
            update(Bounty)
            .where(Bounty.number == number, Bounty.status == BOUNTY_OPEN)
            .values(
                status=BOUNTY_DONE, completed_by=completed_by, completed_at=utcnow()
            )
            .returning(Bounty)
        )
        bounty = (await session.execute(stmt)).scalar_one_or_none()
        await session.commit()
        return bounty


# -- badges ----------------------------------------------------------------


async def add_badge(**fields):
    async with get_session() as session:
        badge = Badge(**fields)
        session.add(badge)
        await session.commit()
        return badge


async def list_badges(owner_id):
    async with get_session() as session:
        rows = await session.execute(
            select(Badge).where(Badge.owner_id == owner_id).order_by(Badge.id)
        )
        return list(rows.scalars())


# -- legacy parsers (pure) -------------------------------------------------

_BOARD_AMOUNT = re.compile(r"\n(-?[0-9]+)\s*$")
_BOUNTY_TITLE = re.compile(r"#(\d+)")
_BOUNTY_BODY = re.compile(
    r"类型: (?P<kind>.*?)\n内容: (?P<content>.*?)\n"
    r"(?:有效时间: (?P<time>.*?)\n)?奖励:\n?(?P<reward>.*?)状态: (?P<status>.*)",
    re.DOTALL,
)
_BADGE_TITLE = re.compile(r"^(?P<emoji>\S+)\s+\*\*(?P<label>.*)\*\*$", re.DOTALL)
# global avatars: /avatars/<user>/<hash>; guild avatars: /users/<user>/avatars/
_AVATAR_OWNER = re.compile(r"/avatars/(\d+)/|/users/(\d+)/avatars/")


# Older messages carry the unicode glyph where today's config holds the
# shortcode (e.g. bounties from 2022 show "❤️" for ":heart:"); only needed to
# read those legacy messages.
UNIT_ALIASES = {
    ":heart:": ("❤️", "❤"),
    ":heartbeat:": ("💓",),
    ":coin:": ("🪙",),
    ":moneybag:": ("💰",),
    ":bubble_tea:": ("🧋",),
}


def count_unit(text, unit):
    """How many times a reward unit (or a legacy glyph of it) occurs."""
    if not unit:
        return 0
    total = 0
    # longest first, so "❤️" is not counted again as "❤"
    for alias in sorted((unit, *UNIT_ALIASES.get(unit, ())), key=len, reverse=True):
        total += text.count(alias)
        text = text.replace(alias, "")
    return total


def parse_board_amount(content):
    """Score shown on a legacy board message ("title\\nunits\\n<amount>")."""
    m = _BOARD_AMOUNT.search(content or "")
    return int(m.group(1)) if m else None


def parse_bounty(title, description, reward_units):
    """
    Parse a legacy #bonus embed. `reward_units` maps board owner -> its
    smallest unit emoji; the unit found in the reward text tells whose board
    pays out, and how many there are is the reward. Returns None when the
    embed is not a bounty.
    """
    m_title = _BOUNTY_TITLE.search(title or "")
    if not m_title:
        return None
    text = description or ""
    done = text.startswith("~")
    # completed bounties are wrapped as "~~<body>~~状态: 已完成🎉"
    text = text.replace("~~", "")
    m = _BOUNTY_BODY.search(text)
    if not m:
        return None
    reward_text = m.group("reward")
    owner, reward = None, 0
    for name, unit in reward_units.items():
        count = count_unit(reward_text, unit)
        if count:
            owner, reward = name, count
            break
    return {
        "number": int(m_title.group(1)),
        "owner": owner,
        "kind": m.group("kind").strip(),
        "content": m.group("content").strip(),
        "time_text": (m.group("time") or "").strip() or None,
        "reward": reward,
        "status": BOUNTY_DONE if done else BOUNTY_OPEN,
    }


def parse_badge(embed_dict):
    """Parse one legacy #badge embed (discord.Embed.to_dict())."""
    title = (embed_dict.get("title") or "").strip()
    footer = embed_dict.get("footer") or {}
    m_owner = _AVATAR_OWNER.search(footer.get("icon_url") or "")
    if not title or not m_owner:
        return None
    m = _BADGE_TITLE.match(title)
    emoji, label = (m.group("emoji"), m.group("label")) if m else (None, title)
    awarded_at = None
    if embed_dict.get("timestamp"):
        awarded_at = datetime.fromisoformat(embed_dict["timestamp"])
    return {
        "owner_id": int(m_owner.group(1) or m_owner.group(2)),
        "emoji": emoji,
        "label": label,
        "description": footer.get("text"),
        "color": embed_dict.get("color"),
        "awarded_at": awarded_at,
    }


# -- legacy import (one transaction) ---------------------------------------


async def write_legacy_import(scores, bounties, badges, entries, summary):
    """
    Persist everything gathered from the legacy Discord channels together
    with the LEGACY_IMPORT_KEY marker in one transaction, so an interrupted
    import leaves nothing behind and simply runs again. Rows that already
    exist (e.g. a score changed by a command) are left untouched.
    """
    async with get_session() as session:
        for owner, amount in scores.items():
            inserted = (
                await session.execute(
                    pg_insert(Score)
                    .values(owner=owner, amount=amount)
                    .on_conflict_do_nothing(index_elements=["owner"])
                    .returning(Score.owner)
                )
            ).scalar_one_or_none()
            if inserted is not None:
                session.add(
                    ScoreEvent(
                        owner=owner,
                        delta=amount,
                        amount_after=amount,
                        description="imported from the Discord board",
                        source="import",
                    )
                )
        for row in bounties:
            await session.execute(
                pg_insert(Bounty)
                .values(**{k: v for k, v in row.items() if v is not None})
                .on_conflict_do_nothing(index_elements=["number"])
            )
        for row in badges:
            session.add(Badge(**{k: v for k, v in row.items() if v is not None}))
        for key, value in {**entries, LEGACY_IMPORT_KEY: summary}.items():
            stmt = pg_insert(BotState).values(key=key, value=value)
            stmt = stmt.on_conflict_do_update(
                index_elements=["key"],
                set_={"value": stmt.excluded.value, "updated_at": func.now()},
            )
            await session.execute(stmt)
        await session.commit()
