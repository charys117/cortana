//! The daily task: persona shift, yesterday's report and the archive sweep.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta, Utc};
use serde_json::json;

use super::Bot;
use super::msg::Embed;
use crate::archive::ChannelRow;
use crate::config::{truthy, value_text};
use crate::state;
use crate::util::time_snowflake;

/// Next run at `hh:mm` UTC strictly after `now`.
pub fn next_run(now: DateTime<Utc>, (h, m): (u32, u32)) -> DateTime<Utc> {
    let at = NaiveTime::from_hms_opt(h.min(23), m.min(59), 0).unwrap_or_default();
    let today = now.date_naive().and_time(at).and_utc();
    if today > now {
        today
    } else {
        today + TimeDelta::days(1)
    }
}

/// Run `daily` every day at the configured time; a config change re-arms it.
pub async fn scheduler(bot: Arc<Bot>) {
    let mut time = bot.daily_time.subscribe();
    loop {
        let at = next_run(Utc::now(), *time.borrow_and_update());
        let wait = (at - Utc::now()).to_std().unwrap_or(Duration::ZERO);
        tracing::info!(at = %at.to_rfc3339(), "daily task scheduled");
        tokio::select! {
            _ = tokio::time::sleep(wait) => {
                if bot.health.ready.load(std::sync::atomic::Ordering::Relaxed) {
                    let started = std::time::Instant::now();
                    if let Err(e) = run(&bot).await {
                        tracing::error!("daily task failed: {e:#}");
                        if let Some(ch) = daily_channel(&bot) {
                            let _ = bot.warn_channel(ch, &format!("每日任务失败: {e}")).await;
                        }
                    }
                    tracing::info!(ms = started.elapsed().as_millis() as u64, "daily task done");
                } else {
                    tracing::warn!("daily task skipped: gateway not ready");
                }
            }
            changed = time.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

fn daily_channel(
    bot: &Bot,
) -> Option<twilight_model::id::Id<twilight_model::id::marker::ChannelMarker>> {
    let name = bot.cfg().at(&["daily", "channel"]).map(value_text)?;
    bot.channel_named(&name)
}

/// Report text from per-author counts (first-message order).
pub fn report_text(counts: &[(i64, i64)]) -> String {
    let mut lines = vec!["昨日消息数:".to_string()];
    lines.extend(counts.iter().map(|(id, n)| format!("<@{id}>: {n}")));
    lines.push(format!(
        "共计{}条消息",
        counts.iter().map(|c| c.1).sum::<i64>()
    ));
    lines.join("\n")
}

/// Yesterday's (UTC) message counts in #chat, read from the archive.
pub async fn daily_report(bot: &Bot, date: NaiveDate) -> Result<serde_json::Value> {
    let chat = bot.channel_named("chat").context("找不到#chat频道")?;
    // catch up on anything missed while disconnected before counting
    if let Some(ch) = bot
        .cache
        .channel(chat)
        .map(|c| ChannelRow::from_channel(&c))
        && let Err(e) = bot.sync_channel(&ch, false).await
    {
        tracing::warn!("daily report catch-up failed: {e:#}");
    }
    let start = date.and_time(NaiveTime::MIN).and_utc();
    let me = bot.me().map(|m| m.get() as i64).unwrap_or(0);
    let counts = state::message_counts(
        &bot.pool,
        chat.get() as i64,
        time_snowflake(start),
        time_snowflake(start + TimeDelta::days(1)),
        me,
    )
    .await?;
    Ok(Embed::new()
        .title("**Daily Report**")
        .desc(report_text(&counts))
        .json())
}

pub async fn run(bot: &Arc<Bot>) -> Result<()> {
    let channel = daily_channel(bot).context("找不到每日任务频道")?;
    let (offline, offline_file) = bot.persona_card("offline")?;
    bot.random_shift().await?;
    let (online, online_file) = bot.persona_card("online")?;
    let report = daily_report(bot, Utc::now().date_naive() - TimeDelta::days(1)).await?;
    bot.send_files(
        channel,
        json!({"embeds": [offline, online, report]}),
        &[offline_file, online_file],
    )
    .await?;
    match bot.sync_all(false).await {
        Ok(stats) => {
            let notify = bot
                .cfg()
                .at(&["daily", "archive_notify"])
                .is_none_or(truthy);
            if notify {
                let mut text = format!(
                    "归档完成:新消息 {},附件下载 {}",
                    stats.new, stats.downloaded
                );
                if stats.failed > 0 {
                    text += &format!(",下载失败 {}", stats.failed);
                }
                bot.send_embed(channel, Embed::new().desc(text).json())
                    .await?;
            }
        }
        Err(e) => {
            tracing::error!("daily archive failed: {e:#}");
            bot.warn_channel(channel, &format!("每日归档失败: {e}"))
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule() {
        let now = "2026-12-16T10:30:00Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(
            next_run(now, (11, 0)).to_rfc3339(),
            "2026-12-16T11:00:00+00:00"
        );
        assert_eq!(
            next_run(now, (10, 30)).to_rfc3339(),
            "2026-12-17T10:30:00+00:00"
        );
        assert_eq!(
            next_run(now, (0, 0)).to_rfc3339(),
            "2026-12-17T00:00:00+00:00"
        );
    }

    #[test]
    fn report() {
        assert_eq!(report_text(&[]), "昨日消息数:\n共计0条消息");
        assert_eq!(
            report_text(&[(5, 2), (3, 1)]),
            "昨日消息数:\n<@5>: 2\n<@3>: 1\n共计3条消息"
        );
    }
}
