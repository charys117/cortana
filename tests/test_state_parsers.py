"""Legacy Discord state parsers and the bounty renderer (no database)."""

from types import SimpleNamespace

import pytest

from src.core import state
from src.core.state import parse_badge, parse_board_amount, parse_bounty
from src.func.views import board_text, bounty_description

UNITS = {"alice": ":heart:", "bob": ":coin:"}


def bounty(**kw):
    fields = {
        "number": 3,
        "owner": "alice",
        "kind": "限时悬赏",
        "content": "洗碗",
        "reward": 7,
        "time_text": "今晚",
        "status": state.BOUNTY_OPEN,
    }
    fields.update(kw)
    return SimpleNamespace(**fields)


class TestParseBoardAmount:
    def test_amount_after_units(self):
        assert parse_board_amount("**CURRENT**:\n:heart::heart:\n12") == 12

    def test_negative_amount_without_units(self):
        assert parse_board_amount("**CURRENT**:\n-2") == -2

    def test_not_a_board(self):
        assert parse_board_amount("hello") is None
        assert parse_board_amount(None) is None


class TestParseBounty:
    def test_open_bounty_with_time(self, cfg):
        desc = bounty_description(bounty())
        parsed = parse_bounty("**悬赏#3**", desc, UNITS)
        assert parsed == {
            "number": 3,
            "owner": "alice",
            "kind": "限时悬赏",
            "content": "洗碗",
            "time_text": "今晚",
            "reward": 7,
            "status": state.BOUNTY_OPEN,
        }

    def test_done_bounty_round_trips(self, cfg):
        done = bounty(status=state.BOUNTY_DONE, time_text=None, owner="bob")
        desc = bounty_description(done, "🎉")
        assert desc.startswith("~~") and desc.endswith("状态: 已完成🎉")
        parsed = parse_bounty("**悬赏#3**", desc, UNITS)
        assert parsed["status"] == state.BOUNTY_DONE
        assert parsed["owner"] == "bob"
        assert parsed["reward"] == 7
        assert parsed["time_text"] is None

    def test_multiline_content(self, cfg):
        desc = bounty_description(bounty(content="第一行\n第二行"))
        assert parse_bounty("悬赏#3", desc, UNITS)["content"] == "第一行\n第二行"

    def test_legacy_layout_written_by_the_old_bot(self):
        # exactly what the pre-database /bonus produced
        desc = "类型: 普通悬赏\n内容: 买菜\n奖励:\n:coin::coin:\n状态: 待完成"
        parsed = parse_bounty("**悬赏#12**", desc, UNITS)
        assert (parsed["number"], parsed["owner"], parsed["reward"]) == (12, "bob", 2)

    def test_legacy_unicode_glyph_counts_for_shortcode(self):
        # 2022-23 bounties show "❤️" where the config now says ":heart:"
        desc = "类型: 紧急悬赏\n内容: x\n有效时间: 12h\n奖励:\n❤️❤️❤️❤️❤️\n❤️\n状态: 待完成"
        parsed = parse_bounty("**悬赏#17**", desc, UNITS)
        assert (parsed["owner"], parsed["reward"]) == ("alice", 6)

    def test_custom_emoji_unit(self):
        unit = "<:fate:976500627981103154>"
        desc = f"类型: 普通悬赏\n内容: x\n奖励:\n{unit} {unit} \n状态: 待完成"
        parsed = parse_bounty("悬赏#2", desc, {"a": ":heart:", "c": unit})
        assert (parsed["owner"], parsed["reward"]) == ("c", 2)

    def test_unknown_unit_keeps_bounty_without_owner(self):
        desc = "类型: 普通悬赏\n内容: x\n奖励:\n:star:\n状态: 待完成"
        parsed = parse_bounty("悬赏#1", desc, UNITS)
        assert parsed["owner"] is None and parsed["reward"] == 0

    @pytest.mark.parametrize(
        "title,desc",
        [("**Bonus Released**", "类型: a\n内容: b\n奖励:\n状态: 待完成"), ("#1", "x")],
    )
    def test_not_a_bounty(self, title, desc):
        assert parse_bounty(title, desc, UNITS) is None


class TestParseBadge:
    def test_global_avatar(self):
        parsed = parse_badge(
            {
                "title": "<:rank1:42> **最佳厨师金牌**",
                "color": 4286945,
                "timestamp": "2024-01-08T12:00:00+00:00",
                "footer": {
                    "text": "做饭好吃",
                    "icon_url": "https://cdn.discordapp.com/avatars/1234/abc.png?size=1024",
                },
            }
        )
        assert parsed["owner_id"] == 1234
        assert parsed["emoji"] == "<:rank1:42>"
        assert parsed["label"] == "最佳厨师金牌"
        assert parsed["description"] == "做饭好吃"
        assert parsed["awarded_at"].year == 2024

    def test_guild_avatar(self):
        parsed = parse_badge(
            {
                "title": "**x**",
                "footer": {
                    "icon_url": "https://cdn.discordapp.com/guilds/9/users/77/avatars/h.png"
                },
            }
        )
        assert parsed["owner_id"] == 77
        assert parsed["emoji"] is None and parsed["label"] == "**x**"

    def test_without_owner_is_skipped(self):
        assert parse_badge({"title": "t", "footer": {}}) is None


class TestBoardText:
    def test_matches_legacy_layout(self):
        board = {"title": "**CURRENT**:", "units": [":heart:", ":heartbeat:"]}
        text = board_text(board, 12)
        assert text == "**CURRENT**:\n:heartbeat:\n:heart::heart:\n12"
        assert parse_board_amount(text) == 12

    def test_non_positive_has_no_units(self):
        assert board_text({"title": "T", "units": ["x"]}, -2) == "T\n-2"
