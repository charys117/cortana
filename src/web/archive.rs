//! Read-only API over the message archive (archive_api.py), plus media
//! serving with Range support for encrypted files too (#11).
//!
//! Snowflakes are strings, timestamps ISO 8601. Pagination is keyset-based on
//! the message id; has_more_* comes from the limit+1 trick.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::FromRow;

use super::{AppState, Shared, json_error};
use crate::archive::UNKNOWN_USER_ID;
use crate::mediacrypto::{Decryptor, HEADER_LEN, Key, TAG_LEN};
use crate::util::{escape_like, is_digits, iso, iso_opt, parse_iso, time_snowflake};

const REPLY_EXCERPT_LEN: usize = 200;
const IMMUTABLE: &str = "private, max-age=31536000, immutable";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/archive/channels", get(channels))
        .route("/api/archive/messages", get(messages))
        .route("/api/archive/messages/{id}/versions", get(versions))
        .route("/api/archive/search", get(search))
        .route("/api/archive/users", get(users))
        .route("/api/archive/media/{id}", get(media))
}

type Params = Query<HashMap<String, String>>;
type ApiResult = Result<Response, Response>;

fn bad(name: &str) -> Response {
    json_error(StatusCode::BAD_REQUEST, &format!("无效的参数: {name}"))
}

fn db_error(e: sqlx::Error) -> Response {
    tracing::error!("archive query: {e}");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "数据库错误")
}

fn snowflake(q: &HashMap<String, String>, name: &str) -> Result<Option<i64>, Response> {
    match q.get(name) {
        None => Ok(None),
        Some(raw) if is_digits(raw) => raw.parse::<i64>().map(Some).map_err(|_| bad(name)),
        Some(_) => Err(bad(name)),
    }
}

fn datetime(q: &HashMap<String, String>, name: &str) -> Result<Option<DateTime<Utc>>, Response> {
    match q.get(name) {
        None => Ok(None),
        Some(raw) => parse_iso(raw).map(Some).ok_or_else(|| bad(name)),
    }
}

fn limit(q: &HashMap<String, String>, default: i64, max: i64) -> Result<i64, Response> {
    match q.get("limit") {
        None => Ok(default),
        Some(raw) if is_digits(raw) => Ok(raw.parse::<i64>().unwrap_or(max).clamp(1, max)),
        Some(_) => Err(bad("limit")),
    }
}

fn sid(v: Option<i64>) -> Value {
    v.map(|v| json!(v.to_string())).unwrap_or(Value::Null)
}

#[derive(FromRow, Clone)]
pub struct MsgRow {
    id: i64,
    channel_id: i64,
    author_id: i64,
    author_name: String,
    content: Option<String>,
    created_at: DateTime<Utc>,
    edited_at: Option<DateTime<Utc>>,
    deleted_at: Option<DateTime<Utc>>,
    #[sqlx(rename = "type")]
    kind: String,
    reply_to_id: Option<i64>,
    pinned: bool,
    embeds: Option<Value>,
    stickers: Option<Value>,
}

const MSG_COLS: &str = "m.id, m.channel_id, m.author_id, m.author_name, m.content, m.created_at, m.edited_at, \
                        m.deleted_at, m.type, m.reply_to_id, m.pinned, m.embeds, m.stickers";

#[derive(FromRow)]
struct UserRow {
    id: i64,
    username: String,
    display_name: Option<String>,
    avatar_url: Option<String>,
    is_bot: bool,
}

#[derive(FromRow)]
struct AttRow {
    id: String,
    message_id: i64,
    kind: String,
    filename: Option<String>,
    content_type: Option<String>,
    size: Option<i64>,
    width: Option<i32>,
    height: Option<i32>,
    downloaded: bool,
    storage_key: Option<String>,
}

#[derive(FromRow)]
struct ReactRow {
    message_id: i64,
    emoji: String,
    user_id: i64,
    count: i32,
}

#[derive(FromRow)]
struct ReplyRow {
    id: i64,
    author_name: String,
    content: Option<String>,
    deleted_at: Option<DateTime<Utc>>,
}

/// Collapse one message's reaction rows into [{emoji, count}]: bulk-scan rows
/// (user 0) carry an aggregate that may overlap per-user rows, so take the max.
pub fn aggregate_reactions(rows: &[(&str, i64, i32)]) -> Value {
    let mut bulk: BTreeMap<&str, i64> = BTreeMap::new();
    let mut individual: BTreeMap<&str, i64> = BTreeMap::new();
    for (emoji, user, count) in rows {
        if *user == UNKNOWN_USER_ID {
            bulk.insert(emoji, *count as i64);
        } else {
            *individual.entry(emoji).or_default() += 1;
        }
    }
    let emojis: std::collections::BTreeSet<&str> =
        bulk.keys().chain(individual.keys()).copied().collect();
    Value::Array(
        emojis
            .into_iter()
            .map(|e| {
                let n = bulk
                    .get(e)
                    .copied()
                    .unwrap_or(0)
                    .max(individual.get(e).copied().unwrap_or(0));
                json!({"emoji": e, "count": n})
            })
            .collect(),
    )
}

fn attachment_json(a: &AttRow) -> Value {
    json!({
        "id": a.id,
        "kind": a.kind,
        "filename": a.filename,
        "content_type": a.content_type,
        "size": a.size,
        "width": a.width,
        "height": a.height,
        "downloaded": a.downloaded,
        "url": if a.downloaded && a.storage_key.is_some() { json!(format!("/api/archive/media/{}", a.id)) } else { Value::Null },
    })
}

#[derive(Default)]
struct Extras {
    users: HashMap<i64, UserRow>,
    atts: HashMap<i64, Vec<AttRow>>,
    reacts: HashMap<i64, Vec<ReactRow>>,
    replies: HashMap<i64, ReplyRow>,
}

fn message_json(m: &MsgRow, x: &Extras) -> Value {
    let user = x.users.get(&m.author_id);
    let reacts: Vec<(&str, i64, i32)> = x
        .reacts
        .get(&m.id)
        .map(|rs| {
            rs.iter()
                .map(|r| (r.emoji.as_str(), r.user_id, r.count))
                .collect()
        })
        .unwrap_or_default();
    let reply = match m.reply_to_id {
        None => Value::Null,
        Some(rid) => match x.replies.get(&rid) {
            None => json!({"id": rid.to_string(), "missing": true}),
            Some(r) => json!({
                "id": r.id.to_string(),
                "author_name": r.author_name,
                "content": r.content.as_deref().unwrap_or("").chars().take(REPLY_EXCERPT_LEN).collect::<String>(),
                "deleted": r.deleted_at.is_some(),
            }),
        },
    };
    json!({
        "id": m.id.to_string(),
        "channel_id": m.channel_id.to_string(),
        "author_id": m.author_id.to_string(),
        "author_name": m.author_name,
        "avatar_url": user.and_then(|u| u.avatar_url.clone()),
        "is_bot": user.is_some_and(|u| u.is_bot),
        "content": m.content,
        "created_at": iso(&m.created_at),
        "edited_at": iso_opt(m.edited_at.as_ref()),
        "deleted_at": iso_opt(m.deleted_at.as_ref()),
        "type": m.kind,
        "pinned": m.pinned,
        "embeds": m.embeds.clone().filter(|v| !v.is_null()).unwrap_or(json!([])),
        "stickers": m.stickers.clone().filter(|v| !v.is_null()).unwrap_or(json!([])),
        "attachments": x.atts.get(&m.id).map(|a| a.iter().map(attachment_json).collect::<Vec<_>>()).unwrap_or_default(),
        "reactions": aggregate_reactions(&reacts),
        "reply_to": reply,
    })
}

async fn load_users(pool: &sqlx::PgPool, msgs: &[MsgRow]) -> sqlx::Result<HashMap<i64, UserRow>> {
    let ids: Vec<i64> = msgs
        .iter()
        .map(|m| m.author_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let rows: Vec<UserRow> = sqlx::query_as(
        "SELECT id, username, display_name, avatar_url, is_bot FROM users WHERE id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|u| (u.id, u)).collect())
}

/// Batch-load users, attachments, reactions and reply excerpts for a page.
async fn load_extras(pool: &sqlx::PgPool, msgs: &[MsgRow]) -> sqlx::Result<Extras> {
    if msgs.is_empty() {
        return Ok(Extras::default());
    }
    let ids: Vec<i64> = msgs.iter().map(|m| m.id).collect();
    let mut x = Extras {
        users: load_users(pool, msgs).await?,
        ..Default::default()
    };
    let atts: Vec<AttRow> = sqlx::query_as(
        "SELECT id, message_id, kind, filename, content_type, size, width, height, downloaded, storage_key \
         FROM attachments WHERE message_id = ANY($1) ORDER BY id",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    for a in atts {
        x.atts.entry(a.message_id).or_default().push(a);
    }
    let reacts: Vec<ReactRow> = sqlx::query_as(
        "SELECT message_id, emoji, user_id, count FROM reactions WHERE message_id = ANY($1) AND removed_at IS NULL",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    for r in reacts {
        x.reacts.entry(r.message_id).or_default().push(r);
    }
    let reply_ids: Vec<i64> = msgs
        .iter()
        .filter_map(|m| m.reply_to_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if !reply_ids.is_empty() {
        let rows: Vec<ReplyRow> = sqlx::query_as(
            "SELECT id, author_name, content, deleted_at FROM messages WHERE id = ANY($1)",
        )
        .bind(&reply_ids)
        .fetch_all(pool)
        .await?;
        x.replies = rows.into_iter().map(|r| (r.id, r)).collect();
    }
    Ok(x)
}

async fn channels(State(state): Shared) -> ApiResult {
    #[derive(FromRow)]
    struct Row {
        id: i64,
        name: String,
        #[sqlx(rename = "type")]
        kind: String,
        parent_id: Option<i64>,
        position: Option<i32>,
        archived: bool,
        message_count: Option<i64>,
        last_sync_at: Option<DateTime<Utc>>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT c.id, c.name, c.type, c.parent_id, c.position, c.archived, s.message_count, s.last_sync_at \
         FROM channels c LEFT JOIN sync_status s ON s.channel_id = c.id \
         ORDER BY c.position ASC NULLS LAST, c.name",
    )
    .fetch_all(&state.bot.pool)
    .await
    .map_err(db_error)?;
    let list: Vec<Value> = rows
        .iter()
        .map(|c| {
            json!({
                "id": c.id.to_string(),
                "name": c.name,
                "type": c.kind,
                "parent_id": sid(c.parent_id),
                "position": c.position,
                "archived": c.archived,
                "message_count": c.message_count.unwrap_or(0),
                "last_sync_at": iso_opt(c.last_sync_at.as_ref()),
            })
        })
        .collect();
    Ok(axum::Json(json!({"channels": list})).into_response())
}

async fn page(
    pool: &sqlx::PgPool,
    channel: i64,
    cond: &str,
    cursor: Option<i64>,
    desc: bool,
    n: i64,
) -> sqlx::Result<Vec<MsgRow>> {
    let order = if desc { "DESC" } else { "ASC" };
    let sql = format!(
        "SELECT {MSG_COLS} FROM messages m WHERE m.channel_id = $1 {cond} ORDER BY m.id {order} LIMIT $3"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(channel)
        .bind(cursor.unwrap_or(0))
        .bind(n)
        .fetch_all(pool)
        .await
}

async fn messages(State(state): Shared, Query(q): Params) -> ApiResult {
    let channel = snowflake(&q, "channel_id")?
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "缺少参数: channel_id"))?;
    let before = snowflake(&q, "before")?;
    let after = snowflake(&q, "after")?;
    let around = snowflake(&q, "around")?;
    if [before, after, around]
        .iter()
        .filter(|c| c.is_some())
        .count()
        > 1
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "before/after/around 只能指定一个",
        ));
    }
    let limit = limit(&q, 50, 100)?;
    let pool = &state.bot.pool;
    let (msgs, has_before, has_after) = if let Some(around) = around {
        let half = limit / 2;
        let mut older = page(pool, channel, "AND m.id < $2", Some(around), true, half + 1)
            .await
            .map_err(db_error)?;
        let has_before = older.len() as i64 > half;
        older.truncate(half as usize);
        let rest = limit - older.len() as i64;
        let mut newer = page(
            pool,
            channel,
            "AND m.id >= $2",
            Some(around),
            false,
            rest + 1,
        )
        .await
        .map_err(db_error)?;
        let has_after = newer.len() as i64 > rest;
        newer.truncate(rest as usize);
        older.reverse();
        older.extend(newer);
        (older, has_before, has_after)
    } else if let Some(after) = after {
        let mut rows = page(
            pool,
            channel,
            "AND m.id > $2",
            Some(after),
            false,
            limit + 1,
        )
        .await
        .map_err(db_error)?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        (rows, true, more)
    } else if let Some(before) = before {
        let mut rows = page(
            pool,
            channel,
            "AND m.id < $2",
            Some(before),
            true,
            limit + 1,
        )
        .await
        .map_err(db_error)?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        rows.reverse();
        (rows, more, true)
    } else {
        let mut rows = page(pool, channel, "AND m.id >= $2", None, true, limit + 1)
            .await
            .map_err(db_error)?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        rows.reverse();
        (rows, more, false)
    };
    let extras = load_extras(pool, &msgs).await.map_err(db_error)?;
    let list: Vec<Value> = msgs.iter().map(|m| message_json(m, &extras)).collect();
    Ok(axum::Json(
        json!({"messages": list, "has_more_before": has_before, "has_more_after": has_after}),
    )
    .into_response())
}

async fn versions(State(state): Shared, Path(id): Path<String>) -> ApiResult {
    let Some(id) = Some(&id)
        .filter(|s| is_digits(s))
        .and_then(|s| s.parse::<i64>().ok())
    else {
        return Err(json_error(StatusCode::BAD_REQUEST, "无效的消息id"));
    };
    #[derive(FromRow)]
    struct Row {
        content: Option<String>,
        embeds: Option<Value>,
        edited_at: Option<DateTime<Utc>>,
        captured_at: DateTime<Utc>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT content, embeds, edited_at, captured_at FROM message_versions WHERE message_id = $1 \
         ORDER BY captured_at ASC",
    )
    .bind(id)
    .fetch_all(&state.bot.pool)
    .await
    .map_err(db_error)?;
    let list: Vec<Value> = rows
        .iter()
        .map(|v| {
            json!({
                "content": v.content,
                "embeds": v.embeds.clone().filter(|e| !e.is_null()).unwrap_or(json!([])),
                "edited_at": iso_opt(v.edited_at.as_ref()),
                "captured_at": iso(&v.captured_at),
            })
        })
        .collect();
    Ok(axum::Json(json!({"versions": list})).into_response())
}

async fn search(State(state): Shared, Query(q): Params) -> ApiResult {
    let text = q.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    if text.chars().count() < 2 {
        return Err(json_error(StatusCode::BAD_REQUEST, "搜索词至少2个字符"));
    }
    let limit = limit(&q, 25, 50)?;
    let channel = snowflake(&q, "channel_id")?;
    let author = snowflake(&q, "author_id")?;
    let before = snowflake(&q, "before")?;
    let since = datetime(&q, "since")?.map(time_snowflake);
    let until = datetime(&q, "until")?.map(time_snowflake);

    #[derive(FromRow)]
    struct Hit {
        #[sqlx(flatten)]
        m: MsgRow,
        channel_name: String,
    }
    // ILIKE '%…%' is served by the pg_trgm GIN index on content; date bounds
    // become snowflake bounds (since inclusive, until exclusive)
    let sql = format!(
        "SELECT {MSG_COLS}, c.name AS channel_name FROM messages m JOIN channels c ON c.id = m.channel_id \
         WHERE m.content ILIKE $1 ESCAPE '\\' \
         AND ($2::bigint IS NULL OR m.channel_id = $2) AND ($3::bigint IS NULL OR m.author_id = $3) \
         AND ($4::bigint IS NULL OR m.id < $4) AND ($5::bigint IS NULL OR m.id >= $5) \
         AND ($6::bigint IS NULL OR m.id < $6) ORDER BY m.id DESC LIMIT $7"
    );
    let mut hits: Vec<Hit> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(format!("%{}%", escape_like(&text)))
        .bind(channel)
        .bind(author)
        .bind(before)
        .bind(since)
        .bind(until)
        .bind(limit + 1)
        .fetch_all(&state.bot.pool)
        .await
        .map_err(db_error)?;
    let more = hits.len() as i64 > limit;
    hits.truncate(limit as usize);
    let msgs: Vec<MsgRow> = hits.iter().map(|h| h.m.clone()).collect();
    let extras = Extras {
        users: load_users(&state.bot.pool, &msgs).await.map_err(db_error)?,
        ..Default::default()
    };
    let results: Vec<Value> = hits
        .iter()
        .map(|h| {
            let mut item = message_json(&h.m, &extras);
            item["channel_name"] = json!(h.channel_name);
            item
        })
        .collect();
    Ok(axum::Json(json!({"results": results, "has_more": more})).into_response())
}

async fn users(State(state): Shared) -> ApiResult {
    let rows: Vec<UserRow> = sqlx::query_as(
        "SELECT id, username, display_name, avatar_url, is_bot FROM users ORDER BY username",
    )
    .fetch_all(&state.bot.pool)
    .await
    .map_err(db_error)?;
    let list: Vec<Value> = rows
        .iter()
        .map(|u| {
            json!({
                "id": u.id.to_string(),
                "username": u.username,
                "display_name": u.display_name,
                "avatar_url": u.avatar_url,
                "is_bot": u.is_bot,
            })
        })
        .collect();
    Ok(axum::Json(json!({"users": list})).into_response())
}

// --- media ----------------------------------------------------------------

/// Parse a single `bytes=a-b` / `bytes=a-` / `bytes=-n` range against `total`.
pub fn parse_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    let spec = raw.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || total == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        (total.saturating_sub(n.min(total)), total - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() {
            total - 1
        } else {
            b.parse::<u64>().ok()?.min(total - 1)
        };
        (start, end)
    };
    (start <= end && start < total).then_some((start, end))
}

/// Layout of a CAG1 file: plaintext chunk size and total plaintext length.
pub fn cag1_layout(file_len: u64, first_record_len: u64) -> (u64, u64) {
    let body = file_len.saturating_sub(HEADER_LEN);
    if body == 0 {
        return (0, 0);
    }
    let record = 4 + first_record_len; // length prefix + ciphertext
    let chunk = first_record_len.saturating_sub(TAG_LEN);
    let records = body.div_ceil(record);
    (chunk, body - records * (4 + TAG_LEN))
}

/// Decrypt plaintext bytes `start..=end` of a CAG1 file, sending chunks to `tx`.
fn decrypt_range(
    path: std::path::PathBuf,
    key: Key,
    start: u64,
    end: u64,
    tx: tokio::sync::mpsc::Sender<std::io::Result<bytes::Bytes>>,
) -> anyhow::Result<()> {
    let mut f = std::fs::File::open(&path)?;
    let mut header = [0u8; 12];
    f.read_exact(&mut header)?;
    let dec = Decryptor::from_header(&key, &header)?;
    let mut len = [0u8; 4];
    f.read_exact(&mut len)?;
    let first = u32::from_be_bytes(len) as u64;
    let chunk = first.saturating_sub(TAG_LEN).max(1);
    let mut counter = (start / chunk) as u32;
    f.seek(SeekFrom::Start(HEADER_LEN + counter as u64 * (4 + first)))?;
    let mut pos = counter as u64 * chunk; // plaintext offset of the record
    while pos <= end {
        match f.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        let mut ct = vec![0u8; u32::from_be_bytes(len) as usize];
        f.read_exact(&mut ct)?;
        let plain = dec.open(counter, &ct)?;
        let lo = start.saturating_sub(pos) as usize;
        let hi = ((end + 1 - pos) as usize).min(plain.len());
        if lo < hi
            && tx
                .blocking_send(Ok(bytes::Bytes::copy_from_slice(&plain[lo..hi])))
                .is_err()
        {
            return Ok(()); // client went away
        }
        pos += plain.len() as u64;
        counter += 1;
    }
    Ok(())
}

async fn media(State(state): Shared, Path(id): Path<String>, req: Request) -> ApiResult {
    #[derive(FromRow)]
    struct Row {
        downloaded: bool,
        storage_key: Option<String>,
        content_type: Option<String>,
        content_hash: Option<String>,
        encrypted: bool,
    }
    let att: Option<Row> = sqlx::query_as(
        "SELECT downloaded, storage_key, content_type, content_hash, encrypted FROM attachments WHERE id = $1",
    )
    .bind(&id)
    .fetch_optional(&state.bot.pool)
    .await
    .map_err(db_error)?;
    let Some((att, key)) = att.and_then(|a| {
        let key = a
            .storage_key
            .clone()
            .filter(|k| a.downloaded && !k.contains(".."))?;
        Some((a, key))
    }) else {
        return Err(json_error(StatusCode::NOT_FOUND, "附件不存在或未下载"));
    };
    let Some(root) = state.bot.cfg().media_root() else {
        return Err(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "archive.media_root未配置",
        ));
    };
    let path = std::path::Path::new(&root).join(&key);
    let Ok(meta) = tokio::fs::metadata(&path)
        .await
        .map(|m| m.is_file().then_some(m))
    else {
        return Err(json_error(StatusCode::NOT_FOUND, "归档文件缺失"));
    };
    let Some(meta) = meta else {
        return Err(json_error(StatusCode::NOT_FOUND, "归档文件缺失"));
    };
    let content_type = att
        .content_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".into());
    let ctype = HeaderValue::from_str(&content_type)
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));

    if !att.encrypted {
        // tower-http handles Range, ETag/Last-Modified and conditionals
        let mut resp = tower_http::services::ServeFile::new(&path)
            .try_call(req)
            .await
            .map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
            .map(Body::new);
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(IMMUTABLE));
        if resp.status().is_success() {
            resp.headers_mut().insert(header::CONTENT_TYPE, ctype);
        }
        return Ok(resp);
    }

    let Some(mkey) = state.bot.media_key else {
        return Err(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "ARCHIVE_MEDIA_KEY未配置, 无法解密媒体",
        ));
    };
    let etag = att.content_hash.as_ref().map(|h| format!("\"{h}\""));
    let headers = req.headers();
    if let Some(tag) = &etag
        && headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            == Some(tag.as_str())
    {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [(header::CACHE_CONTROL, IMMUTABLE)],
        )
            .into_response());
    }
    // the first record's length gives the chunk size of every other record
    let first_len = {
        let p = path.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<u64> {
            let mut f = std::fs::File::open(p)?;
            let mut buf = [0u8; 16];
            let n = f.read(&mut buf)?;
            Ok(if n >= 16 {
                u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]) as u64
            } else {
                0
            })
        })
        .await
        .map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
        .map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    };
    let (_, total) = cag1_layout(meta.len(), first_len);
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .filter(|_| {
            // If-Range: only honour the range when the validator still matches
            headers
                .get(header::IF_RANGE)
                .and_then(|v| v.to_str().ok())
                .is_none_or(|v| Some(v) == etag.as_deref())
        })
        .map(|r| parse_range(r, total));
    let (status, start, end) = match range {
        None => (StatusCode::OK, 0, total.saturating_sub(1)),
        Some(Some((s, e))) => (StatusCode::PARTIAL_CONTENT, s, e),
        Some(None) => {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{total}"))],
            )
                .into_response());
        }
    };
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    if total > 0 {
        tokio::task::spawn_blocking(move || {
            if let Err(e) = decrypt_range(path.clone(), mkey, start, end, tx.clone()) {
                tracing::warn!(path = %path.display(), "decrypting media: {e:#}");
                let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
            }
        });
    }
    let stream =
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) });
    let mut resp = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::CACHE_CONTROL, IMMUTABLE)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_LENGTH,
            if total == 0 { 0 } else { end - start + 1 },
        );
    if let Some(tag) = &etag {
        resp = resp.header(header::ETAG, tag);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        resp = resp.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }
    Ok(resp
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reactions() {
        let rows = [("👍", 0, 3), ("👍", 5, 1), ("❤️", 5, 1), ("❤️", 6, 1)];
        assert_eq!(
            aggregate_reactions(&rows),
            json!([{"emoji": "❤️", "count": 2}, {"emoji": "👍", "count": 3}])
        );
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=990-2000", 1000), Some((990, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=0-1,5-6", 1000), None);
    }

    #[test]
    fn layout() {
        // 3 records of a 10-byte chunk plaintext: 10 + 10 + 5 bytes
        let file = HEADER_LEN + 2 * (4 + 10 + TAG_LEN) + (4 + 5 + TAG_LEN);
        assert_eq!(cag1_layout(file, 10 + TAG_LEN), (10, 25));
        assert_eq!(cag1_layout(HEADER_LEN, 0), (0, 0));
    }

    #[test]
    fn decrypts_ranges() {
        let key: Key = [3u8; 32];
        let plain: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let (mut enc, mut out) = crate::mediacrypto::Encryptor::new(&key);
        for c in plain.chunks(64) {
            out.extend(enc.record(c).unwrap());
        }
        let dir = std::env::temp_dir().join(format!("cortana-range-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.enc");
        std::fs::write(&path, &out).unwrap();
        assert_eq!(cag1_layout(out.len() as u64, 64 + TAG_LEN).1, 1000);
        for (s, e) in [(0u64, 999u64), (63, 64), (100, 300), (999, 999), (640, 703)] {
            let (tx, mut rx) = tokio::sync::mpsc::channel(1000);
            decrypt_range(path.clone(), key, s, e, tx).unwrap();
            let mut got = Vec::new();
            while let Ok(c) = rx.try_recv() {
                got.extend_from_slice(&c.unwrap());
            }
            assert_eq!(
                got,
                plain[s as usize..=e as usize].to_vec(),
                "range {s}-{e}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
