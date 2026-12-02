# Build image (the specific rust version can also be passed, e.g. "1.91-trixie")
ARG RUST_IMAGE_VERSION=trixie
FROM rust:${RUST_IMAGE_VERSION} AS builder

ARG PROFILE=release
ARG TARGET_FOLDER=target/release
ARG CARGO_BUILD_FEATURES
# The GIT_REVISION environment variable is used during build time inside the rust crates
ARG GIT_REVISION
ENV GIT_REVISION=$GIT_REVISION

WORKDIR "/iota"

# Install build dependencies, including clang and lld for faster linking
RUN apt update && apt install -y cmake clang lld protobuf-compiler jq

# Configure Rust to use clang and lld as the linker
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=lld"

# Install additional dependencies
RUN apt install -y ca-certificates libpq5 libpq-dev

COPY crates crates
COPY external-crates external-crates
COPY iota-execution iota-execution
COPY Cargo.toml Cargo.lock binary-build-list.json ./

# Build each binary on its own so that one binary's features (e.g. iota-tool's
# `tracing`, which iota-node refuses to start with) do not leak into the others.
# CARGO_BUILD_FEATURES only applies to the first binary.
RUN BINARIES="\
      iota-localnet \
      iota-tool \
    "; \
    set -e; \
    extra="${CARGO_BUILD_FEATURES}"; \
    for binary in $BINARIES; do \
      features=$(jq -r --arg bin "$binary" '.release_binaries[$bin] // [] | join(",")' binary-build-list.json); \
      features="${features}${extra:+${features:+,}${extra}}"; \
      extra=""; \
      echo ">>> Building $binary with features: $features"; \
      cargo build --profile ${PROFILE} -p "$binary" --bin "$binary" ${features:+--features "$features"}; \
      cp $TARGET_FOLDER/$binary ./$binary; \
    done

# Production image
FROM debian:trixie-slim AS runtime

ARG WORKDIR="/iota"
WORKDIR "$WORKDIR"

# Install runtime dependencies and tools
RUN apt update && apt install -y ca-certificates curl libpq5
COPY --from=builder /iota/iota-localnet /usr/local/bin
COPY --from=builder /iota/iota-tool /usr/local/bin

ARG BUILD_DATE
ARG GIT_REVISION
LABEL build-date=$BUILD_DATE
LABEL git-revision=$GIT_REVISION
