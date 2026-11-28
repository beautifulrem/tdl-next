# syntax=docker/dockerfile:1
FROM rust:1.96-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY benches ./benches

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin tdl && \
    cp /src/target/release/tdl /usr/local/bin/tdl

FROM debian:bookworm-slim

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd -g 10001 tdl && \
    useradd -u 10001 -g 10001 -m -d /home/tdl -s /usr/sbin/nologin tdl && \
    mkdir -p /data /downloads && \
    chown -R 10001:10001 /data /downloads /home/tdl

COPY --from=builder /usr/local/bin/tdl /usr/local/bin/tdl

USER 10001:10001
WORKDIR /downloads
ENV HOME=/home/tdl \
    TDL_DATA_DIR=/data \
    TDL_DISABLE_KEYRING=1

VOLUME ["/data", "/downloads"]
ENTRYPOINT ["tdl"]
CMD ["--help"]
