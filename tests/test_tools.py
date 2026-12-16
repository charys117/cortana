from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from src.core.tools import format_units, identify, warning


class TestFormatUnits:
    def test_zero_and_negative_are_empty(self):
        assert format_units([":heart:"], 0) == ""
        assert format_units([":heart:"], -3) == ""

    def test_single_unit_below_row_size(self):
        assert format_units([":heart:"], 3) == ":heart::heart::heart:\n"

    def test_full_rows_and_remainder(self):
        # 7 = one full row of 5 plus a remainder row of 2
        assert format_units(["x"], 7) == "xxxxx\nxx\n"

    def test_exact_multiple_of_row_size_has_no_remainder_row(self):
        assert format_units(["x"], 10) == "xxxxx\nxxxxx\n"

    def test_decimal_split_across_units(self):
        # 23 = 2 tens + 3 ones; bigger units are printed first
        assert format_units(["o", "T"], 23) == "TT\nooo\n"

    def test_custom_row_size(self):
        assert format_units(["x"], 4, row_size=2) == "xx\nxx\n"


class TestIdentify:
    @pytest.fixture(autouse=True)
    def members(self, cfg):
        cfg["member"] = {"alice": 1, "bob": 2}

    @staticmethod
    def message_from(author_id):
        return SimpleNamespace(author=SimpleNamespace(id=author_id))

    def test_first_of_pair(self):
        assert identify(self.message_from(1)) == ("alice", "bob")

    def test_second_of_pair(self):
        assert identify(self.message_from(2)) == ("bob", "alice")

    def test_unknown_author(self):
        assert identify(self.message_from(999)) == (None, None)


class TestWarning:
    async def test_responds_to_message(self):
        message = SimpleNamespace(respond=AsyncMock())
        await warning("careful", message=message)
        embed = message.respond.call_args.kwargs["embed"]
        assert embed.description == "careful"

    async def test_falls_back_to_channel_send_without_respond(self):
        # plain discord.Message has no .respond; warning falls back to channel.send
        message = SimpleNamespace(channel=SimpleNamespace(send=AsyncMock()))
        await warning("careful", message=message)
        message.channel.send.assert_awaited_once()

    async def test_sends_to_channel(self):
        channel = SimpleNamespace(send=AsyncMock())
        await warning("careful", channel=channel)
        channel.send.assert_awaited_once()

    async def test_requires_channel_or_message(self):
        with pytest.raises(ValueError):
            await warning("careful")
