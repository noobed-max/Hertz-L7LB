# Pingora benchmark proxy — multi-stage Docker build
# rust:1.87-bookworm satisfies pingora 0.8.0's MSRV of Rust 1.84
FROM rust:1.87-bookworm AS builder

# Install build deps that pingora-core 0.8.0 needs
# libzstd-dev  — required by the zstd crate used in pingora-core 0.8.0
# cmake / libclang-dev / pkg-config / libssl-dev / perl / make — as before
RUN apt-get update && apt-get install -y --no-install-recommends \
    cmake libclang-dev pkg-config libssl-dev perl make libzstd-dev && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY Cargo.toml ./
COPY src/ ./src/
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/pingora-bench-proxy /usr/local/bin/pingora-bench-proxy

EXPOSE 6188
ENTRYPOINT ["pingora-bench-proxy"]
