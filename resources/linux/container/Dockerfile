# Release build image for script/bundle-linux.sh --container (spec PKG-9).
#
# Base: ubuntu:22.04, glibc 2.35. Binaries built here run on any distribution
# with glibc 2.35 or newer (Ubuntu 22.04+, Debian 12+, Fedora 36+, RHEL 10+).
# To support older systems, change BASE to an older Debian/Ubuntu image that
# still has the development packages below.
#
# The script passes RUST_VERSION (rust-toolchain.toml) and GO_VERSION
# (helpers/storj/go.mod), so the image always matches the checkout.
ARG BASE=ubuntu:22.04
FROM ${BASE}

ARG RUST_VERSION
ARG GO_VERSION
ARG NODE_VERSION=22.12.0
ARG FLATPAK_RUNTIME_VERSION=25.08
ARG WITH_FLATPAK=1

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential pkg-config curl ca-certificates git xz-utils file \
        libwayland-dev libxcb1-dev libx11-xcb-dev libxkbcommon-dev libxkbcommon-x11-dev \
        libfontconfig-dev libfreetype-dev libdbus-1-dev \
        dpkg-dev rpm gnupg desktop-file-utils librsvg2-bin \
    && rm -rf /var/lib/apt/lists/*

# Rust, exactly the pinned toolchain.
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
RUN test -n "${RUST_VERSION}" \
    && curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --no-modify-path --profile minimal \
            --default-toolchain "${RUST_VERSION}" --component rustfmt --component clippy \
    && chmod -R a+rX /opt/rustup /opt/cargo

# Go and Node.js from the official archives (the distribution's are too old).
RUN test -n "${GO_VERSION}" \
    && arch="$(dpkg --print-architecture)" \
    && curl -fsSL "https://go.dev/dl/go${GO_VERSION}.linux-${arch}.tar.gz" | tar -xz -C /usr/local \
    && case "$arch" in amd64) narch=x64 ;; *) narch="$arch" ;; esac \
    && curl -fsSL "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${narch}.tar.xz" \
        | tar -xJ -C /usr/local --strip-components=1

# appimagetool. There is no FUSE in a container, so it extracts itself to run.
RUN curl -fsSL -o /usr/local/bin/appimagetool \
        "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$(uname -m).AppImage" \
    && chmod 755 /usr/local/bin/appimagetool
ENV APPIMAGE_EXTRACT_AND_RUN=1

# Flatpak tools and the runtime the manifest names. Building a Flatpak inside
# the container needs `--privileged`; the script adds it only for that format.
# librsvg2-common lets Flatpak check the app's SVG icon.
RUN if [ "${WITH_FLATPAK}" = 1 ]; then \
        apt-get update && apt-get install -y --no-install-recommends flatpak flatpak-builder librsvg2-common \
        && rm -rf /var/lib/apt/lists/* \
        && flatpak remote-add --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo \
        && flatpak install -y --noninteractive flathub \
            "org.freedesktop.Platform//${FLATPAK_RUNTIME_VERSION}" "org.freedesktop.Sdk//${FLATPAK_RUNTIME_VERSION}"; \
    fi

ENV PATH=/opt/cargo/bin:/usr/local/go/bin:${PATH}
WORKDIR /src
