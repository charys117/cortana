//! Interaction state (scores, bounties, badges, key/value) in PostgreSQL.

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgPool};

pub const BOUNTY_OPEN: &str = "open";
pub const BOUNTY_DONE: &str = "done";

pub async fn get_state(pool: &PgPool, key: &str) -> Result<Option<Value>> {
    Ok(
        sqlx::query_scalar("SELECT value FROM bot_state WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn set_state(pool: &PgPool, key: &str, value: &Value) -> Result<()> {
    sqlx::query(
        "INSERT INTO bot_state (key, value) VALUES ($1, $2) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated_at = now()",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
pub async fn get_score(pool: &PgPool, owner: &str) -> Result<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT amount FROM scores WHERE owner = $1")
            .bind(owner)
            .fetch_optional(pool)
            .await?,
    )
}

/// What caused a score change (score_events.source and friends).
pub struct ScoreChange<'a> {
    pub description: Option<&'a str>,
    pub source: &'a str,
    pub actor_id: Option<i64>,
    pub bounty_number: Option<i32>,
}

/// Atomically add `delta` to a board (starting from 0) and log the change.
/// Returns the new amount.
pub async fn add_score(
    pool: &PgPool,
    owner: &str,
    delta: i64,
    change: ScoreChange<'_>,
) -> Result<i64> {
    let mut tx = pool.begin().await?;
    let amount: i64 = sqlx::query_scalar(
        "INSERT INTO scores (owner, amount) VALUES ($1, $2) \
         ON CONFLICT (owner) DO UPDATE SET amount = scores.amount + $2, updated_at = now() \
         RETURNING amount",
    )
    .bind(owner)
    .bind(delta)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO score_events (owner, delta, amount_after, description, source, actor_id, bounty_number) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(owner)
    .bind(delta)
    .bind(amount)
    .bind(change.description)
    .bind(change.source)
    .bind(change.actor_id)
    .bind(change.bounty_number)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(amount)
}

#[derive(Clone, Debug, FromRow)]
#[allow(dead_code)] // full row; not every column is shown
pub struct Bounty {
    pub number: i32,
    pub owner: Option<String>,
    pub author_id: Option<i64>,
    pub author_name: Option<String>,
    pub kind: String,
    pub content: String,
    pub reward: i32,
    pub time_text: Option<String>,
    pub status: String,
    pub channel_id: Option<i64>,
    pub message_id: Option<i64>,
    pub completed_by: Option<i64>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

pub struct NewBounty<'a> {
    pub owner: &'a str,
    pub author_id: i64,
    pub author_name: &'a str,
    pub kind: &'a str,
    pub content: &'a str,
    pub reward: i32,
    pub time_text: Option<&'a str>,
}

/// Insert a bounty under the next free number; a racing insert retries once.
pub async fn create_bounty(pool: &PgPool, b: &NewBounty<'_>) -> Result<Bounty> {
    for _ in 0..2 {
        let row: Option<Bounty> = sqlx::query_as(
            "INSERT INTO bounties (number, status, owner, author_id, author_name, kind, content, reward, time_text) \
             SELECT coalesce(max(number), 0) + 1, $1, $2, $3, $4, $5, $6, $7, $8 FROM bounties \
             ON CONFLICT (number) DO NOTHING RETURNING *",
        )
        .bind(BOUNTY_OPEN)
        .bind(b.owner)
        .bind(b.author_id)
        .bind(b.author_name)
        .bind(b.kind)
        .bind(b.content)
        .bind(b.reward)
        .bind(b.time_text)
        .fetch_optional(pool)
        .await?;
        if let Some(row) = row {
            return Ok(row);
        }
    }
    bail!("could not allocate a bounty number")
}

pub async fn get_bounty(pool: &PgPool, number: i32) -> Result<Option<Bounty>> {
    Ok(sqlx::query_as("SELECT * FROM bounties WHERE number = $1")
        .bind(number)
        .fetch_optional(pool)
        .await?)
}

pub async fn set_bounty_message(
    pool: &PgPool,
    number: i32,
    channel_id: i64,
    message_id: i64,
) -> Result<()> {
    sqlx::query("UPDATE bounties SET channel_id = $2, message_id = $3 WHERE number = $1")
        .bind(number)
        .bind(channel_id)
        .bind(message_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Mark an open bounty done; `None` when missing or already completed, so a
/// double /done pays out once.
pub async fn complete_bounty(
    pool: &PgPool,
    number: i32,
    completed_by: i64,
) -> Result<Option<Bounty>> {
    Ok(sqlx::query_as(
        "UPDATE bounties SET status = $2, completed_by = $3, completed_at = now() \
         WHERE number = $1 AND status = $4 RETURNING *",
    )
    .bind(number)
    .bind(BOUNTY_DONE)
    .bind(completed_by)
    .bind(BOUNTY_OPEN)
    .fetch_optional(pool)
    .await?)
}

#[derive(Clone, Debug, FromRow)]
#[allow(dead_code)] // full row; not every column is shown
pub struct Badge {
    pub id: i64,
    pub owner_id: i64,
    pub emoji: Option<String>,
    pub label: String,
    pub description: Option<String>,
    pub color: Option<i32>,
    pub awarded_by: Option<i64>,
    pub awarded_at: DateTime<Utc>,
}

pub struct NewBadge<'a> {
    pub owner_id: i64,
    pub emoji: Option<&'a str>,
    pub label: &'a str,
    pub description: &'a str,
    pub color: Option<i32>,
    pub awarded_by: i64,
}

pub async fn add_badge(pool: &PgPool, b: &NewBadge<'_>) -> Result<Badge> {
    Ok(sqlx::query_as(
        "INSERT INTO badges (owner_id, emoji, label, description, color, awarded_by) \
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING *",
    )
    .bind(b.owner_id)
    .bind(b.emoji)
    .bind(b.label)
    .bind(b.description)
    .bind(b.color)
    .bind(b.awarded_by)
    .fetch_one(pool)
    .await?)
}

pub async fn list_badges(pool: &PgPool, owner_id: i64) -> Result<Vec<Badge>> {
    Ok(
        sqlx::query_as("SELECT * FROM badges WHERE owner_id = $1 ORDER BY id")
            .bind(owner_id)
            .fetch_all(pool)
            .await?,
    )
}

/// Every board's current amount (AI `get_scores`).
pub async fn list_scores(pool: &PgPool) -> Result<Vec<(String, i64)>> {
    Ok(
        sqlx::query_as("SELECT owner, amount FROM scores ORDER BY owner")
            .fetch_all(pool)
            .await?,
    )
}

/// Bounties newest first, optionally by status (AI `list_bounties`).
pub async fn list_bounties(pool: &PgPool, status: Option<&str>, limit: i64) -> Result<Vec<Bounty>> {
    Ok(sqlx::query_as(
        "SELECT * FROM bounties WHERE ($1::text IS NULL OR status = $1) \
         ORDER BY number DESC LIMIT $2",
    )
    .bind(status)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// Messages per author in a channel between two snowflakes (#19: the daily
/// report reads the archive instead of paging Discord history). Authors are
/// ordered by their first message, as the 1.x report was.
pub async fn message_counts(
    pool: &PgPool,
    channel_id: i64,
    from_id: i64,
    to_id: i64,
    exclude_author: i64,
) -> Result<Vec<(i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT author_id, count(*) FROM messages WHERE channel_id = $1 AND id >= $2 AND id < $3 \
         AND author_id <> $4 AND deleted_at IS NULL GROUP BY author_id ORDER BY min(id)",
    )
    .bind(channel_id)
    .bind(from_id)
    .bind(to_id)
    .bind(exclude_author)
    .fetch_all(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdb::TestDb;
    use serde_json::json;

    #[tokio::test]
    async fn state_roundtrip() {
        let Some(db) = TestDb::new().await else {
            return;
        };
        let pool = &db.pool;
        assert_eq!(get_state(pool, "k").await.unwrap(), None);
        set_state(pool, "k", &json!([1, 2])).await.unwrap();
        set_state(pool, "k", &json!([3])).await.unwrap();
        assert_eq!(get_state(pool, "k").await.unwrap(), Some(json!([3])));

        let change = |d| ScoreChange {
            description: Some(d),
            source: "record",
            actor_id: Some(7),
            bounty_number: None,
        };
        assert_eq!(add_score(pool, "max", 5, change("a")).await.unwrap(), 5);
        assert_eq!(add_score(pool, "max", -2, change("b")).await.unwrap(), 3);
        assert_eq!(get_score(pool, "max").await.unwrap(), Some(3));
        assert_eq!(get_score(pool, "nobody").await.unwrap(), None);

        let new = NewBounty {
            owner: "max",
            author_id: 7,
            author_name: "Max",
            kind: "普通悬赏",
            content: "洗碗",
            reward: 3,
            time_text: None,
        };
        let a = create_bounty(pool, &new).await.unwrap();
        let b = create_bounty(pool, &new).await.unwrap();
        assert_eq!(b.number, a.number + 1);
        assert_eq!(a.status, BOUNTY_OPEN);
        set_bounty_message(pool, a.number, 10, 11).await.unwrap();
        let done = complete_bounty(pool, a.number, 8).await.unwrap().unwrap();
        assert_eq!(
            (done.status.as_str(), done.message_id, done.completed_by),
            (BOUNTY_DONE, Some(11), Some(8))
        );
        assert!(
            complete_bounty(pool, a.number, 8).await.unwrap().is_none(),
            "second completion"
        );
        assert!(get_bounty(pool, 999).await.unwrap().is_none());
        let open: Vec<i32> = list_bounties(pool, Some(BOUNTY_OPEN), 10)
            .await
            .unwrap()
            .iter()
            .map(|b| b.number)
            .collect();
        assert_eq!(open, [b.number]);
        assert_eq!(
            list_bounties(pool, None, 1).await.unwrap()[0].number,
            b.number
        );
        assert_eq!(list_scores(pool).await.unwrap(), [("max".to_string(), 3)]);

        let badge = NewBadge {
            owner_id: 9,
            emoji: Some("🏅"),
            label: "L",
            description: "d",
            color: Some(5),
            awarded_by: 7,
        };
        add_badge(pool, &badge).await.unwrap();
        add_badge(
            pool,
            &NewBadge {
                label: "M",
                ..badge
            },
        )
        .await
        .unwrap();
        let labels: Vec<String> = list_badges(pool, 9)
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.label)
            .collect();
        assert_eq!(labels, ["L", "M"]);
        db.drop().await;
    }
}
