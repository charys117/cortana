//! Extension points for the features planned next. Nothing here is wired
//! up yet; each feature is "implement the trait, register a tool, add a
//! loop in config".
//!
//! - **Retrieval** (web or document search): implement [`Retriever`], wrap
//!   it in a Read tool `search_web` that returns `Vec<Doc>` as JSON.
//! - **Chat history**: implement [`HistorySearch`] over the archive tables
//!   (Postgres full-text or pg_trgm; embeddings later), wrap it in a Read
//!   tool `search_history`. Only channels the caller can see, and never
//!   channels in `archive.exclude`.
//! - **Scheduler**: store [`ScheduledJob`]s through a [`JobStore`], run a
//!   tokio task that wakes at `next_run`, calls `ai::ask` with
//!   `agent::Quiet` hooks (so write and act tools are always refused) and
//!   posts the reply to `channel`.
#![allow(dead_code)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::BoxFut;
use anyhow::Result;

/// One search result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Doc {
    pub title: String,
    pub url: Option<String>,
    pub snippet: String,
}

/// Web or document search.
pub trait Retriever: Send + Sync {
    fn search<'a>(&'a self, query: &'a str, limit: usize) -> BoxFut<'a, Result<Vec<Doc>>>;
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HistoryQuery {
    pub text: String,
    pub channel: Option<String>,
    pub author: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryHit {
    pub message_id: u64,
    pub channel: String,
    pub author: String,
    pub time: DateTime<Utc>,
    pub content: String,
    pub link: String,
}

/// Search over archived Discord messages.
pub trait HistorySearch: Send + Sync {
    fn search<'a>(&'a self, q: &'a HistoryQuery) -> BoxFut<'a, Result<Vec<HistoryHit>>>;
}

/// When a job runs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Schedule {
    Once {
        at: DateTime<Utc>,
    },
    /// every day at HH:MM in `ai.timezone` (planned)
    Daily {
        hour: u32,
        minute: u32,
    },
    Cron {
        expr: String,
    },
}

/// A prompt to run on a schedule and post to a channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScheduledJob {
    pub id: i64,
    pub name: String,
    pub schedule: Schedule,
    pub loop_name: String,
    pub prompt: String,
    /// channel name, as in `channels`
    pub channel: String,
    /// whose permissions and session the run uses
    pub run_as: u64,
    pub enabled: bool,
    pub next_run: Option<DateTime<Utc>>,
}

/// Where jobs live (Postgres once migration 004 lands).
pub trait JobStore: Send + Sync {
    fn list(&self) -> BoxFut<'_, Result<Vec<ScheduledJob>>>;
    fn save<'a>(&'a self, job: &'a ScheduledJob) -> BoxFut<'a, Result<i64>>;
    fn delete(&self, id: i64) -> BoxFut<'_, Result<bool>>;
}
