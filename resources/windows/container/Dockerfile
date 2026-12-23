# Build image for script/bundle-windows.sh --container: builds the Windows
# packages of Lumiere Sync on Linux.
#
# What is in it, besides Rust, Go and Node.js:
#   - clang-cl, lld-link, llvm-lib and llvm-rc: compiler and linker for the
#     x86_64-pc-windows-msvc target, the same target as a build on Windows
#   - cargo-xwin, which fetches Microsoft's C runtime and Windows SDK libraries
#     on the first build (into the cache folder, not into this image)
#   - Wine, to run the two Windows programs the build needs: the shader
#     compiler (script/lib/hlsl-compile, with Microsoft's d3dcompiler_47.dll)
#     and the Inno Setup compiler
#   - osslsigncode, for Authenticode signing
#
# The C runtime, the SDK libraries and d3dcompiler_47.dll are Microsoft's, under
# the Microsoft Software License Terms of Visual Studio and the Windows SDK.
# Building this image and running the build accepts those terms.
#
# The script passes RUST_VERSION (rust-toolchain.toml) and GO_VERSION
# (helpers/storj/go.mod), so the image always matches the checkout.
ARG BASE=ubuntu:24.04
FROM ${BASE}

ARG RUST_VERSION
ARG GO_VERSION
ARG NODE_VERSION=22.12.0
ARG LLVM_VERSION=18
ARG CARGO_XWIN_VERSION=0.25.0
ARG INNO_VERSION=6.4.3
ARG WINSDK_VERSION=10.0.26100.4188
ARG WITH_INNO=1

ENV DEBIAN_FRONTEND=noninteractive
# Inno Setup's compiler is a 32-bit program, so Wine needs its 32-bit half too.
RUN dpkg --add-architecture i386 && apt-get update && apt-get install -y --no-install-recommends \
        build-essential pkg-config curl ca-certificates git xz-utils file unzip zip \
        "clang-${LLVM_VERSION}" "lld-${LLVM_VERSION}" "llvm-${LLVM_VERSION}" cmake ninja-build nasm \
        wine wine64 wine32:i386 xvfb xauth osslsigncode imagemagick \
    && rm -rf /var/lib/apt/lists/*
ENV WINEDEBUG=-all

# Rust, exactly the pinned toolchain, with the Windows target.
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
RUN test -n "${RUST_VERSION}" \
    && curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --no-modify-path --profile minimal \
            --default-toolchain "${RUST_VERSION}" --component rustfmt --component clippy \
            --target x86_64-pc-windows-msvc \
    && /opt/cargo/bin/cargo install --locked --version "${CARGO_XWIN_VERSION}" cargo-xwin \
    && rm -rf /opt/cargo/registry /opt/cargo/git \
    && chmod -R a+rX /opt/rustup /opt/cargo

# Go and Node.js from the official archives (the distribution's are too old).
RUN test -n "${GO_VERSION}" \
    && arch="$(dpkg --print-architecture)" \
    && curl -fsSL "https://go.dev/dl/go${GO_VERSION}.linux-${arch}.tar.gz" | tar -xz -C /usr/local \
    && case "$arch" in amd64) narch=x64 ;; *) narch="$arch" ;; esac \
    && curl -fsSL "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${narch}.tar.xz" \
        | tar -xJ -C /usr/local --strip-components=1

# d3dcompiler_47.dll, from Microsoft's Windows SDK package on nuget.org. Only
# this one file is kept.
RUN mkdir -p /opt/windows-tools /tmp/sdk \
    && curl -fsSL -o /tmp/sdk/sdk.zip \
        "https://api.nuget.org/v3-flatcontainer/microsoft.windows.sdk.cpp/${WINSDK_VERSION}/microsoft.windows.sdk.cpp.${WINSDK_VERSION}.nupkg" \
    && unzip -q -j /tmp/sdk/sdk.zip 'c/Redist/D3D/x64/d3dcompiler_47.dll' -d /opt/windows-tools \
    && rm -rf /tmp/sdk \
    && test -s /opt/windows-tools/d3dcompiler_47.dll
ENV LSYNC_D3DCOMPILER=/opt/windows-tools/d3dcompiler_47.dll

# Inno Setup. It is installed with Wine once, here, and its folder is then used
# from any Wine prefix: the compiler needs nothing from the registry. /ALLUSERS
# because an installation for the current user fails under Wine. The installer
# and Wine's own processes share one virtual display until all of them are done.
RUN if [ "${WITH_INNO}" = 1 ]; then \
        curl -fsSL -o /tmp/innosetup.exe \
            "https://github.com/jrsoftware/issrc/releases/download/is-$(printf '%s' "${INNO_VERSION}" | tr . _)/innosetup-${INNO_VERSION}.exe" \
        && export WINEPREFIX=/tmp/wine-inno \
        && xvfb-run -a sh -c "wine /tmp/innosetup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /ALLUSERS '/DIR=C:\\innosetup' && wineserver -w" \
        && cp -r /tmp/wine-inno/drive_c/innosetup /opt/innosetup \
        && test -s /opt/innosetup/ISCC.exe \
        && rm -rf /tmp/wine-inno /tmp/innosetup.exe \
        && chmod -R a+rX /opt/innosetup; \
    fi
ENV ISCC=/opt/innosetup/ISCC.exe

# clang-cl is clang under another name; the clang package does not bring it.
RUN test -e "/usr/lib/llvm-${LLVM_VERSION}/bin/clang-cl" \
    || ln -s clang "/usr/lib/llvm-${LLVM_VERSION}/bin/clang-cl"

ENV PATH=/opt/cargo/bin:/usr/local/go/bin:/usr/lib/llvm-${LLVM_VERSION}/bin:${PATH}
WORKDIR /src
