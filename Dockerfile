# Multi-stage Docker build for 24/7 headless Linux/VPS/Raspberry Pi deployment
FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked --bin tiktok-streak

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    chromium \
    tini \
    ca-certificates \
    tzdata \
    fonts-noto-color-emoji \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 -s /usr/sbin/nologin tiktok \
    && mkdir -p /data \
    && chown tiktok:tiktok /data

COPY --from=builder /src/target/release/tiktok-streak /usr/local/bin/tiktok-streak
COPY LICENSE /usr/share/doc/tiktok-streak/LICENSE

ENV CHROME_BIN=/usr/bin/chromium \
    TIKTOK_STREAK_NO_SANDBOX=1 \
    HOME=/tmp \
    TZ=UTC

USER tiktok
WORKDIR /data
VOLUME ["/data"]

ENTRYPOINT ["/usr/bin/tini", "--", "tiktok-streak", "--dir", "/data"]
CMD ["daemon", "--log-file", "/data/last-run.log"]
