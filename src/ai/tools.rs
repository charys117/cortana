//! Built-in tools: Cortana's existing features, callable by a loop.
//!
//! Each tool reuses the code path of the slash command it mirrors, so a
//! score recorded by the AI looks exactly like one recorded with /record.
//! Read-only tools run freely; the rest ask the caller first (see
//! `agent::Confirmer`).

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde_json::{Value, json};
use twilight_model::id::Id;

use super::tool::{Access, FnTool, Registry, ToolCtx, args};
use crate::config::value_text;
use crate::discord::commands::{self, BountyDone};
use crate::state;

const NO_ARGS: fn() -> Value = || json!({"type": "object", "properties": {}});

/// The tools every Cortana build has.
pub fn builtin() -> Registry {
    let mut r = Registry::new();
    r.register(FnTool::new(
        "bot_status",
        "Cortana 自身的状态：版本、当前形象、服务器、配对成员、当前时间(UTC)、调用者。",
        Access::Read,
        NO_ARGS(),
        |ctx, _| async move { Ok(bot_status(&ctx)) },
    ));
    r.register(FnTool::new(
        "get_scores",
        "查询所有积分榜的当前积分（每个配对成员一个榜）。",
        Access::Read,
        NO_ARGS(),
        |ctx, _| async move { get_scores(&ctx).await },
    ));
    r.register(FnTool::new(
        "list_bounties",
        "列出悬赏，按编号从新到旧。",
        Access::Read,
        json!({"type": "object", "properties": {
            "status": {"type": "string", "enum": ["open", "done", "all"], "description": "默认 open（未完成）"},
            "limit": {"type": "integer", "minimum": 1, "maximum": 20, "description": "默认 10"}
        }}),
        |ctx, a| async move { list_bounties(&ctx, &a).await },
    ));
    r.register(FnTool::new(
        "list_badges",
        "列出某个配对成员获得的勋章。",
        Access::Read,
        json!({"type": "object", "properties": {
            "member": {"type": "string", "description": "配对成员的用户名（见 bot_status 的 pair）；默认调用者自己"}
        }}),
        |ctx, a| async move { list_badges(&ctx, &a).await },
    ));
    r.register(FnTool::new(
        "list_personas",
        "列出 Cortana 可切换的形象。",
        Access::Read,
        NO_ARGS(),
        |ctx, _| async move {
            let cfg = ctx.bot.cfg();
            let list: Vec<Value> = cfg
                .persona_names()
                .into_iter()
                .map(|n| {
                    let display = cfg
                        .persona(&n)
                        .and_then(|p| p.get("display_name"))
                        .map(value_text)
                        .unwrap_or_default();
                    json!({"name": n, "display_name": display})
                })
                .collect();
            Ok(json!({"current": ctx.bot.persona().name, "personas": list}))
        },
    ));
    r.register(FnTool::new(
        "roll_dice",
        "掷一个 1..sides 的骰子。",
        Access::Read,
        json!({"type": "object", "properties": {
            "sides": {"type": "integer", "minimum": 1, "description": "默认 6"}
        }}),
        |_, a| async move {
            let sides = args::opt_int(&a, "sides")?.unwrap_or(6);
            if sides < 1 {
                bail!("sides 至少为 1");
            }
            Ok(json!({"sides": sides, "result": rand::random_range(1..=sides)}))
        },
    ));
    r.register(
        FnTool::new(
            "record_score",
            "给调用者自己的积分榜加减积分（与 /record 相同，会更新榜单并发到 #record）。",
            Access::Write,
            json!({"type": "object", "properties": {
                "description": {"type": "string", "description": "原因"},
                "quantity": {"type": "integer", "description": "正数加分，负数扣分"}
            }, "required": ["description", "quantity"]}),
            |ctx, a| async move { record_score(&ctx, &a).await },
        )
        .with_summary(|a| {
            format!(
                "记录积分：{} {:+}",
                a.get("description").map(value_text).unwrap_or_default(),
                args::int(a, "quantity").unwrap_or(0)
            )
        }),
    );
    r.register(
        FnTool::new(
            "complete_bounty",
            "以调用者身份完成一个悬赏（与 /done 相同：标记完成、取消置顶、给发布者的榜加奖励）。",
            Access::Write,
            json!({"type": "object", "properties": {
                "number": {"type": "integer", "description": "悬赏编号"}
            }, "required": ["number"]}),
            |ctx, a| async move { complete_bounty(&ctx, &a).await },
        )
        .with_summary(|a| format!("完成悬赏 #{}", args::int(a, "number").unwrap_or(0))),
    );
    r.register(
        FnTool::new(
            "poke_partner",
            "给配对的另一方发戳戳推送（与 /chuo 相同）。",
            Access::Act,
            NO_ARGS(),
            |ctx, _| async move {
                let (_, receiver) = ctx.bot.cfg().identify(ctx.caller.user_id);
                let receiver = receiver.context("只有配对的两位成员可以戳戳")?;
                commands::bark(&ctx.bot, &receiver, "⚠️检测到戳戳⚠️检测到戳戳⚠️").await?;
                Ok(json!({"poked": receiver}))
            },
        )
        .with_summary(|_| "给另一方发戳戳推送".into()),
    );
    r.register(
        FnTool::new(
            "shift_persona",
            "切换 Cortana 的形象（头像、昵称、角色颜色），形象名见 list_personas。",
            Access::Act,
            json!({"type": "object", "properties": {
                "name": {"type": "string", "description": "形象名（list_personas 的 name）"}
            }, "required": ["name"]}),
            |ctx, a| async move {
                let name = args::str(&a, "name")?.to_string();
                ctx.bot.shift(&name).await?;
                Ok(json!({"shifted_to": name}))
            },
        )
        .with_summary(|a| {
            format!(
                "切换形象为 {}",
                a.get("name").map(value_text).unwrap_or_default()
            )
        }),
    );
    r
}

fn bot_status(ctx: &ToolCtx) -> Value {
    let bot = &ctx.bot;
    let cfg = bot.cfg();
    json!({
        "version": bot.version,
        "persona": bot.persona().display_name,
        "guild": bot.guild_name(),
        "pair": cfg.pair().map(|(a, b)| vec![a, b]).unwrap_or_default(),
        "now_utc": crate::util::iso(&Utc::now()),
        "caller": {
            "display_name": ctx.caller.display,
            "member": ctx.caller.member,
            "admin": ctx.caller.admin,
        },
    })
}

async fn get_scores(ctx: &ToolCtx) -> Result<Value> {
    let cfg = ctx.bot.cfg();
    let amounts = state::list_scores(&ctx.bot.pool).await?;
    let boards: Vec<Value> = cfg
        .obj("board")
        .map(|b| b.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|owner| {
            let amount = amounts
                .iter()
                .find(|(o, _)| *o == owner)
                .map(|(_, a)| *a)
                .unwrap_or(0);
            json!({
                "owner": owner,
                "title": cfg.board(&owner).and_then(|b| b.get("title")).map(value_text),
                "unit": cfg.board_units(&owner).into_iter().next(),
                "amount": amount,
            })
        })
        .collect();
    Ok(json!({"boards": boards}))
}

async fn list_bounties(ctx: &ToolCtx, a: &Value) -> Result<Value> {
    let status = match a.get("status").and_then(Value::as_str).unwrap_or("open") {
        "all" => None,
        "done" => Some(state::BOUNTY_DONE),
        _ => Some(state::BOUNTY_OPEN),
    };
    let limit = args::opt_int(a, "limit")?.unwrap_or(10).clamp(1, 20);
    let cfg = ctx.bot.cfg();
    let rows = state::list_bounties(&ctx.bot.pool, status, limit).await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|b| {
            json!({
                "number": b.number,
                "kind": b.kind,
                "content": b.content,
                "reward": b.reward,
                "unit": commands::bounty_unit(&cfg, b),
                "valid_time": b.time_text,
                "status": b.status,
                "issued_by": b.author_name,
                "created_at": crate::util::iso(&b.created_at),
                "completed_at": crate::util::iso_opt(b.completed_at.as_ref()),
            })
        })
        .collect();
    Ok(json!({"bounties": list}))
}

async fn list_badges(ctx: &ToolCtx, a: &Value) -> Result<Value> {
    let cfg = ctx.bot.cfg();
    let member = match a.get("member").and_then(Value::as_str) {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => ctx
            .caller
            .member
            .clone()
            .context("调用者不是配对成员，请指定 member")?,
    };
    let id = *cfg
        .member
        .get(&member)
        .with_context(|| format!("找不到成员 {member}"))?;
    let badges = state::list_badges(&ctx.bot.pool, id as i64).await?;
    let list: Vec<Value> = badges
        .iter()
        .map(|b| {
            json!({
                "label": b.label,
                "emoji": b.emoji,
                "description": b.description,
                "awarded_at": crate::util::iso(&b.awarded_at),
            })
        })
        .collect();
    Ok(json!({"member": member, "count": list.len(), "badges": list}))
}

async fn record_score(ctx: &ToolCtx, a: &Value) -> Result<Value> {
    let sender = ctx
        .caller
        .member
        .clone()
        .context("只有配对的两位成员可以记录积分")?;
    let description = args::str(a, "description")?;
    let quantity = args::int(a, "quantity")?;
    let bot = &ctx.bot;
    let user =
        bot.cached_user(ctx.caller.user_id)
            .unwrap_or_else(|| crate::archive::rows::UserInfo {
                id: ctx.caller.user_id,
                username: ctx.caller.display.clone(),
                ..Default::default()
            });
    let author = bot.author(user);
    let color = bot.member_color(ctx.caller.user_id);
    let (amount, embed) = commands::record_score(
        bot,
        &sender,
        &author,
        color,
        ctx.caller.user_id,
        description,
        quantity,
    )
    .await?;
    // show the same record embed where the conversation happens
    if let Some(ch) = Id::new_checked(ctx.channel_id)
        && Some(ch) != bot.channel_named("record")
    {
        bot.send_embed(ch, embed).await?;
    }
    Ok(json!({"board": sender, "delta": quantity, "amount": amount}))
}

async fn complete_bounty(ctx: &ToolCtx, a: &Value) -> Result<Value> {
    let number = args::int(a, "number")?;
    let bot = &ctx.bot;
    match commands::finish_bounty(bot, number, ctx.caller.user_id).await? {
        BountyDone::NotFound(n) => bail!("找不到悬赏#{n}"),
        BountyDone::AlreadyDone => bail!("该悬赏之前已完成"),
        BountyDone::Done { embed, record } => {
            if let Some(ch) = Id::new_checked(ctx.channel_id) {
                bot.send_embed(ch, embed.clone()).await?;
            }
            commands::post_bounty_record(bot, record).await?;
            Ok(json!({"completed": number, "message": embed.get("description")}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_tools_are_well_formed() {
        let r = builtin();
        let mut names = Vec::new();
        for t in r.all() {
            let p = t.parameters();
            assert_eq!(p["type"], "object", "{}", t.name());
            assert!(!t.description().is_empty());
            assert!(
                t.name().chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{}",
                t.name()
            );
            names.push((t.name().to_string(), t.access()));
        }
        assert!(names.contains(&("get_scores".into(), Access::Read)));
        assert!(names.contains(&("record_score".into(), Access::Write)));
        assert!(names.contains(&("poke_partner".into(), Access::Act)));
        let rs = r.get("record_score").unwrap();
        assert_eq!(
            rs.summary(&json!({"description": "洗碗", "quantity": 3})),
            "记录积分：洗碗 +3"
        );
    }

    #[tokio::test]
    async fn read_tools_against_the_database() {
        let Some(db) = crate::testdb::TestDb::new().await else {
            return;
        };
        let cfg = json!({
            "guild_id": 1, "emoji": {}, "cortana": {}, "pair": ["max", "anna"],
            "board": {"max": {"channel": "b", "units": ["🍓"], "title": "Max榜", "response": "r"}},
        });
        let mut ctx = crate::ai::agent::tests::test_ctx();
        ctx.bot = crate::discord::Bot::new(
            "x".into(),
            db.pool.clone(),
            cfg.as_object().unwrap().clone(),
            None,
            "src/assets".into(),
            "2.1.0",
            "abc",
        )
        .unwrap();
        state::add_score(
            &db.pool,
            "max",
            4,
            state::ScoreChange {
                description: None,
                source: "record",
                actor_id: None,
                bounty_number: None,
            },
        )
        .await
        .unwrap();
        let r = builtin();
        let call = |name: &'static str, a: Value| {
            let t = r.get(name).unwrap();
            let ctx = ctx.clone();
            async move { t.call(&ctx, a).await }
        };
        let scores = call("get_scores", json!({})).await.unwrap();
        assert_eq!(scores["boards"][0]["amount"], 4);
        assert_eq!(scores["boards"][0]["unit"], "🍓");
        let b = call("list_bounties", json!({"status": "all"}))
            .await
            .unwrap();
        assert_eq!(b["bounties"], json!([]));
        let status = call("bot_status", json!({})).await.unwrap();
        assert_eq!(status["version"], "2.1.0");
        assert_eq!(status["pair"], json!(["max", "anna"]));
        let dice = call("roll_dice", json!({"sides": 1})).await.unwrap();
        assert_eq!(dice["result"], 1);
        assert!(call("roll_dice", json!({"sides": 0})).await.is_err());
        // member map is filled from the gateway cache, so a name is unknown here
        assert!(
            call("list_badges", json!({"member": "anna"}))
                .await
                .is_err()
        );
        db.drop().await;
    }
}
