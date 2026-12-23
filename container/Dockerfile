# syntax=docker/dockerfile:1

ARG BASE_IMAGE=ubuntu:24.04

# Packages a prebuilt Linux devolutions-browser-server bundle (for example from
# `package-cef --release`, `package/stage.ps1`, or an extracted Linux release
# archive) into a minimal Ubuntu 24.04 runtime image.
#
# Build context must contain `devolutions-browser-server`,
# `devolutions-browser-server-helper`, `libcef.so`, and CEF's resources/locales:
#
#   docker build -f container/Dockerfile -t devolutions-browser server/artifacts/bundle
#
# Or use `./container/build.sh` / `./container/build.ps1` to package directly
# from a bundle directory or a `devolutions-browser-*-linux-*.tar.gz` archive.
FROM ${BASE_IMAGE}

ARG DEVOLUTIONS_BROWSER_VERSION=0.0.0

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update -qq && \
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

COPY . /opt/devolutions-browser/

# Strip client-only binaries/libraries (when packaging from a combined release
# payload) and build-only CEF files, ensure executable permissions (important
# when packaging from a Windows host), and verify runtime shared libraries.
RUN set -eu; \
    rm -rf \
        /opt/devolutions-browser/devolutions-browser \
        /opt/devolutions-browser/librustolonia_host.so \
        /opt/devolutions-browser/libSkiaSharp.so \
        /opt/devolutions-browser/libHarfBuzzSharp.so \
        /opt/devolutions-browser/rustolonia-notices \
        /opt/devolutions-browser/CMakeLists.txt \
        /opt/devolutions-browser/archive.json \
        /opt/devolutions-browser/libcef.lib; \
    test -f /opt/devolutions-browser/devolutions-browser-server; \
    test -f /opt/devolutions-browser/devolutions-browser-server-helper; \
    test -f /opt/devolutions-browser/libcef.so; \
    chmod 0755 \
        /opt/devolutions-browser/devolutions-browser-server \
        /opt/devolutions-browser/devolutions-browser-server-helper; \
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
