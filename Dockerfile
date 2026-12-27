FROM rust:1.100.1-bookworm AS base
WORKDIR /src
ENV CARGO_BUILD_JOBS=2

FROM base AS web-build
RUN rustup target add wasm32-unknown-unknown
RUN cargo install --locked --version 0.2.130 wasm-bindgen-cli
COPY ui ./ui
COPY scripts/build-web.sh ./scripts/build-web.sh
RUN --mount=type=cache,target=/src/ui/target --mount=type=cache,target=/usr/local/cargo/registry sh scripts/build-web.sh

FROM base AS core-build
COPY Cargo.toml Cargo.lock ./
COPY ui/Cargo.toml ui/Cargo.toml
COPY ui/src/lib.rs ui/src/lib.rs
COPY ui/assets/index.html ui/assets/bootstrap.js ui/assets/
COPY resources ./resources
COPY src ./src
RUN --mount=type=cache,target=/src/target --mount=type=cache,target=/usr/local/cargo/registry cargo build --locked --release && cp target/release/young-router-rust /young-router-rust

FROM node:24-bookworm-slim AS workers
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git python3 && rm -rf /var/lib/apt/lists/*
COPY scripts/update_*.py scripts/
RUN python3 scripts/update_bun_runtime.py --output /stage/runtime/bin \
    && python3 scripts/update_connect_workbuddy.py --output /stage/workbuddy/connect-workbuddy \
    && python3 scripts/update_dsh_vision_router.py --output /stage/dsh-vision-router \
    && python3 scripts/update_our_free_model.py --output /stage/our-free-model \
    && cp /usr/local/bin/node /stage/runtime/bin/node \
    && cp /usr/local/LICENSE /stage/runtime/bin/NODE_LICENSE

FROM debian:bookworm-slim AS gateway
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libssl3 chromium chromium-sandbox fonts-liberation fonts-noto-cjk procps \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 youngrouter && useradd --uid 1000 --gid 1000 --home-dir /data --shell /usr/sbin/nologin youngrouter \
    && install -d -m 0700 -o youngrouter -g youngrouter /data
WORKDIR /opt/young-router
COPY --from=workers /stage/ ./
COPY src/workbuddy/*.mjs workbuddy/
COPY src/our_free_model_worker.mjs src/dsh_vision_worker.mjs LICENSE ./
COPY --from=web-build /src/ui/dist/ web/
COPY --from=core-build /young-router-rust ./
ENV HOME=/data YOUNG_ROUTER_HOME=/data YOUNG_ROUTER_PROXY_BIND=0.0.0.0 LITELLM_PORT=12390 \
    LITELLM_CONFIG_FILE=/data/config.yaml YOUNG_ROUTER_HOST_PROFILE=gateway \
    YOUNG_ROUTER_WEB_ASSETS=/opt/young-router/web WORKBUDDY_AUTH_FILE=/data/workbuddy/auth/workbuddy-desktop.info \
    PATH=/opt/young-router:/opt/young-router/runtime/bin:$PATH
USER 1000:1000
WORKDIR /data
EXPOSE 12390
VOLUME ["/data"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=90s --start-interval=1s --retries=3 \
    CMD curl -fsS --max-time 3 "http://127.0.0.1:$LITELLM_PORT/health/liveliness" >/dev/null
ENTRYPOINT ["young-router-rust"]
CMD ["serve"]
