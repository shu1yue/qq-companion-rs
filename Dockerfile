# ==========================================================
# Stage 1: Rust Release Builder
# ==========================================================
FROM rust:1-bookworm AS builder

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && echo "pub fn _dummy() {}" > src/lib.rs \
    && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
RUN touch src/lib.rs src/main.rs && cargo build --release --locked

# ==========================================================
# Stage 2: Minimal Runtime Image
# ==========================================================
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl tzdata \
    && rm -rf /var/lib/apt/lists/*

ENV TZ=Asia/Shanghai

RUN useradd -m -u 10001 companion \
    && mkdir -p /app/prompts /data \
    && chown -R companion:companion /app /data

WORKDIR /app
COPY --from=builder /build/target/release/qq-companion-rs /usr/local/bin/qq-companion-rs
COPY --chown=companion:companion prompts ./prompts

USER companion

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8080/healthz || exit 1

ENTRYPOINT ["/usr/local/bin/qq-companion-rs"]
