# Description

A chat assistant for discord, written in Rust (twilight for Discord, sqlx for
PostgreSQL, axum for the web UI and archive API). Version 2.0.0 replaced the
Python implementation with the same commands, database and config.

# Configuration

The live config is stored in PostgreSQL (`bot_config` table) and edited through
the built-in web UI. On first boot against an empty database, the bot seeds the
table from the yaml file at `CORTANA_CONFIG` — copy `config.example.yml` to
`config.yml` and fill in your values for that one boot; afterwards the file is
no longer read. `config.yml` is gitignored and must never be committed —
secrets stay in environment variables.

The bot migrates the database schema itself at startup (SQL files in
`migrations/`, tracked in the `alembic_version` table so the schema stays
compatible with the 1.x Python releases). `cortana migrate` applies them
without starting the bot.

# Message Archive

Messages, edits, deletions, reactions and pins are archived to PostgreSQL in
real time via gateway listeners, with a daily incremental sweep as a safety
net. Attachment binaries are stored content-addressed (sha256) under
`archive.media_root` — mount persistent storage there. `/sync` runs a manual
sweep; `/sync full:true` backfills the entire history.

When `ARCHIVE_MEDIA_KEY` is set, media files are encrypted at rest with
AES-256-GCM (`*.enc`, see `src/mediacrypto.rs`; the file format is unchanged
from 1.x); without it they are stored in plaintext. Generate a key with
`cortana genkey`, decrypt a file with `cortana decrypt <file.enc> [out]`. The
archive browser streams encrypted media with HTTP range requests, so videos
seek without downloading the whole file. **Losing the key means losing
every encrypted file** — keep a copy of it outside the cluster.

# Scores, Bounties and Badges

`/record`, `/bonus` + `/done` and `/award` keep their state in PostgreSQL
(`scores` + `score_events`, `bounties`, `badges`); the board, bounty and badge
messages in Discord are drawn from those tables, and the ids of the drawn
messages live in `bot_state`. On the first start after migration 003 the bot
imports the existing boards, embed bounties and badges from the Discord
channels once (marker `legacy_import_v1` in `bot_state`). These commands need
`DATABASE_URL`.

Slow commands answer Discord at once ("thinking") and finish afterwards, so
no command times out. `/sync` is limited to the paired members and server
admins (Manage Server).

# AI

`/ask prompt [loop] [new]` asks Cortana through a language model that can
call Cortana's own features as tools. `/ai status|tools|loops|session|reset`
shows (privately) whether AI is set up, the tools, the loops, and your
conversation in the channel, or clears it. Only the paired members and
server admins may use either.

- **Model**: any OpenAI-compatible Chat Completions endpoint, by default the
  in-cluster LiteLLM (`CORTANA_LLM_BASE_URL`, key in `CORTANA_LLM_API_KEY`,
  model name in `ai.model`).
- **Loops** (`ai.loops`): a named recipe of system prompt, tool selection
  (`*` = all, `read` = read-only tools, or names), model, step and tool-call
  limits, timeout and whether it remembers the conversation. Built in:
  `chat` (multi-step, all tools) and `quick` (one call, no tools, no memory).
- **Tools** (`src/ai/tools.rs`): read tools run freely; tools that change
  Cortana's data (`record_score`, `complete_bounty`) or act outside it
  (`poke_partner`, `shift_persona`) post 确认/取消 buttons that only the asker
  can press, and run only on 确认. Runs nobody watches can only read.
- **Limits**: steps, tool calls, whole-run and per-tool timeouts, and a daily
  token budget shared by everyone (`ai.daily_token_budget`).
- **Memory**: conversations live in memory per channel, user and loop, expire
  after `ai.session_ttl_minutes` and are lost on restart.

Planned features plug in through `src/ai/ext.rs` (web search, archive
search, a scheduler that posts to a channel).

# Health

`GET /healthz` (no token needed) answers 200 while the bot is connected to the
Discord gateway and 503 once it has been ready-less or disconnected for longer
than `CORTANA_HEALTH_GRACE_SECONDS` (default 300). Use it for Kubernetes
startup/liveness probes and uptime checks; `/` only proves the web server runs.
The web server starts before the gateway, so `/healthz` answers 503 with
`ready: false` until the bot has connected.

# Web Config UI

The bot serves a config editor (default `http://<host>:8080`) once it is ready:

- pick server emojis visually (loaded live from the guild) for the emoji map
  and the score boards
- edit boards with a live message preview, personas, awards, bark
  notifications and archive rules
- saving writes the config to PostgreSQL and hot-applies it — no restart
  needed; that includes `daily.time` (the daily task reschedules itself)

All timestamps are stored and scheduled in UTC (there is no timezone config);
the web UI renders times in the browser's timezone.

With `CORTANA_WEB_TOKEN` set, the UI asks for the token once; the API answers
`Authorization: Bearer <token>` and sets an HttpOnly cookie (scoped to `/api`)
so media and later requests need no token in the URL. `GET /api/config` masks
the Bark device keys; saving the masked value keeps the stored one.

The frontend is a Vue 3 + Element Plus app in `web/`, served as static files
by the bot. The Docker build compiles it automatically; for a local
(non-Docker) run, build it once first:

```
cd web && npm install && npm run build   # outputs to web/dist/
```

For frontend development, `cd web && npm run dev` starts Vite on port 5173
with `/api` proxied to a locally running bot on port 8080.

# Environment Variables

- `DISCORD_BOT_TOKEN` — Discord bot token (required)
- `CORTANA_WEB_TOKEN` — access token for the web UI; strongly recommended
  whenever the port is reachable beyond localhost
- `CORTANA_WEB_HOST` / `CORTANA_WEB_PORT` — bind address, default `0.0.0.0:8080`
- `CORTANA_WEB_ENABLED` — set `0` to disable the web UI
- `CORTANA_CONFIG` — path to the first-boot seed config, default `./config.yml`
- `DATABASE_URL` — PostgreSQL connection string (required), e.g.
  `postgresql://cortana:...@postgres:5432/cortana`
- `ARCHIVE_MEDIA_KEY` — base64 32-byte key enabling media encryption at rest;
  strongly recommended
- `CORTANA_DB_WAIT_SECONDS` — how long startup waits for PostgreSQL to accept
  connections, default 300
- `CORTANA_HEALTH_GRACE_SECONDS` — gateway outage tolerated by `/healthz`,
  default 300
- `PROXY` — optional HTTP proxy for Bark and media downloads (since 2.0.0 the
  Discord connection itself does not use it)
- `CORTANA_LOG` — log filter (`tracing` env-filter syntax), default
  `info,sqlx=warn,twilight_gateway=info,twilight_http=warn`
- `CORTANA_ASSETS` / `CORTANA_STATIC_DIR` — persona avatars and the built web
  UI, default `src/assets` and `web/dist` (relative to the working directory)
- `CORTANA_LLM_BASE_URL` — OpenAI-compatible API base for `/ask`, default
  `http://litellm.litellm.svc.cluster.local/v1`
- `CORTANA_LLM_API_KEY` — API key for it (a LiteLLM virtual key); AI stays off
  without it
- `CORTANA_VERSION` / `CORTANA_COMMIT` — baked into release images by the
  build; a local run reports `<VERSION>+local`

# Development

CI (`.github/workflows/ci.yml`) gates every PR on lint, tests and a Docker
build. Run the same checks locally:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
# database and web API tests run only against a disposable database
# (each test makes and drops its own schema):
TEST_DATABASE_URL=postgresql://postgres@localhost/cortana_test cargo test
```

Images are built and pushed to GHCR only by `release.yml`, when `VERSION`
changes on `main` (see Releases below).

# Releases

Cortana uses [Semantic Versioning](https://semver.org/). The version lives in
[`VERSION`](VERSION) and nowhere else; [`CHANGELOG.md`](CHANGELOG.md) holds one
section per version.

To ship a change, bump `VERSION` and move its `[Unreleased]` notes into a new
`## [X.Y.Z] - YYYY-MM-DD` section, in the same PR or a follow-up. When that
reaches `main`, `.github/workflows/release.yml` pushes
`ghcr.io/charys117/cortana:X.Y.Z` (plus `X.Y`, `X`, `latest` and
`sha-<commit>`), then tags `vX.Y.Z` and publishes a GitHub Release with that
changelog section. Merges without a version bump build nothing. A pre-release
version such as `2.0.0-rc.1` is published under its own tag only, as a GitHub
pre-release, and is never picked up by the cluster.

- **patch** (`1.0.1`): fixes, no behaviour change anyone needs to know about
- **minor** (`1.1.0`): new commands or features, compatible config and data
- **major** (`2.0.0`): breaking changes to commands, config, data or the
  runtime (the Rust rewrite shipped as 2.0.0)

The cluster's Flux `ImagePolicy` follows the newest stable semver tag. The
running version and commit appear in the startup log and in `/healthz`.
`scripts/release.py check` (run by CI) rejects an invalid `VERSION`, a missing
changelog section, or a version lower than the newest release.
