# ---- Build stage ----
# The pin must be >= the highest `rust-version` in the dependency tree, not just
# whatever built when this file was written. It was `1.86`, and the build failed
# outright — askama 0.15 and time 0.3 both require 1.88 — but nothing ran
# `docker build` until CI did, so the image had simply stopped being buildable.
# Raised again to 1.94 for sqlx 0.9, which CI's docker build caught.
# See `rust-version` in the workspace Cargo.toml, which is the declaration this
# tracks.
FROM rust:1.94-bookworm AS builder
WORKDIR /app

# Install sqlite3 before copying sources so code/template edits reuse this layer.
RUN apt-get update && apt-get install -y --no-install-recommends sqlite3 \
    && rm -rf /var/lib/apt/lists/*

# Pre-build workspace dependencies using manifests + dummy source targets so
# edits under crates/ do not recompile ~200+ third-party crates from scratch.
COPY Cargo.toml Cargo.lock ./
COPY crates/omnivore-core/Cargo.toml crates/omnivore-core/Cargo.toml
COPY crates/omnivore-server/Cargo.toml crates/omnivore-server/Cargo.toml
RUN mkdir -p crates/omnivore-core/src crates/omnivore-server/src \
    && touch crates/omnivore-core/src/lib.rs crates/omnivore-server/src/lib.rs \
    && printf 'fn main() {}\n' > crates/omnivore-server/src/main.rs \
    && cargo build --release --locked \
    && rm -rf crates/omnivore-core/src crates/omnivore-server/src \
        target/release/.fingerprint/omnivore-* target/release/build/omnivore-* \
        target/release/deps/libomnivore_* target/release/deps/omnivore_* \
        target/release/omnivore-dashboard

# Copy real workspace sources
COPY crates/ crates/

# sqlx verifies every query!/query_as! macro against a real database at compile
# time, so the build needs one that already has the tables. Create it from the
# same schema.sql the server applies at startup.
#
# This stage used to create an *empty* database, and the build failed with
# "no such table: projects": the tables only appeared once the server had been
# run, which cannot happen before the binary exists.
RUN sqlite3 omnivore-build.db < crates/omnivore-core/schema.sql
ENV DATABASE_URL="sqlite:omnivore-build.db?mode=rwc"

# Build release binary (strip + LTO enabled in Cargo.toml)
RUN touch crates/omnivore-core/src/lib.rs crates/omnivore-server/src/lib.rs crates/omnivore-server/src/main.rs \
    && cargo build --release --locked

# ---- Runtime stage ----
FROM debian:bookworm-slim
LABEL org.opencontainers.image.title="Omnivore" \
      org.opencontainers.image.description="Self-hosted, single-binary polyglot code coverage dashboard and read-only MCP server" \
      org.opencontainers.image.source="https://github.com/jkjamies/omnivore" \
      org.opencontainers.image.licenses="AGPL-3.0-only"

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# The server runs as this non-root user (pinned UID & GID 10001 for reproducible
# bind-mount / Kubernetes fsGroup ownership); /data is the only writable path.
# The entrypoint starts as root just to re-own /data, then drops to it.
RUN groupadd --system --gid 10001 omnivore \
    && useradd --system --uid 10001 --gid 10001 --home-dir /data --shell /usr/sbin/nologin omnivore

COPY --from=builder /app/target/release/omnivore-dashboard /usr/local/bin/
COPY --from=builder /app/crates/omnivore-server/static /opt/omnivore/static
COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/

RUN mkdir -p /data && chown omnivore:omnivore /data
VOLUME ["/data"]
WORKDIR /data
EXPOSE 3000

ENV DATABASE_URL="sqlite:/data/omnivore.db?mode=rwc"
ENV BIND_ADDR="0.0.0.0:3000"
ENV RUST_LOG="info"
ENV OMNIVORE_STATIC_DIR="/opt/omnivore/static"

# Drop privileges for healthcheck when the container runs with the default root
# entrypoint, while still working when started explicitly with `--user 10001:10001`.
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD if [ "$(id -u)" = "0" ]; then exec setpriv --reuid=omnivore --regid=omnivore --init-groups --no-new-privs -- omnivore-dashboard healthcheck; else exec omnivore-dashboard healthcheck; fi

ENTRYPOINT ["docker-entrypoint.sh"]
CMD ["omnivore-dashboard"]
