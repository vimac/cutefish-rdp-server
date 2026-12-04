# Build image: all compilation happens inside this container.
# No Rust or Wayland development packages are required on the host.
FROM rust:1.94-slim-trixie

# Optional proxy build args; pass --build-arg only if your network needs one.
ARG http_proxy
ARG https_proxy
ENV http_proxy=$http_proxy \
    https_proxy=$https_proxy \
    HTTP_PROXY=$http_proxy \
    HTTPS_PROXY=$https_proxy

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        pkg-config \
        build-essential \
        cmake \
        clang \
        perl \
        libwayland-dev \
        wayland-protocols \
        libxkbcommon-dev \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add clippy rustfmt

WORKDIR /workspace
