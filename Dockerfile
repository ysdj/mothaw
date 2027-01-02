FROM rust:1.100.1-bookworm AS base
WORKDIR /src
ENV CARGO_BUILD_JOBS=2
# Deployment builds use parallel codegen: the manifest's ThinLTO and single
# codegen unit settings are for local release packaging and make every rebuild
# several times slower.
ENV CARGO_PROFILE_RELEASE_LTO=false \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
    CARGO_PROFILE_RELEASE_OPT_LEVEL=3
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*

FROM base AS upstream-build
COPY src/upstream ./src/upstream
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target cargo build --locked --manifest-path src/upstream/check/Cargo.toml --target-dir target && cp target/debug/yr-upstream-check /usr/local/bin/
ADD https://registry.npmjs.org/dsh-vision-router/latest /tmp/releases/dsh-vision-router
ADD https://registry.npmjs.org/dsh-connect-workbuddy/latest /tmp/releases/dsh-connect-workbuddy
ADD https://github.com/Ebony-Vinyl/dsh-our-free-model.git/info/refs?service=git-upload-pack /tmp/releases/dsh-our-free-model
ADD https://github.com/chipfighter/context-attachment-manager.git/info/refs?service=git-upload-pack /tmp/releases/context-attachment-manager
ADD https://github.com/unclecode/modelprint.git/info/refs?service=git-upload-pack /tmp/releases/modelprint
ADD https://github.com/unclecode/modelprint.git/info/refs?service=git-upload-pack /tmp/releases/modelprint-fingerprints
ADD https://crates.io/api/v1/crates/lmfpd /tmp/releases/lmfpd
ADD https://registry.npmjs.org/lmfpd-data/latest /tmp/releases/lmfpd-data
ADD https://raw.githubusercontent.com/ToseaAI/llm-fingerprint-detector/HEAD/package.json /tmp/releases/llm-fingerprint-detector
RUN --network=none YR_BUILD_METADATA=/tmp/releases yr-upstream-check

FROM base AS web-build
RUN rustup target add wasm32-unknown-unknown
# The tool is reinstalled from source on most cache misses; keep its build
# artifacts in a BuildKit cache too.
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/tmp/wasm-bindgen-target CARGO_TARGET_DIR=/tmp/wasm-bindgen-target cargo install --locked --version 0.2.130 wasm-bindgen-cli
COPY build.rs ./
COPY ui ./ui
COPY vendor ./vendor
COPY src/chat_attachment.rs ./src/chat_attachment.rs
COPY src/upstream/generated ./src/upstream/generated
COPY scripts/build-web.sh ./scripts/
COPY --from=upstream-build /src/src/upstream/versions.json ./src/upstream/versions.json
ENV YR_UPSTREAM_STAGE_CHECKED=1
RUN --mount=type=cache,target=/src/ui/target --mount=type=cache,target=/usr/local/cargo/registry sh scripts/build-web.sh

FROM scratch AS web-assets
COPY --from=web-build /src/ui/dist/young_router_ui.js /src/ui/dist/young_router_ui_bg.wasm.gz /

FROM base AS core-build
COPY Cargo.toml Cargo.lock build.rs ./
COPY ui/Cargo.toml ui/Cargo.toml
COPY ui/src/lib.rs ui/src/lib.rs
COPY ui/assets/index.html ui/assets/authenticated.html ui/assets/
COPY vendor ./vendor
COPY resources ./resources
COPY src ./src
COPY --from=upstream-build /src/src/upstream ./src/upstream
ENV YR_UPSTREAM_STAGE_CHECKED=1
RUN --mount=type=cache,target=/src/target --mount=type=cache,target=/usr/local/cargo/registry cargo build --locked --release && cp target/release/young-router /young-router

FROM debian:bookworm-slim AS gateway
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libssl3 chromium chromium-sandbox fonts-liberation fonts-noto-cjk procps python3 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 youngrouter && useradd --uid 1000 --gid 1000 --home-dir /data --shell /usr/sbin/nologin youngrouter \
    && install -d -m 0700 -o youngrouter -g youngrouter /data
WORKDIR /opt/young-router
COPY LICENSE ./
COPY src/upstream/NOTICES.md ./
COPY --from=web-assets / web/
COPY --from=web-build /src/ui/dist/index.html /src/ui/dist/NotoSansSC.ttf.gz /src/ui/dist/OFL.txt web/
COPY --from=core-build /young-router ./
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
ENTRYPOINT ["young-router"]
CMD ["serve"]
