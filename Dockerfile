FROM node:22-slim AS ui-builder
WORKDIR /build
COPY ui-src ./ui-src
RUN npm --prefix ui-src ci && npm --prefix ui-src run build

FROM rust:1.97-trixie AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml build.rs ./
COPY src ./src
COPY tests/support ./tests/support
COPY --from=ui-builder /build/ui ./ui
RUN cargo build --release

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=builder /build/target/release/llm-hub /llm-hub
EXPOSE 8410
ENV LLM_HUB_BIND=0.0.0.0
ENTRYPOINT ["/llm-hub"]
