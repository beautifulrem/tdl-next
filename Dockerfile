# syntax=docker/dockerfile:1
FROM rust:1.96-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# `tdln skill` prints the guide of the agent skill, which is compiled in.
COPY skills ./skills

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin tdln && \
    cp /src/target/release/tdln /usr/local/bin/tdln

FROM debian:bookworm-slim

RUN apt-get update && \
    apt-get install -y --no-install-recommends 'ca-certificates=20250419~deb12u*' && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd -g 10001 tdln && \
    useradd -u 10001 -g 10001 -m -d /home/tdln -s /usr/sbin/nologin tdln && \
    mkdir -p /data /downloads && \
    chown -R 10001:10001 /data /downloads /home/tdln

COPY --from=builder --chmod=0755 /usr/local/bin/tdln /usr/local/bin/tdln

USER 10001:10001
WORKDIR /downloads
ENV HOME=/home/tdln \
    TDLN_DATA_DIR=/data \
    TDLN_DISABLE_KEYRING=1 \
    TDLN_INSTALL_CHANNEL=docker

VOLUME ["/data", "/downloads"]
ENTRYPOINT ["tdln"]
CMD ["--help"]
