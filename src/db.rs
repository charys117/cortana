//! PostgreSQL connection (with a start-up wait) and schema migrations.
//!
//! The schema is the one the Python bot created with Alembic (revisions
//! 001-003). The migrator applies the same DDL and keeps the `alembic_version`
//! table up to date, so the Python image can still run against a database
//! that this binary migrated (rollback) and vice versa.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{ConnectOptions, Connection, Executor, PgConnection};
use tracing::{info, warn};

/// (revision, SQL) in order; the revision ids match the Alembic ones.
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "001",
        include_str!("../migrations/001_initial_archive_schema.sql"),
    ),
    (
        "002",
        include_str!("../migrations/002_channel_position.sql"),
    ),
    (
        "003",
        include_str!("../migrations/003_interaction_state.sql"),
    ),
];

/// Newest schema revision this build knows.
pub const HEAD: &str = "003";

/// Accept SQLAlchemy-style URLs (`postgresql+asyncpg://`) as well.
pub fn normalize_url(url: &str) -> String {
    for prefix in ["postgresql+asyncpg://", "postgres+asyncpg://"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            return format!("postgresql://{rest}");
        }
    }
    url.to_string()
}

fn connect_options(url: &str) -> Result<PgConnectOptions> {
    let opts: PgConnectOptions = normalize_url(url)
        .parse()
        .context("DATABASE_URL is not a valid PostgreSQL URL")?;
    Ok(opts.log_statements(tracing::log::LevelFilter::Debug))
}

/// Whether an error means "not up yet" (worth retrying) rather than
/// "misconfigured".
fn is_transient(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::Tls(_) => true,
        sqlx::Error::Database(db) => matches!(
            db.code().as_deref(),
            // cannot_connect_now ("starting up"), too_many_connections
            Some("57P03") | Some("53300")
        ),
        _ => false,
    }
}

/// Wait (up to `timeout`) until PostgreSQL accepts connections, then build
/// the pool. Retries every 5 seconds, like the Python waitdb step.
pub async fn connect(url: &str, timeout: Duration) -> Result<PgPool> {
    let opts = connect_options(url)?;
    let deadline = Instant::now() + timeout;
    let interval = Duration::from_secs(5);
    let mut attempt = 0;
    loop {
        attempt += 1;
        match PgConnection::connect_with(&opts).await {
            Ok(conn) => {
                let _ = conn.close().await;
                break;
            }
            Err(e) if is_transient(&e) && Instant::now() + interval <= deadline => {
                warn!("database not reachable yet (attempt {attempt}: {e}), retrying in 5s");
                tokio::time::sleep(interval).await;
            }
            Err(e) => return Err(e).context("database unreachable"),
        }
    }
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(30))
        .idle_timeout(Duration::from_secs(600))
        .test_before_acquire(true)
        .connect_with(opts)
        .await?;
    Ok(pool)
}

/// Bring the schema to [`HEAD`]. Runs under an advisory lock in one
/// transaction per revision.
pub async fn migrate(pool: &PgPool) -> Result<()> {
    let mut conn = pool.acquire().await?;
    // arbitrary constant: serialize concurrent migrators (rolling restarts)
    conn.execute("SELECT pg_advisory_lock(7253811)").await?;
    let result = migrate_locked(&mut conn).await;
    let _ = conn.execute("SELECT pg_advisory_unlock(7253811)").await;
    result
}

async fn current_revision(conn: &mut PgConnection) -> Result<Option<String>> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('alembic_version') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(None);
    }
    Ok(
        sqlx::query_scalar("SELECT version_num FROM alembic_version LIMIT 1")
            .fetch_optional(&mut *conn)
            .await?,
    )
}

async fn migrate_locked(conn: &mut PgConnection) -> Result<()> {
    let current = current_revision(conn).await?;
    let start = match current.as_deref() {
        None => 0,
        Some(rev) => match MIGRATIONS.iter().position(|(r, _)| *r == rev) {
            Some(i) => i + 1,
            None => bail!(
                "database schema is at revision {rev}, which this build does not know \
                 (newest known: {HEAD}); refusing to start"
            ),
        },
    };
    if start == MIGRATIONS.len() {
        info!("database schema up to date (revision {HEAD})");
        return Ok(());
    }
    for (rev, sql) in &MIGRATIONS[start..] {
        let mut tx = conn.begin().await?;
        if *rev == "001" {
            tx.execute(
                "CREATE TABLE IF NOT EXISTS alembic_version (\
                 version_num character varying(32) NOT NULL, \
                 CONSTRAINT alembic_version_pkc PRIMARY KEY (version_num))",
            )
            .await?;
            let has_trgm: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_available_extensions WHERE name = 'pg_trgm'",
            )
            .fetch_one(&mut *tx)
            .await?;
            if has_trgm > 0 {
                tx.execute("CREATE EXTENSION IF NOT EXISTS pg_trgm").await?;
            }
            tx.execute(*sql).await?;
            if has_trgm > 0 {
                tx.execute(
                    "CREATE INDEX ix_messages_content_trgm ON messages \
                     USING gin (content gin_trgm_ops)",
                )
                .await?;
            }
        } else {
            tx.execute(*sql).await?;
        }
        sqlx::query("DELETE FROM alembic_version")
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO alembic_version (version_num) VALUES ($1)")
            .bind(rev)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        info!("database migrated to revision {rev}");
    }
    Ok(())
}
