//! Loops: how a run goes from a question to an answer.
//!
//! A [`LoopSpec`] is data (from code or from `ai.loops` in the config), and
//! [`run`] executes it: ask the model, run the tools it asks for (with the
//! caller's yes for anything that is not read-only), feed the results back,
//! and stop on an answer or on a limit (steps, tool calls, time, budget).

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::BoxFut;
use super::llm::{ChatModel, ChatRequest, Message, Role, Usage};
use super::tool::{Access, Tool, ToolCtx};

/// How a loop uses the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    /// model <-> tools until it answers (the usual agent loop)
    Agent,
    /// one model call, no tools (rewrite, translate, summarise)
    Single,
}

#[derive(Clone, Debug)]
pub struct LoopSpec {
    pub name: String,
    pub description: String,
    pub strategy: Strategy,
    /// added after the base prompt
    pub system: String,
    /// tool selection, see `Registry::select`
    pub tools: Vec<String>,
    /// model override; `None` = `ai.model`
    pub model: Option<String>,
    /// model calls per run
    pub max_steps: u32,
    /// tool calls per run
    pub max_tool_calls: u32,
    pub max_output_tokens: u32,
    pub temperature: Option<f32>,
    /// whole run, confirmations included
    pub timeout: Duration,
    pub tool_timeout: Duration,
    /// keep the conversation between runs
    pub remember: bool,
}

impl LoopSpec {
    pub fn agent(name: &str, description: &str) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            strategy: Strategy::Agent,
            system: String::new(),
            tools: vec!["*".into()],
            model: None,
            max_steps: 6,
            max_tool_calls: 12,
            max_output_tokens: 1024,
            temperature: None,
            timeout: Duration::from_secs(180),
            tool_timeout: Duration::from_secs(30),
            remember: true,
        }
    }
}

/// Progress a run reports while it works (Discord shows it by editing the
/// reply; tests record it).
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Thinking { step: u32 },
    ToolStart { name: String, summary: String },
    ToolEnd { name: String, ok: bool },
}

pub trait Observer: Send + Sync {
    fn event<'a>(&'a self, event: Event) -> BoxFut<'a, ()>;
}

/// Asks the caller before a `Write`/`Act` tool runs. `false` = don't.
pub trait Confirmer: Send + Sync {
    fn confirm<'a>(&'a self, tool: &'a str, access: Access, summary: &'a str) -> BoxFut<'a, bool>;
}

/// Token budget shared by all runs.
pub trait Budget: Send + Sync {
    /// tokens left; `None` = unlimited
    fn remaining(&self) -> Option<u64>;
    fn record(&self, caller: u64, usage: Usage);
}

/// No-op observer, and a confirmer that always says no (for unattended
/// runs such as a future scheduler: they can only read).
pub struct Quiet;

impl Observer for Quiet {
    fn event<'a>(&'a self, _: Event) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

impl Confirmer for Quiet {
    fn confirm<'a>(&'a self, _: &'a str, _: Access, _: &'a str) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }
}

impl Budget for Quiet {
    fn remaining(&self) -> Option<u64> {
        None
    }
    fn record(&self, _: u64, _: Usage) {}
}

pub struct Hooks<'a> {
    pub observer: &'a dyn Observer,
    pub confirmer: &'a dyn Confirmer,
    pub budget: &'a dyn Budget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// the model answered
    Done,
    MaxSteps,
    Timeout,
    Budget,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallRecord {
    pub name: String,
    pub ok: bool,
    pub denied: bool,
    pub ms: u64,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    /// text to show the caller
    pub reply: String,
    /// messages this run added after the history (user turn included), for
    /// the session
    pub new_messages: Vec<Message>,
    pub steps: u32,
    pub calls: Vec<CallRecord>,
    pub usage: Usage,
    pub stop: Stop,
    pub elapsed: Duration,
}

/// Longest tool result fed back to the model (characters).
const MAX_RESULT_CHARS: usize = 8000;

fn truncate(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let mut out: String = s.chars().take(max).collect();
    out.push_str("…(已截断)");
    out
}

/// Run one loop. `messages` is the system prompt plus earlier turns; the
/// user's new message is `input`.
#[allow(clippy::too_many_arguments)] // one call site per entry point; a struct adds nothing
pub async fn run(
    model: &dyn ChatModel,
    model_name: &str,
    tools: &[Arc<dyn Tool>],
    spec: &LoopSpec,
    ctx: &ToolCtx,
    messages: Vec<Message>,
    input: Message,
    hooks: &Hooks<'_>,
) -> Outcome {
    let started = Instant::now();
    let deadline = started + spec.timeout;
    let base = messages.len();
    let mut msgs = messages;
    msgs.push(input);
    let defs = match spec.strategy {
        Strategy::Agent => tools.iter().map(|t| t.def()).collect(),
        Strategy::Single => Vec::new(),
    };
    let max_steps = match spec.strategy {
        Strategy::Agent => spec.max_steps.max(1),
        Strategy::Single => 1,
    };
    let mut out = Outcome {
        reply: String::new(),
        new_messages: Vec::new(),
        steps: 0,
        calls: Vec::new(),
        usage: Usage::default(),
        stop: Stop::Done,
        elapsed: Duration::ZERO,
    };
    let mut wrap_up = false;
    loop {
        if hooks.budget.remaining() == Some(0) {
            out.stop = Stop::Budget;
            out.reply = "今天的 AI 额度已用完".into();
            break;
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            out.stop = Stop::Timeout;
            break;
        };
        out.steps += 1;
        hooks
            .observer
            .event(Event::Thinking { step: out.steps })
            .await;
        let mut req_msgs = msgs.clone();
        if wrap_up {
            // not stored: only nudges this last call
            req_msgs.push(Message::system(
                "工具调用次数已用完。请不要再调用工具，直接根据已有信息回答用户。",
            ));
        }
        let req = ChatRequest {
            model: model_name.to_string(),
            messages: req_msgs,
            tools: defs.clone(),
            max_tokens: Some(spec.max_output_tokens),
            temperature: spec.temperature,
            user: Some(ctx.caller.user_id.to_string()),
        };
        let resp = match tokio::time::timeout(left, model.chat(&req)).await {
            Err(_) => {
                out.stop = Stop::Timeout;
                break;
            }
            Ok(Err(e)) => {
                out.stop = Stop::Error(format!("{e:#}"));
                break;
            }
            Ok(Ok(r)) => r,
        };
        out.usage.add(resp.usage);
        hooks.budget.record(ctx.caller.user_id, resp.usage);
        let reply = resp.message;
        let calls = reply.tool_calls.clone();
        if calls.is_empty() || wrap_up || spec.strategy == Strategy::Single {
            out.reply = reply.text_or_empty().trim().to_string();
            // a final answer never carries dangling tool calls into history
            msgs.push(Message::assistant(out.reply.clone()));
            if !calls.is_empty() {
                out.stop = Stop::MaxSteps;
            }
            break;
        }
        msgs.push(reply);
        for call in calls {
            let result = call_tool(
                tools,
                spec,
                ctx,
                hooks,
                &call.function.name,
                &call.function.arguments,
                deadline,
                &mut out,
            )
            .await;
            msgs.push(Message::tool_result(
                call.id,
                truncate(result.to_string(), MAX_RESULT_CHARS),
            ));
        }
        if out.steps >= max_steps || out.calls.len() as u32 >= spec.max_tool_calls {
            wrap_up = true;
        }
    }
    if out.reply.is_empty() {
        out.reply = match &out.stop {
            Stop::Timeout => "超时了，没能完成".into(),
            Stop::Error(e) => format!("模型调用失败: {e}"),
            Stop::MaxSteps => "步数用完了，没能给出答案".into(),
            _ => "（没有回复）".into(),
        };
    }
    // a failed run keeps only complete turns: drop dangling tool calls
    if !matches!(out.stop, Stop::Done | Stop::MaxSteps) {
        msgs.truncate(base);
    }
    out.new_messages = msgs.split_off(base.min(msgs.len()));
    out.elapsed = started.elapsed();
    out
}

#[allow(clippy::too_many_arguments)]
async fn call_tool(
    tools: &[Arc<dyn Tool>],
    spec: &LoopSpec,
    ctx: &ToolCtx,
    hooks: &Hooks<'_>,
    name: &str,
    raw_args: &str,
    deadline: Instant,
    out: &mut Outcome,
) -> Value {
    let started = Instant::now();
    let mut record = CallRecord {
        name: name.to_string(),
        ok: false,
        denied: false,
        ms: 0,
    };
    let result = 'call: {
        if out.calls.len() as u32 >= spec.max_tool_calls {
            break 'call json!({"error": "本次工具调用次数已达上限"});
        }
        let Some(tool) = tools.iter().find(|t| t.name() == name) else {
            break 'call json!({"error": format!("没有这个工具: {name}")});
        };
        let args: Value = match serde_json::from_str(if raw_args.trim().is_empty() {
            "{}"
        } else {
            raw_args
        }) {
            Ok(v @ Value::Object(_)) => v,
            _ => break 'call json!({"error": "参数必须是 JSON 对象"}),
        };
        let summary = tool.summary(&args);
        if tool.access() != Access::Read
            && !hooks.confirmer.confirm(name, tool.access(), &summary).await
        {
            record.denied = true;
            break 'call json!({"error": "用户没有确认这个操作，未执行"});
        }
        hooks
            .observer
            .event(Event::ToolStart {
                name: name.to_string(),
                summary,
            })
            .await;
        let left = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_default()
            .min(spec.tool_timeout);
        let r = match tokio::time::timeout(left, tool.call(ctx, args)).await {
            Err(_) => json!({"error": "工具超时"}),
            Ok(Err(e)) => json!({"error": format!("{e:#}")}),
            Ok(Ok(v)) => {
                record.ok = true;
                v
            }
        };
        hooks
            .observer
            .event(Event::ToolEnd {
                name: name.to_string(),
                ok: record.ok,
            })
            .await;
        r
    };
    record.ms = started.elapsed().as_millis() as u64;
    tracing::info!(tool = %name, ok = record.ok, denied = record.denied, ms = record.ms, "ai tool call");
    out.calls.push(record);
    result
}

/// Trim a conversation to at most `max` messages, cutting only at user
/// turns so tool calls and their results stay together. System messages at
/// the start are kept.
pub fn trim_history(history: &mut Vec<Message>, max: usize) {
    if history.len() <= max {
        return;
    }
    let excess = history.len() - max;
    let cut = history
        .iter()
        .enumerate()
        .skip(excess)
        .find(|(_, m)| m.role == Role::User)
        .map(|(i, _)| i)
        .unwrap_or(history.len());
    history.drain(..cut);
}

#[cfg(test)]
pub mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::ai::llm::{ChatResponse, FunctionCall, ToolCall};
    use crate::ai::tool::{Caller, FnTool};

    /// A model that replays canned responses and records the requests.
    pub struct Script {
        replies: Mutex<VecDeque<Message>>,
        pub seen: Mutex<Vec<ChatRequest>>,
    }

    impl Script {
        pub fn new(replies: Vec<Message>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl ChatModel for Script {
        fn chat<'a>(&'a self, req: &'a ChatRequest) -> BoxFut<'a, anyhow::Result<ChatResponse>> {
            self.seen.lock().unwrap().push(req.clone());
            let next = self.replies.lock().unwrap().pop_front();
            Box::pin(async move {
                let message = next.ok_or_else(|| anyhow::anyhow!("script ran out"))?;
                Ok(ChatResponse {
                    message,
                    finish_reason: None,
                    usage: Usage {
                        prompt_tokens: 10,
                        completion_tokens: 2,
                    },
                })
            })
        }
    }

    pub fn calls(list: &[(&str, &str)]) -> Message {
        Message {
            role: Role::Assistant,
            content: None,
            tool_calls: list
                .iter()
                .enumerate()
                .map(|(i, (name, args))| ToolCall {
                    id: format!("c{i}"),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: name.to_string(),
                        arguments: args.to_string(),
                    },
                })
                .collect(),
            tool_call_id: None,
        }
    }

    struct Answer(bool, Mutex<Vec<String>>);
    impl Confirmer for Answer {
        fn confirm<'a>(&'a self, tool: &'a str, _: Access, _: &'a str) -> BoxFut<'a, bool> {
            self.1.lock().unwrap().push(tool.to_string());
            Box::pin(async move { self.0 })
        }
    }

    #[derive(Default)]
    struct Log(Mutex<Vec<Event>>);
    impl Observer for Log {
        fn event<'a>(&'a self, e: Event) -> BoxFut<'a, ()> {
            self.0.lock().unwrap().push(e);
            Box::pin(async {})
        }
    }

    struct Tokens(Mutex<u64>);
    impl Budget for Tokens {
        fn remaining(&self) -> Option<u64> {
            Some(*self.0.lock().unwrap())
        }
        fn record(&self, _: u64, u: Usage) {
            let mut left = self.0.lock().unwrap();
            *left = left.saturating_sub(u.total());
        }
    }

    pub fn test_ctx() -> ToolCtx {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://x@localhost/x")
            .unwrap();
        let bot = crate::discord::Bot::new(
            "x".into(),
            pool,
            Default::default(),
            None,
            "src/assets".into(),
            "0.0.0",
            "test",
        )
        .unwrap();
        ToolCtx {
            bot,
            caller: Caller {
                user_id: 7,
                display: "max".into(),
                member: Some("max".into()),
                admin: false,
            },
            channel_id: 1,
        }
    }

    fn tools() -> Vec<Arc<dyn Tool>> {
        let echo = FnTool::new(
            "echo",
            "echo",
            Access::Read,
            json!({"type": "object"}),
            |_, args| async move { Ok(json!({"got": args})) },
        );
        let write = FnTool::new(
            "write",
            "write",
            Access::Write,
            json!({"type": "object"}),
            |_, _| async { Ok(json!({"written": true})) },
        );
        let fail = FnTool::new(
            "fail",
            "fail",
            Access::Read,
            json!({"type": "object"}),
            |_, _| async { anyhow::bail!("boom") },
        );
        vec![Arc::new(echo), Arc::new(write), Arc::new(fail)]
    }

    async fn go(
        script: &Script,
        spec: &LoopSpec,
        yes: bool,
        budget: &dyn Budget,
    ) -> (Outcome, Vec<Event>, Vec<String>) {
        let log = Log::default();
        let answer = Answer(yes, Mutex::new(Vec::new()));
        let hooks = Hooks {
            observer: &log,
            confirmer: &answer,
            budget,
        };
        let out = run(
            script,
            "m",
            &tools(),
            spec,
            &test_ctx(),
            vec![Message::system("sys")],
            Message::user("hi"),
            &hooks,
        )
        .await;
        let events = log.0.lock().unwrap().clone();
        let asked = answer.1.lock().unwrap().clone();
        (out, events, asked)
    }

    #[tokio::test]
    async fn tools_then_answer() {
        let script = Script::new(vec![
            calls(&[("echo", r#"{"a":1}"#), ("fail", "{}"), ("nope", "{}")]),
            Message::assistant("done"),
        ]);
        let spec = LoopSpec::agent("chat", "");
        let (out, events, asked) = go(&script, &spec, true, &Quiet).await;
        assert_eq!(out.stop, Stop::Done);
        assert_eq!(out.reply, "done");
        assert_eq!(out.steps, 2);
        assert_eq!(out.usage.total(), 24);
        assert!(asked.is_empty());
        let oks: Vec<_> = out.calls.iter().map(|c| (c.name.as_str(), c.ok)).collect();
        assert_eq!(oks, [("echo", true), ("fail", false), ("nope", false)]);
        // user, assistant(tool calls), 3 tool results, final answer
        assert_eq!(out.new_messages.len(), 6);
        assert_eq!(out.new_messages[0], Message::user("hi"));
        assert!(out.new_messages[2].text_or_empty().contains(r#""a":1"#));
        assert!(out.new_messages[3].text_or_empty().contains("boom"));
        // second request saw the tool results
        let seen = script.seen.lock().unwrap();
        // system, user, assistant(tool calls), 3 tool results
        assert_eq!(seen[1].messages.len(), 6);
        assert_eq!(seen[0].tools.len(), 3);
        assert!(events.contains(&Event::ToolEnd {
            name: "echo".into(),
            ok: true
        }));
    }

    #[tokio::test]
    async fn writes_need_a_yes() {
        let script = Script::new(vec![calls(&[("write", "{}")]), Message::assistant("ok")]);
        let spec = LoopSpec::agent("chat", "");
        let (out, _, asked) = go(&script, &spec, false, &Quiet).await;
        assert_eq!(asked, ["write"]);
        assert!(out.calls[0].denied);
        assert!(out.new_messages[2].text_or_empty().contains("未执行"));

        let script = Script::new(vec![calls(&[("write", "{}")]), Message::assistant("ok")]);
        let (out, _, _) = go(&script, &spec, true, &Quiet).await;
        assert!(out.calls[0].ok);
    }

    #[tokio::test]
    async fn step_limit_wraps_up() {
        let script = Script::new(vec![
            calls(&[("echo", "{}")]),
            calls(&[("echo", "{}")]),
            Message::assistant("summary"),
        ]);
        let mut spec = LoopSpec::agent("chat", "");
        spec.max_steps = 2;
        let (out, _, _) = go(&script, &spec, true, &Quiet).await;
        assert_eq!(out.reply, "summary");
        assert_eq!(out.steps, 3);
        {
            let seen = script.seen.lock().unwrap();
            let last = seen.last().unwrap().messages.last().unwrap();
            assert_eq!(last.role, Role::System);
        }

        // still calling tools on the wrap-up call: stop without them
        let script = Script::new(vec![calls(&[("echo", "{}")]), calls(&[("echo", "{}")])]);
        spec.max_steps = 1;
        let (out, _, _) = go(&script, &spec, true, &Quiet).await;
        assert_eq!(out.stop, Stop::MaxSteps);
        assert!(out.new_messages.last().unwrap().tool_calls.is_empty());
    }

    #[tokio::test]
    async fn tool_call_limit() {
        let script = Script::new(vec![
            calls(&[("echo", "{}"), ("echo", "{}"), ("echo", "{}")]),
            Message::assistant("ok"),
        ]);
        let mut spec = LoopSpec::agent("chat", "");
        spec.max_tool_calls = 2;
        let (out, _, _) = go(&script, &spec, true, &Quiet).await;
        let oks: Vec<_> = out.calls.iter().map(|c| c.ok).collect();
        assert_eq!(oks, [true, true, false]);
        assert_eq!(out.reply, "ok");
    }

    #[tokio::test]
    async fn single_strategy_and_budget() {
        let script = Script::new(vec![calls(&[("echo", "{}")])]);
        let mut spec = LoopSpec::agent("quick", "");
        spec.strategy = Strategy::Single;
        let (out, _, _) = go(&script, &spec, true, &Quiet).await;
        assert!(script.seen.lock().unwrap()[0].tools.is_empty());
        assert!(out.calls.is_empty());

        let script = Script::new(vec![calls(&[("echo", "{}")]), Message::assistant("x")]);
        let budget = Tokens(Mutex::new(5));
        let (out, _, _) = go(&script, &LoopSpec::agent("c", ""), true, &budget).await;
        assert_eq!(out.stop, Stop::Budget);
        // incomplete turn is not kept
        assert!(out.new_messages.is_empty());
    }

    #[tokio::test]
    async fn model_errors_end_the_run() {
        let script = Script::new(vec![]);
        let (out, _, _) = go(&script, &LoopSpec::agent("c", ""), true, &Quiet).await;
        assert!(matches!(out.stop, Stop::Error(_)));
        assert!(out.reply.contains("script ran out"));
        assert!(out.new_messages.is_empty());
    }

    #[test]
    fn trimming_keeps_turns_whole() {
        let mut h = vec![
            Message::user("1"),
            calls(&[("echo", "{}")]),
            Message::tool_result("c0", "{}"),
            Message::assistant("a1"),
            Message::user("2"),
            Message::assistant("a2"),
        ];
        trim_history(&mut h, 3);
        assert_eq!(h, vec![Message::user("2"), Message::assistant("a2")]);
        let mut h = vec![Message::user("1"), Message::assistant("a")];
        trim_history(&mut h, 10);
        assert_eq!(h.len(), 2);
    }
}
