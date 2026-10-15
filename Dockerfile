FROM lukemathwalker/cargo-chef:latest-rust-1.95.0 AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ARG BUILD_PROFILE=release
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --profile $BUILD_PROFILE --recipe-path recipe.json
COPY . .
RUN cargo build --profile $BUILD_PROFILE --locked --bin book \
    && cp /app/target/$BUILD_PROFILE/book /app/book

FROM ubuntu:24.04 AS runtime
LABEL org.opencontainers.image.source=https://github.com/local-xyz/book
WORKDIR /app
COPY --from=builder /app/book /usr/local/bin/book
ENTRYPOINT ["/usr/local/bin/book"]
