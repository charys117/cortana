# Web UI (Vite + Vue 3) -> /web/dist
FROM node:22-alpine AS web

WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

# Bot (Rust) -> /build/target/release/cortana
FROM rust:1.97-slim-trixie AS build

WORKDIR /build

# Dependencies first, so a source change doesn't rebuild them. VERSION is a
# placeholder here: build.rs reads it, and the real one would invalidate
# this layer on every release.
COPY Cargo.toml Cargo.lock build.rs ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && echo 0.0.0 > VERSION \
    && cargo build --release --locked \
    && rm -rf src target/release/cortana target/release/deps/cortana-* \
       target/release/.fingerprint/cortana-*

COPY VERSION ./
COPY migrations/ migrations/
COPY src/ src/
RUN cargo build --release --locked

# Runtime: glibc + CA certificates, no shell
FROM gcr.io/distroless/cc-debian13 AS runner

WORKDIR /app
COPY --from=build /build/target/release/cortana /app/cortana
COPY --from=web /web/dist/ web/dist/
COPY src/assets/ src/assets/
COPY VERSION ./

# Set by the release workflow from the git tag and commit; shown in the
# startup log and in /healthz
ARG CORTANA_VERSION=""
ARG CORTANA_COMMIT=""
ENV CORTANA_VERSION=${CORTANA_VERSION} \
    CORTANA_COMMIT=${CORTANA_COMMIT}

# Web UI, archive API and /healthz
EXPOSE 8080

# Waits for PostgreSQL, applies migrations, then starts the bot
ENTRYPOINT ["/app/cortana"]
