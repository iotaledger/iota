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
# libudev for Ledger hardware wallets
RUN apt update && apt install -y cmake clang lld libudev-dev protobuf-compiler jq

# Configure Rust to use clang and lld as the linker
RUN mkdir -p ~/.cargo && \
    echo -e "[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\nrustflags = [\"-C\", \"link-arg=-fuse-ld=lld\"]" > ~/.cargo/config.toml

# Install additional dependencies
RUN apt install -y ca-certificates

# Copy in all crates, Cargo.toml, Cargo.lock, and binary build list
COPY crates crates
COPY docs docs
COPY external-crates external-crates
COPY iota-execution iota-execution
COPY Cargo.toml Cargo.lock binary-build-list.json ./

# Build the binaries with the features binary-build-list.json lists for them, plus
# CARGO_BUILD_FEATURES, and copy them to the working directory
RUN features=$(jq -r --argjson bins '["iota"]' \
      '[.release_binaries | to_entries[] | select(.key | IN($bins[])) | .key + "/" + .value[]] | join(",")' \
      binary-build-list.json) && \
    features="${features}${CARGO_BUILD_FEATURES:+${features:+,}${CARGO_BUILD_FEATURES}}" && \
    echo ">>> Building with features: ${features}" && \
    cargo build --profile ${PROFILE} \
      -p iota --bin iota \
      ${features:+--features "${features}"} && \
    cp $TARGET_FOLDER/iota ./iota

# Production image
FROM debian:trixie-slim AS runtime

ARG WORKDIR="/iota"
WORKDIR "$WORKDIR"

# Install runtime dependencies and tools
RUN apt update && apt install -y ca-certificates curl

COPY --from=builder /iota/iota /usr/local/bin

ARG BUILD_DATE
ARG GIT_REVISION
LABEL build-date=$BUILD_DATE
LABEL git-revision=$GIT_REVISION
