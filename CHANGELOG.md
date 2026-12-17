# Changelog

All notable changes to Cortana are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/). The version itself lives in
[`VERSION`](VERSION); see "Releases" in the README for how a release ships.

## [Unreleased]

### Added

- AI framework (`src/ai`): an OpenAI-compatible model client (LiteLLM by
  default), a tool registry with Cortana's features as tools, configurable
  loops (`ai.loops`), in-memory conversations, confirmation buttons for tools
  that change data or act outside, and limits on steps, tool calls, time and
  daily tokens. Extension points for web search, archive search and a
  scheduler, not yet implemented.
- `/ask` and `/ai status|tools|loops|session|reset`, for the paired members
  and server admins.
- Config key `ai` and environment variables `CORTANA_LLM_BASE_URL` and
  `CORTANA_LLM_API_KEY`. No schema change.

### Changed

- `/record` and `/done` share their logic with the AI tools. An error while
  redrawing the board now shows as a warning instead of "命令执行失败".

## [2.0.0] - 2026-12-17

Cortana runs on the Rust rewrite. This release is 2.0.0-rc.1 unchanged; see
that section for what changed from 1.0.0. Roll back by pinning `=1.0.0`; the
data stays compatible both ways.

## [2.0.0-rc.1] - 2026-12-16

Cortana is rewritten in Rust. Commands, the database schema, the config, the
encrypted media format and the web UI stay compatible with 1.0.0, so 1.0.0
can be rolled back to without touching data.

### Changed

- The bot is one Rust binary (twilight, sqlx, axum) on a distroless image,
  replacing Python, py-cord, aiohttp and Alembic. Migrations run inside the
  bot at startup and keep the `alembic_version` table.
- Every slash command acknowledges Discord before doing slow work, so none
  can time out.
- The web server starts before the Discord gateway; `/healthz` answers 503
  with `ready: false` until the gateway is connected.
- The daily report counts yesterday's messages from the archive (after a
  quick sync of the chat channel) instead of paging through Discord, in the
  order people first wrote, without deleted messages.
- Web UI auth: the token is sent as a Bearer header and kept in an HttpOnly
  cookie scoped to `/api`; tokens in URLs are no longer accepted.
- `GET /api/config` masks Bark device keys; saving the masked value keeps
  the stored key.
- Pins are paged, so channels with more than 50 pins archive completely.
- `PROXY` applies to Bark and media downloads only; the Discord connection
  no longer goes through it.
- Logs come from `tracing` (filter with `CORTANA_LOG`) and include how long
  each command and sync took.

### Added

- Encrypted media in the archive browser supports HTTP range requests, so
  videos seek and start playing without a full download.
- `cortana migrate`, `cortana genkey`, `cortana decrypt`, `cortana version`.
- `listen_channels` is accepted by config validation.

### Fixed

- `/sync` is limited to the paired members and server admins.
- Messages are downloaded once even when a listener and a sync see them at
  the same time.

## [1.0.0] - 2026-12-16

First versioned release. It covers everything up to and including #20, plus
the release tooling below.

### Added

- Versioned releases: `VERSION` is the single source of the version, merging a
  version bump to `main` tags `vX.Y.Z`, publishes a GitHub Release from this
  changelog and pushes `ghcr.io/charys117/cortana:X.Y.Z` (plus `X.Y`, `X`,
  `latest` and `sha-<commit>`).
- The running version and commit show up in the startup log, in `/healthz`
  (`version`, `commit`) and in the image's OCI labels.

### Fixed

- Slow slash commands (`/record`, `/chuo`, `/awake`, the `/shift` picker)
  acknowledge the interaction before their REST calls; members outside the
  config get a warning instead of an error; default avatars, attachments
  without a content type and DMs no longer raise. Presence and typing intents
  are off (#20).

### Highlights so far

- Scores, bounties and badges are stored in PostgreSQL; the legacy boards,
  bounties and badges were imported from Discord once (#18).
- `/healthz` reports the Discord gateway connection for probes and uptime
  checks; startup waits for PostgreSQL (#18).
- Message archive in PostgreSQL with real-time listeners, a daily sweep,
  content-addressed media with optional AES-256-GCM encryption, and a
  Discord-style archive browser with trigram search and date filters
  (#6-#10, #13-#15, #17).
- Config lives in PostgreSQL and is edited in the Vite + Vue 3 web UI with
  hot reload, including the daily task time (#4, #11, #12, #16).
