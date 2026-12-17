//! Bot configuration: a JSON object stored in `bot_config` (id = 1), edited
//! in the web UI and hot-applied. The shape is the one the Python bot used,
//! so the stored row stays interchangeable between the two implementations.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

pub type Obj = Map<String, Value>;

/// Keys filled in at runtime from the guild (never persisted).
pub const RUNTIME_KEYS: [&str; 2] = ["channel", "member"];

/// Upgrade legacy config shapes in place (same rules as the Python bot):
/// board unit_1/unit_10 -> units, derived `pair`, `backup` -> `archive`,
/// `timezone` dropped, `daily.time` defaulting to 00:00.
pub fn normalize(cfg: &mut Obj) {
    cfg.remove("timezone");
    if let Some(Value::Object(daily)) = cfg.get_mut("daily") {
        daily.entry("time").or_insert_with(|| json!("00:00"));
    }
    if let Some(Value::Object(boards)) = cfg.get_mut("board") {
        for board in boards.values_mut() {
            if let Value::Object(board) = board
                && !board.contains_key("units")
            {
                let units: Vec<Value> = ["unit_1", "unit_10"]
                    .iter()
                    .filter_map(|k| board.remove(*k))
                    .filter(truthy)
                    .collect();
                board.insert("units".into(), Value::Array(units));
            }
        }
    }
    if !cfg.contains_key("pair")
        && let Some(Value::Object(boards)) = cfg.get("board")
        && !boards.is_empty()
    {
        let pair: Vec<Value> = boards.keys().map(|k| json!(k)).collect();
        cfg.insert("pair".into(), Value::Array(pair));
    }
    if cfg.contains_key("archive") {
        cfg.remove("backup");
    } else {
        let backup = cfg.remove("backup");
        let folder = backup
            .as_ref()
            .and_then(|b| b.get("local_folder"))
            .and_then(Value::as_str)
            .unwrap_or("./archive")
            .to_string();
        let media_root = Path::new(&folder).join("media");
        cfg.insert(
            "archive".into(),
            json!({ "media_root": media_root.to_string_lossy() }),
        );
    }
}

/// Python truthiness for JSON values.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Top-level keys the editor may persist, with their JSON types.
const SCHEMA: &[(&str, &str)] = &[
    ("guild", "str"),
    ("guild_id", "int"),
    ("pair", "list"),
    ("bark", "dict"),
    ("emoji", "dict"),
    ("cortana", "dict"),
    ("awake_notify", "dict"),
    ("archive_keyword", "dict"),
    ("board", "dict"),
    ("award", "dict"),
    ("archive_embed", "dict"),
    ("archive", "dict"),
    ("daily", "dict"),
    ("listen_channels", "list"),
    ("ai", "dict"),
];
const REQUIRED: [&str; 4] = ["guild_id", "emoji", "cortana", "board"];

fn type_ok(v: &Value, ty: &str) -> bool {
    match ty {
        "str" => v.is_string(),
        // Python's isinstance(x, int) accepts bools too
        "int" => v.is_i64() || v.is_u64() || v.is_boolean(),
        "list" => v.is_array(),
        "dict" => v.is_object(),
        _ => false,
    }
}

/// Validate an editor payload; returns the user-facing error message.
pub fn validate(cfg: &Value) -> Option<String> {
    let Some(obj) = cfg.as_object() else {
        return Some("config必须是对象".into());
    };
    for key in REQUIRED {
        if !obj.contains_key(key) {
            return Some(format!("缺少必需字段: {key}"));
        }
    }
    for (key, value) in obj {
        let Some((_, ty)) = SCHEMA.iter().find(|(k, _)| k == key) else {
            return Some(format!("未知字段: {key}"));
        };
        if !type_ok(value, ty) {
            return Some(format!("字段类型错误: {key}"));
        }
    }
    for (name, board) in obj["board"].as_object().into_iter().flatten() {
        for field in ["channel", "units", "title", "response"] {
            if board.get(field).is_none() {
                return Some(format!("board.{name} 缺少 {field}"));
            }
        }
        if !truthy(&board["units"]) {
            return Some(format!("board.{name}.units 至少需要一个单位"));
        }
    }
    for (name, persona) in obj["cortana"].as_object().into_iter().flatten() {
        for field in ["display_name", "color", "online", "offline"] {
            if persona.get(field).is_none() {
                return Some(format!("cortana.{name} 缺少 {field}"));
            }
        }
    }
    if let Some(daily) = obj.get("daily") {
        let t = daily.get("time").cloned().unwrap_or(json!("00:00"));
        let re = Regex::new(r"^(?:[01]\d|2[0-3]):[0-5]\d$").unwrap();
        if !t.as_str().is_some_and(|s| re.is_match(s)) {
            return Some("daily.time 必须是 HH:MM (UTC, 24小时制)".into());
        }
    }
    None
}

/// Read-only view over the current config plus the runtime maps.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub data: Obj,
    /// text channel name -> id
    pub channel: HashMap<String, u64>,
    /// member username -> id
    pub member: HashMap<String, u64>,
}

impl Config {
    pub fn new(data: Obj) -> Self {
        Self {
            data,
            ..Default::default()
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.data.get(key)
    }

    pub fn obj(&self, key: &str) -> Option<&Obj> {
        self.data.get(key).and_then(Value::as_object)
    }

    pub fn str_at(&self, path: &[&str]) -> Option<&str> {
        self.at(path).and_then(Value::as_str)
    }

    pub fn at(&self, path: &[&str]) -> Option<&Value> {
        let mut cur = self.data.get(*path.first()?)?;
        for key in &path[1..] {
            cur = cur.get(*key)?;
        }
        Some(cur)
    }

    pub fn guild_id(&self) -> Option<u64> {
        let v = self.data.get("guild_id")?;
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    }

    /// The two paired members (by username), as in `cfg["pair"]`.
    pub fn pair(&self) -> Option<(String, String)> {
        let pair = self.data.get("pair")?.as_array()?;
        let first = pair.first()?.as_str()?.to_string();
        let second = pair.get(1)?.as_str()?.to_string();
        Some((first, second))
    }

    /// (sender, receiver) for a paired member's user id.
    pub fn identify(&self, user_id: u64) -> (Option<String>, Option<String>) {
        let Some((first, second)) = self.pair() else {
            return (None, None);
        };
        if self.member.get(&first) == Some(&user_id) {
            (Some(first), Some(second))
        } else if self.member.get(&second) == Some(&user_id) {
            (Some(second), Some(first))
        } else {
            (None, None)
        }
    }

    pub fn channel_id(&self, name: &str) -> Option<u64> {
        self.channel.get(name).copied()
    }

    pub fn board(&self, owner: &str) -> Option<&Obj> {
        self.obj("board")?.get(owner)?.as_object()
    }

    pub fn board_units(&self, owner: &str) -> Vec<String> {
        self.board(owner)
            .and_then(|b| b.get("units"))
            .and_then(Value::as_array)
            .map(|units| units.iter().map(value_text).collect())
            .unwrap_or_default()
    }

    pub fn emoji(&self, name: &str) -> Option<String> {
        self.obj("emoji")?.get(name).map(value_text)
    }

    pub fn persona(&self, name: &str) -> Option<&Obj> {
        self.obj("cortana")?.get(name)?.as_object()
    }

    pub fn persona_names(&self) -> Vec<String> {
        self.obj("cortana")
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// `HH:MM` (UTC) the daily task fires at.
    pub fn daily_time(&self) -> (u32, u32) {
        let t = self.str_at(&["daily", "time"]).unwrap_or("00:00");
        let mut it = t.split(':').map(|p| p.parse::<u32>().unwrap_or(0));
        (
            it.next().unwrap_or(0).min(23),
            it.next().unwrap_or(0).min(59),
        )
    }

    pub fn media_root(&self) -> Option<String> {
        self.str_at(&["archive", "media_root"])
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn archive_u64(&self, key: &str, default: u64) -> u64 {
        self.at(&["archive", key])
            .and_then(Value::as_u64)
            .unwrap_or(default)
    }

    pub fn archive_excluded(&self, channel_name: &str) -> bool {
        self.at(&["archive", "exclude_channels"])
            .and_then(Value::as_array)
            .is_some_and(|names| names.iter().any(|n| n.as_str() == Some(channel_name)))
    }

    /// The persisted config as the web UI expects it.
    pub fn to_editor_json(&self) -> Value {
        let mut out = self.data.clone();
        for k in RUNTIME_KEYS {
            out.remove(k);
        }
        if let Some(id) = self.guild_id() {
            out.insert("guild_id".into(), json!(id.to_string()));
        }
        Value::Object(out)
    }
}

/// Text of a config value, as Python's f-string would render it.
pub fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// Load the config row; seed it from the yaml file on an empty database.
pub async fn bootstrap(pool: &PgPool, seed_path: &str) -> Result<Obj> {
    let raw: Option<Value> = sqlx::query_scalar("SELECT data FROM bot_config WHERE id = 1")
        .fetch_optional(pool)
        .await?;
    if let Some(raw) = raw {
        let Value::Object(mut obj) = raw else {
            bail!("bot_config row 1 is not a JSON object");
        };
        normalize(&mut obj);
        return Ok(obj);
    }
    if !Path::new(seed_path).exists() {
        bail!("no config in database and no seed file at {seed_path}");
    }
    let text =
        std::fs::read_to_string(seed_path).with_context(|| format!("reading {seed_path}"))?;
    let yaml: Value = serde_yaml_ng::from_str(&text).context("parsing the seed config")?;
    let Value::Object(mut obj) = yaml else {
        bail!("{seed_path} must hold a mapping");
    };
    normalize(&mut obj);
    sqlx::query("INSERT INTO bot_config (id, data) VALUES (1, $1)")
        .bind(Value::Object(obj.clone()))
        .execute(pool)
        .await?;
    Ok(obj)
}

/// Persist a config (runtime keys stripped, normalized); returns what was stored.
pub async fn save(pool: &PgPool, mut new: Obj) -> Result<Obj> {
    for k in RUNTIME_KEYS {
        new.remove(k);
    }
    normalize(&mut new);
    sqlx::query(
        "INSERT INTO bot_config (id, data) VALUES (1, $1) \
         ON CONFLICT (id) DO UPDATE SET data = excluded.data, updated_at = now()",
    )
    .bind(Value::Object(new.clone()))
    .execute(pool)
    .await?;
    Ok(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Obj {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn normalize_legacy_shapes() {
        let mut cfg = obj(json!({
            "timezone": "Asia/Shanghai",
            "daily": {"channel": "chat"},
            "board": {"a": {"unit_1": "x", "unit_10": "y"}, "b": {"units": ["z"]}},
            "backup": {"local_folder": "/data"},
        }));
        normalize(&mut cfg);
        assert!(!cfg.contains_key("timezone"));
        assert_eq!(cfg["daily"]["time"], "00:00");
        assert_eq!(cfg["board"]["a"]["units"], json!(["x", "y"]));
        assert_eq!(cfg["pair"], json!(["a", "b"]));
        assert_eq!(cfg["archive"], json!({"media_root": "/data/media"}));
        assert!(!cfg.contains_key("backup"));

        let mut cfg = obj(json!({"archive": {"media_root": "/m"}, "backup": {}}));
        normalize(&mut cfg);
        assert!(!cfg.contains_key("backup"));
        assert!(!cfg.contains_key("pair"));
        let mut cfg = obj(json!({}));
        normalize(&mut cfg);
        assert_eq!(cfg["archive"]["media_root"], "./archive/media");
    }

    fn valid() -> Value {
        json!({
            "guild_id": 1,
            "emoji": {},
            "cortana": {"c": {"display_name": "C", "color": 1, "online": "on", "offline": "off"}},
            "board": {"a": {"channel": "x", "units": ["u"], "title": "t", "response": "r"}},
            "daily": {"time": "23:59"},
        })
    }

    #[test]
    fn validate_messages() {
        assert_eq!(validate(&valid()), None);
        assert_eq!(validate(&json!([])).unwrap(), "config必须是对象");
        let mut v = valid();
        v.as_object_mut().unwrap().remove("emoji");
        assert_eq!(validate(&v).unwrap(), "缺少必需字段: emoji");
        let mut v = valid();
        v["what"] = json!(1);
        assert_eq!(validate(&v).unwrap(), "未知字段: what");
        let mut v = valid();
        v["pair"] = json!("ab");
        assert_eq!(validate(&v).unwrap(), "字段类型错误: pair");
        let mut v = valid();
        v["board"]["a"].as_object_mut().unwrap().remove("title");
        assert_eq!(validate(&v).unwrap(), "board.a 缺少 title");
        let mut v = valid();
        v["board"]["a"]["units"] = json!([]);
        assert_eq!(validate(&v).unwrap(), "board.a.units 至少需要一个单位");
        let mut v = valid();
        v["cortana"]["c"].as_object_mut().unwrap().remove("online");
        assert_eq!(validate(&v).unwrap(), "cortana.c 缺少 online");
        for bad in ["24:00", "7:00", "07:60", "x"] {
            let mut v = valid();
            v["daily"]["time"] = json!(bad);
            assert_eq!(
                validate(&v).unwrap(),
                "daily.time 必须是 HH:MM (UTC, 24小时制)"
            );
        }
    }

    #[test]
    fn identify_pair() {
        let mut cfg = Config::new(obj(json!({"pair": ["a", "b"]})));
        cfg.member.insert("a".into(), 1);
        cfg.member.insert("b".into(), 2);
        assert_eq!(cfg.identify(1), (Some("a".into()), Some("b".into())));
        assert_eq!(cfg.identify(2), (Some("b".into()), Some("a".into())));
        assert_eq!(cfg.identify(3), (None, None));
    }

    #[test]
    fn editor_json_hides_runtime_keys() {
        let mut cfg = Config::new(obj(
            json!({"guild_id": 123456789012345678u64, "channel": {}}),
        ));
        cfg.channel.insert("x".into(), 1);
        let out = cfg.to_editor_json();
        assert_eq!(out["guild_id"], "123456789012345678");
        assert!(out.get("channel").is_none());
    }
}
