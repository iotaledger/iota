#!/bin/bash
set -x
set -e

DIESEL_VERSION=$1

if [ -z "${DIESEL_VERSION}" ]; then
    echo "Diesel version required (e.g. v2.3.5)"
    echo "Usage: build.sh <DIESEL_VERSION>"
    exit 1
fi

if ! command -v git &> /dev/null; then
    echo "git not installed" >&2
    exit 1
fi

REPO_ROOT=$(git rev-parse --show-toplevel)

echo "Parse the rust toolchain version from 'rust-toolchain.toml'..."
RUST_TOOLCHAIN_VERSION=$(grep -oE 'channel = "[^"]+' ${REPO_ROOT}/rust-toolchain.toml | sed 's/channel = "//')
if [ -z "$RUST_TOOLCHAIN_VERSION" ]; then
    echo "Failed to parse the rust toolchain version"
    exit 1
fi

docker build --build-arg RUST_TOOLCHAIN_VERSION=${RUST_TOOLCHAIN_VERSION} --build-arg DIESEL_VERSION=${DIESEL_VERSION} -t postgres-rust-diesel:${DIESEL_VERSION} ${REPO_ROOT}/scripts/indexer-schema
