//! Turning raw Discord message JSON into archive rows.
//!
//! The rows must match what the Python bot (py-cord) stored, otherwise every
//! rescan would record a spurious edit: embeds are rendered like py-cord's
//! `Embed.to_dict()`, system messages get py-cord's `system_content` text and
//! avatar URLs use its asset format.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};

use crate::util::{iso, parse_iso, snowflake_time};

pub const CDN: &str = "https://cdn.discordapp.com";

/// Parse a snowflake that Discord sends as a string (or a number).
pub fn sf(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// The user fields the archive needs, from a raw user object.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UserInfo {
    pub id: u64,
    pub username: String,
    pub global_name: Option<String>,
    pub avatar: Option<String>,
    /// raw discriminator string ("0" for migrated usernames)
    pub discriminator: String,
    pub bot: bool,
}

impl UserInfo {
    pub fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            id: sf(v.get("id"))?,
            username: s(v, "username").unwrap_or_default().to_string(),
            global_name: s(v, "global_name")
                .filter(|g| !g.is_empty())
                .map(str::to_string),
            avatar: s(v, "avatar").map(str::to_string),
            discriminator: match v.get("discriminator") {
                Some(Value::String(d)) => d.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => "0".into(),
            },
            bot: v.get("bot").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    pub fn display_name(&self) -> &str {
        self.global_name.as_deref().unwrap_or(&self.username)
    }

    pub fn default_avatar_url(&self) -> String {
        let index = if self.discriminator == "0" {
            (self.id >> 22) % 6
        } else {
            self.discriminator.parse::<u64>().unwrap_or(0) % 5
        };
        format!("{CDN}/embed/avatars/{index}.png")
    }

    pub fn avatar_url(&self) -> Option<String> {
        self.avatar.as_ref().map(|hash| {
            format!(
                "{CDN}/avatars/{}/{hash}.{}?size=1024",
                self.id,
                image_ext(hash)
            )
        })
    }

    pub fn display_avatar_url(&self) -> String {
        self.avatar_url()
            .unwrap_or_else(|| self.default_avatar_url())
    }
}

/// Guild-specific member overrides.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemberInfo {
    pub nick: Option<String>,
    pub avatar: Option<String>,
}

impl MemberInfo {
    pub fn from_json(v: &Value) -> Self {
        Self {
            nick: s(v, "nick").filter(|n| !n.is_empty()).map(str::to_string),
            avatar: s(v, "avatar").map(str::to_string),
        }
    }
}

/// A user as seen in a guild: what py-cord's Member/User exposes.
#[derive(Clone, Debug, PartialEq)]
pub struct Author {
    pub user: UserInfo,
    pub member: Option<MemberInfo>,
    pub guild_id: u64,
}

impl Author {
    pub fn display_name(&self) -> String {
        self.member
            .as_ref()
            .and_then(|m| m.nick.clone())
            .unwrap_or_else(|| self.user.display_name().to_string())
    }

    pub fn display_avatar_url(&self) -> String {
        if let Some(hash) = self.member.as_ref().and_then(|m| m.avatar.as_ref()) {
            return format!(
                "{CDN}/guilds/{}/users/{}/avatars/{hash}.{}?size=1024",
                self.guild_id,
                self.user.id,
                image_ext(hash)
            );
        }
        self.user.display_avatar_url()
    }
}

fn image_ext(hash: &str) -> &'static str {
    if hash.starts_with("a_") { "gif" } else { "png" }
}

pub fn guild_icon_url(guild_id: u64, hash: &str) -> String {
    format!(
        "{CDN}/icons/{guild_id}/{hash}.{}?size=1024",
        image_ext(hash)
    )
}

pub fn emoji_url(id: u64, animated: bool) -> String {
    format!("{CDN}/emojis/{id}.{}", if animated { "gif" } else { "png" })
}

/// `str(emoji)` as py-cord renders reaction emojis.
pub fn emoji_text(id: Option<u64>, name: Option<&str>, animated: bool) -> String {
    let name = name.filter(|n| !n.is_empty()).unwrap_or("_");
    match id {
        None => name.to_string(),
        Some(id) => format!("<{}:{name}:{id}>", if animated { "a" } else { "" }),
    }
}

/// `str(emoji)` for a raw emoji object (reactions).
pub fn emoji_json_text(v: &Value) -> String {
    emoji_text(
        sf(v.get("id")),
        s(v, "name"),
        v.get("animated").and_then(Value::as_bool).unwrap_or(false),
    )
}

/// py-cord's `MessageType.name`.
pub fn message_type_name(t: u64) -> String {
    const NAMES: [&str; 33] = [
        "default",
        "recipient_add",
        "recipient_remove",
        "call",
        "channel_name_change",
        "channel_icon_change",
        "pins_add",
        "new_member",
        "premium_guild_subscription",
        "premium_guild_tier_1",
        "premium_guild_tier_2",
        "premium_guild_tier_3",
        "channel_follow_add",
        "guild_stream",
        "guild_discovery_disqualified",
        "guild_discovery_requalified",
        "guild_discovery_grace_period_initial_warning",
        "guild_discovery_grace_period_final_warning",
        "thread_created",
        "reply",
        "application_command",
        "thread_starter_message",
        "guild_invite_reminder",
        "context_menu_command",
        "auto_moderation_action",
        "role_subscription_purchase",
        "interaction_premium_upsell",
        "stage_start",
        "stage_end",
        "stage_speaker",
        "stage_raise_hand",
        "stage_topic",
        "guild_application_premium_subscription",
    ];
    NAMES
        .get(t as usize)
        .map(|n| n.to_string())
        .unwrap_or_else(|| format!("unknown_{t}"))
}

/// py-cord's `str(ChannelType)`.
pub fn channel_type_name(t: u64) -> String {
    match t {
        0 => "text",
        1 => "private",
        2 => "voice",
        3 => "group",
        4 => "category",
        5 => "news",
        10 => "news_thread",
        11 => "public_thread",
        12 => "private_thread",
        13 => "stage_voice",
        14 => "directory",
        15 => "forum",
        _ => return format!("unknown_{t}"),
    }
    .to_string()
}

/// py-cord `Embed.from_dict(raw).to_dict()`.
pub fn embed_to_dict(raw: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "footer",
        "image",
        "thumbnail",
        "video",
        "provider",
        "author",
    ] {
        if let Some(v) = raw.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    let fields: Vec<Value> = raw
        .get("fields")
        .and_then(Value::as_array)
        .map(|fields| {
            fields
                .iter()
                .map(|f| {
                    json!({
                        "name": f.get("name").cloned().unwrap_or(Value::Null),
                        "value": f.get("value").cloned().unwrap_or(Value::Null),
                        "inline": f.get("inline").cloned().unwrap_or(Value::Bool(false)),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    out.insert("fields".into(), Value::Array(fields));
    if let Some(color) = raw.get("color") {
        // Colour objects are always truthy in py-cord, so even 0 is kept
        out.insert("color".into(), color.clone());
    }
    if let Some(ts) = raw
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    {
        let rendered = parse_iso(ts)
            .map(|dt| iso(&dt))
            .unwrap_or_else(|| ts.to_string());
        out.insert("timestamp".into(), json!(rendered));
    }
    for key in ["type", "description", "url", "title"] {
        if let Some(v) = raw.get(key).filter(|v| crate::config::truthy(v)) {
            out.insert(key.into(), v.clone());
        }
    }
    Value::Object(out)
}

/// Text of a system message (py-cord `Message.system_content`), or `None`
/// for types it renders as nothing.
pub fn system_content(msg: &Value, guild_name: &str) -> Option<String> {
    let t = msg.get("type").and_then(Value::as_u64).unwrap_or(0);
    let content = s(msg, "content").unwrap_or_default();
    let author = msg
        .get("author")
        .map(|a| s(a, "username").unwrap_or_default())
        .unwrap_or_default();
    let first_mention = || {
        msg.get("mentions")
            .and_then(Value::as_array)
            .and_then(|m| m.first())
            .and_then(|m| s(m, "username"))
            .unwrap_or_default()
            .to_string()
    };
    let boost = |level: Option<u8>| {
        let base = if content.is_empty() {
            format!("{author} just boosted the server!")
        } else {
            format!("{author} just boosted the server **{content}** times!")
        };
        match level {
            None => base,
            Some(l) => format!("{base} {guild_name} has achieved **Level {l}!**"),
        }
    };
    Some(match t {
        0 | 19 => content.to_string(),
        1 => format!("{author} added {} to the thread.", first_mention()),
        2 => format!("{author} removed {} from the thread.", first_mention()),
        4 => format!("{author} changed the channel name: **{content}**"),
        5 => format!("{author} changed the channel icon."),
        6 => format!("{author} pinned a message to this channel."),
        7 => {
            const FORMATS: [&str; 13] = [
                "{0} joined the party.",
                "{0} is here.",
                "Welcome, {0}. We hope you brought pizza.",
                "A wild {0} appeared.",
                "{0} just landed.",
                "{0} just slid into the server.",
                "{0} just showed up!",
                "Welcome {0}. Say hi!",
                "{0} hopped into the server.",
                "Everyone welcome {0}!",
                "Glad you're here, {0}.",
                "Good to see you, {0}.",
                "Yay you made it, {0}!",
            ];
            let id = sf(msg.get("id")).unwrap_or(0);
            let ms = snowflake_time(id).timestamp_millis();
            FORMATS[(ms.rem_euclid(13)) as usize].replace("{0}", author)
        }
        8 => boost(None),
        9 => boost(Some(1)),
        10 => boost(Some(2)),
        11 => boost(Some(3)),
        12 => format!("{author} has added {content} to this channel"),
        14 => "This server has been removed from Server Discovery because it no longer passes all the \
               requirements. Check Server Settings for more details."
            .into(),
        15 => "This server is eligible for Server Discovery again and has been automatically relisted!".into(),
        16 => "This server has failed Discovery activity requirements for 1 week. If this server fails for 4 \
               weeks in a row, it will be automatically removed from Discovery."
            .into(),
        17 => "This server has failed Discovery activity requirements for 3 weeks in a row. If this server \
               fails for 1 more week, it will be removed from Discovery."
            .into(),
        18 => format!("{author} started a thread: **{content}**. See all **threads**."),
        21 => match msg.get("referenced_message").filter(|r| !r.is_null()) {
            Some(r) => s(r, "content").unwrap_or_default().to_string(),
            None => "Sorry, we couldn't load the first message in this thread".into(),
        },
        22 => "Wondering who to invite?\nStart by inviting anyone who can help you build the server!".into(),
        _ => return None,
    })
}

/// py-cord `Message.is_system()`.
pub fn is_system(t: u64) -> bool {
    !matches!(t, 0 | 19 | 20 | 21)
}

/// Columns of a `messages` row (synced_at is set by the database).
#[derive(Clone, Debug, PartialEq)]
pub struct MessageRow {
    pub id: i64,
    pub channel_id: i64,
    pub author_id: i64,
    pub author_name: String,
    pub content: Option<String>,
    pub created_at: DateTime<Utc>,
    pub edited_at: Option<DateTime<Utc>>,
    pub kind: String,
    pub reply_to_id: Option<i64>,
    pub pinned: bool,
    pub embeds: Option<Value>,
    pub stickers: Option<Value>,
}

pub fn message_row(msg: &Value, author: &Author, guild_name: &str) -> Option<MessageRow> {
    let id = sf(msg.get("id"))?;
    let t = msg.get("type").and_then(Value::as_u64).unwrap_or(0);
    let content = if is_system(t) {
        system_content(msg, guild_name)
    } else {
        Some(s(msg, "content").unwrap_or_default().to_string())
    };
    let embeds: Vec<Value> = msg
        .get("embeds")
        .and_then(Value::as_array)
        .map(|e| e.iter().map(embed_to_dict).collect())
        .unwrap_or_default();
    let stickers: Vec<Value> = msg
        .get("sticker_items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|st| {
                    let sid = sf(st.get("id")).unwrap_or(0);
                    let ext = match st.get("format_type").and_then(Value::as_u64) {
                        Some(3) => "json",
                        Some(4) => "gif",
                        _ => "png",
                    };
                    json!({"id": sid, "name": st.get("name").cloned().unwrap_or(Value::Null),
                           "url": format!("{CDN}/stickers/{sid}.{ext}")})
                })
                .collect()
        })
        .unwrap_or_default();
    Some(MessageRow {
        id: id as i64,
        channel_id: sf(msg.get("channel_id"))? as i64,
        author_id: author.user.id as i64,
        author_name: author.display_name(),
        content,
        created_at: snowflake_time(id),
        edited_at: s(msg, "edited_timestamp").and_then(parse_iso),
        kind: message_type_name(t),
        reply_to_id: msg
            .get("message_reference")
            .and_then(|r| sf(r.get("message_id")))
            .map(|v| v as i64),
        pinned: msg.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        embeds: (!embeds.is_empty()).then(|| Value::Array(embeds)),
        stickers: (!stickers.is_empty()).then(|| Value::Array(stickers)),
    })
}

/// Columns of an `attachments` row before download.
#[derive(Clone, Debug, PartialEq)]
pub struct AttachmentRow {
    pub id: String,
    pub message_id: i64,
    pub kind: &'static str,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub size: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub source_url: String,
}

/// Attachment id for embed media: sha1 of the URL without its query string
/// (CDN signature params change on every fetch).
pub fn stable_url_id(url: &str) -> String {
    let (head, fragment) = match url.split_once('#') {
        Some((h, f)) => (h, Some(f)),
        None => (url, None),
    };
    let mut base = head
        .split_once('?')
        .map(|(b, _)| b)
        .unwrap_or(head)
        .to_string();
    if let Some(f) = fragment {
        base.push('#');
        base.push_str(f);
    }
    hex::encode(Sha1::digest(base.as_bytes()))
}

fn int(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_i64)
}

pub fn attachment_rows(msg: &Value) -> Vec<AttachmentRow> {
    let Some(mid) = sf(msg.get("id")) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for att in msg
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = sf(att.get("id")) else {
            continue;
        };
        rows.push(AttachmentRow {
            id: id.to_string(),
            message_id: mid as i64,
            kind: "attachment",
            filename: s(att, "filename").map(str::to_string),
            content_type: s(att, "content_type").map(str::to_string),
            size: int(att.get("size")),
            width: int(att.get("width")).map(|v| v as i32),
            height: int(att.get("height")).map(|v| v as i32),
            source_url: s(att, "url").unwrap_or_default().to_string(),
        });
    }
    for embed in msg
        .get("embeds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for (kind, key) in [("embed_image", "image"), ("embed_thumbnail", "thumbnail")] {
            let Some(media) = embed.get(key) else {
                continue;
            };
            let url = s(media, "proxy_url")
                .filter(|u| !u.is_empty())
                .or_else(|| s(media, "url"));
            let Some(url) = url.filter(|u| !u.is_empty()) else {
                continue;
            };
            rows.push(AttachmentRow {
                id: stable_url_id(url),
                message_id: mid as i64,
                kind,
                filename: None,
                content_type: None,
                size: None,
                width: int(media.get("width")).map(|v| v as i32),
                height: int(media.get("height")).map(|v| v as i32),
                source_url: url.to_string(),
            });
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embed_dict_matches_pycord() {
        let raw = json!({
            "type": "rich", "title": "", "description": "d", "color": 0,
            "timestamp": "2026-01-02T03:04:05.120Z",
            "image": {"url": "u", "proxy_url": "p", "width": 1, "height": 2, "flags": 0},
            "fields": [{"name": "n", "value": "v"}],
            "unknown": 1,
        });
        assert_eq!(
            embed_to_dict(&raw),
            json!({
                "type": "rich", "description": "d", "color": 0,
                "timestamp": "2026-01-02T03:04:05.120000+00:00",
                "image": {"url": "u", "proxy_url": "p", "width": 1, "height": 2, "flags": 0},
                "fields": [{"name": "n", "value": "v", "inline": false}],
            })
        );
        assert_eq!(embed_to_dict(&json!({})), json!({"fields": []}));
    }

    #[test]
    fn stable_ids_ignore_query() {
        let a = stable_url_id("https://media.discordapp.net/x.png?ex=1&is=2");
        assert_eq!(a, stable_url_id("https://media.discordapp.net/x.png?ex=3"));
        assert_eq!(
            a,
            hex::encode(Sha1::digest(b"https://media.discordapp.net/x.png"))
        );
        assert_eq!(
            stable_url_id("https://a/b?q#frag"),
            hex::encode(Sha1::digest(b"https://a/b#frag"))
        );
    }

    #[test]
    fn avatars_and_names() {
        let user = UserInfo::from_json(&json!({
            "id": "80351110224678912", "username": "nelly", "global_name": null,
            "avatar": "a_abc", "discriminator": "0"
        }))
        .unwrap();
        assert_eq!(
            user.display_avatar_url(),
            "https://cdn.discordapp.com/avatars/80351110224678912/a_abc.gif?size=1024"
        );
        let mut plain = user.clone();
        plain.avatar = None;
        assert_eq!(
            plain.default_avatar_url(),
            format!(
                "{CDN}/embed/avatars/{}.png",
                (80351110224678912u64 >> 22) % 6
            )
        );
        plain.discriminator = "1337".into();
        assert_eq!(
            plain.default_avatar_url(),
            format!("{CDN}/embed/avatars/2.png")
        );
        let author = Author {
            user: user.clone(),
            member: Some(MemberInfo {
                nick: Some("N".into()),
                avatar: Some("h".into()),
            }),
            guild_id: 5,
        };
        assert_eq!(author.display_name(), "N");
        assert_eq!(
            author.display_avatar_url(),
            "https://cdn.discordapp.com/guilds/5/users/80351110224678912/avatars/h.png?size=1024"
        );
        let author = Author {
            user,
            member: None,
            guild_id: 5,
        };
        assert_eq!(author.display_name(), "nelly");
    }

    #[test]
    fn system_messages() {
        let base = json!({"id": "1", "type": 6, "content": "", "author": {"username": "max"}});
        assert_eq!(
            system_content(&base, "G").unwrap(),
            "max pinned a message to this channel."
        );
        let mut m = base.clone();
        m["type"] = json!(9);
        assert_eq!(
            system_content(&m, "G").unwrap(),
            "max just boosted the server! G has achieved **Level 1!**"
        );
        m["type"] = json!(3);
        assert_eq!(system_content(&m, "G"), None);
        m["type"] = json!(7);
        // created_at_ms % 13 picks the greeting
        let ms = snowflake_time(1).timestamp_millis();
        assert!(system_content(&m, "G").unwrap().contains("max"));
        assert_eq!(ms.rem_euclid(13), DISCORD_EPOCH_REM);
        assert_eq!(message_type_name(19), "reply");
        assert_eq!(message_type_name(99), "unknown_99");
        assert_eq!(channel_type_name(11), "public_thread");
        assert_eq!(emoji_text(Some(5), Some("x"), true), "<a:x:5>");
        assert_eq!(emoji_text(None, Some("👍"), false), "👍");
    }

    const DISCORD_EPOCH_REM: i64 = crate::util::DISCORD_EPOCH_MS % 13;

    #[test]
    fn rows_from_message() {
        let msg = json!({
            "id": "1100000000000000000", "channel_id": "2", "type": 19, "content": "hi",
            "author": {"id": "3", "username": "u", "discriminator": "0"},
            "edited_timestamp": "2026-01-02T03:04:05.000000+00:00",
            "message_reference": {"message_id": "9"}, "pinned": true,
            "attachments": [{"id": "10", "filename": "a.png", "url": "https://x/a.png", "size": 5,
                             "content_type": "image/png", "width": 1, "height": 1}],
            "embeds": [{"type": "image", "thumbnail": {"url": "https://x/t.png", "proxy_url": "https://p/t.png?x=1"}}],
            "sticker_items": [{"id": "11", "name": "s", "format_type": 3}],
        });
        let author = Author {
            user: UserInfo::from_json(&msg["author"]).unwrap(),
            member: None,
            guild_id: 1,
        };
        let row = message_row(&msg, &author, "G").unwrap();
        assert_eq!(row.kind, "reply");
        assert_eq!(row.reply_to_id, Some(9));
        assert_eq!(row.content.as_deref(), Some("hi"));
        assert_eq!(
            row.stickers.unwrap(),
            json!([{"id": 11, "name": "s", "url": format!("{CDN}/stickers/11.json")}])
        );
        let atts = attachment_rows(&msg);
        assert_eq!(atts.len(), 2);
        assert_eq!(atts[1].kind, "embed_thumbnail");
        assert_eq!(atts[1].source_url, "https://p/t.png?x=1");
        assert_eq!(atts[1].id, stable_url_id("https://p/t.png"));
    }
}
