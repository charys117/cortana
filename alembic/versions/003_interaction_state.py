"""interaction state tables (scores, bounties, badges, bot_state)

Revision ID: 003
Revises: 002
Create Date: 2026-12-16

Scores, bounties and badges were previously parsed out of Discord channel
history; the bot imports the existing ones from Discord once on first start
after this migration (see src/core/state.py, import_legacy_state).
"""

import sqlalchemy as sa
from sqlalchemy.dialects.postgresql import JSONB

from alembic import op

revision = "003"
down_revision = "002"
branch_labels = None
depends_on = None


def _now():
    return sa.Column(
        "updated_at",
        sa.DateTime(timezone=True),
        nullable=False,
        server_default=sa.func.now(),
    )


def upgrade() -> None:
    op.create_table(
        "scores",
        sa.Column("owner", sa.Text(), primary_key=True),
        sa.Column("amount", sa.BigInteger(), nullable=False, server_default="0"),
        _now(),
    )

    op.create_table(
        "score_events",
        sa.Column("id", sa.BigInteger(), primary_key=True, autoincrement=True),
        sa.Column("owner", sa.Text(), nullable=False),
        sa.Column("delta", sa.BigInteger(), nullable=False),
        sa.Column("amount_after", sa.BigInteger(), nullable=False),
        sa.Column("description", sa.Text()),
        sa.Column("source", sa.Text(), nullable=False),
        sa.Column("actor_id", sa.BigInteger()),
        sa.Column("bounty_number", sa.Integer()),
        sa.Column(
            "created_at",
            sa.DateTime(timezone=True),
            nullable=False,
            server_default=sa.func.now(),
        ),
    )
    op.create_index("ix_score_events_owner_id", "score_events", ["owner", "id"])

    op.create_table(
        "bounties",
        sa.Column("number", sa.Integer(), primary_key=True, autoincrement=False),
        sa.Column("owner", sa.Text()),
        sa.Column("author_id", sa.BigInteger()),
        sa.Column("author_name", sa.Text()),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("content", sa.Text(), nullable=False),
        sa.Column("reward", sa.Integer(), nullable=False, server_default="0"),
        sa.Column("time_text", sa.Text()),
        sa.Column("status", sa.Text(), nullable=False, server_default="open"),
        sa.Column("channel_id", sa.BigInteger()),
        sa.Column("message_id", sa.BigInteger()),
        sa.Column("completed_by", sa.BigInteger()),
        sa.Column("completed_at", sa.DateTime(timezone=True)),
        sa.Column(
            "created_at",
            sa.DateTime(timezone=True),
            nullable=False,
            server_default=sa.func.now(),
        ),
    )

    op.create_table(
        "badges",
        sa.Column("id", sa.BigInteger(), primary_key=True, autoincrement=True),
        sa.Column("owner_id", sa.BigInteger(), nullable=False),
        sa.Column("emoji", sa.Text()),
        sa.Column("label", sa.Text(), nullable=False),
        sa.Column("description", sa.Text()),
        sa.Column("color", sa.Integer()),
        sa.Column("awarded_by", sa.BigInteger()),
        sa.Column(
            "awarded_at",
            sa.DateTime(timezone=True),
            nullable=False,
            server_default=sa.func.now(),
        ),
    )
    op.create_index("ix_badges_owner_id", "badges", ["owner_id", "id"])

    op.create_table(
        "bot_state",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("value", JSONB(), nullable=False),
        _now(),
    )


def downgrade() -> None:
    op.drop_table("bot_state")
    op.drop_index("ix_badges_owner_id", table_name="badges")
    op.drop_table("badges")
    op.drop_table("bounties")
    op.drop_index("ix_score_events_owner_id", table_name="score_events")
    op.drop_table("score_events")
    op.drop_table("scores")
