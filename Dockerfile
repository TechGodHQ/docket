# syntax=docker/dockerfile:1

# Source-only container packaging for docket-http (DOCKET-7).
# Nothing here deploys, publishes or pushes to a registry.

FROM rust:1-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release -p docket-cli --bin docket-http

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 --shell /usr/sbin/nologin docket \
    && install -d -o docket -g docket /data

COPY --from=builder /build/target/release/docket-http /usr/local/bin/docket-http

ENV DOCKET_DATA_DIR=/data \
    DOCKET_HTTP_HOST=0.0.0.0

EXPOSE 8951
USER docket

HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8951/docket || exit 1

ENTRYPOINT ["docket-http"]
