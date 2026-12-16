-- Port of alembic revision 001 (initial archive schema). Kept byte-for-byte
-- compatible with the Python bot so either can run against the same database.
-- pg_trgm (and the trigram index below) is created by the migrator only when
-- the server ships the extension.
CREATE TABLE bot_config (
    id integer NOT NULL PRIMARY KEY,
    data jsonb NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE TABLE channels (
    id bigint NOT NULL PRIMARY KEY,
    name text NOT NULL,
    type text NOT NULL,
    parent_id bigint,
    archived boolean DEFAULT false NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE TABLE users (
    id bigint NOT NULL PRIMARY KEY,
    username text NOT NULL,
    display_name text,
    is_bot boolean DEFAULT false NOT NULL,
    avatar_url text,
    updated_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE TABLE messages (
    id bigint NOT NULL PRIMARY KEY,
    channel_id bigint NOT NULL REFERENCES channels (id),
    author_id bigint NOT NULL REFERENCES users (id),
    author_name text NOT NULL,
    content text,
    created_at timestamp with time zone NOT NULL,
    edited_at timestamp with time zone,
    type text DEFAULT 'default' NOT NULL,
    reply_to_id bigint,
    pinned boolean DEFAULT false NOT NULL,
    deleted_at timestamp with time zone,
    embeds jsonb,
    stickers jsonb,
    synced_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE INDEX ix_messages_channel_id_id ON messages (channel_id, id);
CREATE TABLE message_versions (
    id bigserial NOT NULL PRIMARY KEY,
    message_id bigint NOT NULL REFERENCES messages (id),
    content text,
    embeds jsonb,
    edited_at timestamp with time zone,
    captured_at timestamp with time zone DEFAULT now() NOT NULL
);
CREATE INDEX ix_message_versions_message_id ON message_versions (message_id);
CREATE TABLE attachments (
    id text NOT NULL PRIMARY KEY,
    message_id bigint NOT NULL REFERENCES messages (id),
    kind text NOT NULL,
    filename text,
    content_type text,
    size bigint,
    width integer,
    height integer,
    source_url text NOT NULL,
    content_hash text,
    storage_key text,
    encrypted boolean DEFAULT false NOT NULL,
    downloaded boolean DEFAULT false NOT NULL,
    download_attempts integer DEFAULT '0' NOT NULL,
    downloaded_at timestamp with time zone
);
CREATE INDEX ix_attachments_message_id ON attachments (message_id);
CREATE TABLE reactions (
    message_id bigint NOT NULL REFERENCES messages (id),
    emoji text NOT NULL,
    user_id bigint NOT NULL,
    count integer DEFAULT '1' NOT NULL,
    removed_at timestamp with time zone,
    PRIMARY KEY (message_id, emoji, user_id)
);
CREATE TABLE sync_status (
    channel_id bigint NOT NULL PRIMARY KEY REFERENCES channels (id),
    last_message_id bigint DEFAULT '0' NOT NULL,
    last_sync_at timestamp with time zone,
    message_count bigint DEFAULT '0' NOT NULL
);
