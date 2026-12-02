# syntax=docker/dockerfile:1

# `builder` compiles from source. Release CI sets BINARY_SOURCE=prebuilt to package the musl
# binaries it already built at dist/docker/<arch>/miserable-proxy, skipping Rust under QEMU.
ARG BINARY_SOURCE=builder

# Build a static musl binary with the Rune Web UI embedded. Alpine's toolchain already targets
# musl, so the resulting binary runs on any Linux base image without a glibc version floor.
FROM rust:1-alpine AS builder
RUN apk add --no-cache build-base musl-dev pkgconf ca-certificates
WORKDIR /src
COPY . .
# web-dist/ may already be populated by the release workflow; otherwise build it here.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    if [ ! -f web-dist/app_bg.wasm ]; then \
        rustup target add wasm32-unknown-unknown \
        && cargo install wasm-bindgen-cli --version 0.2.129 --locked \
        && ./scripts/build-web-ui.sh --out web-dist --locked; \
    fi \
    && cargo build --release --locked --features require-embedded-ui

FROM scratch AS prebuilt
ARG TARGETARCH
COPY --chmod=0755 dist/docker/${TARGETARCH}/miserable-proxy /src/target/release/miserable-proxy

FROM ${BINARY_SOURCE} AS binary

FROM alpine:3.21
RUN apk add --no-cache ca-certificates \
    && adduser -D -H -u 10001 -s /sbin/nologin proxy \
    && mkdir -p /data \
    && chown proxy:proxy /data
COPY --from=binary /src/target/release/miserable-proxy /usr/local/bin/miserable-proxy

# Binding to 0.0.0.0 requires MISERABLE_PROXY_API_KEY (the server refuses unauthenticated
# non-loopback binds); set it with `-e` or a Compose environment entry.
ENV MISERABLE_PROXY_HOME=/data \
    MISERABLE_PROXY_HOST=0.0.0.0 \
    MISERABLE_PROXY_PORT=8787

USER 10001:10001
VOLUME ["/data"]
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD wget -q --spider http://127.0.0.1:8787/health || exit 1

ENTRYPOINT ["miserable-proxy"]
CMD ["serve"]
