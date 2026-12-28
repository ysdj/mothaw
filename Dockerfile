FROM rust:1.100.1-bookworm AS base
WORKDIR /src
ENV CARGO_BUILD_JOBS=2
RUN apt-get update && apt-get install -y --no-install-recommends git python3 ca-certificates && rm -rf /var/lib/apt/lists/*

FROM base AS upstream-build
COPY scripts/check_upstream_versions.py scripts/port_upstreams.py ./scripts/
COPY src/upstream ./src/upstream
RUN python3 -B scripts/check_upstream_versions.py

FROM base AS web-build
RUN rustup target add wasm32-unknown-unknown
RUN cargo install --locked --version 0.2.130 wasm-bindgen-cli
COPY ui ./ui
COPY scripts/build-web.sh ./scripts/build-web.sh
COPY --from=upstream-build /src/src/upstream/versions.json ./src/upstream/versions.json
ENV YOUNG_ROUTER_UPSTREAMS_CHECKED=1
RUN --mount=type=cache,target=/src/ui/target --mount=type=cache,target=/usr/local/cargo/registry sh scripts/build-web.sh

FROM base AS core-build
COPY Cargo.toml Cargo.lock build.rs ./
COPY ui/Cargo.toml ui/Cargo.toml
COPY ui/src/lib.rs ui/src/lib.rs
COPY ui/assets/index.html ui/assets/bootstrap.js ui/assets/
COPY resources ./resources
COPY src ./src
COPY --from=upstream-build /src/src/upstream ./src/upstream
ENV YOUNG_ROUTER_UPSTREAMS_CHECKED=1
RUN --mount=type=cache,target=/src/target --mount=type=cache,target=/usr/local/cargo/registry cargo build --locked --release && cp target/release/young-router-rust /young-router-rust

FROM debian:bookworm-slim AS gateway
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libssl3 chromium chromium-sandbox fonts-liberation fonts-noto-cjk procps \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 youngrouter && useradd --uid 1000 --gid 1000 --home-dir /data --shell /usr/sbin/nologin youngrouter \
    && install -d -m 0700 -o youngrouter -g youngrouter /data
WORKDIR /opt/young-router
COPY LICENSE ./
COPY src/upstream/NOTICES.md ./
COPY --from=web-build /src/ui/dist/ web/
COPY --from=core-build /young-router-rust ./
ENV HOME=/data YOUNG_ROUTER_HOME=/data YOUNG_ROUTER_PROXY_BIND=0.0.0.0 LITELLM_PORT=12390 \
    WORKBUDDY_AUTH_FILE=/data/workbuddy/auth/workbuddy-desktop.info \
    LITELLM_CONFIG_FILE=/data/config.yaml YOUNG_ROUTER_HOST_PROFILE=gateway \
    YOUNG_ROUTER_WEB_ASSETS=/opt/young-router/web \
    PATH=/opt/young-router:$PATH
USER 1000:1000
WORKDIR /data
EXPOSE 12390
VOLUME ["/data"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=90s --start-interval=1s --retries=3 \
    CMD curl -fsS --max-time 3 "http://127.0.0.1:$LITELLM_PORT/health/liveliness" >/dev/null
ENTRYPOINT ["young-router-rust"]
CMD ["serve"]
