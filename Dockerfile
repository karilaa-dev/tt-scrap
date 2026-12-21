FROM rust:1.100.1-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock LICENSE.md openapi.json ./
COPY data/ data/
COPY src/ src/
# Buildx may compile both release platforms concurrently on one builder.
ARG TARGETARCH
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,id=tt-scrap-target-${TARGETARCH},target=/src/target,sharing=locked \
    cargo build --locked --release --bin tt-scrap && \
    install -Dm755 target/release/tt-scrap /out/tt-scrap

FROM debian:trixie-slim AS runtime
WORKDIR /app
COPY --from=build /out/tt-scrap /usr/local/bin/tt-scrap
USER 10001:10001
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=3s --start-period=5m --retries=3 \
    CMD ["tt-scrap", "healthcheck"]
ENTRYPOINT ["tt-scrap"]
