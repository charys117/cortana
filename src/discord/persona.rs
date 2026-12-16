//! The bot's persona (name, nickname, avatar, role colour), as cortana.py.

use anyhow::{Context, Result, bail};
use base64::Engine;
use rand::seq::IndexedRandom;
use serde_json::Value;

use super::msg::{Embed, File};
use super::{Bot, Persona};
use crate::config::value_text;

impl Bot {
    /// Pick the persona whose display name matches the bot's current nickname.
    pub fn init_persona(&self) {
        let cfg = self.cfg();
        let current = self.my_display_name();
        let mut p = Persona {
            name: None,
            display_name: current.clone(),
            color: 0,
        };
        for name in cfg.persona_names() {
            if cfg
                .persona(&name)
                .and_then(|o| o.get("display_name"))
                .map(value_text)
                == Some(current.clone())
            {
                p.color = persona_color(cfg.persona(&name).and_then(|o| o.get("color")));
                p.name = Some(name);
                break;
            }
        }
        if p.name.is_none() {
            tracing::warn!(nick = %current, "no persona matches the bot's display name; /shift picks one");
        }
        *self.persona.lock().unwrap() = p;
    }

    /// The bot member's display name (nick, global name, username).
    pub fn my_display_name(&self) -> String {
        let Some(me) = self.me() else {
            return String::new();
        };
        self.cached_user(me.get())
            .map(|u| self.author(u).display_name())
            .unwrap_or_default()
    }

    pub fn persona(&self) -> Persona {
        self.persona.lock().unwrap().clone()
    }

    pub fn persona_name(&self) -> Result<String> {
        self.persona().name.context("当前形象未匹配任何人格配置")
    }

    pub fn avatar_bytes(&self, name: &str) -> Result<Vec<u8>> {
        let path = self
            .assets
            .join("avatars")
            .join(format!("{}.jpg", name.to_lowercase()));
        std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
    }

    pub fn persona_emoji(&self) -> Option<String> {
        self.cfg().emoji(&self.persona().name?)
    }

    pub fn lyric(&self, key: &str) -> String {
        let p = self.persona();
        p.name
            .and_then(|n| {
                self.cfg()
                    .persona(&n)
                    .and_then(|o| o.get(key))
                    .map(value_text)
            })
            .unwrap_or_default()
    }

    /// Embed + file announcing the current persona (`slot` = offline/online).
    pub fn persona_card(&self, slot: &str) -> Result<(Value, File)> {
        let p = self.persona();
        let name = self.persona_name()?;
        let file = format!("{slot}.jpg");
        let embed = Embed::new()
            .desc(self.lyric(slot))
            .color(p.color)
            .author(p.display_name.clone(), format!("attachment://{file}"))
            .json();
        Ok((
            embed,
            File {
                name: file,
                bytes: self.avatar_bytes(&name)?,
            },
        ))
    }

    /// Switch to persona `name`: avatar, nickname and the Cortana role colour.
    pub async fn shift(&self, name: &str) -> Result<()> {
        let cfg = self.cfg();
        let Some(persona) = cfg.persona(name) else {
            bail!("未知形象: {name}")
        };
        let display = persona
            .get("display_name")
            .map(value_text)
            .unwrap_or_default();
        let color = persona_color(persona.get("color"));
        *self.persona.lock().unwrap() = Persona {
            name: Some(name.to_string()),
            display_name: display.clone(),
            color,
        };
        let avatar = self.avatar_bytes(name)?;
        let data = format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&avatar)
        );
        self.http
            .update_current_user()
            .avatar(Some(&data))
            .await
            .context("uploading the avatar")?;
        let guild = self.guild_id().context("guild_id未配置")?;
        self.http
            .update_current_member(guild)
            .nick(Some(&display))
            .await
            .context("setting the nickname")?;
        let me = self.me().context("bot尚未连接")?;
        if let Some(member) = self.cache.member(guild, me) {
            for role_id in member.roles() {
                if let Some(role) = self.cache.role(*role_id)
                    && role.name == "Cortana"
                {
                    self.http
                        .update_role(guild, role.id)
                        .color(Some(color))
                        .await
                        .context("role colour")?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Switch to a random other persona.
    pub async fn random_shift(&self) -> Result<()> {
        let current = self.persona().name;
        let names: Vec<String> = self
            .cfg()
            .persona_names()
            .into_iter()
            .filter(|n| Some(n) != current.as_ref())
            .collect();
        let Some(next) = names.choose(&mut rand::rng()).cloned() else {
            bail!("没有可切换的形象");
        };
        self.shift(&next).await
    }
}

/// Persona colours are ints (or "0x..." strings in hand-written configs).
pub fn persona_color(v: Option<&Value>) -> u32 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0) as u32,
        Some(Value::String(s)) => {
            let s = s.trim();
            let parsed = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix('#')) {
                u32::from_str_radix(hex, 16).ok()
            } else {
                s.parse().ok()
            };
            parsed.unwrap_or(0)
        }
        _ => 0,
    }
}
