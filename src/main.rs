//! Cortana: a Discord bot for a pair of members (bounties, scores, badges,
//! persona shifts, link forwarding) with a full message archive and a web UI.
//!
//! Startup order is explicit (#12): config -> database + migrations -> web
//! server -> gateway. /healthz answers from the start and turns healthy once
//! the gateway is ready (#13).

mod ai;
mod archive;
mod config;
mod db;
mod discord;
mod mediacrypto;
mod state;
#[cfg(test)]
mod testdb;
mod util;
mod version;
mod web;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn env_secs(name: &str, default: f64) -> Duration {
    Duration::from_secs_f64(
        env(name)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
            .max(0.0),
    )
}

fn usage() -> ! {
    eprintln!(
        "usage: cortana                      run the bot\n       \
         cortana genkey               print a new {}\n       \
         cortana decrypt FILE [OUT]   decrypt an archived media file\n       \
         cortana migrate              migrate DATABASE_URL to the latest schema",
        mediacrypto::KEY_ENV
    );
    std::process::exit(2)
}

/// Standalone tools: media keys and files, and schema migration.
fn cli(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("migrate") => {
            let url = env("DATABASE_URL").context("DATABASE_URL is not set")?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let pool = db::connect(&url, Duration::from_secs(30)).await?;
                    db::migrate(&pool).await?;
                    println!("schema is at the latest revision");
                    Ok(())
                })
        }
        Some("genkey") => {
            println!("{}", mediacrypto::generate_key());
            Ok(())
        }
        Some("decrypt") => {
            let Some(src) = args.get(1) else { usage() };
            let key = mediacrypto::load_key()?
                .with_context(|| format!("{} is not set", mediacrypto::KEY_ENV))?;
            let input = std::io::BufReader::new(
                std::fs::File::open(src).with_context(|| format!("opening {src}"))?,
            );
            match args.get(2) {
                Some(out) => mediacrypto::decrypt_stream(input, std::fs::File::create(out)?, &key),
                None => mediacrypto::decrypt_stream(input, std::io::stdout().lock(), &key),
            }
        }
        Some("-V" | "--version" | "version") => {
            println!("cortana {} ({})", version::version(), version::commit());
            Ok(())
        }
        _ => usage(),
    }
}

fn main() -> Result<()> {
    util::install_tls();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        return cli(&args);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CORTANA_LOG").unwrap_or_else(|_| {
                "info,sqlx=warn,twilight_gateway=info,twilight_http=warn".into()
            }),
        )
        .with_target(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    tracing::info!(
        version = version::version(),
        commit = version::commit(),
        "starting cortana"
    );
    let token = env("DISCORD_BOT_TOKEN").context("DISCORD_BOT_TOKEN is not set")?;
    let Some(url) = env("DATABASE_URL") else {
        bail!("DATABASE_URL is not set")
    };
    let media_key = mediacrypto::load_key()?;
    if media_key.is_none() {
        tracing::warn!(
            "{} not set - media stored unencrypted",
            mediacrypto::KEY_ENV
        );
    }

    // Postgres can come up after the bot on a node reboot: wait for it
    let pool = db::connect(&url, env_secs("CORTANA_DB_WAIT_SECONDS", 300.0)).await?;
    db::migrate(&pool).await?;
    let seed = env("CORTANA_CONFIG").unwrap_or_else(|| "./config.yml".into());
    let cfg = config::bootstrap(&pool, &seed).await?;

    let assets = PathBuf::from(env("CORTANA_ASSETS").unwrap_or_else(|| "src/assets".into()));
    let bot = discord::Bot::new(
        token.clone(),
        pool,
        cfg,
        media_key,
        assets,
        version::version(),
        version::commit(),
    )?;

    if env("CORTANA_WEB_ENABLED").as_deref() != Some("0") {
        let state = web::AppState {
            bot: bot.clone(),
            token: env("CORTANA_WEB_TOKEN").map(Into::into),
            static_dir: PathBuf::from(
                env("CORTANA_STATIC_DIR").unwrap_or_else(|| "web/dist".into()),
            ),
            grace: env_secs("CORTANA_HEALTH_GRACE_SECONDS", 300.0),
        };
        let host = env("CORTANA_WEB_HOST").unwrap_or_else(|| "0.0.0.0".into());
        let port: u16 = env("CORTANA_WEB_PORT")
            .and_then(|p| p.parse().ok())
            .unwrap_or(8080);
        let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
        tracing::info!("web UI listening on http://{host}:{port}");
        tokio::spawn(async move {
            if let Err(e) = web::serve(state, listener).await {
                tracing::error!("web server stopped: {e:#}");
            }
        });
    }

    tokio::spawn(discord::daily::scheduler(bot.clone()));
    let gateway = tokio::spawn(discord::gateway::run(bot.clone(), token));

    tokio::select! {
        _ = gateway => tracing::error!("gateway closed for good; exiting"),
        _ = shutdown_signal() => tracing::info!("shutting down"),
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}
