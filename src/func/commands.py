"""
This module contains functions that handle various commands in a Discord bot.
"""

import random
from functools import partial

import discord
from discord.ui import Button, Select, View

from src.core import state
from src.core.archiver import archiver
from src.core.cortana import cortana
from src.core.init import bot, cfg, httpx_client
from src.core.tools import identify, warning
from src.func.views import (
    badge_embed,
    bounty_description,
    bounty_unit,
    channel_named,
    ensure_state,
    fetch_message,
    render_badges,
    render_board,
)

# how long interactive prompts (buttons, follow-up answers) wait for input
PROMPT_TIMEOUT = 300


async def _ask(message, prompt_message, prompt):
    """
    Show `prompt` and wait for the command author's next message in the
    channel. Returns the message, or None on timeout or "cancel" (the prompt
    then says so).
    """
    await prompt_message.edit(content=prompt, view=None, embed=None)

    def check(m):
        return m.author == message.author and m.channel == message.channel

    try:
        answer = await bot.wait_for("message", check=check, timeout=PROMPT_TIMEOUT)
    except TimeoutError:
        await prompt_message.edit(content="已超时, 已取消")
        return None
    if answer.content.strip().lower() == "cancel":
        await prompt_message.edit(content="已取消")
        return None
    return answer


async def _bonus_flow(message, sender, kind, interaction):
    """Rest of /bonus after the type button: collect fields and publish."""
    await interaction.response.defer()
    prompt = interaction.message
    content = await _ask(message, prompt, "请输入内容 (输入 cancel 取消)")
    if content is None:
        return
    await content.delete()
    answer = await _ask(message, prompt, "请输入奖励 (整数)")
    if answer is None:
        return
    await answer.delete()
    try:
        reward = int(answer.content)
    except ValueError:
        await prompt.edit(content="奖励必须为整数, 已取消")
        return
    time_text = None
    if kind in ("限时悬赏", "紧急悬赏"):
        answer = await _ask(message, prompt, "请输入时间")
        if answer is None:
            return
        await answer.delete()
        time_text = answer.content
    bounty = await state.create_bounty(
        owner=sender,
        author_id=message.author.id,
        author_name=message.author.display_name,
        kind=kind,
        content=content.content,
        reward=reward,
        time_text=time_text,
    )
    title = f"**悬赏#{bounty.number}**"
    description = bounty_description(bounty)
    embed = discord.Embed(
        title=title, description=description, color=message.author.color
    )
    embed.set_author(
        name=message.author.display_name, icon_url=message.author.display_avatar.url
    )
    bonus_channel = channel_named("bonus")
    if bonus_channel is not None:
        posted = await bonus_channel.send(embed=embed)
        await state.set_bounty_message(bounty.number, bonus_channel.id, posted.id)
        await posted.pin()
        # drop the "pinned a message" system notice
        async for m in bonus_channel.history(limit=1):
            if m.type == discord.MessageType.pins_add:
                await m.delete()
    embed.title = "**Bonus Released**"
    embed.description = f"{title}\n{description}"
    await prompt.edit(content="", embed=embed)


class Cmd:
    @staticmethod
    async def awake(message):
        """
        Sends a notification to the receiver indicating that the user is awake.

        Args:
            message: The message with command
        """
        _, receiver = identify(message)
        if receiver is None:
            await warning("只有配对的两位成员可以使用", message=message)
            return
        # ack first: the Bark push can outlast Discord's 3 s response window
        await message.defer()
        post = cfg["bark"]["post"].copy()
        post["body"] = cfg["awake_notify"][receiver]
        await httpx_client.post(url=cfg["bark"][receiver], data=post)
        await message.respond(
            embed=discord.Embed(description=f"已通知{receiver}您醒了")
        )

    @staticmethod
    async def bonus(message):
        """
        Create a bounty: pick a type with buttons, then answer the prompts
        for content, reward and (for timed bounties) the time limit.
        """
        sender, _ = identify(message)
        if sender is None:
            await warning("只有配对的两位成员可以发起悬赏", message=message)
            return
        try:
            await ensure_state()
        except Exception as e:
            await warning(f"悬赏不可用: {e}", message=message)
            return
        kinds = [
            ("普通悬赏", discord.ButtonStyle.green),
            ("限时悬赏", discord.ButtonStyle.primary),
            ("紧急悬赏", discord.ButtonStyle.red),
        ]
        view = View(timeout=PROMPT_TIMEOUT)
        for label, style in kinds:
            button = Button(label=label, style=style)
            button.callback = partial(_bonus_flow, message, sender, label)
            view.add_item(button)
        await message.respond("选择悬赏类型", view=view)

    @staticmethod
    async def chuo(message):
        """
        Sends a chuochuo to the receiver.

        Args:
            message: The message with command
        """
        _, receiver = identify(message)
        if receiver is None:
            await warning("只有配对的两位成员可以使用", message=message)
            return
        await message.defer()
        post = cfg["bark"]["post"].copy()
        post["body"] = "⚠️检测到戳戳⚠️检测到戳戳⚠️"
        await httpx_client.post(url=cfg["bark"][receiver], data=post)
        await warning(f"⚠️戳戳警报已抵达{receiver}⚠️", message=message)

    @staticmethod
    async def record(message, description, quantity):
        """
        Change the sender's score by `quantity`, redraw the board and log the
        change to #record.

        Args:
            message (discord.ApplicationContext): The command context.
            description (str): The description of the record.
            quantity (int): The quantity to be recorded.
        """
        sender, _ = identify(message)
        if sender is None:
            await warning("只有配对的两位成员可以记录积分", message=message)
            return
        # ack first: the board fetch + edit and the #record post below are
        # three REST round trips, too close to Discord's 3 s response window
        await message.defer()
        try:
            await ensure_state()
        except Exception as e:
            await warning(f"积分不可用: {e}", message=message)
            return
        amount = await state.add_score(
            sender, quantity, description, source="record", actor_id=message.author.id
        )
        await render_board(sender, amount)
        response = cfg["board"][sender]["response"]
        embed = discord.Embed(
            description=f"{description}{quantity:+d}\n{response}: {amount}",
            color=message.author.color,
        )
        embed.set_author(
            name=message.author.display_name,
            icon_url=message.author.display_avatar.url,
        )
        record_channel = channel_named("record")
        if record_channel is not None:
            await record_channel.send(embed=embed)
        await message.respond(embed=embed)

    @staticmethod
    async def night(message):
        """
        Forwards messages from the 'night' channel to the current channel.

        Args:
            message (discord.Message): The message triggering the forward.
        """
        night_ch = bot.get_channel(cfg["channel"]["night"])
        await message.respond(embed=discord.Embed(description="开始转发"))
        start = None
        async for m in night_ch.history(limit=None):
            if (
                m.author == bot.user
                and m.embeds
                and str(m.embeds[0].description).startswith("已转发")
            ):
                start = m
                break
        bundle = []
        async for m in night_ch.history(after=start, oldest_first=True):
            if m.author == bot.user:
                bundle += m.embeds
                if len(bundle) >= 8:
                    await message.channel.send(embeds=bundle)
                    bundle = []
            else:
                if m.content:
                    embed = discord.Embed(
                        description=m.content,
                        color=m.author.color,
                        timestamp=m.created_at,
                    )
                    embed.set_author(
                        name=m.author.display_name, icon_url=m.author.display_avatar.url
                    )
                    bundle.append(embed)
                for att in m.attachments:
                    content_type = att.content_type or ""
                    if content_type.startswith("image"):
                        embed = discord.Embed(
                            color=m.author.color, timestamp=m.created_at
                        )
                        embed.set_author(
                            name=m.author.display_name,
                            icon_url=m.author.display_avatar.url,
                        )
                        embed.set_image(url=att.url)
                        bundle.append(embed)
                    elif content_type.startswith("video"):
                        if bundle:
                            await message.channel.send(embeds=bundle)
                            bundle = []
                        await message.channel.send(att.url)
                    if len(bundle) >= 8:
                        await message.channel.send(embeds=bundle)
                        bundle = []
                if len(bundle) >= 8:
                    await message.channel.send(embeds=bundle)
                    bundle = []
        if bundle:
            await message.channel.send(embeds=bundle)
        await night_ch.send(
            embed=discord.Embed(description=f"已转发到<#{message.channel.id}>")
        )
        await message.channel.send(embed=discord.Embed(description="转发结束"))

    @staticmethod
    async def done(message, index):
        """
        Complete bounty #index: mark it done, pay the reward onto the board
        of the bounty's poster and strike the bounty message through.

        Args:
            message (discord.ApplicationContext): The command context.
            index (int): The number of the bounty to complete.
        """
        await message.defer()
        try:
            await ensure_state()
        except Exception as e:
            await warning(f"悬赏不可用: {e}", message=message)
            return
        bounty = await state.get_bounty(index)
        if bounty is None:
            await warning(f"找不到悬赏#{index}", message=message)
            return
        bounty = await state.complete_bounty(index, message.author.id)
        if bounty is None:
            await warning("该悬赏之前已完成, 请重新确认", message=message)
            return
        success_emoji = random.choice(["🎉", "🎊", "🥳", "🍾", "💐"])
        # the poster's board pays out; legacy bounties whose unit could not
        # be recognised fall back to the other member of the pair
        _, receiver = identify(message)
        payer = bounty.owner or receiver
        if payer not in cfg["board"]:
            payer = None
        reward_emoji = bounty_unit(bounty) or (
            cfg["board"][payer]["units"][0] if payer else ""
        )
        embed = None
        channel = bot.get_channel(bounty.channel_id) if bounty.channel_id else None
        bounty_message = await fetch_message(channel, bounty.message_id)
        if bounty_message is not None:
            embed = bounty_message.embeds[0] if bounty_message.embeds else None
            if embed is not None:
                embed.description = bounty_description(bounty, success_emoji)
                await bounty_message.edit(embed=embed)
            if bounty_message.pinned:
                await bounty_message.unpin()
        amount = None
        if payer and bounty.reward:
            amount = await state.add_score(
                payer,
                bounty.reward,
                f"悬赏#{index}",
                source="bounty",
                actor_id=message.author.id,
                bounty_number=index,
            )
            await render_board(payer, amount)
        lines = [f"悬赏{index}已完成{success_emoji}"]
        lines.append(f"恭喜<@{message.author.id}>获得{reward_emoji}x{bounty.reward}")
        if amount is not None:
            lines.append(f"{cfg['board'][payer]['response']}: {amount}")
        await message.respond(
            embed=discord.Embed(
                title="**CONGRATULATIONS!!**", description="\n".join(lines)
            )
        )
        record_channel = channel_named("record")
        if record_channel is not None and embed is not None:
            await record_channel.send(embed=embed)

    @staticmethod
    async def shift(message):
        """
        Function to handle character change command.
        """
        options = [
            discord.SelectOption(
                label=cfg["cortana"][name]["display_name"], emoji=cfg["emoji"][name]
            )
            for name in cfg["cortana"]
        ]
        select = Select(options=options, placeholder="选择你的BOT")

        async def callback(interaction):
            new_disname = select.values[0]
            for name in cfg["cortana"]:
                if new_disname == cfg["cortana"][name]["display_name"]:
                    new_name = name
                    break
            # ack before the avatar upload: Discord rate-limits avatar changes
            # hard, and a waited-out 429 would blow the 3 s response window
            await interaction.response.defer()
            await cortana.shift(new_name)
            embed = discord.Embed(
                description=cortana.get_lyric("online"), color=cortana.color
            )
            # attached avatar instead of a CDN URL: the shift above just
            # invalidated the old hash, linking by URL races the CDN purge
            embed.set_author(
                name=cortana.display_name, icon_url="attachment://online.jpg"
            )
            await interaction.channel.send(
                embed=embed,
                file=discord.File(cortana.avatar_path(), filename="online.jpg"),
            )

        view = View()
        view.add_item(select)
        select.callback = callback
        embed = discord.Embed(
            description=cortana.get_lyric("offline"), color=cortana.color
        )
        embed.set_author(name=cortana.display_name, icon_url="attachment://offline.jpg")
        await message.respond(
            embed=embed,
            view=view,
            file=discord.File(cortana.avatar_path(), filename="offline.jpg"),
        )

    @staticmethod
    async def roll(message, num):
        """
        Rolls a dice and returns the result.

        Args:
            message (discord.Message): The message triggering the command.
            num (int, optional): The number of sides of the dice. Defaults to 6.
        """
        await message.respond(
            embed=discord.Embed(
                description=f"1-{num}之间随机数: {random.randint(1, num)}"
            )
        )

    @staticmethod
    async def award(message, title, description):
        """
        Award a badge to the other member of the pair.

        Args:
            message (discord.ApplicationContext): The command context.
            title (str): The field shown before the chosen award title.
            description (str): The description shown in the badge footer.
        """
        sender, receiver = identify(message)
        titles = list(cfg.get("award", {}).get(sender) or {})
        if sender is None or not titles:
            await warning("没有可授予的称号", message=message)
            return
        try:
            await ensure_state()
        except Exception as e:
            await warning(f"勋章不可用: {e}", message=message)
            return
        owner = bot.get_user(cfg["member"][receiver])
        func_cfg = cfg["award"][sender]
        styles = [
            discord.ButtonStyle.green,
            discord.ButtonStyle.secondary,
            discord.ButtonStyle.primary,
        ]

        async def grant(name, interaction):
            await interaction.response.defer()
            emoji_key, color = func_cfg[name][0], func_cfg[name][1]
            badge = await state.add_badge(
                owner_id=owner.id,
                emoji=cfg["emoji"].get(emoji_key),
                label=f"{title}{name}",
                description=description,
                color=color,
                awarded_by=message.author.id,
            )
            await interaction.channel.send(
                content="已授予",
                embed=badge_embed(badge, owner.display_avatar.url),
            )
            await interaction.message.edit(content="已完成", view=None)
            await render_badges(owner)

        view = View(timeout=PROMPT_TIMEOUT)
        # Discord allows up to 25 buttons per message
        for i, name in enumerate(titles[:25]):
            button = Button(label=name, style=styles[i % len(styles)])
            button.callback = partial(grant, name)
            view.add_item(button)
        await message.respond("请选择称号", view=view)

    @staticmethod
    async def sync(message, full=False):
        """
        Manually run an archive sync to PostgreSQL.

        Args:
            message (discord.ApplicationContext): The context triggering the command.
            full (bool): Rescan the entire history instead of syncing incrementally.
        """
        await message.respond(
            embed=discord.Embed(
                description="开始全量归档..." if full else "开始增量归档..."
            )
        )
        stats = await archiver.sync_all(full=full)
        description = (
            f"新消息 {stats['new']},更新 {stats['updated']},"
            f"附件下载 {stats['downloaded']},失败 {stats['failed']}"
        )
        await message.channel.send(
            embed=discord.Embed(title="归档完成", description=description)
        )
