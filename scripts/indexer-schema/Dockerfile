# Use the official PostgreSQL image as a base
FROM postgres:15

# Install dependencies
RUN apt-get update && apt-get install -y \
    curl && \
    rm -rf /var/lib/apt/lists/*

ARG DIESEL_VERSION

# Install Diesel CLI
RUN curl --proto '=https' --tlsv1.2 -LsSf https://github.com/diesel-rs/diesel/releases/download/${DIESEL_VERSION}/diesel_cli-installer.sh -o /tmp/diesel_cli-installer.sh \
    && sh /tmp/diesel_cli-installer.sh \
    && rm /tmp/diesel_cli-installer.sh \
    && /root/.cargo/bin/diesel --version

# Add the Diesel CLI binary to PATH
ENV PATH="/root/.cargo/bin:${PATH}"
