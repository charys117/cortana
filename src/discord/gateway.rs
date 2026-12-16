//! The gateway loop: keep the cache and waiters current, track health and
//! hand each event to its handler on its own task.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::StreamExt;
use serde_json::Value;
use twilight_gateway::{
    ConfigBuilder, EventTypeFlags, Intents, Message, Shard, ShardId, ShardState,
};
use twilight_model::gateway::event::{Event, GatewayEvent};
use twilight_model::gateway::payload::outgoing::RequestGuildMembers;

use super::Bot;

/// Only what the bot reads: no presences, typing or voice (#7).
pub fn intents() -> Intents {
    Intents::GUILDS
        | Intents::GUILD_MEMBERS
        | Intents::GUILD_EMOJIS_AND_STICKERS
        | Intents::GUILD_MESSAGES
        | Intents::GUILD_MESSAGE_REACTIONS
        | Intents::MESSAGE_CONTENT
}

pub async fn run(bot: Arc<Bot>, token: String) {
    let config = ConfigBuilder::new(token, intents())
        .large_threshold(250)
        .build();
    let mut shard = Shard::with_config(ShardId::ONE, config);
    let _ = bot.shard.set(shard.sender());
    let mut started = false;
    while let Some(item) = shard.next().await {
        update_latency(&bot, &shard);
        let text = match item {
            Ok(Message::Text(text)) => text,
            Ok(Message::Close(frame)) => {
                tracing::warn!(?frame, "gateway connection closed");
                bot.health.mark_disconnected();
                if matches!(shard.state(), ShardState::FatallyClosed) {
                    bot.health.closed.store(true, Ordering::SeqCst);
                    tracing::error!("gateway closed fatally (bad token or intents?)");
                    break;
                }
                continue;
            }
            Err(e) => {
                tracing::warn!("gateway error: {e}");
                continue;
            }
        };
        // MESSAGE_CREATE is archived from the raw payload (exact embeds)
        let raw = text
            .contains("\"t\":\"MESSAGE_CREATE\"")
            .then(|| raw_data(&text))
            .flatten();
        let event = match twilight_gateway::parse(text, EventTypeFlags::all()) {
            Ok(Some(GatewayEvent::Dispatch(_, dispatch))) => Event::from(dispatch),
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!("undecodable gateway event: {e}");
                continue;
            }
        };
        bot.cache.update(&event);
        bot.standby.process(&event);
        match &event {
            Event::Ready(ready) => {
                let _ = bot.me.set(ready.user.id);
                let _ = bot.app_id.set(ready.application.id);
                bot.health.ready.store(true, Ordering::SeqCst);
                bot.health.mark_connected();
                tracing::info!(user = %ready.user.name, version = bot.version, "logged in");
            }
            Event::Resumed => bot.health.mark_connected(),
            Event::GuildCreate(g) if Some(g.id()) == bot.guild_id() => {
                bot.refresh_maps();
                shard.command(&RequestGuildMembers::builder(g.id()).query("", None));
                if !started {
                    started = true;
                    let bot = bot.clone();
                    tokio::spawn(async move { bot.on_guild_ready().await });
                }
            }
            Event::ChannelCreate(_)
            | Event::ChannelUpdate(_)
            | Event::ChannelDelete(_)
            | Event::MemberAdd(_)
            | Event::MemberUpdate(_)
            | Event::MemberRemove(_)
            | Event::MemberChunk(_) => bot.refresh_maps(),
            _ => {}
        }
        dispatch(&bot, event, raw);
    }
    bot.health.closed.store(true, Ordering::SeqCst);
}

fn update_latency(bot: &Bot, shard: &Shard) {
    if let Some(last) = shard.latency().recent().last() {
        bot.health
            .latency_ms
            .store(last.as_millis() as u64, Ordering::Relaxed);
    }
}

fn raw_data(text: &str) -> Option<Value> {
    let mut v: Value = serde_json::from_str(text).ok()?;
    Some(v.get_mut("d")?.take())
}

fn dispatch(bot: &Arc<Bot>, event: Event, raw: Option<Value>) {
    match event {
        Event::MessageCreate(_) => {
            let Some(raw) = raw else { return };
            let bot = bot.clone();
            tokio::spawn(async move {
                // forwarding first (user-visible), archiving after
                if let Err(e) = bot.on_message(&raw).await {
                    tracing::warn!("on_message: {e:#}");
                }
                if let Err(e) = bot.archive_live(&raw).await {
                    tracing::warn!("archiving a new message: {e:#}");
                }
            });
        }
        Event::InteractionCreate(inter) => {
            let bot = bot.clone();
            tokio::spawn(async move { super::commands::handle(bot, inter.0).await });
        }
        Event::MessageUpdate(_)
        | Event::MessageDelete(_)
        | Event::MessageDeleteBulk(_)
        | Event::ReactionAdd(_)
        | Event::ReactionRemove(_)
        | Event::ChannelPinsUpdate(_) => {
            let bot = bot.clone();
            tokio::spawn(async move {
                if let Err(e) = bot.archive_event(&event).await {
                    tracing::warn!(kind = ?event.kind(), "archive listener: {e:#}");
                }
            });
        }
        _ => {}
    }
}

impl Bot {
    /// First time the configured guild is available: persona, commands.
    async fn on_guild_ready(self: Arc<Self>) {
        self.init_persona();
        if let Err(e) = super::commands::register(&self).await {
            tracing::error!("registering slash commands failed: {e:#}");
        }
    }
}
