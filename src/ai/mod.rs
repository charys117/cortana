//! Cortana's AI framework: a model client, a tool registry, configurable
//! loops and per-conversation memory. See ai-framework.md (project notes)
//! and the README's "AI" section.
//!
//! ```text
//! /ask ─▶ ai::ask ─▶ agent::run ─▶ model (LiteLLM, OpenAI API)
//!                         │  ▲
//!                         ▼  │ tool results
//!                    Registry (tools.rs: scores, bounties, badges, ...)
//!                         │ Write/Act tools ─▶ Confirmer (caller presses 确认)
//! ```
//!
//! Features still to come plug in as tools and loops: web search and
//! archive search implement the traits in `ext`, a scheduler calls
//! [`ask`] with [`agent::Quiet`] hooks (read-only by construction).

pub mod agent;
pub mod ext;
pub mod llm;
pub mod session;
pub mod tool;
pub mod tools;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::Utc;
use serde_json::Value;

use crate::config::{Config, value_text};
use crate::discord::Bot;
use agent::{Confirmer, Hooks, LoopSpec, Observer, Outcome, Strategy};
use llm::{ChatModel, Message, OpenAiCompat};
use session::{Meter, SessionKey, Sessions};
use tool::{Caller, Registry, ToolCtx};

/// A boxed future, for the dyn-compatible traits here.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// In-cluster LiteLLM (apps/litellm in nas-gitops), OpenAI API under /v1.
pub const DEFAULT_BASE_URL: &str = "http://litellm.litellm.svc.cluster.local/v1";

/// `ai` in the bot config, with defaults filled in.
#[derive(Clone, Debug)]
pub struct Settings {
    pub enabled: bool,
    /// LiteLLM model name; AI stays off until this is set
    pub model: Option<String>,
    /// extra instructions after the built-in prompt
    pub system: String,
    pub default_loop: String,
    pub daily_token_budget: Option<u64>,
    pub session_ttl: Duration,
    pub session_max_messages: usize,
    pub loops: BTreeMap<String, LoopSpec>,
    /// config mistakes worth showing in /ai status
    pub problems: Vec<String>,
}

fn u64_at(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Self {
        let empty = Value::Object(Default::default());
        let ai = cfg.get("ai").unwrap_or(&empty);
        let mut problems = Vec::new();
        let mut defaults = LoopSpec::agent("chat", "默认对话：可以查询和调用 Cortana 的功能");
        if let Some(n) = u64_at(ai, "max_steps") {
            defaults.max_steps = n as u32;
        }
        if let Some(n) = u64_at(ai, "max_tool_calls") {
            defaults.max_tool_calls = n as u32;
        }
        if let Some(n) = u64_at(ai, "max_output_tokens") {
            defaults.max_output_tokens = n as u32;
        }
        if let Some(n) = u64_at(ai, "timeout_secs") {
            defaults.timeout = Duration::from_secs(n.max(10));
        }
        defaults.temperature = ai
            .get("temperature")
            .and_then(Value::as_f64)
            .map(|t| t as f32);

        let mut loops = BTreeMap::new();
        loops.insert("chat".to_string(), defaults.clone());
        let mut quick = defaults.clone();
        quick.name = "quick".into();
        quick.description = "单次回答，不调用工具、不记上下文（改写、翻译、闲聊）".into();
        quick.strategy = Strategy::Single;
        quick.tools = Vec::new();
        quick.remember = false;
        loops.insert("quick".to_string(), quick);

        for (name, spec) in ai
            .get("loops")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                || name.is_empty()
            {
                problems.push(format!("loop 名只能用字母、数字、_ 和 -: {name}"));
                continue;
            }
            let mut l = loops.get(name).cloned().unwrap_or_else(|| {
                let mut l = defaults.clone();
                l.name = name.clone();
                l.description = String::new();
                l
            });
            if let Some(d) = spec.get("description") {
                l.description = value_text(d);
            }
            if let Some(s) = spec.get("system") {
                l.system = value_text(s);
            }
            match spec.get("strategy").and_then(Value::as_str) {
                None => {}
                Some("agent") => l.strategy = Strategy::Agent,
                Some("single") => l.strategy = Strategy::Single,
                Some(other) => problems.push(format!("loops.{name}.strategy 未知: {other}")),
            }
            if let Some(t) = spec.get("tools").and_then(Value::as_array) {
                l.tools = t.iter().map(value_text).collect();
            }
            if let Some(m) = spec
                .get("model")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
            {
                l.model = Some(m.to_string());
            }
            if let Some(n) = u64_at(spec, "max_steps") {
                l.max_steps = n as u32;
            }
            if let Some(n) = u64_at(spec, "max_tool_calls") {
                l.max_tool_calls = n as u32;
            }
            if let Some(n) = u64_at(spec, "max_output_tokens") {
                l.max_output_tokens = n as u32;
            }
            if let Some(n) = u64_at(spec, "timeout_secs") {
                l.timeout = Duration::from_secs(n.max(10));
            }
            if let Some(t) = spec.get("temperature").and_then(Value::as_f64) {
                l.temperature = Some(t as f32);
            }
            if let Some(r) = spec.get("remember").and_then(Value::as_bool) {
                l.remember = r;
            }
            loops.insert(name.clone(), l);
        }
        let default_loop = ai
            .get("default_loop")
            .and_then(Value::as_str)
            .unwrap_or("chat")
            .to_string();
        if !loops.contains_key(&default_loop) {
            problems.push(format!("default_loop 不存在: {default_loop}"));
        }
        Self {
            enabled: ai.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            model: ai
                .get("model")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .map(str::to_string),
            system: ai.get("system").map(value_text).unwrap_or_default(),
            default_loop,
            daily_token_budget: u64_at(ai, "daily_token_budget")
                .or(Some(300_000))
                .filter(|b| *b > 0),
            session_ttl: Duration::from_secs(60 * u64_at(ai, "session_ttl_minutes").unwrap_or(60)),
            session_max_messages: u64_at(ai, "session_max_messages").unwrap_or(40) as usize,
            loops,
            problems,
        }
    }
}

/// The AI half of the bot (lives on [`Bot`]).
pub struct Runtime {
    model: RwLock<Option<Arc<dyn ChatModel>>>,
    pub endpoint: String,
    pub registry: Registry,
    pub sessions: Sessions,
    pub meter: Meter,
}

impl Runtime {
    /// `CORTANA_LLM_BASE_URL` (default: in-cluster LiteLLM) and
    /// `CORTANA_LLM_API_KEY` (a LiteLLM virtual key). No key = no model.
    pub fn from_env() -> Self {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let endpoint = get("CORTANA_LLM_BASE_URL").unwrap_or_else(|| DEFAULT_BASE_URL.into());
        let model: Option<Arc<dyn ChatModel>> = match get("CORTANA_LLM_API_KEY") {
            None => None,
            Some(key) => match OpenAiCompat::new(&endpoint, &key, Duration::from_secs(120)) {
                Ok(c) => Some(Arc::new(c)),
                Err(e) => {
                    tracing::warn!("AI model client: {e:#}");
                    None
                }
            },
        };
        Self {
            model: RwLock::new(model),
            endpoint,
            registry: tools::builtin(),
            sessions: Sessions::new(),
            meter: Meter::new(),
        }
    }

    pub fn has_model(&self) -> bool {
        self.model.read().unwrap().is_some()
    }

    #[cfg(test)]
    pub fn set_model(&self, model: Arc<dyn ChatModel>) {
        *self.model.write().unwrap() = Some(model);
    }
}

/// One question to a loop.
pub struct Ask {
    pub caller: Caller,
    pub channel_id: u64,
    /// `None` = `ai.default_loop`
    pub loop_name: Option<String>,
    pub prompt: String,
    /// start a new conversation instead of continuing
    pub fresh: bool,
}

/// The built-in system prompt, then `ai.system`, then the loop's own.
pub fn system_prompt(bot: &Bot, settings: &Settings, spec: &LoopSpec, caller: &Caller) -> String {
    let cfg = bot.cfg();
    let persona = bot.persona();
    let name = if persona.display_name.is_empty() {
        "Cortana".to_string()
    } else {
        persona.display_name
    };
    let pair = cfg
        .pair()
        .map(|(a, b)| format!("{a} 和 {b}"))
        .unwrap_or_else(|| "两位成员".into());
    let who = match &caller.member {
        Some(m) => format!("{}（配对成员 {m}）", caller.display),
        None => format!("{}（管理员）", caller.display),
    };
    let mut text = format!(
        "你是 Cortana（当前形象：{name}），Discord 服务器「{guild}」里的助手，服务于 {pair}。\n\
         现在是 {now} UTC。正在和你说话的是 {who}。\n\
         规则：用简洁的中文回答；需要事实时调用工具，不要编造积分、悬赏等数据；\
         会改动数据或对外发送的工具需要用户在 Discord 里确认，被拒绝时不要重试，告诉用户即可。\
         回复会显示在 Discord 里，可以用 Discord Markdown。",
        guild = bot.guild_name(),
        now = Utc::now().format("%Y-%m-%d %H:%M"),
    );
    for extra in [&settings.system, &spec.system] {
        if !extra.trim().is_empty() {
            text.push_str("\n\n");
            text.push_str(extra.trim());
        }
    }
    text
}

/// Run `req` through its loop, with memory, budget and the caller's hooks.
/// The caller's permission is checked here, so every entry point (slash
/// command, mention, scheduler) gets the same rules.
pub async fn ask(
    bot: &Arc<Bot>,
    req: Ask,
    observer: &dyn Observer,
    confirmer: &dyn Confirmer,
) -> Result<(LoopSpec, Outcome)> {
    if !req.caller.allowed() {
        bail!("只有配对的两位成员或管理员可以使用 AI");
    }
    let settings = Settings::from_config(&bot.cfg());
    if !settings.enabled {
        bail!("AI 已在配置中关闭（ai.enabled）");
    }
    let Some(model_name) = settings.model.clone() else {
        bail!("还没有配置模型（ai.model）");
    };
    let model = bot.ai.model.read().unwrap().clone();
    let Some(model) = model else {
        bail!("没有模型密钥（CORTANA_LLM_API_KEY）");
    };
    let loop_name = req
        .loop_name
        .unwrap_or_else(|| settings.default_loop.clone());
    let Some(spec) = settings.loops.get(&loop_name).cloned() else {
        bail!("没有这个 loop: {loop_name}");
    };
    let key = SessionKey {
        channel_id: req.channel_id,
        user_id: req.caller.user_id,
        loop_name: loop_name.clone(),
    };
    let Some(_busy) = bot.ai.sessions.try_lock(&key) else {
        bail!("上一个问题还在处理，请稍等");
    };
    bot.ai.meter.set_limit(settings.daily_token_budget);
    let (tools, unknown) = bot.ai.registry.select(&spec.tools);
    if !unknown.is_empty() {
        tracing::warn!(loop_name = %spec.name, ?unknown, "loop lists unknown tools");
    }
    let mut messages = vec![Message::system(system_prompt(
        bot,
        &settings,
        &spec,
        &req.caller,
    ))];
    if spec.remember && !req.fresh {
        messages.extend(bot.ai.sessions.history(&key, settings.session_ttl));
    } else if req.fresh {
        bot.ai.sessions.reset_one(&key);
    }
    let ctx = ToolCtx {
        bot: bot.clone(),
        caller: req.caller.clone(),
        channel_id: req.channel_id,
    };
    let hooks = Hooks {
        observer,
        confirmer,
        budget: &bot.ai.meter,
    };
    bot.ai.meter.count_run();
    let model_name = spec.model.clone().unwrap_or(model_name);
    let out = agent::run(
        model.as_ref(),
        &model_name,
        &tools,
        &spec,
        &ctx,
        messages,
        Message::user(req.prompt),
        &hooks,
    )
    .await;
    tracing::info!(
        loop_name = %spec.name,
        user = req.caller.user_id,
        steps = out.steps,
        tools = out.calls.len(),
        tokens = out.usage.total(),
        ms = out.elapsed.as_millis() as u64,
        stop = ?out.stop,
        "ai run"
    );
    if spec.remember {
        bot.ai.sessions.append(
            &key,
            out.new_messages.clone(),
            out.usage,
            settings.session_max_messages,
        );
    }
    Ok((spec, out))
}

/// Entry point for runs nobody watches (the planned scheduler): no
/// progress, and every Write/Act tool is refused, so it can only read.
#[allow(dead_code)] // first caller: the scheduler
pub async fn ask_unattended(bot: &Arc<Bot>, req: Ask) -> Result<(LoopSpec, Outcome)> {
    ask(bot, req, &agent::Quiet, &agent::Quiet).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::agent::Quiet;
    use crate::ai::agent::tests::{Script, calls, test_ctx};
    use serde_json::json;

    fn settings(ai: Value) -> Settings {
        let mut data = serde_json::Map::new();
        data.insert("ai".into(), ai);
        Settings::from_config(&Config::new(data))
    }

    #[test]
    fn settings_defaults_and_loops() {
        let s = settings(json!({}));
        assert!(s.enabled);
        assert_eq!(s.model, None);
        assert_eq!(s.default_loop, "chat");
        assert_eq!(s.daily_token_budget, Some(300_000));
        assert_eq!(s.loops["quick"].strategy, Strategy::Single);
        assert!(s.problems.is_empty());

        let s = settings(json!({
            "model": "gpt-x", "max_steps": 3, "daily_token_budget": 0,
            "loops": {
                "bounty": {"description": "悬赏助手", "tools": ["list_bounties", "complete_bounty"], "max_steps": 4, "model": "small"},
                "quick": {"remember": true},
                "bad name": {},
                "x": {"strategy": "loopy"}
            },
            "default_loop": "nope"
        }));
        assert_eq!(s.model.as_deref(), Some("gpt-x"));
        assert_eq!(s.daily_token_budget, None);
        assert_eq!(s.loops["chat"].max_steps, 3);
        let b = &s.loops["bounty"];
        assert_eq!((b.max_steps, b.model.as_deref()), (4, Some("small")));
        assert_eq!(b.tools, ["list_bounties", "complete_bounty"]);
        assert!(s.loops["quick"].remember);
        assert_eq!(s.loops["quick"].strategy, Strategy::Single);
        assert_eq!(s.problems.len(), 3, "{:?}", s.problems);
    }

    #[tokio::test]
    async fn ask_checks_and_remembers() {
        let ctx = test_ctx();
        let bot = ctx.bot.clone();
        let mut caller = ctx.caller.clone();
        let req = |caller: &Caller, prompt: &str, fresh: bool| Ask {
            caller: caller.clone(),
            channel_id: 5,
            loop_name: None,
            prompt: prompt.into(),
            fresh,
        };
        // no model configured
        let err = ask(&bot, req(&caller, "hi", false), &Quiet, &Quiet)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ai.model"), "{err}");
        let mut data = bot.cfg().data.clone();
        data.insert("ai".into(), json!({"model": "m"}));
        bot.set_config(data);
        let err = ask(&bot, req(&caller, "hi", false), &Quiet, &Quiet)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("CORTANA_LLM_API_KEY"), "{err}");

        let script = Arc::new(Script::new(vec![
            calls(&[("roll_dice", r#"{"sides": 1}"#)]),
            Message::assistant("掷出了 1"),
            Message::assistant("还是 1"),
            Message::assistant("新的开始"),
        ]));
        bot.ai.set_model(script.clone());
        let (_, out) = ask(&bot, req(&caller, "掷骰子", false), &Quiet, &Quiet)
            .await
            .unwrap();
        assert_eq!(out.reply, "掷出了 1");
        let (_, out) = ask(&bot, req(&caller, "再来", false), &Quiet, &Quiet)
            .await
            .unwrap();
        assert_eq!(out.reply, "还是 1");
        {
            let seen = script.seen.lock().unwrap();
            // system + first turn (4 messages) + new user message
            assert_eq!(seen[2].messages.len(), 6);
            assert_eq!(seen[2].model, "m");
            assert!(seen[2].messages[0].text_or_empty().contains("Cortana"));
        }
        ask(&bot, req(&caller, "重来", true), &Quiet, &Quiet)
            .await
            .unwrap();
        assert_eq!(script.seen.lock().unwrap()[3].messages.len(), 2);
        assert_eq!(bot.ai.meter.snapshot().runs, 3);

        caller.member = None;
        let err = ask(&bot, req(&caller, "hi", false), &Quiet, &Quiet)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("管理员"));
    }
}
