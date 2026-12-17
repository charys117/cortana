//! The Discord side: shared bot context, gateway loop, commands and the
//! jobs that post to Discord.

pub mod ai_cmd;
pub mod commands;
pub mod daily;
pub mod gateway;
pub mod listen;
pub mod msg;
pub mod persona;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::watch;
use twilight_cache_inmemory::{DefaultInMemoryCache, ResourceType};
use twilight_gateway::MessageSender;
use twilight_http::Client as Http;
use twilight_model::channel::ChannelType;
use twilight_model::id::Id;
use twilight_model::id::marker::{ApplicationMarker, ChannelMarker, GuildMarker, UserMarker};
use twilight_standby::Standby;

use crate::archive::rows::{Author, MemberInfo, UserInfo};
use crate::config::{Config, Obj};
use crate::mediacrypto::Key;

/// Gateway connection state for /healthz.
#[derive(Default)]
pub struct Health {
    pub ready: std::sync::atomic::AtomicBool,
    pub closed: std::sync::atomic::AtomicBool,
    pub disconnected_since: Mutex<Option<Instant>>,
    /// last heartbeat round trip in ms; u64::MAX = unknown
    pub latency_ms: std::sync::atomic::AtomicU64,
}

impl Health {
    pub fn new() -> Self {
        let h = Self::default();
        h.latency_ms
            .store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        // not connected yet: count the wait toward the grace period
        *h.disconnected_since.lock().unwrap() = Some(Instant::now());
        h
    }

    pub fn mark_connected(&self) {
        *self.disconnected_since.lock().unwrap() = None;
    }

    pub fn mark_disconnected(&self) {
        let mut since = self.disconnected_since.lock().unwrap();
        if since.is_none() {
            *since = Some(Instant::now());
        }
    }
}

/// The current persona (bot identity), as cortana.py kept it.
#[derive(Clone, Debug, Default)]
pub struct Persona {
    pub name: Option<String>,
    pub display_name: String,
    pub color: u32,
}

pub struct Bot {
    pub http: Arc<Http>,
    pub cache: DefaultInMemoryCache,
    pub standby: Standby,
    pub pool: PgPool,
    cfg: RwLock<Arc<Config>>,
    pub app_id: OnceLock<Id<ApplicationMarker>>,
    pub me: OnceLock<Id<UserMarker>>,
    pub shard: OnceLock<MessageSender>,
    pub health: Health,
    /// outbound HTTP for Bark pushes and media downloads
    pub web: reqwest::Client,
    pub persona: Mutex<Persona>,
    pub assets: PathBuf,
    pub media_key: Option<Key>,
    /// attachment ids being downloaded right now
    pub inflight: Mutex<HashSet<String>>,
    pub daily_time: watch::Sender<(u32, u32)>,
    pub version: &'static str,
    pub commit: &'static str,
    /// model client, tools, sessions and usage for the AI commands
    pub ai: crate::ai::Runtime,
}

impl Bot {
    pub fn new(
        token: String,
        pool: PgPool,
        cfg: Obj,
        media_key: Option<Key>,
        assets: PathBuf,
        version: &'static str,
        commit: &'static str,
    ) -> anyhow::Result<Arc<Self>> {
        crate::util::install_tls();
        let http = Http::builder().token(token);
        let mut web = reqwest::Client::builder().timeout(std::time::Duration::from_secs(300));
        if let Ok(proxy) = std::env::var("PROXY")
            && !proxy.is_empty()
        {
            // twilight only speaks to a twilight-http-proxy, not an HTTP
            // CONNECT proxy, so PROXY covers Bark and media downloads only
            tracing::info!(
                "PROXY is used for Bark and media downloads, not for the Discord connection"
            );
            web = web.proxy(reqwest::Proxy::all(&proxy)?);
        }
        let cache = DefaultInMemoryCache::builder()
            .resource_types(
                ResourceType::CHANNEL
                    | ResourceType::EMOJI
                    | ResourceType::GUILD
                    | ResourceType::MEMBER
                    | ResourceType::ROLE
                    | ResourceType::USER
                    | ResourceType::USER_CURRENT,
            )
            .message_cache_size(0)
            .build();
        let config = Config::new(cfg);
        let (daily_time, _) = watch::channel(config.daily_time());
        Ok(Arc::new(Self {
            http: Arc::new(http.build()),
            cache,
            standby: Standby::new(),
            pool,
            cfg: RwLock::new(Arc::new(config)),
            app_id: OnceLock::new(),
            me: OnceLock::new(),
            shard: OnceLock::new(),
            health: Health::new(),
            web: web.build()?,
            persona: Mutex::new(Persona::default()),
            assets,
            media_key,
            inflight: Mutex::new(HashSet::new()),
            daily_time,
            version,
            commit,
            ai: crate::ai::Runtime::from_env(),
        }))
    }

    /// Snapshot of the current config.
    pub fn cfg(&self) -> Arc<Config> {
        self.cfg.read().unwrap().clone()
    }

    /// Replace the persisted part of the config and re-derive the runtime maps.
    pub fn set_config(&self, data: Obj) {
        let mut config = Config::new(data);
        self.fill_runtime(&mut config);
        let (h, m) = config.daily_time();
        *self.cfg.write().unwrap() = Arc::new(config);
        self.daily_time.send_if_modified(|t| {
            let changed = *t != (h, m);
            *t = (h, m);
            changed
        });
    }

    /// Rebuild channel-name and username maps from the cache (cheap; done on
    /// every channel/member change so names never go stale).
    pub fn refresh_maps(&self) {
        let mut config = (*self.cfg()).clone();
        self.fill_runtime(&mut config);
        *self.cfg.write().unwrap() = Arc::new(config);
    }

    fn fill_runtime(&self, config: &mut Config) {
        let Some(guild) = config.guild_id().and_then(Id::<GuildMarker>::new_checked) else {
            return;
        };
        let mut channels = HashMap::new();
        if let Some(ids) = self.cache.guild_channels(guild) {
            let mut sorted: Vec<_> = ids.iter().copied().collect();
            sorted.sort();
            for id in sorted {
                if let Some(ch) = self.cache.channel(id)
                    && ch.kind == ChannelType::GuildText
                    && let Some(name) = &ch.name
                {
                    channels.entry(name.clone()).or_insert(id.get());
                }
            }
        }
        let mut members = HashMap::new();
        if let Some(ids) = self.cache.guild_members(guild) {
            for id in ids.iter() {
                if let Some(user) = self.cache.user(*id) {
                    members.insert(user.name.clone(), id.get());
                }
            }
        }
        config.channel = channels;
        config.member = members;
    }

    pub fn guild_id(&self) -> Option<Id<GuildMarker>> {
        self.cfg().guild_id().and_then(Id::new_checked)
    }

    pub fn app_id(&self) -> anyhow::Result<Id<ApplicationMarker>> {
        self.app_id
            .get()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("bot尚未连接"))
    }

    pub fn me(&self) -> Option<Id<UserMarker>> {
        self.me.get().copied()
    }

    /// A guild text channel by name (#15: resolved from the live cache).
    pub fn channel_named(&self, name: &str) -> Option<Id<ChannelMarker>> {
        self.cfg().channel_id(name).and_then(Id::new_checked)
    }

    pub fn guild_name(&self) -> String {
        self.guild_id()
            .and_then(|g| self.cache.guild(g).map(|g| g.name().to_string()))
            .unwrap_or_default()
    }

    /// Author info for a user from the cache (member overrides included).
    pub fn author(&self, user: UserInfo) -> Author {
        let guild_id = self.guild_id().map(|g| g.get()).unwrap_or(0);
        let member = self
            .guild_id()
            .and_then(|g| self.cache.member(g, Id::new_checked(user.id)?))
            .map(|m| MemberInfo {
                nick: m.nick().map(str::to_string),
                avatar: m.avatar().map(|h| h.to_string()),
            });
        Author {
            user,
            member,
            guild_id,
        }
    }

    /// Author of a raw message: the payload's member if present, else the
    /// cached member, else the bare user (py-cord semantics).
    pub fn message_author(&self, msg: &Value) -> Option<Author> {
        let user = UserInfo::from_json(msg.get("author")?)?;
        if let Some(member) = msg.get("member").filter(|m| m.is_object()) {
            let guild_id = self.guild_id().map(|g| g.get()).unwrap_or(0);
            return Some(Author {
                user,
                member: Some(MemberInfo::from_json(member)),
                guild_id,
            });
        }
        Some(self.author(user))
    }

    pub fn cached_user(&self, id: u64) -> Option<UserInfo> {
        let user = self.cache.user(Id::new_checked(id)?)?;
        Some(UserInfo {
            id,
            username: user.name.clone(),
            global_name: user.global_name.clone().filter(|g| !g.is_empty()),
            avatar: user.avatar.map(|h| h.to_string()),
            discriminator: user.discriminator.to_string(),
            bot: user.bot,
        })
    }

    /// `Member.color`: colour of the highest coloured role (0 if none).
    pub fn member_color(&self, user_id: u64) -> u32 {
        let (Some(guild), Some(uid)) = (self.guild_id(), Id::new_checked(user_id)) else {
            return 0;
        };
        let Some(member) = self.cache.member(guild, uid) else {
            return 0;
        };
        let mut best: Option<(i64, u64, u32)> = None;
        for role_id in member.roles() {
            if let Some(role) = self.cache.role(*role_id)
                && role.colors.primary_color != 0
            {
                let key = (role.position, role.id.get(), role.colors.primary_color);
                if best.is_none_or(|b| (key.0, key.1) > (b.0, b.1)) {
                    best = Some(key);
                }
            }
        }
        best.map(|b| b.2).unwrap_or(0)
    }
}
