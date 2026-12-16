# syntax=docker/dockerfile:1.7

FROM public.ecr.aws/docker/library/node:22-slim AS ui-builder
WORKDIR /build
# Manifests first: the npm install layer stays cached until a manifest changes.
COPY --link ui-src/package.json ui-src/package-lock.json ./ui-src/
RUN --mount=type=cache,id=llm-hub-npm,target=/root/.npm \
    npm --prefix ui-src ci
COPY --link ui-src ./ui-src
# vite writes ../ui (vite.config outDir).
RUN npm --prefix ui-src run build

FROM public.ecr.aws/docker/library/rust:1.97-trixie AS builder
WORKDIR /build
COPY --link Cargo.toml Cargo.lock rust-toolchain.toml build.rs ./
COPY --link src ./src
COPY --link data ./data
COPY --link tests/support ./tests/support
COPY --link --from=ui-builder /build/ui ./ui
# Unset by default (fat LTO, the release profile). The PR job passes thin LTO and parallel codegen to build faster.
# No default value: an undefined ARG is not exported, and an empty one would break cargo.
ARG CARGO_PROFILE_RELEASE_LTO
ARG CARGO_PROFILE_RELEASE_CODEGEN_UNITS
# build.rs stamps GIT_SHA (the context has no .git). Declared last: it changes on every commit.
ARG GIT_SHA=unknown
# The registry and target caches survive between builds. target/ is a cache mount, so copy the
# binary out inside the same RUN.
RUN --mount=type=cache,id=llm-hub-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=llm-hub-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=llm-hub-target,target=/build/target \
    cargo build --release --locked \
    && cp target/release/llm-hub /llm-hub

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --link --from=builder /llm-hub /llm-hub
EXPOSE 8410
ENV LLM_HUB_BIND=0.0.0.0 \
    LLM_HUB_HEADLESS=true \
    LLM_HUB_CONFIG_READONLY=true
ENTRYPOINT ["/llm-hub"]
