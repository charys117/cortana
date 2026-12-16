# Changelog

All notable changes to Cortana are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/). The version itself lives in
[`VERSION`](VERSION); see "Releases" in the README for how a release ships.

## [Unreleased]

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
