//! Reactions to messages: keyword/link forwarding (functions.py) and the
//! real-time archive listeners (listeners.py).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use regex::Regex;
use serde_json::{Value, json};
use twilight_http::request::channel::reaction::RequestReactionType;
use twilight_model::channel::Channel;
use twilight_model::channel::message::EmojiReactionType;
use twilight_model::gateway::event::Event;
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, MessageMarker};

use super::Bot;
use super::msg::{Embed, warning_embed};
use crate::archive::rows::{embed_to_dict, emoji_text, sf};
use crate::archive::{ChannelRow, upsert_reaction};
use crate::config::value_text;

/// Channels whose messages are checked for keywords and links (#16: configurable).
pub const DEFAULT_LISTEN: [&str; 3] = ["chat", "night", "test"];

/// A reaction emoji from config text: `<:name:id>`, `<a:name:id>` or unicode.
pub fn parse_emoji(text: &str) -> RequestReactionType<'_> {
    let re = Regex::new(r"^<a?:([A-Za-z0-9_~]*):(\d+)>$").unwrap();
    if let Some(c) = re.captures(text)
        && let Some(id) = c
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .and_then(Id::new_checked)
    {
        let name = c.get(1).map(|m| m.as_str()).filter(|n| !n.is_empty());
        return RequestReactionType::Custom { id, name };
    }
    RequestReactionType::Unicode { name: text }
}

impl Bot {
    pub fn listened(&self, channel_name: &str) -> bool {
        match self.cfg().get("listen_channels").and_then(Value::as_array) {
            Some(names) => names.iter().any(|n| n.as_str() == Some(channel_name)),
            None => DEFAULT_LISTEN.contains(&channel_name),
        }
    }

    /// A channel from the cache, or from the API when not cached (threads).
    pub async fn channel_info(&self, id: Id<ChannelMarker>) -> Option<Channel> {
        if let Some(ch) = self.cache.channel(id) {
            return Some(ch.clone());
        }
        self.http.channel(id).await.ok()?.model().await.ok()
    }

    pub async fn react_persona(
        &self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
    ) -> Result<()> {
        if let Some(emoji) = self.persona_emoji() {
            self.http
                .create_reaction(channel, message, &parse_emoji(&emoji))
                .await?;
        }
        Ok(())
    }

    /// on_message for the listened channels (raw MESSAGE_CREATE payload).
    pub async fn on_message(self: &Arc<Self>, msg: &Value) -> Result<()> {
        let (Some(channel), Some(id)) = (sf(msg.get("channel_id")), sf(msg.get("id"))) else {
            return Ok(());
        };
        let author_id = msg.get("author").and_then(|a| sf(a.get("id")));
        if author_id.is_none() || author_id == self.me().map(|m| m.get()) {
            return Ok(());
        }
        if msg.get("guild_id").is_none() {
            return Ok(()); // DMs have no channel name
        }
        let channel = Id::new(channel);
        let Some(info) = self.channel_info(channel).await else {
            return Ok(());
        };
        if !info.name.as_deref().is_some_and(|n| self.listened(n)) {
            return Ok(());
        }
        let content = msg.get("content").and_then(Value::as_str).unwrap_or("");
        let attachments = msg
            .get("attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !attachments.is_empty() && !content.is_empty() {
            self.archive_keyword(channel, Id::new(id), msg, content, &attachments[0])
                .await
        } else if content.contains("https://") || content.contains("http://") {
            self.archive_embed(channel, Id::new(id), msg, content).await
        } else {
            Ok(())
        }
    }

    async fn archive_keyword(
        &self,
        channel: Id<ChannelMarker>,
        id: Id<MessageMarker>,
        msg: &Value,
        content: &str,
        first: &Value,
    ) -> Result<()> {
        let cfg = self.cfg();
        let Some(rules) = cfg.obj("archive_keyword") else {
            return Ok(());
        };
        for (target, keywords) in rules {
            let words: Vec<String> = keywords
                .as_array()
                .into_iter()
                .flatten()
                .map(value_text)
                .collect();
            let Ok(re) = Regex::new(&words.join("|")) else {
                tracing::warn!(target = %target, "invalid archive_keyword pattern");
                continue;
            };
            if !re.is_match(content) {
                continue;
            }
            let Some(dest) = self.channel_named(target) else {
                tracing::warn!(target = %target, "archive_keyword channel not found");
                return Ok(());
            };
            let url = first.get("url").and_then(Value::as_str).unwrap_or("");
            let ctype = first
                .get("content_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            if ctype.contains("video") {
                self.send(dest, json!({"content": url})).await?;
            } else {
                let author = self
                    .message_author(msg)
                    .ok_or_else(|| anyhow::anyhow!("no author"))?;
                let embed = Embed::new()
                    .desc(content)
                    .color(self.member_color(author.user.id))
                    .author_of(&author)
                    .image(url)
                    .json();
                self.send_embed(dest, embed).await?;
            }
            self.react_persona(channel, id).await?;
            return Ok(());
        }
        Ok(())
    }

    async fn archive_embed(
        &self,
        channel: Id<ChannelMarker>,
        id: Id<MessageMarker>,
        msg: &Value,
        content: &str,
    ) -> Result<()> {
        let cfg = self.cfg();
        let Some(rules) = cfg.obj("archive_embed") else {
            return Ok(());
        };
        for (target, urls) in rules {
            let hit = urls
                .as_array()
                .into_iter()
                .flatten()
                .map(value_text)
                .any(|u| content.contains(&u));
            if !hit {
                continue;
            }
            let mut embeds = msg
                .get("embeds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if embeds.is_empty() {
                embeds = self.wait_for_embeds(channel, id).await?;
            }
            let Some(first) = embeds.first() else {
                self.send(channel, json!({"embeds": [warning_embed("自动embed失败")]}))
                    .await?;
                return Ok(());
            };
            let Some(dest) = self.channel_named(target) else {
                tracing::warn!(target = %target, "archive_embed channel not found");
                return Ok(());
            };
            self.send_embed(dest, embed_to_dict(first)).await?;
            self.react_persona(channel, id).await?;
            return Ok(());
        }
        Ok(())
    }

    /// Wait up to 5 s for Discord to attach link previews to a message.
    async fn wait_for_embeds(
        &self,
        channel: Id<ChannelMarker>,
        id: Id<MessageMarker>,
    ) -> Result<Vec<Value>> {
        let wait = self.standby.wait_for(self.guild_id().unwrap_or(Id::new(1)), move |e: &Event| {
            matches!(e, Event::MessageUpdate(u) if u.id == id && !u.embeds.is_empty())
        });
        if tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .is_err()
        {
            // the update may have raced the waiter: look once more
            if let Some(raw) = self.fetch_raw(channel, id).await? {
                return Ok(raw
                    .get("embeds")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default());
            }
            return Ok(Vec::new());
        }
        let raw = self.fetch_raw(channel, id).await?;
        Ok(raw
            .and_then(|r| r.get("embeds").and_then(Value::as_array).cloned())
            .unwrap_or_default())
    }

    /// Archive a freshly created message and download its media.
    pub async fn archive_live(&self, msg: &Value) -> Result<()> {
        let Some(channel) = sf(msg.get("channel_id")).and_then(Id::new_checked) else {
            return Ok(());
        };
        if msg.get("guild_id").is_none() {
            return Ok(());
        }
        let Some(info) = self.channel_info(channel).await else {
            return Ok(());
        };
        if !self.archivable(&info) {
            return Ok(());
        }
        self.archive_message(&ChannelRow::from_channel(&info), msg, true)
            .await?;
        let has_media = msg
            .get("attachments")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
            || msg
                .get("embeds")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
        if has_media {
            let id = sf(msg.get("id")).unwrap_or(0) as i64;
            self.download_pending(Some(id)).await?;
        }
        Ok(())
    }

    /// The archive side of the other gateway events.
    pub async fn archive_event(&self, event: &Event) -> Result<()> {
        match event {
            Event::MessageUpdate(u) => {
                let Some(info) = self.channel_info(u.channel_id).await else {
                    return Ok(());
                };
                if !self.archivable(&info) {
                    return Ok(());
                }
                if let Some(raw) = self.fetch_raw(u.channel_id, u.id).await? {
                    self.archive_live(&raw_with_guild(raw, info.guild_id.map(|g| g.get())))
                        .await?;
                }
            }
            Event::MessageDelete(d) => self.mark_deleted(&[d.id.get() as i64]).await?,
            Event::MessageDeleteBulk(d) => {
                let ids: Vec<i64> = d.ids.iter().map(|i| i.get() as i64).collect();
                self.mark_deleted(&ids).await?;
            }
            Event::ReactionAdd(r) => {
                if r.guild_id.is_none() || !self.ensure_message(r.channel_id, r.message_id).await? {
                    return Ok(());
                }
                let mut conn = self.pool.acquire().await?;
                upsert_reaction(
                    &mut conn,
                    r.message_id.get() as i64,
                    &reaction_text(&r.emoji),
                    r.user_id.get() as i64,
                    1,
                )
                .await?;
            }
            Event::ReactionRemove(r) => {
                sqlx::query(
                    "UPDATE reactions SET removed_at = now() WHERE message_id = $1 AND emoji = $2 AND user_id = $3",
                )
                .bind(r.message_id.get() as i64)
                .bind(reaction_text(&r.emoji))
                .bind(r.user_id.get() as i64)
                .execute(&self.pool)
                .await?;
            }
            Event::ChannelPinsUpdate(p) => {
                let Some(info) = self.channel_info(p.channel_id).await else {
                    return Ok(());
                };
                if !self.archivable(&info) {
                    return Ok(());
                }
                let mut ids = Vec::new();
                let mut before = None;
                loop {
                    let mut req = self.http.pins(p.channel_id).limit(50);
                    if let Some(b) = before {
                        req = req.before(b);
                    }
                    let page = req.await?.model().await?;
                    for pin in &page.items {
                        if self.ensure_message(p.channel_id, pin.message.id).await? {
                            ids.push(pin.message.id.get() as i64);
                        }
                    }
                    before = page.items.last().map(|pin| pin.pinned_at);
                    if !page.has_more || before.is_none() {
                        break;
                    }
                }
                sqlx::query("UPDATE messages SET pinned = (id = ANY($2)) WHERE channel_id = $1")
                    .bind(p.channel_id.get() as i64)
                    .bind(&ids)
                    .execute(&self.pool)
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn mark_deleted(&self, ids: &[i64]) -> Result<()> {
        sqlx::query(
            "UPDATE messages SET deleted_at = now() WHERE id = ANY($1) AND deleted_at IS NULL",
        )
        .bind(ids)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

fn raw_with_guild(mut raw: Value, guild: Option<u64>) -> Value {
    if let (Some(g), Some(obj)) = (guild, raw.as_object_mut()) {
        obj.entry("guild_id").or_insert(json!(g.to_string()));
    }
    raw
}

/// `str(payload.emoji)` for gateway reaction events.
pub fn reaction_text(emoji: &EmojiReactionType) -> String {
    match emoji {
        EmojiReactionType::Custom { animated, id, name } => {
            emoji_text(Some(id.get()), name.as_deref(), *animated)
        }
        EmojiReactionType::Unicode { name } => name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_parsing() {
        assert!(matches!(
            parse_emoji("<:cortana:123>"),
            RequestReactionType::Custom {
                name: Some("cortana"),
                ..
            }
        ));
        assert!(matches!(
            parse_emoji("<a:x:5>"),
            RequestReactionType::Custom { .. }
        ));
        assert!(matches!(
            parse_emoji("🥳"),
            RequestReactionType::Unicode { name: "🥳" }
        ));
    }
}
