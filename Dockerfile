# syntax=docker/dockerfile:1.7
FROM rust:1.93-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config build-essential && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY migrations ./migrations
COPY web ./web
RUN cargo build --release --locked --bin powerd --bin sim-gateway

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl tini \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /app --shell /usr/sbin/nologin powerd \
    && mkdir -p /app /data/artifacts \
    && chown -R powerd:powerd /app /data
WORKDIR /app
COPY --from=builder /src/target/release/powerd /usr/local/bin/powerd
COPY --from=builder /src/target/release/sim-gateway /usr/local/bin/sim-gateway
COPY --from=builder /src/web /app/web
USER powerd
ENV WEB_DIR=/app/web \
    ARTIFACT_DIR=/data/artifacts \
    BIND_ADDR=0.0.0.0:8080
EXPOSE 8080
HEALTHCHECK --interval=15s --timeout=4s --start-period=20s --retries=5 CMD curl -fsS http://127.0.0.1:8080/healthz || exit 1
ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["powerd"]
