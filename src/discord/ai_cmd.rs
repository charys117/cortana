//! `/ask` and `/ai`: the Discord face of the AI framework (`crate::ai`).
//!
//! `/ask` answers in the channel. While the run works, the reply shows its
//! progress; a tool that changes data or reaches outside posts a 确认/取消
//! prompt that only the asker can answer. `/ai` subcommands are private
//! (ephemeral) views of the configuration, tools, loops and the caller's
//! conversation.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};
use twilight_model::application::interaction::application_command::CommandOptionValue;
use twilight_model::application::interaction::{Interaction, InteractionData};
use twilight_model::guild::Permissions;

use super::msg::{Ctx, Embed, warning_embed};
use crate::ai::agent::{Confirmer, Event, Observer, Stop};
use crate::ai::tool::{Access, Caller};
use crate::ai::{self, Ask, BoxFut, Settings};

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);
const PROGRESS_EVERY: Duration = Duration::from_millis(1200);
const CHUNK: usize = 4000;
const EPHEMERAL: u64 = 64;

/// Command definitions, appended to the guild command set.
pub fn definitions() -> Vec<Value> {
    let opt = |name: &str, desc: &str, kind: u8, required: bool| json!({"name": name, "description": desc, "type": kind, "required": required});
    let sub = |name: &str, desc: &str| json!({"name": name, "description": desc, "type": 1});
    vec![
        json!({"name": "ask", "description": "问 Cortana (AI)", "type": 1, "version": "1", "options": [
            opt("prompt", "问题或要做的事", 3, true),
            opt("loop", "用哪个 loop（默认 ai.default_loop，见 /ai loops）", 3, false),
            opt("new", "开始新对话，不带之前的上下文", 5, false),
        ]}),
        json!({"name": "ai", "description": "AI 设置和状态", "type": 1, "version": "1", "options": [
            sub("status", "AI 是否可用、模型和今天的用量"),
            sub("tools", "AI 可以调用的工具"),
            sub("loops", "可用的 loop"),
            sub("session", "我在这个频道的对话"),
            sub("reset", "清空我在这个频道的对话"),
        ]}),
    ]
}

/// Who is calling, with the permission bits that decide what they may do.
pub fn caller(ctx: &Ctx) -> Caller {
    let user_id = ctx.user_id().get();
    let (member, _) = ctx.bot.cfg().identify(user_id);
    let admin = ctx
        .inter
        .member
        .as_ref()
        .and_then(|m| m.permissions)
        .is_some_and(|p| p.intersects(Permissions::ADMINISTRATOR | Permissions::MANAGE_GUILD));
    Caller {
        user_id,
        display: ctx.author().display_name(),
        member,
        admin,
    }
}

fn opt<'a>(ctx: &'a Ctx, name: &str) -> Option<&'a CommandOptionValue> {
    let Some(InteractionData::ApplicationCommand(data)) = ctx.data() else {
        return None;
    };
    data.options
        .iter()
        .find(|o| o.name == name)
        .map(|o| &o.value)
}

fn subcommand(ctx: &Ctx) -> String {
    let Some(InteractionData::ApplicationCommand(data)) = ctx.data() else {
        return String::new();
    };
    data.options
        .first()
        .filter(|o| matches!(o.value, CommandOptionValue::SubCommand(_)))
        .map(|o| o.name.clone())
        .unwrap_or_default()
}

/// Split `text` into pieces of at most `max` characters, preferring line
/// breaks.
pub fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in text.split_inclusive('\n') {
        let mut line = line;
        while line.chars().count() > max {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            let cut = line.char_indices().nth(max).map(|(i, _)| i).unwrap();
            out.push(line[..cut].to_string());
            line = &line[cut..];
        }
        if cur.chars().count() + line.chars().count() > max {
            out.push(std::mem::take(&mut cur));
        }
        cur.push_str(line);
    }
    if !cur.trim().is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// Shows the run's progress by editing the deferred reply.
struct Progress<'a> {
    ctx: &'a Ctx,
    lines: Mutex<Vec<String>>,
    last: Mutex<Option<Instant>>,
}

impl Progress<'_> {
    fn render(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }
}

impl Observer for Progress<'_> {
    fn event<'a>(&'a self, event: Event) -> BoxFut<'a, ()> {
        Box::pin(async move {
            {
                let mut lines = self.lines.lock().unwrap();
                match event {
                    Event::Thinking { step } => {
                        lines.retain(|l| !l.starts_with("💭"));
                        lines.push(format!("💭 思考中（第 {step} 步）…"));
                    }
                    Event::ToolStart { summary, .. } => {
                        lines.retain(|l| !l.starts_with("💭"));
                        lines.push(format!("🔧 {summary}"));
                    }
                    Event::ToolEnd { ok, .. } => {
                        if let Some(l) = lines.iter_mut().rev().find(|l| l.starts_with("🔧")) {
                            *l = format!("{} {}", if ok { "✅" } else { "⚠️" }, &l["🔧 ".len()..]);
                        }
                    }
                }
                let keep = lines.len().saturating_sub(8);
                lines.drain(..keep);
            }
            {
                let mut last = self.last.lock().unwrap();
                if last.is_some_and(|t| t.elapsed() < PROGRESS_EVERY) {
                    return;
                }
                *last = Some(Instant::now());
            }
            let body = json!({"content": self.render(), "embeds": []});
            if let Err(e) = self.ctx.edit_original(body).await {
                tracing::debug!("ai progress edit: {e:#}");
            }
        })
    }
}

/// Posts 确认/取消 buttons; only the asker's press counts.
struct ButtonConfirm<'a> {
    ctx: &'a Ctx,
}

impl ButtonConfirm<'_> {
    async fn ask(&self, access: Access, summary: &str) -> Result<bool> {
        let bot = &self.ctx.bot;
        let uid = self.ctx.user_id();
        let kind = match access {
            Access::Act => "这会对外发送或改变 Cortana",
            _ => "这会修改数据",
        };
        let body = json!({
            "content": format!("<@{uid}> Cortana 想要：**{summary}**\n{kind}，确认吗？（60 秒内）"),
            "allowed_mentions": {"users": [uid.to_string()]},
            "components": [{"type": 1, "components": [
                {"type": 2, "style": 3, "label": "确认", "custom_id": "ai_yes"},
                {"type": 2, "style": 4, "label": "取消", "custom_id": "ai_no"},
            ]}],
        });
        let msg = bot.send(self.ctx.channel_id(), body).await?;
        let wait = bot
            .standby
            .wait_for_component(msg.id, move |i: &Interaction| i.author_id() == Some(uid));
        let press = tokio::time::timeout(CONFIRM_TIMEOUT, wait)
            .await
            .ok()
            .and_then(Result::ok);
        let (yes, verdict) = match press {
            Some(inter) => {
                let press = Ctx::new(bot.clone(), inter);
                let _ = press.defer_update().await;
                let yes = matches!(press.data(), Some(InteractionData::MessageComponent(d)) if d.custom_id == "ai_yes");
                (
                    yes,
                    if yes {
                        "✅ 已确认"
                    } else {
                        "❌ 已取消，没有执行"
                    },
                )
            }
            None => (false, "⌛ 超时，没有执行"),
        };
        bot.edit(
            msg.channel_id,
            msg.id,
            json!({"content": format!("{summary}\n{verdict}"), "components": []}),
        )
        .await?;
        Ok(yes)
    }
}

impl Confirmer for ButtonConfirm<'_> {
    fn confirm<'a>(&'a self, _tool: &'a str, access: Access, summary: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async move {
            match self.ask(access, summary).await {
                Ok(yes) => yes,
                Err(e) => {
                    tracing::warn!("ai confirmation: {e:#}");
                    false
                }
            }
        })
    }
}

fn stop_note(stop: &Stop) -> Option<&'static str> {
    match stop {
        Stop::Done => None,
        Stop::MaxSteps => Some("已到步数上限"),
        Stop::Timeout => Some("超时"),
        Stop::Budget => Some("今日额度已用完"),
        Stop::Error(_) => Some("出错"),
    }
}

/// `/ask prompt [loop] [new]`
pub async fn ask(ctx: &Ctx) -> Result<()> {
    let caller = caller(ctx);
    if !caller.allowed() {
        return ctx.warning("只有配对的两位成员或管理员可以使用 AI").await;
    }
    let prompt = match opt(ctx, "prompt") {
        Some(CommandOptionValue::String(s)) if !s.trim().is_empty() => s.clone(),
        _ => return ctx.warning("问题不能为空").await,
    };
    let loop_name = match opt(ctx, "loop") {
        Some(CommandOptionValue::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    };
    let fresh = matches!(opt(ctx, "new"), Some(CommandOptionValue::Boolean(true)));
    ctx.defer().await?;
    let progress = Progress {
        ctx,
        lines: Mutex::new(Vec::new()),
        last: Mutex::new(None),
    };
    let confirm = ButtonConfirm { ctx };
    let req = Ask {
        caller,
        channel_id: ctx.channel_id().get(),
        loop_name,
        prompt,
        fresh,
    };
    let (spec, out) = match ai::ask(&ctx.bot, req, &progress, &confirm).await {
        Ok(r) => r,
        Err(e) => {
            ctx.edit_original(json!({"content": "", "embeds": [warning_embed(&format!("{e:#}"))]}))
                .await?;
            return Ok(());
        }
    };
    let mut footer = format!(
        "{} · {} 步 · {} 次工具 · {} tokens · {:.1}s",
        spec.name,
        out.steps,
        out.calls.len(),
        out.usage.total(),
        out.elapsed.as_secs_f32()
    );
    if let Some(note) = stop_note(&out.stop) {
        footer.push_str(" · ");
        footer.push_str(note);
    }
    let color = ctx.bot.persona().color;
    let parts = chunks(&out.reply, CHUNK);
    let last = parts.len() - 1;
    for (i, part) in parts.into_iter().enumerate() {
        let mut embed = Embed::new().desc(part).color(color);
        if i == last {
            embed = embed.footer(footer.clone(), None);
        }
        let body = json!({"content": "", "embeds": [embed.json()]});
        if i == 0 {
            ctx.edit_original(body).await?;
        } else {
            ctx.respond(body).await?;
        }
    }
    Ok(())
}

fn private(embed: Value) -> Value {
    json!({"embeds": [embed], "flags": EPHEMERAL})
}

/// `/ai status|tools|loops|session|reset`
pub async fn admin(ctx: &Ctx) -> Result<()> {
    let caller = caller(ctx);
    if !caller.allowed() {
        return ctx.warning("只有配对的两位成员或管理员可以使用 AI").await;
    }
    let bot = &ctx.bot;
    let settings = Settings::from_config(&bot.cfg());
    let channel = ctx.channel_id().get();
    let text = match subcommand(ctx).as_str() {
        "status" => {
            let day = bot.ai.meter.snapshot();
            let budget = settings
                .daily_token_budget
                .map(|b| b.to_string())
                .unwrap_or_else(|| "不限".into());
            let ready = settings.enabled && settings.model.is_some() && bot.ai.has_model();
            let mut t = format!(
                "**状态**：{}\n**模型**：{}\n**密钥**：{}\n**地址**：{}\n**默认 loop**：{}\n**今天**：{} 次，{} / {} tokens",
                if ready {
                    "可用"
                } else if !settings.enabled {
                    "已关闭"
                } else {
                    "未就绪"
                },
                settings.model.as_deref().unwrap_or("未配置（ai.model）"),
                if bot.ai.has_model() {
                    "已配置"
                } else {
                    "未配置（CORTANA_LLM_API_KEY）"
                },
                bot.ai.endpoint,
                settings.default_loop,
                day.runs,
                day.total.total(),
                budget,
            );
            if !settings.problems.is_empty() {
                t.push_str("\n**配置问题**：\n");
                for p in &settings.problems {
                    t.push_str(&format!("- {p}\n"));
                }
            }
            t
        }
        "tools" => bot
            .ai
            .registry
            .all()
            .map(|t| {
                format!(
                    "`{}`（{}）{}",
                    t.name(),
                    t.access().label(),
                    t.description()
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "loops" => settings
            .loops
            .values()
            .map(|l| {
                let (tools, _) = bot.ai.registry.select(&l.tools);
                format!(
                    "`{}` {}（{}，{} 个工具，{}）",
                    l.name,
                    l.description,
                    match l.strategy {
                        ai::agent::Strategy::Agent => "多步",
                        ai::agent::Strategy::Single => "单次",
                    },
                    tools.len(),
                    if l.remember {
                        "记上下文"
                    } else {
                        "不记上下文"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "session" => {
            let info = bot
                .ai
                .sessions
                .info(channel, caller.user_id, settings.session_ttl);
            if info.is_empty() {
                "你在这个频道还没有进行中的对话".to_string()
            } else {
                info.iter()
                    .map(|(name, s)| {
                        format!(
                            "`{name}`：{} 条消息，{} 次提问，{} tokens，{} 分钟前开始，{} 分钟前更新",
                            s.messages,
                            s.runs,
                            s.tokens,
                            s.age.as_secs() / 60,
                            s.idle.as_secs() / 60
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "reset" => {
            let n = bot.ai.sessions.reset(channel, caller.user_id);
            format!("已清空 {n} 个对话")
        }
        other => format!("未知子命令: {other}"),
    };
    let text = if text.is_empty() {
        "（空）".to_string()
    } else {
        text
    };
    let title = format!("AI · {}", subcommand(ctx));
    let first = chunks(&text, CHUNK).remove(0);
    ctx.respond(private(Embed::new().title(title).desc(first).json()))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_model::application::command::Command;

    #[test]
    fn definitions_deserialize() {
        let cmds: Vec<Command> = serde_json::from_value(Value::Array(definitions())).unwrap();
        assert_eq!(cmds[0].name, "ask");
        assert_eq!(cmds[1].options.len(), 5);
    }

    #[test]
    fn chunking() {
        assert_eq!(chunks("", 10), [""]);
        assert_eq!(chunks("ab\ncd\n", 10), ["ab\ncd\n"]);
        assert_eq!(chunks("abc\ndef\n", 5), ["abc\n", "def\n"]);
        let long = "字".repeat(12);
        assert_eq!(chunks(&long, 5), ["字字字字字", "字字字字字", "字字"]);
    }
}
