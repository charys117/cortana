//! The web server: config editor API, archive browser API, /healthz and the
//! built frontend. Starts before the gateway so probes can see the process
//! (#13); /healthz stays 503 until the bot is ready.

pub mod archive;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower_http::services::ServeDir;

use crate::archive::rows::{UserInfo, emoji_text, emoji_url, guild_icon_url};
use crate::config::{self, Obj};
use crate::discord::Bot;

const AUTH_COOKIE: &str = "cortana_auth";

#[derive(Clone)]
pub struct AppState {
    pub bot: Arc<Bot>,
    pub token: Option<Arc<str>>,
    pub static_dir: PathBuf,
    pub grace: Duration,
}

pub type Shared = State<AppState>;

pub fn json_error(status: StatusCode, msg: &str) -> Response {
    (status, axum::Json(json!({"error": msg}))).into_response()
}

pub fn router(state: AppState) -> Router {
    let assets = ServeDir::new(state.static_dir.join("assets"));
    Router::new()
        .route("/", get(index))
        .route("/{channel}", get(spa_or_404))
        .route("/settings", get(index))
        .route("/config", get(index))
        .route("/archive", get(index))
        .route("/archive/{*tail}", get(index))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/guild", get(get_guild))
        .merge(archive::routes())
        .route("/healthz", get(healthz))
        .route("/favicon.svg", get(favicon))
        .route("/avatars/{name}", get(avatar))
        .nest_service("/assets", assets)
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

/// The cookie value that stands for the token (never the token itself).
pub fn cookie_value(token: &str) -> String {
    hex::encode(Sha256::digest(format!("cortana-web:{token}").as_bytes()))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// /api/* needs `Authorization: Bearer <token>` or the auth cookie (#18). A
/// successful bearer request sets the cookie so <img>/<video> can load media
/// without the token in the URL.
async fn auth(State(state): Shared, req: Request, next: Next) -> Response {
    let Some(token) = state.token.clone() else {
        return next.run(req).await;
    };
    if !req.uri().path().starts_with("/api/") {
        return next.run(req).await;
    }
    let headers = req.headers();
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| ct_eq(t.as_bytes(), token.as_bytes()));
    let expected = cookie_value(&token);
    let has_cookie =
        cookie(headers, AUTH_COOKIE).is_some_and(|c| ct_eq(c.as_bytes(), expected.as_bytes()));
    if !bearer && !has_cookie {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        == Some("https");
    let mut resp = next.run(req).await;
    if bearer && !has_cookie {
        let mut c = format!(
            "{AUTH_COOKIE}={expected}; Path=/api; HttpOnly; SameSite=Strict; Max-Age=2592000"
        );
        if secure {
            c += "; Secure";
        }
        if let Ok(v) = HeaderValue::from_str(&c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

async fn index(State(state): Shared) -> Response {
    match tokio::fs::read(state.static_dir.join("index.html")).await {
        Ok(html) => ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "前端未构建: 请先运行 cd web && npm install && npm run build",
        )
            .into_response(),
    }
}

/// `/{channel_id}` deep links (digits only) serve the SPA.
async fn spa_or_404(state: Shared, Path(seg): Path<String>) -> Response {
    if crate::util::is_digits(&seg) {
        index(state).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn favicon(State(state): Shared) -> Response {
    match tokio::fs::read(state.static_dir.join("favicon.svg")).await {
        Ok(b) => ([(header::CONTENT_TYPE, "image/svg+xml")], b).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn avatar(State(state): Shared, Path(name): Path<String>) -> Response {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    if name.is_empty() || name.contains("..") {
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::fs::read(state.bot.assets.join("avatars").join(format!("{name}.jpg"))).await {
        Ok(b) => ([(header::CONTENT_TYPE, "image/jpeg")], b).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Health of the Discord connection (unauthenticated).
pub fn health_status(bot: &Bot, grace: Duration) -> (bool, Value) {
    let h = &bot.health;
    let ready = h.ready.load(Ordering::Relaxed);
    let closed = h.closed.load(Ordering::Relaxed);
    let since = *h.disconnected_since.lock().unwrap();
    let down = since.map(|s| s.elapsed()).unwrap_or_default();
    let healthy = ready && !closed && down <= grace;
    let latency = h.latency_ms.load(Ordering::Relaxed);
    let body = json!({
        "ok": healthy,
        "version": bot.version,
        "commit": bot.commit,
        "ready": ready,
        "closed": closed,
        "disconnected_seconds": (down.as_secs_f64() * 10.0).round() / 10.0,
        "latency_ms": if latency == u64::MAX { Value::Null } else { json!(latency) },
    });
    (healthy, body)
}

async fn healthz(State(state): Shared) -> Response {
    let (ok, body) = health_status(&state.bot, state.grace);
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, axum::Json(body)).into_response()
}

// --- config editor --------------------------------------------------------

/// `scheme://host/********`: enough to recognise the server, not the key.
pub fn mask_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or_default();
            format!("{scheme}://{host}/********")
        }
        None => "********".into(),
    }
}

/// Bark push URLs carry the device key; never ship them to the browser (#21).
pub fn mask_bark(cfg: &mut Value) {
    if let Some(bark) = cfg.get_mut("bark").and_then(Value::as_object_mut) {
        for (k, v) in bark.iter_mut() {
            if k != "post"
                && let Some(s) = v.as_str()
            {
                *v = json!(mask_url(s));
            }
        }
    }
}

/// Put back stored Bark URLs the editor sent unchanged (still masked).
pub fn unmask_bark(new: &mut Obj, old: &Obj) {
    let Some(old_bark) = old.get("bark").and_then(Value::as_object) else {
        return;
    };
    let Some(bark) = new.get_mut("bark").and_then(Value::as_object_mut) else {
        return;
    };
    for (k, v) in bark.iter_mut() {
        if let (Some(sent), Some(stored)) = (v.as_str(), old_bark.get(k).and_then(Value::as_str))
            && k != "post"
            && sent == mask_url(stored)
        {
            *v = json!(stored);
        }
    }
}

async fn get_config(State(state): Shared) -> Response {
    let mut cfg = state.bot.cfg().to_editor_json();
    mask_bark(&mut cfg);
    axum::Json(json!({"config": cfg, "source": "postgresql"})).into_response()
}

async fn put_config(State(state): Shared, body: axum::body::Bytes) -> Response {
    let Ok(Value::Object(mut new)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "无效的JSON");
    };
    config::normalize(&mut new);
    if let Some(Value::String(id)) = new.get("guild_id") {
        if !crate::util::is_digits(id) {
            return json_error(StatusCode::BAD_REQUEST, "guild_id必须是数字");
        }
        let id: u64 = id.parse().unwrap_or(0);
        new.insert("guild_id".into(), json!(id));
    }
    let current = state.bot.cfg();
    unmask_bark(&mut new, &current.data);
    if let Some(err) = config::validate(&Value::Object(new.clone())) {
        return json_error(StatusCode::BAD_REQUEST, &err);
    }
    match config::save(&state.bot.pool, new).await {
        Ok(saved) => {
            state.bot.set_config(saved);
            tracing::info!("config updated via web UI");
            axum::Json(json!({"ok": true})).into_response()
        }
        Err(e) => {
            tracing::error!("saving config: {e:#}");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("保存失败: {e}"))
        }
    }
}

async fn get_guild(State(state): Shared) -> Response {
    let bot = &state.bot;
    let guild = bot
        .guild_id()
        .filter(|_| bot.health.ready.load(Ordering::Relaxed));
    let Some(guild) = guild.and_then(|g| {
        bot.cache
            .guild(g)
            .map(|c| (g, c.name().to_string(), c.icon().copied()))
    }) else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "bot尚未连接到guild");
    };
    let (gid, name, icon) = guild;
    let emojis: Vec<Value> = bot
        .cache
        .guild_emojis(gid)
        .map(|ids| {
            let mut ids: Vec<_> = ids.iter().copied().collect();
            ids.sort();
            ids.into_iter()
                .filter_map(|id| bot.cache.emoji(id))
                .map(|e| {
                    let name = e.name().to_string();
                    json!({
                        "name": name,
                        "id": e.id().to_string(),
                        "animated": e.animated(),
                        "url": emoji_url(e.id().get(), e.animated()),
                        "code": emoji_text(Some(e.id().get()), Some(&name), e.animated()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let mut channels: Vec<(i32, u64, String)> = bot
        .cache
        .guild_channels(gid)
        .map(|ids| {
            ids.iter()
                .filter_map(|id| bot.cache.channel(*id))
                .filter(|c| c.kind == twilight_model::channel::ChannelType::GuildText)
                .map(|c| {
                    (
                        c.position.unwrap_or(0),
                        c.id.get(),
                        c.name.clone().unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    channels.sort();
    let members: Vec<Value> = bot
        .cache
        .guild_members(gid)
        .map(|ids| {
            let mut ids: Vec<_> = ids.iter().copied().collect();
            ids.sort();
            ids.into_iter()
                .filter_map(|id| bot.cached_user(id.get()))
                .map(|u: UserInfo| {
                    let a = bot.author(u);
                    json!({
                        "name": a.user.username,
                        "display_name": a.display_name(),
                        "id": a.user.id.to_string(),
                        "avatar": a.display_avatar_url(),
                        "bot": a.user.bot,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    axum::Json(json!({
        "guild": {
            "name": name,
            "id": gid.to_string(),
            "icon": icon.map(|h| guild_icon_url(gid.get(), &h.to_string())),
        },
        "emojis": emojis,
        "channels": channels.into_iter().map(|(_, id, name)| json!({"name": name, "id": id.to_string()})).collect::<Vec<_>>(),
        "members": members,
    }))
    .into_response()
}

/// Serve until the process ends.
pub async fn serve(state: AppState, listener: tokio::net::TcpListener) -> anyhow::Result<()> {
    if state.token.is_none() {
        tracing::warn!("CORTANA_WEB_TOKEN未设置, 配置页面无鉴权, 请勿暴露到公网");
    }
    axum::serve(listener, router(state)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking() {
        assert_eq!(
            mask_url("https://api.day.app/KEY123/"),
            "https://api.day.app/********"
        );
        let mut cfg = json!({"bark": {"max": "https://h/k", "post": {"sound": "x"}}});
        mask_bark(&mut cfg);
        assert_eq!(cfg["bark"]["max"], "https://h/********");
        assert_eq!(cfg["bark"]["post"]["sound"], "x");
        let old = json!({"bark": {"max": "https://h/k"}});
        let mut new = cfg.as_object().unwrap().clone();
        unmask_bark(&mut new, old.as_object().unwrap());
        assert_eq!(new["bark"]["max"], "https://h/k");
    }

    #[test]
    fn cookies() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; cortana_auth=xyz"),
        );
        assert_eq!(cookie(&h, AUTH_COOKIE), Some("xyz"));
        assert!(ct_eq(b"abc", b"abc") && !ct_eq(b"abc", b"abd") && !ct_eq(b"ab", b"abc"));
        assert_eq!(cookie_value("t").len(), 64);
    }

    async fn call(
        app: &Router,
        req: axum::http::Request<axum::body::Body>,
    ) -> (StatusCode, HeaderMap, Value) {
        use tower::ServiceExt;
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&body).unwrap_or(Value::Null),
        )
    }

    fn get(uri: &str, auth: Option<&str>) -> axum::http::Request<axum::body::Body> {
        let mut b = axum::http::Request::get(uri);
        if let Some(a) = auth {
            b = b.header(header::AUTHORIZATION, a);
        }
        b.body(axum::body::Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn api_end_to_end() {
        use crate::archive::{store_message, tests as at};
        let Some(db) = crate::testdb::TestDb::new().await else {
            return;
        };
        let cfg = json!({
            "guild_id": 1, "emoji": {}, "cortana": {}, "board": {},
            "bark": {"max": "https://api.day.app/SECRET/", "post": {"group": "c"}},
        });
        crate::config::save(&db.pool, cfg.as_object().unwrap().clone())
            .await
            .unwrap();
        let data = crate::config::bootstrap(&db.pool, "/nonexistent")
            .await
            .unwrap();
        let bot = Bot::new(
            "x".into(),
            db.pool.clone(),
            data,
            None,
            "src/assets".into(),
            "2.0.0",
            "abc",
        )
        .unwrap();
        let app = router(AppState {
            bot: bot.clone(),
            token: Some("tok".into()),
            static_dir: "/nonexistent".into(),
            grace: Duration::from_secs(300),
        });
        {
            let mut conn = db.pool.acquire().await.unwrap();
            at::seed_channel(&mut conn).await;
            for i in 1..=5u64 {
                store_message(
                    &mut conn,
                    &at::raw(i << 22, &format!("hello {i}")),
                    &at::author(),
                    "g",
                    None,
                )
                .await
                .unwrap();
            }
            store_message(
                &mut conn,
                &at::raw(2 << 22, "hello 2 edited"),
                &at::author(),
                "g",
                None,
            )
            .await
            .unwrap();
        }

        // health: not connected yet
        let (st, _, body) = call(&app, get("/healthz", None)).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            (body["ok"].clone(), body["version"].clone()),
            (json!(false), json!("2.0.0"))
        );

        // auth: no token, wrong token, bearer sets the cookie, cookie alone works
        assert_eq!(
            call(&app, get("/api/archive/users", None)).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&app, get("/api/archive/users", Some("Bearer nope")))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&app, get("/api/archive/users?token=tok", None))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        let (st, headers, users) = call(&app, get("/api/archive/users", Some("Bearer tok"))).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(users["users"][0]["display_name"], "Max");
        let cookie = headers
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            cookie.contains("HttpOnly") && cookie.contains("Path=/api"),
            "{cookie}"
        );
        let pair = cookie.split(';').next().unwrap().to_string();
        let req = axum::http::Request::get("/api/archive/channels")
            .header(header::COOKIE, pair)
            .body(axum::body::Body::empty())
            .unwrap();
        let (st, _, chans) = call(&app, req).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(chans["channels"][0]["message_count"], 0);
        let bearer = Some("Bearer tok");

        // paging
        let (_, _, page) = call(
            &app,
            get("/api/archive/messages?channel_id=100&limit=2", bearer),
        )
        .await;
        let ids: Vec<&str> = page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [(4u64 << 22).to_string(), (5u64 << 22).to_string()]);
        assert_eq!(
            (
                page["has_more_before"].clone(),
                page["has_more_after"].clone()
            ),
            (json!(true), json!(false))
        );
        assert_eq!(page["messages"][0]["attachments"][0]["url"], Value::Null);
        let before = format!(
            "/api/archive/messages?channel_id=100&limit=10&before={}",
            4u64 << 22
        );
        let (_, _, page) = call(&app, get(&before, bearer)).await;
        assert_eq!(page["messages"].as_array().unwrap().len(), 3);
        assert_eq!(page["has_more_before"], false);
        let around = format!(
            "/api/archive/messages?channel_id=100&limit=2&around={}",
            3u64 << 22
        );
        let (_, _, page) = call(&app, get(&around, bearer)).await;
        let ids: Vec<&str> = page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, [(2u64 << 22).to_string(), (3u64 << 22).to_string()]);
        let (st, _, err) = call(
            &app,
            get(
                "/api/archive/messages?channel_id=100&before=1&after=2",
                bearer,
            ),
        )
        .await;
        assert_eq!(
            (st, err["error"].as_str().unwrap()),
            (StatusCode::BAD_REQUEST, "before/after/around 只能指定一个")
        );
        assert_eq!(
            call(&app, get("/api/archive/messages", bearer)).await.0,
            StatusCode::BAD_REQUEST
        );

        // versions and search
        let (_, _, v) = call(
            &app,
            get(
                &format!("/api/archive/messages/{}/versions", 2u64 << 22),
                bearer,
            ),
        )
        .await;
        assert_eq!(v["versions"][0]["content"], "hello 2");
        let (_, _, s) = call(&app, get("/api/archive/search?q=EDITED", bearer)).await;
        assert_eq!(s["results"][0]["channel_name"], "chat");
        assert_eq!(s["results"].as_array().unwrap().len(), 1);
        let (_, _, s) = call(&app, get("/api/archive/search?q=hello&limit=2", bearer)).await;
        assert_eq!(
            (
                s["results"].as_array().unwrap().len(),
                s["has_more"].clone()
            ),
            (2, json!(true))
        );
        let (_, _, s) = call(
            &app,
            get(
                "/api/archive/search?q=hello&until=2015-01-01T00:00:00.004",
                bearer,
            ),
        )
        .await;
        assert_eq!(
            s["results"].as_array().unwrap().len(),
            3,
            "until is exclusive: id n << 22 is n ms after the Discord epoch"
        );
        assert_eq!(
            call(&app, get("/api/archive/search?q=h", bearer)).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            call(&app, get("/api/archive/media/900", bearer)).await.0,
            StatusCode::NOT_FOUND
        );

        // config: bark masked on read, kept when sent back masked
        let (_, _, c) = call(&app, get("/api/config", bearer)).await;
        assert_eq!(c["config"]["bark"]["max"], "https://api.day.app/********");
        assert_eq!(c["config"]["guild_id"], "1");
        let mut sent = c["config"].clone();
        sent["daily"] = json!({"time": "08:30"});
        let put = |body: Value| {
            axum::http::Request::put("/api/config")
                .header(header::AUTHORIZATION, "Bearer tok")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap()
        };
        let (st, _, r) = call(&app, put(sent.clone())).await;
        assert_eq!((st, r), (StatusCode::OK, json!({"ok": true})));
        assert_eq!(
            bot.cfg().str_at(&["bark", "max"]),
            Some("https://api.day.app/SECRET/")
        );
        assert_eq!(*bot.daily_time.borrow(), (8, 30));
        sent["nope"] = json!(1);
        let (st, _, r) = call(&app, put(sent)).await;
        assert_eq!(
            (st, r["error"].as_str().unwrap()),
            (StatusCode::BAD_REQUEST, "未知字段: nope")
        );
        assert_eq!(call(&app, put(json!("x"))).await.0, StatusCode::BAD_REQUEST);

        // frontend not built
        assert_eq!(
            call(&app, get("/", None)).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            call(&app, get("/12345", None)).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            call(&app, get("/nope", None)).await.0,
            StatusCode::NOT_FOUND
        );
        db.drop().await;
    }
}
