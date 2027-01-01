FROM rust:1.100.1-alpine AS build
RUN apk add --no-cache build-base cmake clang perl openssl-dev openssl-libs-static pkgconf protobuf-dev
WORKDIR /build
COPY Cargo.lock Cargo.toml rust-toolchain.toml ./
COPY apps ./apps
COPY crates ./crates
ARG ORCH_BUILD_VERSION
ARG ORCH_BUILD_COMMIT
ARG ORCH_BUILD_DATE
RUN cargo build --release --workspace --bins --locked
FROM scratch
COPY --from=build /build/target/release/orch /build/target/release/orch-server /build/target/release/orch-lsp /build/target/release/orch-vpn /
