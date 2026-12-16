from datetime import datetime, timedelta

import discord

from src.core.init import bot, cfg


def identify(message):
    """
    Identifies the author of a message and returns the corresponding user IDs.

    Parameters:
        message (object): The message object containing author information.

    Returns:
        tuple: A tuple containing the user IDs of the identified author and the corresponding user.
               If the author is not identified, returns (None, None).
    """
    first, second = cfg["pair"]
    if message.author.id == cfg["member"].get(first):
        return first, second
    elif message.author.id == cfg["member"].get(second):
        return second, first
    else:
        return None, None


def format_units(units, total, row_size=5):
    """
    Formats the given units in decimal system based on the total value and row size.

    Args:
        units (list): List of units to be formatted from smaller to bigger units.
        total (int): Total value to be divided into units.
        row_size (int, optional): Number of units per row. Defaults to 5.

    Returns:
        str: Formatted units.
    """
    if total <= 0:
        return ""
    nums = []
    for i, unit in list(enumerate(units))[::-1]:
        nums.append((total // 10**i, unit))
        total %= 10**i
    result = ""
    for num, unit in nums:
        result += f"{unit * row_size}\n" * (num // row_size)
        result += f"{unit * (num % row_size)}\n" if num % row_size else ""
    return result


async def warning(content, channel=None, message=None):
    """
    Sends a warning message with the specified content to a channel or a user.

    Parameters:
    - content (str): The content of the warning message.
    - channel (discord.TextChannel, optional): The channel to send to.
    - message (discord.Message, optional): The message object to respond to.
    Raises:
    - ValueError: If neither channel nor message is provided.
    """
    embed = discord.Embed(title="**Warning**", description=content, color=0xFFC800)
    if message:
        try:
            await message.respond(embed=embed)
        except AttributeError:
            await message.channel.send(embed=embed)
    elif channel:
        await channel.send(embed=embed)
    else:
        raise ValueError("channel or message is required")


async def daily_report(date):
    """
    Generate a daily report of message counts.

    Returns:
        discord.Embed: Embed object containing the daily report.
    """
    channel = bot.get_channel(cfg["channel"]["chat"])
    daily_message_count = {}
    date_min = datetime.combine(date, datetime.min.time())
    async for message in channel.history(
        limit=None, after=date_min, before=date_min + timedelta(days=1)
    ):
        if message.author == bot.user:
            continue
        author_id = message.author.id
        if author_id not in daily_message_count:
            daily_message_count[author_id] = 0
        daily_message_count[author_id] += 1
    lines = ["昨日消息数:"]
    for author_id, count in daily_message_count.items():
        # <@id> renders as a mention in the embed without pinging anyone
        lines.append(f"<@{author_id}>: {count}")
    lines.append(f"共计{sum(daily_message_count.values())}条消息")
    return discord.Embed(title="**Daily Report**", description="\n".join(lines))
