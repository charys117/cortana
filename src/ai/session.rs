//! Conversation memory and token accounting, both in memory for now.
//!
//! Sessions are keyed by (channel, user, loop) and expire after a quiet
//! period. Nothing here touches the database, so this release keeps the
//! schema (and rollback to 2.0.0) unchanged; keeping sessions across
//! restarts comes with the chat-history feature (see ai-framework.md).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{NaiveDate, Utc};

use super::agent::{Budget, trim_history};
use super::llm::{Message, Usage};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub channel_id: u64,
    pub user_id: u64,
    pub loop_name: String,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub messages: Vec<Message>,
    pub started: Instant,
    pub touched: Instant,
    pub runs: u32,
    pub usage: Usage,
}

#[derive(Clone, Debug, Default)]
pub struct SessionInfo {
    pub messages: usize,
    pub runs: u32,
    pub tokens: u64,
    pub age: Duration,
    pub idle: Duration,
}

pub struct Sessions {
    map: Mutex<HashMap<SessionKey, Session>>,
    busy: Mutex<HashSet<SessionKey>>,
}

/// Held while a run uses a session; a second run on the same session is
/// refused until it drops.
pub struct BusyGuard<'a> {
    sessions: &'a Sessions,
    key: SessionKey,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.sessions.busy.lock().unwrap().remove(&self.key);
    }
}

impl Sessions {
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            busy: Mutex::new(HashSet::new()),
        }
    }

    pub fn try_lock(&self, key: &SessionKey) -> Option<BusyGuard<'_>> {
        if !self.busy.lock().unwrap().insert(key.clone()) {
            return None;
        }
        Some(BusyGuard {
            sessions: self,
            key: key.clone(),
        })
    }

    /// Earlier turns of a live session (empty if none or expired).
    pub fn history(&self, key: &SessionKey, ttl: Duration) -> Vec<Message> {
        let mut map = self.map.lock().unwrap();
        map.retain(|_, s| s.touched.elapsed() < ttl);
        map.get(key).map(|s| s.messages.clone()).unwrap_or_default()
    }

    /// Append a run's messages, keeping at most `max` messages.
    pub fn append(&self, key: &SessionKey, new: Vec<Message>, usage: Usage, max: usize) {
        let now = Instant::now();
        let mut map = self.map.lock().unwrap();
        let s = map.entry(key.clone()).or_insert_with(|| Session {
            messages: Vec::new(),
            started: now,
            touched: now,
            runs: 0,
            usage: Usage::default(),
        });
        s.messages.extend(new);
        trim_history(&mut s.messages, max);
        s.touched = now;
        s.runs += 1;
        s.usage.add(usage);
    }

    /// Forget a caller's sessions in a channel; returns how many.
    pub fn reset(&self, channel_id: u64, user_id: u64) -> usize {
        let mut map = self.map.lock().unwrap();
        let before = map.len();
        map.retain(|k, _| !(k.channel_id == channel_id && k.user_id == user_id));
        before - map.len()
    }

    pub fn reset_one(&self, key: &SessionKey) {
        self.map.lock().unwrap().remove(key);
    }

    pub fn info(&self, channel_id: u64, user_id: u64, ttl: Duration) -> Vec<(String, SessionInfo)> {
        let map = self.map.lock().unwrap();
        let mut out: Vec<_> = map
            .iter()
            .filter(|(k, s)| {
                k.channel_id == channel_id && k.user_id == user_id && s.touched.elapsed() < ttl
            })
            .map(|(k, s)| {
                (
                    k.loop_name.clone(),
                    SessionInfo {
                        messages: s.messages.len(),
                        runs: s.runs,
                        tokens: s.usage.total(),
                        age: s.started.elapsed(),
                        idle: s.touched.elapsed(),
                    },
                )
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

impl Default for Sessions {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DayUsage {
    pub day: Option<NaiveDate>,
    pub runs: u64,
    pub total: Usage,
    pub by_user: HashMap<u64, Usage>,
}

/// Tokens used today (UTC) against `ai.daily_token_budget`.
pub struct Meter {
    day: Mutex<DayUsage>,
    limit: Mutex<Option<u64>>,
}

impl Meter {
    pub fn new() -> Self {
        Self {
            day: Mutex::new(DayUsage::default()),
            limit: Mutex::new(None),
        }
    }

    pub fn set_limit(&self, limit: Option<u64>) {
        *self.limit.lock().unwrap() = limit;
    }

    fn today(&self) -> std::sync::MutexGuard<'_, DayUsage> {
        let mut d = self.day.lock().unwrap();
        let today = Utc::now().date_naive();
        if d.day != Some(today) {
            *d = DayUsage {
                day: Some(today),
                ..Default::default()
            };
        }
        d
    }

    pub fn count_run(&self) {
        self.today().runs += 1;
    }

    pub fn snapshot(&self) -> DayUsage {
        self.today().clone()
    }
}

impl Default for Meter {
    fn default() -> Self {
        Self::new()
    }
}

impl Budget for Meter {
    fn remaining(&self) -> Option<u64> {
        let limit = (*self.limit.lock().unwrap())?;
        Some(limit.saturating_sub(self.today().total.total()))
    }

    fn record(&self, caller: u64, usage: Usage) {
        let mut d = self.today();
        d.total.add(usage);
        d.by_user.entry(caller).or_default().add(usage);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(user: u64) -> SessionKey {
        SessionKey {
            channel_id: 1,
            user_id: user,
            loop_name: "chat".into(),
        }
    }

    #[test]
    fn sessions_append_expire_reset() {
        let s = Sessions::new();
        let ttl = Duration::from_secs(60);
        assert!(s.history(&key(1), ttl).is_empty());
        let u = Usage {
            prompt_tokens: 3,
            completion_tokens: 1,
        };
        s.append(
            &key(1),
            vec![Message::user("a"), Message::assistant("b")],
            u,
            10,
        );
        s.append(
            &key(1),
            vec![Message::user("c"), Message::assistant("d")],
            u,
            3,
        );
        assert_eq!(
            s.history(&key(1), ttl),
            vec![Message::user("c"), Message::assistant("d")]
        );
        let info = s.info(1, 1, ttl);
        assert_eq!(info[0].1.runs, 2);
        assert_eq!(info[0].1.tokens, 8);
        assert!(s.history(&key(1), Duration::ZERO).is_empty()); // expired
        s.append(&key(2), vec![Message::user("x")], u, 10);
        assert_eq!(s.reset(1, 2), 1);
        assert_eq!(s.reset(1, 2), 0);
    }

    #[test]
    fn busy_guard() {
        let s = Sessions::new();
        let g = s.try_lock(&key(1)).unwrap();
        assert!(s.try_lock(&key(1)).is_none());
        assert!(s.try_lock(&key(2)).is_some());
        drop(g);
        assert!(s.try_lock(&key(1)).is_some());
    }

    #[test]
    fn meter_budget() {
        let m = Meter::new();
        assert_eq!(m.remaining(), None);
        m.set_limit(Some(10));
        m.record(
            5,
            Usage {
                prompt_tokens: 6,
                completion_tokens: 1,
            },
        );
        assert_eq!(m.remaining(), Some(3));
        m.record(
            5,
            Usage {
                prompt_tokens: 6,
                completion_tokens: 0,
            },
        );
        assert_eq!(m.remaining(), Some(0));
        assert_eq!(m.snapshot().by_user[&5].total(), 13);
    }
}
