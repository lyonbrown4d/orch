# syntax=docker/dockerfile:1
FROM rust:1.100.1-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config libssl-dev cmake clang protobuf-compiler && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.lock Cargo.toml rust-toolchain.toml ./
COPY apps ./apps
COPY crates ./crates
RUN cargo build --release --locked --workspace --bins

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates libssl3 libgcc-s1 && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --create-home --shell /usr/sbin/nologin orch \
    && install -d -m 700 -o orch -g orch /var/lib/orch
COPY --from=build /build/target/release/orch /build/target/release/orch-server /usr/local/bin/
USER orch
WORKDIR /var/lib/orch
EXPOSE 17443
ENTRYPOINT ["/usr/local/bin/orch-server"]
CMD ["--allow-remote", "--bind", "0.0.0.0:17443", "--data-dir", "/var/lib/orch"]
