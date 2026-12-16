-- Port of alembic revision 003: scores, bounties, badges and bot_state.
CREATE TABLE scores (
    owner text NOT NULL PRIMARY KEY,
    amount bigint DEFAULT '0' NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE TABLE score_events (
    id bigserial NOT NULL PRIMARY KEY,
    owner text NOT NULL,
    delta bigint NOT NULL,
    amount_after bigint NOT NULL,
    description text,
    source text NOT NULL,
    actor_id bigint,
    bounty_number integer,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE INDEX ix_score_events_owner_id ON score_events (owner, id);
CREATE TABLE bounties (
    number integer NOT NULL PRIMARY KEY,
    owner text,
    author_id bigint,
    author_name text,
    kind text NOT NULL,
    content text NOT NULL,
    reward integer DEFAULT '0' NOT NULL,
    time_text text,
    status text DEFAULT 'open' NOT NULL,
    channel_id bigint,
    message_id bigint,
    completed_by bigint,
    completed_at timestamp with time zone,
    created_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE TABLE badges (
    id bigserial NOT NULL PRIMARY KEY,
    owner_id bigint NOT NULL,
    emoji text,
    label text NOT NULL,
    description text,
    color integer,
    awarded_by bigint,
    awarded_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE INDEX ix_badges_owner_id ON badges (owner_id, id);
CREATE TABLE bot_state (
    key text NOT NULL PRIMARY KEY,
    value jsonb NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);
