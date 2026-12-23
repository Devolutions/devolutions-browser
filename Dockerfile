# syntax=docker/dockerfile:1

ARG BASE_IMAGE=ubuntu:24.04

# ------------------------------------------------------------------------------
# Stage 1: Build devolutions-browser-server and bundle patched CEF
# ------------------------------------------------------------------------------
FROM ${BASE_IMAGE} AS builder

ARG TARGETARCH
ARG DEVOLUTIONS_BROWSER_VERSION=0.0.0

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    CARGO_INCREMENTAL=0 \
    CARGO_PROFILE_RELEASE_STRIP=symbols

RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt,sharing=locked \
    apt-get update -qq && \
    apt-get install -y --no-install-recommends \
        bzip2 \
        ca-certificates \
        cmake \
        curl \
        git \
        build-essential \
        libasound2-dev \
        libgbm-dev \
        libgtk-3-dev \
        libnss3-dev \
        libx11-dev \
        libx11-xcb-dev \
        libxcb-dri3-dev \
        libxcomposite-dev \
        libxdamage-dev \
        libxext-dev \
        libxfixes-dev \
        libxkbcommon-dev \
        libxrandr-dev \
        libxrender-dev \
        libxss-dev \
        libxtst-dev \
        nasm \
        ninja-build \
        pkg-config \
        python3 \
        xz-utils

WORKDIR /src

# Install the exact Rust toolchain channel pinned in rust-toolchain.toml.
COPY rust-toolchain.toml ./
RUN set -eu; \
    channel=$(tr -d '\r' < rust-toolchain.toml | sed -n 's/^channel = "\([^"]*\)"/\1/p'); \
    test -n "$channel"; \
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | \
        sh -s -- -y --profile minimal --default-toolchain "$channel"; \
    rustc --version; \
    cargo --version

# Fetch, verify, and unpack the pinned patched CEF distribution for TARGETARCH.
COPY server/cef-distro.json server/cef-distro.json
COPY container/fetch-cef.py container/fetch-cef.py
RUN --mount=type=cache,id=devolutions-browser-cef-${TARGETARCH},target=/var/cache/cef \
    python3 container/fetch-cef.py \
        --config server/cef-distro.json \
        --output /opt/cef \
        --cache-dir /var/cache/cef \
        --arch "${TARGETARCH}"

ENV CEF_PATH=/opt/cef \
    DEVOLUTIONS_BROWSER_VERSION=${DEVOLUTIONS_BROWSER_VERSION}

# Copy workspace sources required by the server crate.
COPY LICENSE-APACHE LICENSE-MIT ./
COPY chrome/ chrome/
COPY server/ server/

# Build and package the Linux server bundle into /opt/devolutions-browser.
RUN --mount=type=cache,id=devolutions-browser-cargo-reg,target=/usr/local/cargo/registry \
    --mount=type=cache,id=devolutions-browser-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=devolutions-browser-server-target-${TARGETARCH},target=/src/server/target \
    set -eu; \
    cargo run --locked --release \
        --manifest-path server/Cargo.toml \
        --features bundle \
        --bin package-cef -- --release /opt/devolutions-browser; \
    rm -f /opt/devolutions-browser/CMakeLists.txt \
          /opt/devolutions-browser/archive.json \
          /opt/devolutions-browser/libcef.lib; \
    cp LICENSE-MIT LICENSE-APACHE server/THIRD_PARTY_NOTICES /opt/devolutions-browser/; \
    cp server/assets/cursors/LICENSE /opt/devolutions-browser/cursors-LICENSE; \
    test -x /opt/devolutions-browser/devolutions-browser-server; \
    test -x /opt/devolutions-browser/devolutions-browser-server-helper; \
    test -f /opt/devolutions-browser/libcef.so

# ------------------------------------------------------------------------------
# Stage 2: Minimal Linux runtime image for devolutions-browser-server
# ------------------------------------------------------------------------------
FROM ${BASE_IMAGE} AS runtime

ARG DEVOLUTIONS_BROWSER_VERSION=0.0.0

ENV DEBIAN_FRONTEND=noninteractive

RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt,sharing=locked \
    apt-get update -qq && \
    apt-get install -y --no-install-recommends \
        ca-certificates \
        fontconfig \
        fonts-dejavu-core \
        libasound2t64 \
        libatk-bridge2.0-0t64 \
        libatspi2.0-0t64 \
        libcups2t64 \
        libdrm2 \
        libgbm1 \
        libgtk-3-0t64 \
        libnss3 \
        libx11-6 \
        libx11-xcb1 \
        libxcb-dri3-0 \
        libxcb1 \
        libxcomposite1 \
        libxdamage1 \
        libxext6 \
        libxfixes3 \
        libxkbcommon0 \
        libxrandr2 \
        libxrender1 \
        libxshmfence1 \
        libxss1 \
        libxtst6 && \
    rm -rf /var/lib/apt/lists/*

# Create an unprivileged user (UID/GID 1000) for Chromium's Linux sandbox.
RUN set -eu; \
    if id -u ubuntu >/dev/null 2>&1; then userdel -r ubuntu; fi; \
    groupadd --gid 1000 browser; \
    useradd --uid 1000 --gid 1000 --create-home --shell /usr/sbin/nologin browser; \
    install -d -o browser -g browser -m 0750 \
        /var/lib/devolutions-browser \
        /var/lib/devolutions-browser/artifacts \
        /var/lib/devolutions-browser/profile

COPY --from=builder /opt/devolutions-browser /opt/devolutions-browser

# Verify every bundled binary and shared library resolves its runtime libraries.
RUN set -eu; \
    missing=0; \
    for binary in \
        /opt/devolutions-browser/devolutions-browser-server \
        /opt/devolutions-browser/devolutions-browser-server-helper \
        /opt/devolutions-browser/*.so*; do \
        [ -f "$binary" ] || continue; \
        output=$(ldd "$binary"); \
        if printf '%s\n' "$output" | grep -q 'not found'; then \
            echo "Unresolved runtime dependency in $binary:" >&2; \
            printf '%s\n' "$output" >&2; \
            missing=1; \
        fi; \
    done; \
    test "$missing" -eq 0; \
    /opt/devolutions-browser/devolutions-browser-server --help >/dev/null; \
    /opt/devolutions-browser/devolutions-browser-server --version

LABEL org.opencontainers.image.title="devolutions-browser" \
      org.opencontainers.image.description="Devolutions Browser server (Chromium/CEF over IronRDP)" \
      org.opencontainers.image.source="https://github.com/Devolutions/devolutions-browser" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.version="${DEVOLUTIONS_BROWSER_VERSION}"

USER browser:browser
WORKDIR /var/lib/devolutions-browser

ENV LANG=C.UTF-8 \
    IRONRDP_BROWSER_BIND_ADDR=0.0.0.0:3399

EXPOSE 3399/tcp
STOPSIGNAL SIGTERM

ENTRYPOINT ["/opt/devolutions-browser/devolutions-browser-server"]
CMD ["--artifacts-root", "/var/lib/devolutions-browser/artifacts"]
