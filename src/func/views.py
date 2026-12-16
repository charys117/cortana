"""
Discord rendering of the interaction state (board messages, bounty embeds,
badge walls) and the one-time import of the legacy state out of Discord.

The database (src/core/state.py) is the source of truth; everything here only
draws it. Rendered message ids are remembered in bot_state, so no command
scans channel history any more.
"""

import asyncio
import os
from datetime import UTC, datetime

import discord

from src.core import state
from src.core.init import Log, bot, cfg
from src.core.tools import format_units

log = Log.get("state")

BADGE_EMBEDS_PER_MESSAGE = 10  # Discord's limit per message

_import_lock = asyncio.Lock()


def state_enabled():
    return bool(os.environ.get("DATABASE_URL"))


def channel_named(name):
    channel_id = cfg.get("channel", {}).get(name)
    return bot.get_channel(channel_id) if channel_id else None


async def fetch_message(channel, message_id):
    if channel is None or not message_id:
        return None
    try:
        return await channel.fetch_message(message_id)
    except (discord.NotFound, discord.Forbidden):
        return None


# -- boards ----------------------------------------------------------------


def board_text(board_cfg, amount):
    units = format_units(board_cfg["units"], amount)
    return f"{board_cfg['title']}\n{units}{amount}"


async def render_board(owner, amount):
    """Show `amount` on the owner's board message, editing it in place."""
    board_cfg = cfg["board"][owner]
    channel = channel_named(board_cfg["channel"])
    if channel is None:
        log.warning(f"board channel #{board_cfg['channel']} not found")
        return
    content = board_text(board_cfg, amount)
    key = f"board_message:{owner}"
    message = await fetch_message(channel, await state.get_state(key))
    if message is not None:
        await message.edit(content=content)
        return
    message = await channel.send(content)
    await state.set_state(key, message.id)


# -- bounties --------------------------------------------------------------


def bounty_unit(bounty):
    board = cfg["board"].get(bounty.owner) if bounty.owner else None
    return board["units"][0] if board and board.get("units") else ""


def bounty_description(bounty, done_emoji=""):
    body = f"类型: {bounty.kind}\n内容: {bounty.content}\n"
    if bounty.time_text:
        body += f"有效时间: {bounty.time_text}\n"
    body += f"奖励:\n{format_units([bounty_unit(bounty)], bounty.reward)}"
    if bounty.status == state.BOUNTY_DONE:
        return f"~~{body}~~状态: 已完成{done_emoji}"
    return f"{body}状态: 待完成"


# -- badges ----------------------------------------------------------------


def badge_embed(badge, icon_url=None):
    title = f"**{badge.label}**"
    if badge.emoji:
        title = f"{badge.emoji} {title}"
    embed = discord.Embed(title=title, color=badge.color)
    embed.set_footer(text=badge.description, icon_url=icon_url)
    # Discord clients render embed timestamps in their own timezone
    embed.timestamp = badge.awarded_at
    return embed


async def render_badges(owner):
    """Redraw the owner's badge wall in #badge (10 embeds per message)."""
    channel = channel_named("badge")
    if channel is None:
        log.warning("#badge channel not found")
        return
    icon = owner.display_avatar.url if owner.display_avatar else None
    embeds = [badge_embed(b, icon) for b in await state.list_badges(owner.id)]
    chunks = [
        embeds[i : i + BADGE_EMBEDS_PER_MESSAGE]
        for i in range(0, len(embeds), BADGE_EMBEDS_PER_MESSAGE)
    ]
    key = f"badge_messages:{owner.id}"
    old_ids = await state.get_state(key, []) or []
    new_ids = []
    for i, chunk in enumerate(chunks):
        message = await fetch_message(channel, old_ids[i] if i < len(old_ids) else None)
        if message is not None:
            await message.edit(embeds=chunk)
        else:
            message = await channel.send(embeds=chunk)
        new_ids.append(message.id)
    await state.set_state(key, new_ids)


# -- one-time import of the legacy Discord state ---------------------------


async def ensure_state():
    """
    Import the legacy state once before the first command touches the
    tables, so a score written before the import cannot shadow the old one.
    """
    if not state_enabled():
        raise RuntimeError("积分/悬赏/勋章需要数据库 (DATABASE_URL)")
    async with _import_lock:
        if await state.get_state(state.LEGACY_IMPORT_KEY):
            return
        await _import_legacy_state()


async def _import_legacy_state():
    scores, entries = {}, {}
    for owner, board_cfg in cfg.get("board", {}).items():
        channel = channel_named(board_cfg["channel"])
        if channel is None:
            continue
        last = await channel.history(limit=1).flatten()
        amount = state.parse_board_amount(last[0].content) if last else None
        if amount is None:
            continue
        scores[owner] = amount
        if last[0].author == bot.user:
            entries[f"board_message:{owner}"] = last[0].id

    bounties = []
    channel = channel_named("bonus")
    if channel is not None:
        units = {
            owner: b["units"][0]
            for owner, b in cfg.get("board", {}).items()
            if b.get("units")
        }
        async for m in channel.history(limit=None):
            if m.author != bot.user or not m.embeds:
                continue
            embed = m.embeds[0]
            parsed = state.parse_bounty(embed.title, embed.description, units)
            if parsed is None:
                continue
            parsed.update(
                author_name=embed.author.name if embed.author else None,
                author_id=cfg.get("member", {}).get(parsed["owner"]),
                channel_id=channel.id,
                message_id=m.id,
                created_at=m.created_at,
                completed_at=(
                    m.edited_at if parsed["status"] == state.BOUNTY_DONE else None
                ),
            )
            bounties.append(parsed)

    badges = []
    channel = channel_named("badge")
    if channel is not None:
        walls = {}
        async for m in channel.history(limit=None, oldest_first=True):
            if m.author != bot.user:
                continue
            for embed in m.embeds:
                parsed = state.parse_badge(embed.to_dict())
                if parsed is None:
                    continue
                badges.append(parsed)
                ids = walls.setdefault(parsed["owner_id"], [])
                if m.id not in ids:
                    ids.append(m.id)
        for owner_id, ids in walls.items():
            entries[f"badge_messages:{owner_id}"] = ids

    summary = {
        "at": datetime.now(UTC).isoformat(),
        "scores": len(scores),
        "bounties": len(bounties),
        "badges": len(badges),
    }
    await state.write_legacy_import(scores, bounties, badges, entries, summary)
    log.info(f"imported legacy interaction state: {summary}")
