//! Slash commands (commands.py) and the Discord rendering of the
//! interaction state (views.py).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rand::Rng;
use rand::seq::IndexedRandom;
use serde_json::{Value, json};
use twilight_model::application::command::Command;
use twilight_model::application::interaction::application_command::CommandOptionValue;
use twilight_model::application::interaction::{Interaction, InteractionData};
use twilight_model::gateway::payload::incoming::MessageCreate;
use twilight_model::guild::Permissions;
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, MessageMarker};

use super::Bot;
use super::msg::{Ctx, Embed, is_not_found};
use crate::archive::rows::{UserInfo, embed_to_dict, sf};
use crate::config::{Config, value_text};
use crate::state::{self, BOUNTY_DONE, Badge, Bounty, NewBadge, NewBounty, ScoreChange};
use crate::util::format_units;

const PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
const SHIFT_TIMEOUT: Duration = Duration::from_secs(180);
const BADGE_EMBEDS_PER_MESSAGE: usize = 10;
const NO_DESC: &str = "No description provided";

/// The guild command set (same names, descriptions and options as 1.x).
pub fn definitions() -> Value {
    let opt = |name: &str, kind: u8, required: bool| json!({"name": name, "description": NO_DESC, "type": kind, "required": required});
    let cmd = |name: &str, desc: &str, options: Vec<Value>| json!({"name": name, "description": desc, "type": 1, "options": options, "version": "1"});
    json!([
        cmd("chuo", "戳戳", vec![]),
        cmd("awake", "醒来提醒", vec![]),
        cmd("bonus", "发起悬赏", vec![]),
        cmd("done", "完成悬赏", vec![opt("index", 4, true)]),
        cmd("shift", "切换形象", vec![]),
        cmd(
            "record",
            "积分变更",
            vec![opt("description", 3, true), opt("quantity", 4, true)]
        ),
        cmd("night", "转发#night消息", vec![]),
        cmd("roll", "摇骰子", vec![opt("num", 4, false)]),
        cmd(
            "award",
            "授勋",
            vec![opt("title", 3, true), opt("description", 3, true)]
        ),
        cmd("sync", "手动归档同步", vec![opt("full", 5, false)]),
    ])
    .as_array()
    .cloned()
    .map(|mut v| {
        v.extend(super::ai_cmd::definitions());
        Value::Array(v)
    })
    .unwrap()
}

pub async fn register(bot: &Bot) -> Result<()> {
    let guild = bot.guild_id().context("guild_id未配置")?;
    let commands: Vec<Command> = serde_json::from_value(definitions())?;
    bot.http
        .interaction(bot.app_id()?)
        .set_guild_commands(guild, &commands)
        .await?;
    tracing::info!(count = commands.len(), "slash commands registered");
    Ok(())
}

pub async fn handle(bot: Arc<Bot>, inter: Interaction) {
    let Some(InteractionData::ApplicationCommand(data)) = &inter.data else {
        return; // components are awaited by the command that posted them
    };
    let name = data.name.clone();
    let started = std::time::Instant::now();
    let ctx = Ctx::new(bot, inter.clone());
    let result = run(&ctx, &name).await;
    let ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(()) => tracing::info!(command = %name, ms, "command done"),
        Err(e) => {
            tracing::warn!(command = %name, ms, "command failed: {e:#}");
            let _ = ctx.warning(&format!("命令执行失败: {e}")).await;
        }
    }
}

fn int_opt(ctx: &Ctx, name: &str) -> Option<i64> {
    match option(ctx, name)? {
        CommandOptionValue::Integer(i) => Some(*i),
        _ => None,
    }
}

fn str_opt(ctx: &Ctx, name: &str) -> String {
    match option(ctx, name) {
        Some(CommandOptionValue::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn bool_opt(ctx: &Ctx, name: &str) -> Option<bool> {
    match option(ctx, name)? {
        CommandOptionValue::Boolean(b) => Some(*b),
        _ => None,
    }
}

fn option<'a>(ctx: &'a Ctx, name: &str) -> Option<&'a CommandOptionValue> {
    let Some(InteractionData::ApplicationCommand(data)) = ctx.data() else {
        return None;
    };
    data.options
        .iter()
        .find(|o| o.name == name)
        .map(|o| &o.value)
}

async fn run(ctx: &Ctx, name: &str) -> Result<()> {
    match name {
        "chuo" => chuo(ctx).await,
        "awake" => awake(ctx).await,
        "bonus" => bonus(ctx).await,
        "done" => done(ctx, int_opt(ctx, "index").unwrap_or(0)).await,
        "shift" => shift(ctx).await,
        "record" => {
            record(
                ctx,
                &str_opt(ctx, "description"),
                int_opt(ctx, "quantity").unwrap_or(0),
            )
            .await
        }
        "night" => night(ctx).await,
        "roll" => roll(ctx, int_opt(ctx, "num").unwrap_or(6)).await,
        "award" => award(ctx, &str_opt(ctx, "title"), &str_opt(ctx, "description")).await,
        "sync" => sync(ctx, bool_opt(ctx, "full").unwrap_or(false)).await,
        "ask" => super::ai_cmd::ask(ctx).await,
        "ai" => super::ai_cmd::admin(ctx).await,
        other => ctx.warning(&format!("未知命令: {other}")).await,
    }
}

// --- Bark notifications -------------------------------------------------

/// POST the Bark form (`bark.post` with `body` replaced) to the receiver.
pub async fn bark(bot: &Bot, receiver: &str, body: &str) -> Result<()> {
    let cfg = bot.cfg();
    let url = cfg
        .str_at(&["bark", receiver])
        .with_context(|| format!("bark.{receiver} 未配置"))?
        .to_string();
    let mut form: Vec<(String, String)> = cfg
        .obj("bark")
        .and_then(|b| b.get("post"))
        .and_then(Value::as_object)
        .map(|post| {
            post.iter()
                .map(|(k, v)| (k.clone(), form_value(v)))
                .collect()
        })
        .unwrap_or_default();
    match form.iter_mut().find(|(k, _)| k == "body") {
        Some(entry) => entry.1 = body.to_string(),
        None => form.push(("body".into(), body.to_string())),
    }
    bot.web
        .post(&url)
        .form(&form)
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

fn form_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

async fn awake(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.bot.cfg();
    let (_, receiver) = cfg.identify(ctx.user_id().get());
    let Some(receiver) = receiver else {
        return ctx.warning("只有配对的两位成员可以使用").await;
    };
    ctx.defer().await?;
    let text = cfg
        .at(&["awake_notify", &receiver])
        .map(value_text)
        .unwrap_or_default();
    if let Err(e) = bark(&ctx.bot, &receiver, &text).await {
        return ctx.warning(&format!("通知发送失败: {e:#}")).await;
    }
    ctx.respond_embed(Embed::new().desc(format!("已通知{receiver}您醒了")).json())
        .await
}

async fn chuo(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.bot.cfg();
    let (_, receiver) = cfg.identify(ctx.user_id().get());
    let Some(receiver) = receiver else {
        return ctx.warning("只有配对的两位成员可以使用").await;
    };
    ctx.defer().await?;
    if let Err(e) = bark(&ctx.bot, &receiver, "⚠️检测到戳戳⚠️检测到戳戳⚠️").await
    {
        return ctx.warning(&format!("通知发送失败: {e:#}")).await;
    }
    ctx.warning(&format!("⚠️戳戳警报已抵达{receiver}⚠️")).await
}

// --- boards -------------------------------------------------------------

pub fn board_text(cfg: &Config, owner: &str, amount: i64) -> String {
    let title = cfg
        .board(owner)
        .and_then(|b| b.get("title"))
        .map(value_text)
        .unwrap_or_default();
    format!(
        "{title}\n{}{amount}",
        format_units(&cfg.board_units(owner), amount)
    )
}

/// Show `amount` on the owner's board message, editing it in place.
pub async fn render_board(bot: &Bot, owner: &str, amount: i64) -> Result<()> {
    let cfg = bot.cfg();
    let channel_name = cfg
        .board(owner)
        .and_then(|b| b.get("channel"))
        .map(value_text)
        .unwrap_or_default();
    let Some(channel) = bot.channel_named(&channel_name) else {
        tracing::warn!(channel = %channel_name, "board channel not found");
        return Ok(());
    };
    let content = board_text(&cfg, owner, amount);
    let key = format!("board_message:{owner}");
    if let Some(id) = state::get_state(&bot.pool, &key)
        .await?
        .as_ref()
        .and_then(Value::as_u64)
        .and_then(Id::new_checked)
    {
        match bot.edit(channel, id, json!({"content": content})).await {
            Ok(()) => return Ok(()),
            Err(e) if not_found(&e) => {}
            Err(e) => return Err(e),
        }
    }
    let posted = bot.send(channel, json!({"content": content})).await?;
    state::set_state(&bot.pool, &key, &json!(posted.id.get())).await
}

fn not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<twilight_http::Error>()
        .is_some_and(is_not_found)
}

async fn record(ctx: &Ctx, description: &str, quantity: i64) -> Result<()> {
    let cfg = ctx.bot.cfg();
    let (sender, _) = cfg.identify(ctx.user_id().get());
    let Some(sender) = sender else {
        return ctx.warning("只有配对的两位成员可以记录积分").await;
    };
    ctx.defer().await?;
    let recorded = record_score(
        &ctx.bot,
        &sender,
        &ctx.author(),
        ctx.color(),
        ctx.user_id().get(),
        description,
        quantity,
    )
    .await;
    match recorded {
        Ok((_, embed)) => ctx.respond_embed(embed).await,
        Err(e) => ctx.warning(&format!("{e:#}")).await,
    }
}

/// Add `quantity` to `sender`'s board, refresh the board message and log the
/// change in #record. Shared by /record and the AI `record_score` tool.
/// Returns the new amount and the record embed.
pub async fn record_score(
    bot: &Bot,
    sender: &str,
    author: &crate::archive::rows::Author,
    color: u32,
    actor_id: u64,
    description: &str,
    quantity: i64,
) -> Result<(i64, Value)> {
    let cfg = bot.cfg();
    let change = ScoreChange {
        description: Some(description),
        source: "record",
        actor_id: Some(actor_id as i64),
        bounty_number: None,
    };
    let amount = state::add_score(&bot.pool, sender, quantity, change)
        .await
        .context("积分不可用")?;
    render_board(bot, sender, amount).await?;
    let response = cfg
        .board(sender)
        .and_then(|b| b.get("response"))
        .map(value_text)
        .unwrap_or_default();
    let embed = Embed::new()
        .desc(format!("{description}{quantity:+}\n{response}: {amount}"))
        .color(color)
        .author_of(author)
        .json();
    if let Some(ch) = bot.channel_named("record") {
        bot.send_embed(ch, embed.clone()).await?;
    }
    Ok((amount, embed))
}

// --- bounties -----------------------------------------------------------

pub fn bounty_unit(cfg: &Config, bounty: &Bounty) -> String {
    bounty
        .owner
        .as_deref()
        .map(|o| cfg.board_units(o))
        .and_then(|u| u.into_iter().next())
        .unwrap_or_default()
}

pub fn bounty_description(cfg: &Config, b: &Bounty, done_emoji: &str) -> String {
    let mut body = format!("类型: {}\n内容: {}\n", b.kind, b.content);
    if let Some(t) = b.time_text.as_deref().filter(|t| !t.is_empty()) {
        body += &format!("有效时间: {t}\n");
    }
    body += &format!(
        "奖励:\n{}",
        format_units(&[bounty_unit(cfg, b)], b.reward as i64)
    );
    if b.status == BOUNTY_DONE {
        format!("~~{body}~~状态: 已完成{done_emoji}")
    } else {
        format!("{body}状态: 待完成")
    }
}

fn button(label: &str, style: u8, id: &str) -> Value {
    json!({"type": 2, "style": style, "label": label, "custom_id": id})
}

fn rows(buttons: Vec<Value>) -> Value {
    Value::Array(
        buttons
            .chunks(5)
            .map(|c| json!({"type": 1, "components": c}))
            .collect(),
    )
}

/// Wait for a press on one of the buttons of `message`; `None` on timeout.
async fn wait_press(bot: &Arc<Bot>, message: Id<MessageMarker>, timeout: Duration) -> Option<Ctx> {
    let fut = bot
        .standby
        .wait_for_component(message, |_: &Interaction| true);
    let inter = tokio::time::timeout(timeout, fut).await.ok()?.ok()?;
    Some(Ctx::new(bot.clone(), inter))
}

fn pressed_id(ctx: &Ctx) -> String {
    match ctx.data() {
        Some(InteractionData::MessageComponent(d)) => d.custom_id.clone(),
        _ => String::new(),
    }
}

fn selected(ctx: &Ctx) -> Option<String> {
    match ctx.data() {
        Some(InteractionData::MessageComponent(d)) => d.values.first().cloned(),
        _ => None,
    }
}

/// Show `prompt` and wait for the invoker's next message in the channel.
async fn ask(
    ctx: &Ctx,
    prompt: (Id<ChannelMarker>, Id<MessageMarker>),
    text: &str,
) -> Result<Option<MessageCreate>> {
    let bot = &ctx.bot;
    let uid = ctx.user_id();
    let wait = bot
        .standby
        .wait_for_message(ctx.channel_id(), move |m: &MessageCreate| {
            m.author.id == uid
        });
    bot.edit(
        prompt.0,
        prompt.1,
        json!({"content": text, "components": [], "embeds": []}),
    )
    .await?;
    let answer = match tokio::time::timeout(PROMPT_TIMEOUT, wait).await {
        Ok(Ok(m)) => m,
        _ => {
            bot.edit(prompt.0, prompt.1, json!({"content": "已超时, 已取消"}))
                .await?;
            return Ok(None);
        }
    };
    if answer.content.trim().eq_ignore_ascii_case("cancel") {
        bot.edit(prompt.0, prompt.1, json!({"content": "已取消"}))
            .await?;
        return Ok(None);
    }
    Ok(Some(answer))
}

async fn delete(bot: &Bot, m: &MessageCreate) {
    if let Err(e) = bot.http.delete_message(m.channel_id, m.id).await {
        tracing::warn!("deleting a prompt answer: {e}");
    }
}

async fn bonus(ctx: &Ctx) -> Result<()> {
    let bot = &ctx.bot;
    let (sender, _) = bot.cfg().identify(ctx.user_id().get());
    let Some(sender) = sender else {
        return ctx.warning("只有配对的两位成员可以发起悬赏").await;
    };
    const KINDS: [(&str, u8); 3] = [("普通悬赏", 3), ("限时悬赏", 1), ("紧急悬赏", 4)];
    let buttons = KINDS
        .iter()
        .enumerate()
        .map(|(i, (l, s))| button(l, *s, &format!("bonus:{i}")))
        .collect();
    ctx.respond(json!({"content": "选择悬赏类型", "components": rows(buttons)}))
        .await?;
    let prompt = ctx.original().await?;
    let Some(press) = wait_press(bot, prompt.id, PROMPT_TIMEOUT).await else {
        bot.edit(prompt.channel_id, prompt.id, json!({"components": []}))
            .await?;
        return Ok(());
    };
    press.defer_update().await?;
    let kind = pressed_id(&press)
        .strip_prefix("bonus:")
        .and_then(|i| i.parse::<usize>().ok())
        .unwrap_or(0);
    let kind = KINDS.get(kind).map(|k| k.0).unwrap_or(KINDS[0].0);
    let at = (prompt.channel_id, prompt.id);
    let Some(content) = ask(ctx, at, "请输入内容 (输入 cancel 取消)").await? else {
        return Ok(());
    };
    delete(bot, &content).await;
    let Some(answer) = ask(ctx, at, "请输入奖励 (整数)").await? else {
        return Ok(());
    };
    delete(bot, &answer).await;
    let Ok(reward) = answer.content.trim().parse::<i32>() else {
        return bot
            .edit(at.0, at.1, json!({"content": "奖励必须为整数, 已取消"}))
            .await;
    };
    let mut time_text = None;
    if kind != "普通悬赏" {
        let Some(answer) = ask(ctx, at, "请输入时间").await? else {
            return Ok(());
        };
        delete(bot, &answer).await;
        time_text = Some(answer.content.clone());
    }
    let author = ctx.author();
    let new = NewBounty {
        owner: &sender,
        author_id: ctx.user_id().get() as i64,
        author_name: &author.display_name(),
        kind,
        content: &content.content,
        reward,
        time_text: time_text.as_deref(),
    };
    let bounty = match state::create_bounty(&bot.pool, &new).await {
        Ok(b) => b,
        Err(e) => {
            return bot
                .edit(at.0, at.1, json!({"content": format!("悬赏不可用: {e}")}))
                .await;
        }
    };
    let cfg = bot.cfg();
    let title = format!("**悬赏#{}**", bounty.number);
    let description = bounty_description(&cfg, &bounty, "");
    let color = ctx.color();
    let embed = Embed::new()
        .title(&title)
        .desc(&description)
        .color(color)
        .author_of(&author)
        .json();
    if let Some(ch) = bot.channel_named("bonus") {
        let posted = bot.send_embed(ch, embed).await?;
        state::set_bounty_message(
            &bot.pool,
            bounty.number,
            ch.get() as i64,
            posted.id.get() as i64,
        )
        .await?;
        bot.http.create_pin(ch, posted.id).await?;
        // drop the "pinned a message" notice if it is the latest message
        if let Some(last) = bot.history_page(ch, None, None, 1).await?.first()
            && last.get("type").and_then(Value::as_u64) == Some(6)
            && let Some(id) = sf(last.get("id")).and_then(Id::new_checked)
        {
            bot.http.delete_message(ch, id).await?;
        }
    }
    let released = Embed::new()
        .title("**Bonus Released**")
        .desc(format!("{title}\n{description}"))
        .color(color)
        .author_of(&author)
        .json();
    bot.edit(at.0, at.1, json!({"content": "", "embeds": [released]}))
        .await
}

async fn done(ctx: &Ctx, index: i64) -> Result<()> {
    ctx.defer().await?;
    match finish_bounty(&ctx.bot, index, ctx.user_id().get()).await {
        Err(e) => ctx.warning(&format!("{e:#}")).await,
        Ok(BountyDone::NotFound(n)) => ctx.warning(&format!("找不到悬赏#{n}")).await,
        Ok(BountyDone::AlreadyDone) => ctx.warning("该悬赏之前已完成, 请重新确认").await,
        Ok(BountyDone::Done { embed, record }) => {
            ctx.respond_embed(embed).await?;
            post_bounty_record(&ctx.bot, record).await
        }
    }
}

/// Result of completing a bounty (/done and the AI `complete_bounty` tool).
pub enum BountyDone {
    NotFound(i32),
    AlreadyDone,
    /// `embed` congratulates; `record` (the struck-through bounty) goes to
    /// #record once the congratulation is out
    Done {
        embed: Value,
        record: Option<Value>,
    },
}

pub async fn post_bounty_record(bot: &Bot, record: Option<Value>) -> Result<()> {
    if let (Some(ch), Some(embed)) = (bot.channel_named("record"), record) {
        bot.send_embed(ch, embed).await?;
    }
    Ok(())
}

/// Complete bounty `index` for `actor_id`: mark it done, strike it through
/// in #bonus, unpin it and pay the reward to the issuer's board.
pub async fn finish_bounty(bot: &Bot, index: i64, actor_id: u64) -> Result<BountyDone> {
    let index = i32::try_from(index).unwrap_or(-1);
    let bounty = state::get_bounty(&bot.pool, index)
        .await
        .context("悬赏不可用")?;
    if bounty.is_none() {
        return Ok(BountyDone::NotFound(index));
    }
    let Some(bounty) = state::complete_bounty(&bot.pool, index, actor_id as i64).await? else {
        return Ok(BountyDone::AlreadyDone);
    };
    let emoji = *["🎉", "🎊", "🥳", "🍾", "💐"]
        .choose(&mut rand::rng())
        .unwrap();
    let cfg = bot.cfg();
    let (_, receiver) = cfg.identify(actor_id);
    let payer = bounty
        .owner
        .clone()
        .filter(|o| !o.is_empty())
        .or(receiver)
        .filter(|p| cfg.board(p).is_some());
    let mut reward_emoji = bounty_unit(&cfg, &bounty);
    if reward_emoji.is_empty()
        && let Some(p) = &payer
    {
        reward_emoji = cfg.board_units(p).into_iter().next().unwrap_or_default();
    }
    let mut edited = None;
    if let (Some(ch), Some(mid)) = (
        bounty
            .channel_id
            .and_then(|c| Id::<ChannelMarker>::new_checked(c as u64)),
        bounty
            .message_id
            .and_then(|m| Id::<MessageMarker>::new_checked(m as u64)),
    ) && let Some(raw) = bot.fetch_raw(ch, mid).await?
    {
        if let Some(first) = raw
            .get("embeds")
            .and_then(Value::as_array)
            .and_then(|e| e.first())
        {
            let mut embed = embed_to_dict(first);
            embed["description"] = json!(bounty_description(&cfg, &bounty, emoji));
            bot.edit(ch, mid, json!({"embeds": [embed.clone()]}))
                .await?;
            edited = Some(embed);
        }
        if raw.get("pinned").and_then(Value::as_bool) == Some(true) {
            bot.http.delete_pin(ch, mid).await?;
        }
    }
    let mut amount = None;
    if let Some(p) = payer.as_deref()
        && bounty.reward != 0
    {
        let change = ScoreChange {
            description: Some(&format!("悬赏#{index}")),
            source: "bounty",
            actor_id: Some(actor_id as i64),
            bounty_number: Some(index),
        };
        let a = state::add_score(&bot.pool, p, bounty.reward as i64, change).await?;
        render_board(bot, p, a).await?;
        amount = Some(a);
    }
    let mut lines = vec![
        format!("悬赏{index}已完成{emoji}"),
        format!("恭喜<@{}>获得{reward_emoji}x{}", actor_id, bounty.reward),
    ];
    if let (Some(a), Some(p)) = (amount, payer.as_deref()) {
        let response = cfg
            .board(p)
            .and_then(|b| b.get("response"))
            .map(value_text)
            .unwrap_or_default();
        lines.push(format!("{response}: {a}"));
    }
    let embed = Embed::new()
        .title("**CONGRATULATIONS!!**")
        .desc(lines.join("\n"))
        .json();
    Ok(BountyDone::Done {
        embed,
        record: edited,
    })
}

// --- persona ------------------------------------------------------------

/// A select-menu emoji from config text.
fn partial_emoji(text: &str) -> Value {
    let re = regex::Regex::new(r"^<(a?):([A-Za-z0-9_~]*):(\d+)>$").unwrap();
    if let Some(c) = re.captures(text) {
        return json!({"id": &c[3], "name": &c[2], "animated": !c[1].is_empty()});
    }
    json!({"name": text})
}

async fn shift(ctx: &Ctx) -> Result<()> {
    let bot = &ctx.bot;
    let cfg = bot.cfg();
    let options: Vec<Value> = cfg
        .persona_names()
        .iter()
        .map(|name| {
            let label = cfg
                .persona(name)
                .and_then(|p| p.get("display_name"))
                .map(value_text)
                .unwrap_or_default();
            let mut o = json!({"label": label, "value": label});
            if let Some(e) = cfg.emoji(name) {
                o["emoji"] = partial_emoji(&e);
            }
            o
        })
        .collect();
    let select = json!([{"type": 1, "components": [
        {"type": 3, "custom_id": "shift", "placeholder": "选择你的BOT", "options": options}
    ]}]);
    let (embed, file) = bot.persona_card("offline")?;
    ctx.respond_files(json!({"embeds": [embed], "components": select}), vec![file])
        .await?;
    let prompt = ctx.original().await?;
    // reusable until 180 s pass without a pick (py-cord View timeout)
    while let Some(pick) = wait_press(bot, prompt.id, SHIFT_TIMEOUT).await {
        pick.defer_update().await?;
        let Some(choice) = selected(&pick) else {
            continue;
        };
        let cfg = bot.cfg();
        let Some(name) = cfg.persona_names().into_iter().find(|n| {
            cfg.persona(n)
                .and_then(|p| p.get("display_name"))
                .map(value_text)
                .as_deref()
                == Some(choice.as_str())
        }) else {
            continue;
        };
        if let Err(e) = bot.shift(&name).await {
            bot.warn_channel(pick.channel_id(), &format!("切换形象失败: {e:#}"))
                .await?;
            continue;
        }
        let (embed, file) = bot.persona_card("online")?;
        bot.send_files(pick.channel_id(), json!({"embeds": [embed]}), &[file])
            .await?;
    }
    bot.edit(prompt.channel_id, prompt.id, json!({"components": []}))
        .await
}

// --- misc ---------------------------------------------------------------

async fn roll(ctx: &Ctx, num: i64) -> Result<()> {
    if num < 1 {
        return ctx.warning("骰子面数必须大于0").await;
    }
    let n = rand::rng().random_range(1..=num);
    ctx.respond_embed(Embed::new().desc(format!("1-{num}之间随机数: {n}")).json())
        .await
}

/// Forward #night since the last "已转发" marker into the current channel.
async fn night(ctx: &Ctx) -> Result<()> {
    let bot = &ctx.bot;
    let night = bot.channel_named("night").context("找不到#night频道")?;
    ctx.respond_embed(Embed::new().desc("开始转发").json())
        .await?;
    let me = bot.me().map(|m| m.get());
    let is_mine = |m: &Value| m.get("author").and_then(|a| sf(a.get("id"))) == me;
    // newest first: find the last marker
    let mut start = 0u64;
    let mut before = None;
    'scan: loop {
        let page = bot.history_page(night, None, before, 100).await?;
        for m in &page {
            let desc = m
                .pointer("/embeds/0/description")
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_mine(m) && desc.starts_with("已转发") {
                start = sf(m.get("id")).unwrap_or(0);
                break 'scan;
            }
        }
        if page.len() < 100 {
            break;
        }
        before = page.last().and_then(|m| sf(m.get("id")));
    }
    let target = ctx.channel_id();
    let mut bundle: Vec<Value> = Vec::new();
    async fn flush(bot: &Bot, ch: Id<ChannelMarker>, bundle: &mut Vec<Value>) -> Result<()> {
        if !bundle.is_empty() {
            bot.send(ch, json!({"embeds": std::mem::take(bundle)}))
                .await?;
        }
        Ok(())
    }
    let mut after = start;
    loop {
        let mut page = bot.history_page(night, Some(after), None, 100).await?;
        if page.is_empty() {
            break;
        }
        page.sort_by_key(|m| sf(m.get("id")).unwrap_or(0));
        let n = page.len();
        for m in &page {
            after = after.max(sf(m.get("id")).unwrap_or(0));
            if is_mine(m) {
                let embeds: Vec<Value> = m
                    .get("embeds")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(embed_to_dict)
                    .collect();
                if bundle.len() + embeds.len() > 10 {
                    flush(bot, target, &mut bundle).await?;
                }
                bundle.extend(embeds);
                if bundle.len() >= 8 {
                    flush(bot, target, &mut bundle).await?;
                }
                continue;
            }
            let Some(author) = bot.message_author(m) else {
                continue;
            };
            let color = bot.member_color(author.user.id);
            let at = crate::util::snowflake_time(sf(m.get("id")).unwrap_or(0));
            let content = m.get("content").and_then(Value::as_str).unwrap_or("");
            if !content.is_empty() {
                bundle.push(
                    Embed::new()
                        .desc(content)
                        .color(color)
                        .timestamp(&at)
                        .author_of(&author)
                        .json(),
                );
            }
            for att in m
                .get("attachments")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let ctype = att
                    .get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let url = att.get("url").and_then(Value::as_str).unwrap_or("");
                if ctype.starts_with("image") {
                    bundle.push(
                        Embed::new()
                            .color(color)
                            .timestamp(&at)
                            .author_of(&author)
                            .image(url)
                            .json(),
                    );
                } else if ctype.starts_with("video") {
                    flush(bot, target, &mut bundle).await?;
                    bot.send(target, json!({"content": url})).await?;
                }
                if bundle.len() >= 8 {
                    flush(bot, target, &mut bundle).await?;
                }
            }
            if bundle.len() >= 8 {
                flush(bot, target, &mut bundle).await?;
            }
        }
        if n < 100 {
            break;
        }
    }
    flush(bot, target, &mut bundle).await?;
    bot.send_embed(
        night,
        Embed::new().desc(format!("已转发到<#{target}>")).json(),
    )
    .await?;
    bot.send_embed(target, Embed::new().desc("转发结束").json())
        .await?;
    Ok(())
}

// --- badges -------------------------------------------------------------

pub fn badge_embed(b: &Badge, icon: Option<String>) -> Value {
    let mut title = format!("**{}**", b.label);
    if let Some(e) = b.emoji.as_deref().filter(|e| !e.is_empty()) {
        title = format!("{e} {title}");
    }
    let mut embed = Embed::new().title(title);
    if let Some(c) = b.color {
        embed = embed.color(c as u32);
    }
    embed
        .footer(b.description.clone().unwrap_or_default(), icon)
        .timestamp(&b.awarded_at)
        .json()
}

/// Redraw the owner's badge wall in #badge (10 embeds per message).
pub async fn render_badges(bot: &Bot, owner: &UserInfo) -> Result<()> {
    let Some(channel) = bot.channel_named("badge") else {
        tracing::warn!("#badge channel not found");
        return Ok(());
    };
    let icon = Some(owner.display_avatar_url());
    let embeds: Vec<Value> = state::list_badges(&bot.pool, owner.id as i64)
        .await?
        .iter()
        .map(|b| badge_embed(b, icon.clone()))
        .collect();
    let key = format!("badge_messages:{}", owner.id);
    let old: Vec<u64> = state::get_state(&bot.pool, &key)
        .await?
        .and_then(|v| {
            v.as_array()
                .map(|a| a.iter().filter_map(Value::as_u64).collect())
        })
        .unwrap_or_default();
    let mut ids = Vec::new();
    for (i, chunk) in embeds.chunks(BADGE_EMBEDS_PER_MESSAGE).enumerate() {
        let body = json!({"embeds": chunk});
        if let Some(id) = old.get(i).copied().and_then(Id::new_checked) {
            match bot.edit(channel, id, body.clone()).await {
                Ok(()) => {
                    ids.push(id.get());
                    continue;
                }
                Err(e) if not_found(&e) => {}
                Err(e) => return Err(e),
            }
        }
        ids.push(bot.send(channel, body).await?.id.get());
    }
    state::set_state(&bot.pool, &key, &json!(ids)).await
}

async fn award(ctx: &Ctx, title: &str, description: &str) -> Result<()> {
    let bot = &ctx.bot;
    let cfg = bot.cfg();
    let (sender, receiver) = cfg.identify(ctx.user_id().get());
    let grants = sender
        .as_deref()
        .and_then(|s| cfg.at(&["award", s]))
        .and_then(Value::as_object)
        .cloned();
    let (Some(sender), Some(receiver), Some(grants)) =
        (sender, receiver, grants.filter(|g| !g.is_empty()))
    else {
        return ctx.warning("没有可授予的称号").await;
    };
    let owner_id = cfg
        .member
        .get(&receiver)
        .copied()
        .context("找不到被授勋的成员")?;
    let owner = bot.cached_user(owner_id).context("找不到被授勋的成员")?;
    let names: Vec<String> = grants.keys().take(25).cloned().collect();
    const STYLES: [u8; 3] = [3, 2, 1];
    let buttons = names
        .iter()
        .enumerate()
        .map(|(i, n)| button(n, STYLES[i % 3], &format!("award:{i}")))
        .collect();
    ctx.respond(json!({"content": "请选择称号", "components": rows(buttons)}))
        .await?;
    let prompt = ctx.original().await?;
    let Some(press) = wait_press(bot, prompt.id, PROMPT_TIMEOUT).await else {
        bot.edit(prompt.channel_id, prompt.id, json!({"components": []}))
            .await?;
        return Ok(());
    };
    press.defer_update().await?;
    let picked = pressed_id(&press)
        .strip_prefix("award:")
        .and_then(|i| i.parse::<usize>().ok())
        .unwrap_or(0);
    let Some(name) = names.get(picked) else {
        return Ok(());
    };
    let spec = grants
        .get(name)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let emoji = spec.first().map(value_text).and_then(|k| cfg.emoji(&k));
    let color = spec
        .get(1)
        .map(|c| super::persona::persona_color(Some(c)) as i32);
    let label = format!("{title}{name}");
    let badge = state::add_badge(
        &bot.pool,
        &NewBadge {
            owner_id: owner.id as i64,
            emoji: emoji.as_deref(),
            label: &label,
            description,
            color,
            awarded_by: ctx.user_id().get() as i64,
        },
    )
    .await;
    let badge = match badge {
        Ok(b) => b,
        Err(e) => {
            return bot
                .warn_channel(press.channel_id(), &format!("勋章不可用: {e}"))
                .await;
        }
    };
    let _ = sender;
    bot.send(
        press.channel_id(),
        json!({"content": "已授予", "embeds": [badge_embed(&badge, Some(owner.display_avatar_url()))]}),
    )
    .await?;
    bot.edit(
        prompt.channel_id,
        prompt.id,
        json!({"content": "已完成", "components": []}),
    )
    .await?;
    render_badges(bot, &owner).await
}

// --- archive --------------------------------------------------------------

async fn sync(ctx: &Ctx, full: bool) -> Result<()> {
    let bot = &ctx.bot;
    let (sender, _) = bot.cfg().identify(ctx.user_id().get());
    let is_admin = ctx
        .inter
        .member
        .as_ref()
        .and_then(|m| m.permissions)
        .is_some_and(|p| p.intersects(Permissions::ADMINISTRATOR | Permissions::MANAGE_GUILD));
    if sender.is_none() && !is_admin {
        return ctx.warning("只有配对的两位成员或管理员可以手动归档").await;
    }
    ctx.respond_embed(
        Embed::new()
            .desc(if full {
                "开始全量归档..."
            } else {
                "开始增量归档..."
            })
            .json(),
    )
    .await?;
    let channel = ctx.channel_id();
    match bot.sync_all(full).await {
        Ok(s) => {
            let text = format!(
                "新消息 {},更新 {},附件下载 {},失败 {}",
                s.new, s.updated, s.downloaded, s.failed
            );
            bot.send_embed(channel, Embed::new().title("归档完成").desc(text).json())
                .await?;
        }
        Err(e) => {
            bot.warn_channel(channel, &format!("归档失败: {e:#}"))
                .await?
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn cfg() -> Config {
        let data = json!({
            "board": {"max": {"channel": "board", "units": ["⭐", "🌟"], "title": "T", "response": "R"}},
        });
        Config::new(data.as_object().unwrap().clone())
    }

    fn bounty(status: &str) -> Bounty {
        Bounty {
            number: 3,
            owner: Some("max".into()),
            author_id: None,
            author_name: None,
            kind: "普通悬赏".into(),
            content: "洗碗".into(),
            reward: 12,
            time_text: None,
            status: status.into(),
            channel_id: None,
            message_id: None,
            completed_by: None,
            completed_at: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn bounty_text() {
        let c = cfg();
        assert_eq!(
            bounty_description(&c, &bounty("open"), ""),
            format!(
                "类型: 普通悬赏\n内容: 洗碗\n奖励:\n{}状态: 待完成",
                format_units(&["⭐".into()], 12)
            )
        );
        let done = bounty_description(&c, &bounty("done"), "🎉");
        assert!(done.starts_with("~~类型") && done.ends_with("~~状态: 已完成🎉"));
        assert_eq!(board_text(&c, "max", 0), "T\n0");
    }

    #[test]
    fn commands_deserialize() {
        let cmds: Vec<Command> = serde_json::from_value(definitions()).unwrap();
        assert_eq!(cmds.len(), 12);
        assert_eq!(cmds[3].options[0].name, "index");
    }

    #[test]
    fn select_emoji() {
        assert_eq!(
            partial_emoji("<a:x:5>"),
            json!({"id": "5", "name": "x", "animated": true})
        );
        assert_eq!(partial_emoji("🥳"), json!({"name": "🥳"}));
    }
}
