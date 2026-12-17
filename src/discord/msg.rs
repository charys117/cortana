//! Sending and editing messages with raw JSON bodies, and the interaction
//! context the commands use.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use twilight_http::error::ErrorType;
use twilight_model::application::interaction::{Interaction, InteractionData};
use twilight_model::channel::message::Message;
use twilight_model::http::attachment::Attachment;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, MessageMarker, UserMarker};

use super::Bot;
use crate::archive::rows::Author;
use crate::util::iso;

/// An embed under construction (the dict py-cord would send).
#[derive(Clone, Debug, Default)]
pub struct Embed(Map<String, Value>);

impl Embed {
    pub fn new() -> Self {
        let mut m = Map::new();
        m.insert("type".into(), json!("rich"));
        Self(m)
    }
    pub fn title(mut self, t: impl Into<String>) -> Self {
        self.0.insert("title".into(), json!(t.into()));
        self
    }
    pub fn desc(mut self, d: impl Into<String>) -> Self {
        self.0.insert("description".into(), json!(d.into()));
        self
    }
    pub fn color(mut self, c: u32) -> Self {
        self.0.insert("color".into(), json!(c));
        self
    }
    pub fn author(mut self, name: impl Into<String>, icon: impl Into<String>) -> Self {
        self.0.insert(
            "author".into(),
            json!({"name": name.into(), "icon_url": icon.into()}),
        );
        self
    }
    pub fn author_of(self, a: &Author) -> Self {
        self.author(a.display_name(), a.display_avatar_url())
    }
    pub fn image(mut self, url: impl Into<String>) -> Self {
        self.0.insert("image".into(), json!({"url": url.into()}));
        self
    }
    pub fn footer(mut self, text: impl Into<String>, icon: Option<String>) -> Self {
        let mut f = json!({"text": text.into()});
        if let Some(icon) = icon {
            f["icon_url"] = json!(icon);
        }
        self.0.insert("footer".into(), f);
        self
    }
    pub fn timestamp(mut self, at: &DateTime<Utc>) -> Self {
        self.0.insert("timestamp".into(), json!(iso(at)));
        self
    }
    pub fn json(self) -> Value {
        Value::Object(self.0)
    }
}

/// Embed for warnings (tools.warning).
pub fn warning_embed(text: &str) -> Value {
    Embed::new()
        .title("**Warning**")
        .desc(text)
        .color(0xFFC800)
        .json()
}

/// A file uploaded with a message.
pub struct File {
    pub name: String,
    pub bytes: Vec<u8>,
}

fn with_files(mut body: Value, files: &[File]) -> (Value, Vec<Attachment>) {
    let mut atts = Vec::new();
    let mut meta = Vec::new();
    for (i, f) in files.iter().enumerate() {
        atts.push(Attachment::from_bytes(
            f.name.clone(),
            f.bytes.clone(),
            i as u64,
        ));
        meta.push(json!({"id": i, "filename": f.name}));
    }
    if !files.is_empty() {
        body["attachments"] = Value::Array(meta);
    }
    (body, atts)
}

pub fn is_not_found(e: &twilight_http::Error) -> bool {
    matches!(e.kind(), ErrorType::Response { status, .. } if status.get() == 404 || status.get() == 403)
}

impl Bot {
    /// Post a message with a raw JSON body; returns the created message.
    pub async fn send(&self, channel: Id<ChannelMarker>, body: Value) -> Result<Message> {
        self.send_files(channel, body, &[]).await
    }

    pub async fn send_files(
        &self,
        channel: Id<ChannelMarker>,
        body: Value,
        files: &[File],
    ) -> Result<Message> {
        let (body, atts) = with_files(body, files);
        let bytes = serde_json::to_vec(&body)?;
        let mut req = self.http.create_message(channel).payload_json(&bytes);
        if !atts.is_empty() {
            req = req.attachments(&atts);
        }
        Ok(req.await?.model().await?)
    }

    pub async fn send_embed(&self, channel: Id<ChannelMarker>, embed: Value) -> Result<Message> {
        self.send(channel, json!({"embeds": [embed]})).await
    }

    pub async fn warn_channel(&self, channel: Id<ChannelMarker>, text: &str) -> Result<()> {
        self.send_embed(channel, warning_embed(text))
            .await
            .map(|_| ())
    }

    pub async fn edit(
        &self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        body: Value,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(&body)?;
        self.http
            .update_message(channel, message)
            .payload_json(&bytes)
            .await?;
        Ok(())
    }

    /// Fetch one message as raw JSON; `None` if it is gone or unreadable.
    pub async fn fetch_raw(
        &self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
    ) -> Result<Option<Value>> {
        match self.http.message(channel, message).await {
            Ok(resp) => Ok(Some(serde_json::from_slice(&resp.bytes().await?)?)),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// A page of channel history (raw JSON, newest first as Discord sends it).
    pub async fn history_page(
        &self,
        channel: Id<ChannelMarker>,
        after: Option<u64>,
        before: Option<u64>,
        limit: u16,
    ) -> Result<Vec<Value>> {
        let req = self.http.channel_messages(channel).limit(limit);
        let resp = match (after, before) {
            (Some(a), _) => req.after(Id::new(a.max(1))).await?,
            (None, Some(b)) => req.before(Id::new(b)).await?,
            (None, None) => req.await?,
        };
        Ok(serde_json::from_slice(&resp.bytes().await?)?)
    }
}

/// One slash command or component invocation.
pub struct Ctx {
    pub bot: Arc<Bot>,
    pub inter: Interaction,
    responded: AtomicBool,
}

impl Ctx {
    pub fn new(bot: Arc<Bot>, inter: Interaction) -> Self {
        Self {
            bot,
            inter,
            responded: AtomicBool::new(false),
        }
    }

    pub fn user_id(&self) -> Id<UserMarker> {
        self.inter.author_id().expect("interaction without a user")
    }

    pub fn channel_id(&self) -> Id<ChannelMarker> {
        self.inter
            .channel
            .as_ref()
            .map(|c| c.id)
            .expect("interaction without a channel")
    }

    /// The invoking member as an archive-style author (nick, guild avatar).
    pub fn author(&self) -> Author {
        let user = self.inter.author().cloned();
        let mut info = crate::archive::rows::UserInfo::default();
        if let Some(u) = user {
            info = crate::archive::rows::UserInfo {
                id: u.id.get(),
                username: u.name,
                global_name: u.global_name.filter(|g| !g.is_empty()),
                avatar: u.avatar.map(|h| h.to_string()),
                discriminator: u.discriminator.to_string(),
                bot: u.bot,
            };
        }
        let mut author = self.bot.author(info);
        if let Some(m) = &self.inter.member {
            author.member = Some(crate::archive::rows::MemberInfo {
                nick: m.nick.clone().filter(|n| !n.is_empty()),
                avatar: m.avatar.map(|h| h.to_string()),
            });
        }
        author
    }

    pub fn color(&self) -> u32 {
        self.bot.member_color(self.user_id().get())
    }

    pub fn data(&self) -> Option<&InteractionData> {
        self.inter.data.as_ref()
    }

    async fn create(
        &self,
        kind: InteractionResponseType,
        data: Option<InteractionResponseData>,
    ) -> Result<()> {
        let app = self.bot.app_id()?;
        self.bot
            .http
            .interaction(app)
            .create_response(
                self.inter.id,
                &self.inter.token,
                &InteractionResponse { kind, data },
            )
            .await
            .context("interaction response")?;
        self.responded.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Acknowledge now, answer later (shows "thinking").
    pub async fn defer(&self) -> Result<()> {
        if self.responded.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.create(
            InteractionResponseType::DeferredChannelMessageWithSource,
            None,
        )
        .await
    }

    /// Acknowledge a component press without changing its message.
    pub async fn defer_update(&self) -> Result<()> {
        self.create(InteractionResponseType::DeferredUpdateMessage, None)
            .await
    }

    /// `ctx.respond`: the initial response, or a followup once answered.
    pub async fn respond(&self, body: Value) -> Result<()> {
        self.respond_files(body, Vec::new()).await
    }

    pub async fn respond_files(&self, body: Value, files: Vec<File>) -> Result<()> {
        if self.responded.load(Ordering::SeqCst) {
            let app = self.bot.app_id()?;
            let (body, atts) = with_files(body, &files);
            let bytes = serde_json::to_vec(&body)?;
            let client = self.bot.http.interaction(app);
            let mut req = client
                .create_followup(&self.inter.token)
                .payload_json(&bytes);
            if !atts.is_empty() {
                req = req.attachments(&atts);
            }
            req.await.context("interaction followup")?;
            return Ok(());
        }
        let mut data: InteractionResponseData =
            serde_json::from_value(body).context("response body")?;
        if !files.is_empty() {
            data.attachments = Some(
                files
                    .into_iter()
                    .enumerate()
                    .map(|(i, f)| Attachment::from_bytes(f.name, f.bytes, i as u64))
                    .collect(),
            );
        }
        self.create(
            InteractionResponseType::ChannelMessageWithSource,
            Some(data),
        )
        .await
    }

    pub async fn respond_embed(&self, embed: Value) -> Result<()> {
        self.respond(json!({"embeds": [embed]})).await
    }

    pub async fn warning(&self, text: &str) -> Result<()> {
        self.respond_embed(warning_embed(text)).await
    }

    /// Replace the first response (after `defer`, this is how the answer
    /// lands; also used for progress updates).
    pub async fn edit_original(&self, body: Value) -> Result<()> {
        let app = self.bot.app_id()?;
        let bytes = serde_json::to_vec(&body)?;
        self.bot
            .http
            .interaction(app)
            .update_response(&self.inter.token)
            .payload_json(&bytes)
            .await
            .context("interaction edit")?;
        Ok(())
    }

    /// The message our first response created (for later edits).
    pub async fn original(&self) -> Result<Message> {
        let app = self.bot.app_id()?;
        Ok(self
            .bot
            .http
            .interaction(app)
            .response(&self.inter.token)
            .await?
            .model()
            .await?)
    }
}
