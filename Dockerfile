# syntax=docker/dockerfile:1
FROM rust:1.96-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663 AS builder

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

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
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
