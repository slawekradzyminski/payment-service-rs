# syntax=docker/dockerfile:1
# Keep the Rust version in step with rust-toolchain.toml, and the Debian
# release (trixie = 13) in step with the distroless runtime image below.
#   docker build -t payment-service-rs:local .
FROM rust:1.100-trixie AS chef
# cargo-chef splits the build in two: the dependencies are compiled from a recipe
# that only changes with Cargo.toml and Cargo.lock, so a code change reuses that
# layer and recompiles only this crate.
RUN cargo install cargo-chef --locked --version 0.1.78
WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY openapi ./openapi
COPY src ./src
RUN cargo build --release --locked

# Distroless has no shell: the healthcheck is the binary itself
# (`payment-service-rs health` probes /actuator/health on the local port; `healthcheck`
# is the same probe under the name the other Rust services use).
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /app/target/release/payment-service-rs /app/payment-service-rs
EXPOSE 4004
HEALTHCHECK --interval=10s --timeout=5s --start-period=10s --retries=6 \
  CMD ["/app/payment-service-rs", "health"]
ENTRYPOINT ["/app/payment-service-rs"]
