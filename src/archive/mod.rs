//! Archiving Discord messages, attachments and reactions to PostgreSQL.
//!
//! Real-time: gateway listeners (discord::listen) archive each message as it
//! arrives. Safety net: `sync_all` (daily and /sync) scans every channel from
//! its cursor minus a rescan window.

pub mod download;
pub mod rows;

use std::time::Instant;

use anyhow::Result;
use chrono::{Duration, Utc};
use serde_json::Value;
use sqlx::{PgConnection, Row};
use twilight_http::request::channel::reaction::RequestReactionType;
use twilight_model::channel::{Channel, ChannelType};
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, MessageMarker};

use crate::discord::Bot;
use crate::util::time_snowflake;
use rows::{Author, attachment_rows, channel_type_name, emoji_json_text, message_row, sf};

/// user_id stored for reactions whose reactors could not be listed.
pub const UNKNOWN_USER_ID: i64 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    New,
    Updated,
    Unchanged,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SyncStats {
    pub new: u64,
    pub updated: u64,
    pub downloaded: u64,
    pub failed: u64,
}

/// A `channels` row.
#[derive(Clone, Debug)]
pub struct ChannelRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub parent_id: Option<i64>,
    pub position: Option<i32>,
    pub archived: bool,
}

impl ChannelRow {
    pub fn from_channel(ch: &Channel) -> Self {
        Self {
            id: ch.id.get() as i64,
            name: ch.name.clone().unwrap_or_default(),
            kind: channel_type_name(u8::from(ch.kind) as u64),
            parent_id: ch.parent_id.map(|p| p.get() as i64),
            position: ch.position,
            archived: ch.thread_metadata.as_ref().is_some_and(|t| t.archived),
        }
    }
}

pub async fn upsert_channel(conn: &mut PgConnection, ch: &ChannelRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO channels (id, name, type, parent_id, position, archived, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, now()) ON CONFLICT (id) DO UPDATE SET \
         name = excluded.name, type = excluded.type, parent_id = excluded.parent_id, \
         position = excluded.position, archived = excluded.archived, updated_at = excluded.updated_at",
    )
    .bind(ch.id)
    .bind(&ch.name)
    .bind(&ch.kind)
    .bind(ch.parent_id)
    .bind(ch.position)
    .bind(ch.archived)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn upsert_user(conn: &mut PgConnection, a: &Author) -> Result<()> {
    sqlx::query(
        "INSERT INTO users (id, username, display_name, is_bot, avatar_url, updated_at) \
         VALUES ($1, $2, $3, $4, $5, now()) ON CONFLICT (id) DO UPDATE SET \
         username = excluded.username, display_name = excluded.display_name, is_bot = excluded.is_bot, \
         avatar_url = excluded.avatar_url, updated_at = excluded.updated_at",
    )
    .bind(a.user.id as i64)
    .bind(&a.user.username)
    .bind(a.display_name())
    .bind(a.user.bot)
    .bind(a.display_avatar_url())
    .execute(conn)
    .await?;
    Ok(())
}

/// Reactor rows for one message: (emoji, user_id, count).
pub type ReactionRows = Vec<(String, i64, i32)>;

/// Write one message (author, row, attachments, reactions) in a transaction.
pub async fn store_message(
    conn: &mut PgConnection,
    msg: &Value,
    author: &Author,
    guild_name: &str,
    reactions: Option<&ReactionRows>,
) -> Result<Outcome> {
    let Some(row) = message_row(msg, author, guild_name) else {
        anyhow::bail!("message without id/channel_id");
    };
    upsert_user(conn, author).await?;
    let existing = sqlx::query("SELECT content, embeds FROM messages WHERE id = $1 FOR UPDATE")
        .bind(row.id)
        .fetch_optional(&mut *conn)
        .await?;
    let outcome = match existing {
        None => {
            sqlx::query(
                "INSERT INTO messages (id, channel_id, author_id, author_name, content, created_at, edited_at, \
                 type, reply_to_id, pinned, embeds, stickers, synced_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, now())",
            )
            .bind(row.id)
            .bind(row.channel_id)
            .bind(row.author_id)
            .bind(&row.author_name)
            .bind(&row.content)
            .bind(row.created_at)
            .bind(row.edited_at)
            .bind(&row.kind)
            .bind(row.reply_to_id)
            .bind(row.pinned)
            .bind(&row.embeds)
            .bind(&row.stickers)
            .execute(&mut *conn)
            .await?;
            Outcome::New
        }
        Some(old) => {
            let old_content: Option<String> = old.try_get("content")?;
            let old_embeds: Option<Value> = old.try_get("embeds")?;
            if old_content != row.content || old_embeds != row.embeds {
                sqlx::query(
                    "INSERT INTO message_versions (message_id, content, embeds, edited_at, captured_at) \
                     SELECT id, content, embeds, edited_at, now() FROM messages WHERE id = $1",
                )
                .bind(row.id)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "UPDATE messages SET channel_id = $2, author_id = $3, author_name = $4, content = $5, \
                     created_at = $6, edited_at = $7, type = $8, reply_to_id = $9, pinned = $10, embeds = $11, \
                     stickers = $12, synced_at = now() WHERE id = $1",
                )
                .bind(row.id)
                .bind(row.channel_id)
                .bind(row.author_id)
                .bind(&row.author_name)
                .bind(&row.content)
                .bind(row.created_at)
                .bind(row.edited_at)
                .bind(&row.kind)
                .bind(row.reply_to_id)
                .bind(row.pinned)
                .bind(&row.embeds)
                .bind(&row.stickers)
                .execute(&mut *conn)
                .await?;
                Outcome::Updated
            } else {
                sqlx::query("UPDATE messages SET pinned = $2, edited_at = $3 WHERE id = $1")
                    .bind(row.id)
                    .bind(row.pinned)
                    .bind(row.edited_at)
                    .execute(&mut *conn)
                    .await?;
                Outcome::Unchanged
            }
        }
    };
    for att in attachment_rows(msg) {
        sqlx::query(
            "INSERT INTO attachments (id, message_id, kind, filename, content_type, size, width, height, source_url) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) ON CONFLICT (id) DO UPDATE SET \
             source_url = excluded.source_url, download_attempts = 0 WHERE NOT attachments.downloaded",
        )
        .bind(&att.id)
        .bind(att.message_id)
        .bind(att.kind)
        .bind(&att.filename)
        .bind(&att.content_type)
        .bind(att.size)
        .bind(att.width)
        .bind(att.height)
        .bind(&att.source_url)
        .execute(&mut *conn)
        .await?;
    }
    for (emoji, user_id, count) in reactions.into_iter().flatten() {
        upsert_reaction(&mut *conn, row.id, emoji, *user_id, *count).await?;
    }
    Ok(outcome)
}

pub async fn upsert_reaction(
    conn: &mut PgConnection,
    message_id: i64,
    emoji: &str,
    user_id: i64,
    count: i32,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO reactions (message_id, emoji, user_id, count, removed_at) VALUES ($1, $2, $3, $4, NULL) \
         ON CONFLICT (message_id, emoji, user_id) DO UPDATE SET count = excluded.count, removed_at = NULL",
    )
    .bind(message_id)
    .bind(emoji)
    .bind(user_id)
    .bind(count)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn message_exists(conn: &mut PgConnection, id: i64) -> Result<bool> {
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT id FROM messages WHERE id = $1")
            .bind(id)
            .fetch_optional(conn)
            .await?
            .is_some(),
    )
}

impl Bot {
    /// Whether a channel is archived (cfg guild, not excluded by name).
    pub fn archivable(&self, channel: &Channel) -> bool {
        let cfg = self.cfg();
        channel
            .guild_id
            .is_some_and(|g| Some(g.get()) == cfg.guild_id())
            && !channel
                .name
                .as_deref()
                .is_some_and(|n| cfg.archive_excluded(n))
            && channel.name.is_some()
    }

    pub fn archivable_id(&self, channel: Id<ChannelMarker>) -> Option<Channel> {
        let ch = self.cache.channel(channel)?;
        self.archivable(&ch).then(|| ch.clone())
    }

    /// Everyone who reacted, per emoji (one row per user, or one aggregate
    /// row with user 0 when the list could not be fetched).
    pub async fn fetch_reactions(&self, msg: &Value) -> ReactionRows {
        let mut rows = Vec::new();
        let Some(reactions) = msg.get("reactions").and_then(Value::as_array) else {
            return rows;
        };
        let (Some(channel), Some(message)) = (sf(msg.get("channel_id")), sf(msg.get("id"))) else {
            return rows;
        };
        for reaction in reactions {
            let Some(emoji) = reaction.get("emoji") else {
                continue;
            };
            let text = emoji_json_text(emoji);
            match self
                .reactors(Id::new(channel), Id::new(message), emoji)
                .await
            {
                Ok(users) if !users.is_empty() => {
                    rows.extend(users.into_iter().map(|u| (text.clone(), u as i64, 1)));
                }
                result => {
                    if let Err(e) = result {
                        tracing::warn!(message, emoji = %text, "fetching reactors failed: {e:#}");
                    }
                    let count = reaction.get("count").and_then(Value::as_i64).unwrap_or(1) as i32;
                    rows.push((text, UNKNOWN_USER_ID, count));
                }
            }
        }
        rows
    }

    async fn reactors(
        &self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        emoji: &Value,
    ) -> Result<Vec<u64>> {
        let name = emoji.get("name").and_then(Value::as_str).unwrap_or("_");
        let kind = match sf(emoji.get("id")) {
            Some(id) => RequestReactionType::Custom {
                id: Id::new(id),
                name: Some(name),
            },
            None => RequestReactionType::Unicode { name },
        };
        let mut users = Vec::new();
        let mut after = None;
        loop {
            let mut req = self.http.reactions(channel, message, &kind).limit(100);
            if let Some(a) = after {
                req = req.after(a);
            }
            let page = req.await?.models().await?;
            let n = page.len();
            after = page.last().map(|u| u.id);
            users.extend(page.into_iter().map(|u| u.id.get()));
            if n < 100 {
                break;
            }
        }
        Ok(users)
    }

    /// Archive one raw message with its channel row; returns the outcome.
    pub async fn archive_message(
        &self,
        channel: &ChannelRow,
        msg: &Value,
        with_reactions: bool,
    ) -> Result<Outcome> {
        let Some(author) = self.message_author(msg) else {
            anyhow::bail!("message without author");
        };
        let reactions = if with_reactions {
            Some(self.fetch_reactions(msg).await)
        } else {
            None
        };
        let guild_name = self.guild_name();
        let mut tx = self.pool.begin().await?;
        upsert_channel(&mut tx, channel).await?;
        let outcome = store_message(&mut tx, msg, &author, &guild_name, reactions.as_ref()).await?;
        tx.commit().await?;
        Ok(outcome)
    }

    /// Make sure a message row exists (FK target for reactions); fetch and
    /// archive it if not. False when it cannot be archived.
    pub async fn ensure_message(
        &self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
    ) -> Result<bool> {
        {
            let mut conn = self.pool.acquire().await?;
            if message_exists(&mut conn, message.get() as i64).await? {
                return Ok(true);
            }
        }
        let Some(ch) = self.archivable_id(channel) else {
            return Ok(false);
        };
        let Some(raw) = self.fetch_raw(channel, message).await? else {
            return Ok(false);
        };
        self.archive_message(&ChannelRow::from_channel(&ch), &raw, true)
            .await?;
        Ok(true)
    }

    /// Incrementally archive one channel or thread.
    pub async fn sync_channel(&self, channel: &ChannelRow, full: bool) -> Result<SyncStats> {
        let mut stats = SyncStats::default();
        let status = {
            let mut conn = self.pool.acquire().await?;
            upsert_channel(&mut conn, channel).await?;
            sqlx::query(
                "SELECT last_message_id, message_count FROM sync_status WHERE channel_id = $1",
            )
            .bind(channel.id)
            .fetch_optional(&mut *conn)
            .await?
            .map(|r| (r.get::<i64, _>(0), r.get::<i64, _>(1)))
        };
        let (mut last_id, count) = status.unwrap_or((0, 0));
        let rescan_days = self.cfg().archive_u64("rescan_days", 7) as i64;
        let rescan_from = time_snowflake(Utc::now() - Duration::days(rescan_days));
        let mut after = if full { 0 } else { last_id.min(rescan_from) }.max(0) as u64;
        let started = Instant::now();
        let mut processed = 0u64;
        let id = Id::new(channel.id as u64);
        loop {
            let mut page = self.history_page(id, Some(after), None, 100).await?;
            if page.is_empty() {
                break;
            }
            page.sort_by_key(|m| sf(m.get("id")).unwrap_or(0));
            let n = page.len();
            for msg in &page {
                let mid = sf(msg.get("id")).unwrap_or(0);
                match self.archive_message(channel, msg, true).await? {
                    Outcome::New => stats.new += 1,
                    Outcome::Updated => stats.updated += 1,
                    Outcome::Unchanged => {}
                }
                last_id = last_id.max(mid as i64);
                after = after.max(mid);
                processed += 1;
                if processed.is_multiple_of(500) {
                    tracing::info!(channel = %channel.name, processed, new = stats.new, "syncing");
                }
            }
            if n < 100 {
                break;
            }
        }
        sqlx::query(
            "INSERT INTO sync_status (channel_id, last_message_id, last_sync_at, message_count) \
             VALUES ($1, $2, now(), $3) ON CONFLICT (channel_id) DO UPDATE SET \
             last_message_id = excluded.last_message_id, last_sync_at = excluded.last_sync_at, \
             message_count = excluded.message_count",
        )
        .bind(channel.id)
        .bind(last_id)
        .bind(count + stats.new as i64)
        .execute(&self.pool)
        .await?;
        if stats.new > 0 || stats.updated > 0 {
            tracing::info!(
                channel = %channel.name, new = stats.new, updated = stats.updated,
                ms = started.elapsed().as_millis() as u64, "synced"
            );
        }
        Ok(stats)
    }

    /// Sync every readable text channel and its threads, then download media.
    pub async fn sync_all(&self, full: bool) -> Result<SyncStats> {
        let guild = self
            .guild_id()
            .ok_or_else(|| anyhow::anyhow!("guild_id未配置"))?;
        let me = self.me().ok_or_else(|| anyhow::anyhow!("bot尚未连接"))?;
        let cfg = self.cfg();
        let mut channels: Vec<Channel> = self
            .cache
            .guild_channels(guild)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| self.cache.channel(*id).map(|c| c.clone()))
                    .collect()
            })
            .unwrap_or_default();
        channels.sort_by_key(|c| (c.position.unwrap_or(0), c.id));
        {
            let mut conn = self.pool.acquire().await?;
            for c in channels
                .iter()
                .filter(|c| c.kind == ChannelType::GuildCategory)
            {
                upsert_channel(&mut conn, &ChannelRow::from_channel(c)).await?;
            }
        }
        let active = match self.http.active_threads(guild).await {
            Ok(r) => r.model().await.map(|t| t.threads).unwrap_or_default(),
            Err(e) => {
                tracing::warn!("listing active threads: {e}");
                Vec::new()
            }
        };
        let mut totals = SyncStats::default();
        for channel in channels.iter().filter(|c| {
            c.kind == ChannelType::GuildText || c.kind == ChannelType::GuildAnnouncement
        }) {
            let name = channel.name.clone().unwrap_or_default();
            if cfg.archive_excluded(&name) {
                continue;
            }
            let can_read = self
                .cache
                .permissions()
                .in_channel(me, channel.id)
                .map(|p| p.contains(twilight_model::guild::Permissions::READ_MESSAGE_HISTORY))
                .unwrap_or(false);
            if !can_read {
                tracing::warn!(channel = %name, "skipping: no history permission");
                continue;
            }
            let mut targets = vec![ChannelRow::from_channel(channel)];
            targets.extend(
                active
                    .iter()
                    .filter(|t| t.parent_id == Some(channel.id))
                    .map(ChannelRow::from_channel),
            );
            match self.archived_threads(channel.id).await {
                Ok(threads) => targets.extend(threads.iter().map(ChannelRow::from_channel)),
                Err(e) => tracing::warn!(channel = %name, "listing archived threads: {e:#}"),
            }
            for target in targets {
                match self.sync_channel(&target, full).await {
                    Ok(s) => {
                        totals.new += s.new;
                        totals.updated += s.updated;
                    }
                    Err(e) => tracing::warn!(channel = %target.name, "skipping: {e:#}"),
                }
            }
        }
        let (ok, failed) = self.download_pending(None).await?;
        totals.downloaded = ok;
        totals.failed = failed;
        Ok(totals)
    }

    async fn archived_threads(&self, channel: Id<ChannelMarker>) -> Result<Vec<Channel>> {
        let mut out = Vec::new();
        let mut before: Option<String> = None;
        loop {
            let mut req = self.http.public_archived_threads(channel).limit(100);
            if let Some(b) = &before {
                req = req.before(b);
            }
            let page = req.await?.model().await?;
            before = page
                .threads
                .last()
                .and_then(|t| t.thread_metadata.as_ref())
                .map(|m| m.archive_timestamp.iso_8601().to_string());
            let more = page.has_more.unwrap_or(false);
            out.extend(page.threads);
            if !more || before.is_none() {
                break;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::testdb::TestDb;
    use rows::UserInfo;
    use serde_json::json;

    pub fn author() -> Author {
        Author {
            user: UserInfo {
                id: 42,
                username: "max".into(),
                global_name: Some("Max".into()),
                avatar: None,
                discriminator: "0".into(),
                bot: false,
            },
            member: None,
            guild_id: 1,
        }
    }

    pub fn raw(id: u64, content: &str) -> Value {
        json!({
            "id": id.to_string(), "channel_id": "100", "type": 0, "content": content,
            "author": {"id": "42", "username": "max", "global_name": "Max", "discriminator": "0"},
            "timestamp": "2026-12-16T10:00:00.000000+00:00", "edited_timestamp": null, "pinned": false,
            "embeds": [], "attachments": [{
                "id": "900", "filename": "a.png", "size": 3, "url": "https://cdn.discordapp.com/attachments/100/900/a.png?ex=1",
                "proxy_url": "https://media.discordapp.net/x", "content_type": "image/png", "width": 1, "height": 1
            }],
        })
    }

    pub async fn seed_channel(conn: &mut PgConnection) {
        let ch = ChannelRow {
            id: 100,
            name: "chat".into(),
            kind: "text".into(),
            parent_id: None,
            position: Some(0),
            archived: false,
        };
        upsert_channel(conn, &ch).await.unwrap();
    }

    #[tokio::test]
    async fn store_outcomes() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        let mut conn = db.pool.acquire().await.unwrap();
        seed_channel(&mut conn).await;
        let a = author();
        let reacts = vec![("👍".to_string(), 0i64, 2i32)];
        assert_eq!(
            store_message(&mut conn, &raw(1 << 22, "hi"), &a, "g", Some(&reacts))
                .await
                .unwrap(),
            Outcome::New
        );
        assert_eq!(
            store_message(&mut conn, &raw(1 << 22, "hi"), &a, "g", None)
                .await
                .unwrap(),
            Outcome::Unchanged
        );
        assert_eq!(
            store_message(&mut conn, &raw(1 << 22, "hi!"), &a, "g", None)
                .await
                .unwrap(),
            Outcome::Updated
        );
        let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM message_versions")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(versions, 1);
        let (content, name): (String, String) =
            sqlx::query_as("SELECT content, author_name FROM messages")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!((content.as_str(), name.as_str()), ("hi!", "Max"));
        let att: (String, bool, i32) =
            sqlx::query_as("SELECT kind, downloaded, download_attempts FROM attachments")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(att, ("attachment".into(), false, 0));
        let r: (String, i32) = sqlx::query_as("SELECT emoji, count FROM reactions")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(r, ("👍".into(), 2));
        assert!(message_exists(&mut conn, 1 << 22).await.unwrap());

        // daily report counts: per author, deleted messages excluded
        store_message(&mut conn, &raw(2 << 22, "x"), &a, "g", None)
            .await
            .unwrap();
        store_message(&mut conn, &raw(3 << 22, "y"), &a, "g", None)
            .await
            .unwrap();
        sqlx::query("UPDATE messages SET deleted_at = now() WHERE id = $1")
            .bind(3i64 << 22)
            .execute(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        let counts = crate::state::message_counts(&db.pool, 100, 0, 10 << 22, 7)
            .await
            .unwrap();
        assert_eq!(counts, vec![(42, 2)]);
        assert!(
            crate::state::message_counts(&db.pool, 100, 0, 10 << 22, 42)
                .await
                .unwrap()
                .is_empty()
        );
        db.drop().await;
    }
}
