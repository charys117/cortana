//! Tools: what a loop may call, who called it, and what needs a yes first.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Result;
use serde_json::Value;

use super::BoxFut;
use super::llm::ToolDef;
use crate::discord::Bot;

/// What a tool does to the world. Anything above `Read` is shown to the
/// caller and runs only after they press "确认".
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    /// looks things up; changes nothing
    Read,
    /// changes Cortana's own data (scores, bounties, badges)
    Write,
    /// reaches outside the database: pushes, posts, the bot's avatar
    Act,
}

impl Access {
    pub fn label(self) -> &'static str {
        match self {
            Access::Read => "读",
            Access::Write => "写",
            Access::Act => "动作",
        }
    }
}

/// Who started a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub user_id: u64,
    pub display: String,
    /// the caller's name in `pair` (owns a board), if they are paired
    pub member: Option<String>,
    pub admin: bool,
}

impl Caller {
    /// Paired members and server admins may use AI; nobody else.
    pub fn allowed(&self) -> bool {
        self.member.is_some() || self.admin
    }
}

/// Everything a tool call gets besides its arguments.
#[derive(Clone)]
pub struct ToolCtx {
    pub bot: Arc<Bot>,
    pub caller: Caller,
    /// channel the run answers in (where tool side effects show up)
    pub channel_id: u64,
}

/// A callable tool.
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema of the arguments object
    fn parameters(&self) -> Value;
    fn access(&self) -> Access;
    /// One line, in Chinese, telling the caller what a call would do (shown
    /// on the confirmation for `Write`/`Act` tools).
    fn summary(&self, args: &Value) -> String {
        format!("{} {}", self.name(), args)
    }
    fn call<'a>(&'a self, ctx: &'a ToolCtx, args: Value) -> BoxFut<'a, Result<Value>>;

    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters(),
        }
    }
}

type Handler = dyn Fn(ToolCtx, Value) -> BoxFut<'static, Result<Value>> + Send + Sync;
type Summary = dyn Fn(&Value) -> String + Send + Sync;

/// A tool made from a closure; most built-in tools are one of these.
pub struct FnTool {
    name: String,
    description: String,
    parameters: Value,
    access: Access,
    handler: Box<Handler>,
    summary: Option<Box<Summary>>,
}

impl FnTool {
    pub fn new<F, Fut>(
        name: &str,
        description: &str,
        access: Access,
        parameters: Value,
        handler: F,
    ) -> Self
    where
        F: Fn(ToolCtx, Value) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Value>> + Send + 'static,
    {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
            access,
            handler: Box::new(move |ctx, args| Box::pin(handler(ctx, args))),
            summary: None,
        }
    }

    pub fn with_summary(mut self, f: impl Fn(&Value) -> String + Send + Sync + 'static) -> Self {
        self.summary = Some(Box::new(f));
        self
    }
}

impl Tool for FnTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        self.parameters.clone()
    }
    fn access(&self) -> Access {
        self.access
    }
    fn summary(&self, args: &Value) -> String {
        match &self.summary {
            Some(f) => f(args),
            None => format!("{} {}", self.name, args),
        }
    }
    fn call<'a>(&'a self, ctx: &'a ToolCtx, args: Value) -> BoxFut<'a, Result<Value>> {
        (self.handler)(ctx.clone(), args)
    }
}

/// All tools by name. Loops pick from it with [`Registry::select`].
#[derive(Clone, Default)]
pub struct Registry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a tool; a later tool with the same name replaces the earlier one.
    pub fn register(&mut self, tool: impl Tool + 'static) {
        self.tools.insert(tool.name().to_string(), Arc::new(tool));
    }

    #[allow(dead_code)] // for callers that run one tool directly (scheduler, tests)
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn all(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.values()
    }

    /// Tools for a loop: `"*"` = all, `"read"` = every read-only tool, else
    /// names. Unknown names are returned separately so they can be reported.
    pub fn select(&self, wanted: &[String]) -> (Vec<Arc<dyn Tool>>, Vec<String>) {
        let mut picked: BTreeMap<String, Arc<dyn Tool>> = BTreeMap::new();
        let mut unknown = Vec::new();
        for w in wanted {
            match w.as_str() {
                "*" => picked.extend(self.tools.clone()),
                "read" => picked.extend(
                    self.tools
                        .iter()
                        .filter(|(_, t)| t.access() == Access::Read)
                        .map(|(k, t)| (k.clone(), t.clone())),
                ),
                name => match self.tools.get(name) {
                    Some(t) => {
                        picked.insert(name.to_string(), t.clone());
                    }
                    None => unknown.push(name.to_string()),
                },
            }
        }
        (picked.into_values().collect(), unknown)
    }
}

/// Small helpers for reading tool arguments.
pub mod args {
    use anyhow::{Result, anyhow};
    use serde_json::Value;

    pub fn str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
        args.get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("缺少参数 {key}"))
    }

    pub fn int(args: &Value, key: &str) -> Result<i64> {
        let v = args.get(key).ok_or_else(|| anyhow!("缺少参数 {key}"))?;
        v.as_i64()
            .or_else(|| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .ok_or_else(|| anyhow!("参数 {key} 必须是整数"))
    }

    pub fn opt_int(args: &Value, key: &str) -> Result<Option<i64>> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(_) => int(args, key).map(Some),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, access: Access) -> FnTool {
        FnTool::new(name, "d", access, json!({"type": "object"}), |_, _| async {
            Ok(json!(null))
        })
    }

    #[test]
    fn select_tools() {
        let mut r = Registry::new();
        r.register(tool("a", Access::Read));
        r.register(tool("b", Access::Write));
        r.register(tool("c", Access::Act));
        let names =
            |v: Vec<Arc<dyn Tool>>| v.iter().map(|t| t.name().to_string()).collect::<Vec<_>>();
        assert_eq!(names(r.select(&["*".into()]).0), ["a", "b", "c"]);
        assert_eq!(names(r.select(&["read".into()]).0), ["a"]);
        let (picked, unknown) = r.select(&["c".into(), "zzz".into(), "read".into()]);
        assert_eq!(names(picked), ["a", "c"]);
        assert_eq!(unknown, ["zzz"]);
    }

    #[test]
    fn arg_helpers() {
        let a = json!({"n": 3, "f": 4.0, "s": " 5 ", "x": "no", "t": "hi"});
        assert_eq!(args::int(&a, "n").unwrap(), 3);
        assert_eq!(args::int(&a, "f").unwrap(), 4);
        assert_eq!(args::int(&a, "s").unwrap(), 5);
        assert!(args::int(&a, "x").is_err());
        assert!(args::int(&a, "missing").is_err());
        assert_eq!(args::opt_int(&a, "missing").unwrap(), None);
        assert_eq!(args::str(&a, "t").unwrap(), "hi");
    }

    #[test]
    fn caller_permissions() {
        let mut c = Caller {
            user_id: 1,
            display: "x".into(),
            member: None,
            admin: false,
        };
        assert!(!c.allowed());
        c.admin = true;
        assert!(c.allowed());
    }
}
