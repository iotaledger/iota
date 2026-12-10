# Use the official PostgreSQL image as a base
FROM postgres:15

# Install dependencies
RUN apt-get update && apt-get install -y \
    curl \
    build-essential \
    libpq-dev && \
    rm -rf /var/lib/apt/lists/*

ARG RUST_TOOLCHAIN_VERSION
ARG DIESEL_VERSION

# Install Rust
RUN curl https://sh.rustup.rs -sSf | sh -s -- -y --default-toolchain ${RUST_TOOLCHAIN_VERSION}

# Install Diesel CLI
RUN curl --proto '=https' --tlsv1.2 -LsSf https://github.com/diesel-rs/diesel/releases/download/${DIESEL_VERSION}/diesel_cli-installer.sh | sh

# Add the Rust and Diesel CLI binaries to PATH
ENV PATH="/root/.cargo/bin:${PATH}"
