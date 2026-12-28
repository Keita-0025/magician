# syntax=docker/dockerfile:1

# Build from repository root:
#   docker build -f backend/Dockerfile -t magician-backend .

FROM rust:1-slim-bookworm AS builder

WORKDIR /app

# Copy SQL migrations so sqlx::migrate!("../migrations") embeds them at compile time.
COPY migrations ./migrations

# Pre-build dependencies for fast incremental builds.
COPY backend/Cargo.toml backend/Cargo.lock ./backend/
RUN mkdir -p backend/src && \
    echo "pub fn _dummy() {}" > backend/src/lib.rs && \
    echo "fn main() {}" > backend/src/main.rs && \
    cd backend && cargo build --release --locked && \
    rm -rf src

# Build the real application binary.
COPY backend/src ./backend/src
WORKDIR /app/backend
RUN touch src/lib.rs src/main.rs && \
    cargo build --release --locked

FROM debian:bookworm-slim AS runtime

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates ffmpeg && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin magician

COPY --from=builder /app/backend/target/release/magician-backend /usr/local/bin/magician-backend

USER magician

ENV PORT=8080
ENV RUST_LOG=magician_backend=info,tower_http=info
ENV LOG_FORMAT=json

EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/magician-backend"]
