ARG RUST_TOOLCHAIN=1.95.0
FROM rust:${RUST_TOOLCHAIN}-bookworm

RUN apt-get update -qq \
  && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    build-essential \
    clang \
    cmake \
    libasound2-dev \
    libclang-dev \
    libpipewire-0.3-dev \
    libspa-0.2-dev \
    pkg-config \
    python3 \
  && rm -rf /var/lib/apt/lists/*

# rust-toolchain.toml requests these components; installing them here avoids a
# network download on every docker run because the container filesystem is ephemeral.
RUN rustup component add clippy rustfmt
