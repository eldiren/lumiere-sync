#!/usr/bin/env bash
# Build the Windows packages of Lumiere Sync on Linux: an installer (.exe, Inno
# Setup) and a portable .zip, for x86_64. On Windows use script\bundle-windows.cmd.
#
# The programs are built for the same target as on Windows
# (x86_64-pc-windows-msvc), with clang-cl and lld-link instead of Microsoft's
# compiler and linker. Two steps need a Windows program and run it with Wine:
# compiling the renderer's shaders and building the installer.
set -euo pipefail

PROG="script/bundle-windows.sh"
# shellcheck source=script/lib/common.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/common.sh"

RUST_TARGET=x86_64-pc-windows-msvc
RES="$ROOT/resources/windows"
SHIM="$ROOT/script/lib/hlsl-compile"

usage() {
    cat <<'EOF'
Usage: script/bundle-windows.sh [--portable-only] [--container] [--skip-extension]
                                [--check] [--help]

Builds Lumiere Sync for Windows x86_64 on a Linux computer and writes

  dist/LumiereSync-<version>-windows-x86_64.exe   installer (Inno Setup)
  dist/LumiereSync-<version>-windows-x86_64.zip   portable build
  dist/SHA256SUMS

Options:
  --portable-only   build only the portable .zip; Inno Setup is not needed
  --container       build inside a container that has every tool; needs only
                    Docker or Podman. Image: resources/windows/container/Dockerfile.
  --skip-extension  do not build or include the browser extension
  --check           only check that the required tools are there
  -h, --help        show this help

Runs on Linux. On Windows use script\bundle-windows.cmd. Required tools are
checked first and are never installed by this script.

The build uses Microsoft's C runtime, Windows SDK libraries and
d3dcompiler_47.dll. cargo-xwin downloads the first two on the first build.
They come under the Microsoft Software License Terms; building accepts them.

Signing (optional; without it the build is UNSIGNED and says so):
  WINDOWS_SIGN_PFX              path of a .pfx file with the certificate and key
  WINDOWS_SIGN_PFX_PASSWORD     password of that .pfx file
  WINDOWS_SIGN_TIMESTAMP_URL    RFC 3161 server (default http://timestamp.digicert.com)
The programs and the installer are signed; the uninstaller inside the installer
is not. Build on Windows to have that signed as well.

Other variables:
  ISCC                          path of Inno Setup's ISCC.exe (run with Wine)
  LSYNC_D3DCOMPILER             path of Microsoft's d3dcompiler_47.dll (x64)
  LSYNC_CONTAINER_ENGINE        docker or podman (default: whichever exists)
  LSYNC_CONTAINER_BASE          base image for --container (default ubuntu:24.04)
  LSYNC_NOTICES_TOOL            auto | about | license | metadata (default auto)
EOF
}

PORTABLE_ONLY=0
USE_CONTAINER=0
CHECK_ONLY=0
SIGNING=0

parse_args() {
    local arg
    for arg in "$@"; do
        case "$arg" in
            -h | --help)
                usage
                exit 0
                ;;
            --portable-only) PORTABLE_ONLY=1 ;;
            --container) USE_CONTAINER=1 ;;
            --skip-extension) SKIP_EXTENSION=1 ;;
            --check) CHECK_ONLY=1 ;;
            *) usage_error "unknown argument: $arg" ;;
        esac
    done
}

# --- signing variables ------------------------------------------------------

check_signing_variables() {
    if [ -n "${WINDOWS_SIGN_CERT_SHA1:-}" ]; then
        die "WINDOWS_SIGN_CERT_SHA1 names a certificate in the Windows certificate store, which does not exist on Linux. Set WINDOWS_SIGN_PFX to a .pfx file instead, or build on Windows."
    fi
    if [ -n "${WINDOWS_SIGN_PFX:-}" ]; then
        [ -f "$WINDOWS_SIGN_PFX" ] || die "WINDOWS_SIGN_PFX points to a file that does not exist: $WINDOWS_SIGN_PFX"
        SIGNING=1
    fi
}

# --- tool check -------------------------------------------------------------

check_build_tools() {
    local tool
    need_cmd cargo "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" "cargo (Rust)"
    if command -v cargo >/dev/null 2>&1; then
        if ! (cd "$ROOT" && rustc --print target-libdir --target "$RUST_TARGET" 2>/dev/null | { read -r d && [ -d "$d" ]; }); then
            missing "the Rust target $RUST_TARGET" "rustup target add $RUST_TARGET"
        fi
        if ! cargo xwin --version >/dev/null 2>&1; then
            missing "cargo-xwin (builds for Windows with clang-cl and fetches Microsoft's libraries)" \
                "cargo install --locked cargo-xwin"
        fi
    fi
    for tool in clang-cl lld-link llvm-lib llvm-rc; do
        need_cmd "$tool" "sudo apt-get install -y clang lld llvm   (and have the folder with $tool on PATH, for example /usr/lib/llvm-<version>/bin)" \
            "$tool (LLVM: compiler and linker for the Windows target)"
    done
    need_cmd cmake "sudo apt-get install -y cmake" "cmake (builds the TLS library)"
    if [ "${AWS_LC_SYS_PREBUILT_NASM:-}" != 1 ]; then
        need_cmd nasm "sudo apt-get install -y nasm   (or set AWS_LC_SYS_PREBUILT_NASM=1 to use the ready-made objects of the TLS library)"
    fi
    need_cmd go "see https://go.dev/dl/ for the version in helpers/storj/go.mod" \
        "go (builds the Storj helper and the notices)"
    need_cmd zip "sudo apt-get install -y zip"
    need_cmd wine "sudo dpkg --add-architecture i386 && sudo apt-get update && sudo apt-get install -y wine wine64 wine32:i386" \
        "wine (runs the shader compiler and Inno Setup)"
    if [ -z "${LSYNC_D3DCOMPILER:-}" ] || [ ! -f "${LSYNC_D3DCOMPILER:-}" ]; then
        missing "Microsoft's d3dcompiler_47.dll for x64 (compiles the shaders); LSYNC_D3DCOMPILER must hold its path" \
            "take c/Redist/D3D/x64/d3dcompiler_47.dll from https://www.nuget.org/packages/Microsoft.Windows.SDK.CPP (a .nupkg is a zip file), then: export LSYNC_D3DCOMPILER=/path/to/d3dcompiler_47.dll"
    fi
    if [ "$PORTABLE_ONLY" = 0 ] && { [ -z "${ISCC:-}" ] || [ ! -f "${ISCC:-}" ]; }; then
        missing "Inno Setup 6.3 or newer (ISCC.exe, builds the installer); ISCC must hold its path" \
            "install Inno Setup with Wine from https://jrsoftware.org/isdl.php, then: export ISCC=\"\$HOME/.wine/drive_c/Program Files (x86)/Inno Setup 6/ISCC.exe\"   (or pass --portable-only, or --container)"
    fi
    check_extension_tools "sudo apt-get install -y nodejs"
    if [ "$SIGNING" = 1 ]; then
        need_cmd osslsigncode "sudo apt-get install -y osslsigncode" "osslsigncode (WINDOWS_SIGN_PFX is set)"
    fi
    if [ "$MISSING_COUNT" -gt 0 ]; then
        MISSING_TEXT="${MISSING_TEXT}
With --container none of these is needed, only Docker or Podman.
"
    fi
    finish_tool_check
}

# --- Wine -------------------------------------------------------------------

# Runs a Windows program in a Wine prefix of this build, not the user's own.
run_wine() {
    WINEPREFIX="$WINE_PREFIX" WINEDEBUG="${WINEDEBUG:--all}" \
        WINEDLLOVERRIDES="mscoree,mshtml=;d3dcompiler_47=n" wine "$@"
}

# Prints a path the way a program under Wine names it (Z:\...).
wine_path() {
    WINEPREFIX="$WINE_PREFIX" WINEDEBUG="${WINEDEBUG:--all}" winepath -w "$1"
}

# --- shaders ----------------------------------------------------------------

# cargo_xwin <cargo arguments>: cargo for the Windows target.
cargo_xwin() {
    (cd "$ROOT" && XWIN_ARCH=x86_64 cargo xwin "$@")
}

# The renderer embeds compiled shaders. Its build script compiles them with
# fxc.exe, which only exists on Windows, or takes ready ones from
# GPUI_SHADERS_DIR. Here they are compiled from the renderer's own source with
# the same compiler library as fxc.exe, and passed that way.
compile_shaders() {
    local manifests count name crate build_rs source modules module pair entry suffix out dir="$WORK/shaders"
    step "Compiling the renderer's shaders"
    (cd "$ROOT" && cargo fetch --locked --target "$RUST_TARGET")
    # Only the renderer that these programs are built with counts: the lock
    # file can hold others, for packages that are not bundled.
    # shellcheck disable=SC2086  # word splitting of the package list is intended
    manifests=$(cd "$ROOT" && cargo tree --locked $CARGO_PACKAGES --target "$RUST_TARGET" -e normal,build \
        --prefix none --format '{p}' | awk '$1 ~ /d3d11/ { print $1 "-" substr($2, 2) }' | sort -u |
        while read -r name; do
            (cd "$ROOT" && cargo metadata --format-version 1 --locked --filter-platform "$RUST_TARGET") |
                grep -o "\"manifest_path\":\"[^\"]*/$name/Cargo.toml\"" | sed -e 's/^"manifest_path":"//' -e 's/"$//'
        done | sort -u)
    count=$(printf '%s\n' "$manifests" | grep -c . || true)
    [ "$count" = 1 ] ||
        die "expected one Direct3D renderer package among the dependencies and found $count. $PROG has to be adapted to the renderer in use."
    crate=$(dirname "$manifests")
    build_rs="$crate/build.rs"
    source="$crate/src/shaders.hlsl"
    [ -f "$source" ] || die "the renderer's shader source is not where it was: $source"
    grep -q GPUI_SHADERS_DIR "$build_rs" ||
        die "the renderer in $crate no longer takes ready shaders from GPUI_SHADERS_DIR. $PROG has to be adapted."
    modules=$(sed -n '/^const SHADER_MODULES/,/^];/p' "$build_rs" | grep -o '"[a-z_]*"' | tr -d '"')
    [ -n "$modules" ] || die "could not read the list of shaders from $build_rs"

    cargo_xwin build --release --locked --target "$RUST_TARGET" \
        --manifest-path "$SHIM/Cargo.toml" --target-dir "$TARGET_DIR/hlsl-compile"
    rm -rf "$dir"
    mkdir -p "$dir"
    cp "$TARGET_DIR/hlsl-compile/$RUST_TARGET/release/hlsl-compile.exe" "$LSYNC_D3DCOMPILER" "$source" "$dir/"
    [ -f "$dir/d3dcompiler_47.dll" ] || cp "$LSYNC_D3DCOMPILER" "$dir/d3dcompiler_47.dll"
    for module in $modules; do
        for pair in vertex:vs fragment:ps; do
            entry="${module}_${pair%%:*}"
            suffix=${pair##*:}
            out="${module}_${suffix}.cso"
            (cd "$dir" && run_wine ./hlsl-compile.exe "${suffix}_4_1" "$entry" "$out" shaders.hlsl) ||
                die "the shader $entry did not compile (see above)"
            # A compiled shader starts with the letters DXBC.
            [ "$(head -c 4 "$dir/$out" 2>/dev/null)" = DXBC ] || die "the shader compiler wrote no usable $out"
        done
    done
    rm -f "$dir/hlsl-compile.exe" "$dir/d3dcompiler_47.dll" "$dir/shaders.hlsl"
    export GPUI_SHADERS_DIR="$dir"
    say "compiled $(find "$dir" -name '*.cso' | wc -l | tr -d ' ') shaders into $dir"
}

# --- signing ----------------------------------------------------------------

# sign_file <file.exe>: signs it in place.
sign_file() {
    local args=(sign -pkcs12 "$WINDOWS_SIGN_PFX" -h sha256
        -ts "${WINDOWS_SIGN_TIMESTAMP_URL:-http://timestamp.digicert.com}")
    if [ -n "${WINDOWS_SIGN_PFX_PASSWORD:-}" ]; then
        args+=(-pass "$WINDOWS_SIGN_PFX_PASSWORD")
    fi
    osslsigncode "${args[@]}" -in "$1" -out "$1.signed"
    mv -f "$1.signed" "$1"
    say "signed: $1"
}

# --- build ------------------------------------------------------------------

build_all() {
    local release bin icon master committed base zip_path setup_path numeric iscc_args=()
    TARGET_DIR=$(cargo_target_dir)
    WORK="$TARGET_DIR/bundle/windows"
    STAGE="$WORK/$DIST_PREFIX"
    WINE_PREFIX="$TARGET_DIR/bundle/wine"
    rm -rf "$WORK"
    mkdir -p "$STAGE" "$DIST" "$WINE_PREFIX"

    compile_shaders

    # Link the C runtime statically so that the portable build starts on a
    # clean Windows without the Visual C++ redistributable. Left alone when the
    # caller already controls the Rust flags.
    if [ -z "${RUSTFLAGS:-}" ] && [ -z "${CARGO_ENCODED_RUSTFLAGS:-}" ] &&
        [ -z "${CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS:-}" ]; then
        export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS='-C target-feature=+crt-static'
    fi
    step "cargo xwin build --release --locked --target $RUST_TARGET"
    # shellcheck disable=SC2086  # word splitting of the package list is intended
    cargo_xwin build --release --locked --target "$RUST_TARGET" $CARGO_PACKAGES
    release="$TARGET_DIR/$RUST_TARGET/release"

    step "Building the Storj helper"
    GOOS=windows GOARCH=amd64 sh "$ROOT/helpers/storj/build.sh" "$STAGE"

    step "Staging files"
    for bin in $RUST_BINARIES; do
        if [ ! -f "$release/$bin.exe" ]; then
            if [ "$bin" = lsync-native-host ]; then
                die "cannot package: the browser native-messaging host '$bin.exe' was not built. It is the second [[bin]] of crates/ls-cli; add it there, then run this script again."
            fi
            die "cannot package: cargo did not produce $release/$bin.exe"
        fi
        cp "$release/$bin.exe" "$STAGE/"
    done
    [ -f "$STAGE/$STORJ_HELPER.exe" ] || die "cannot package: helpers/storj/build.sh did not produce $STORJ_HELPER.exe"
    cp "$ROOT/LICENSE" "$STAGE/LICENSE.txt"
    generate_notices "$STAGE/THIRD-PARTY-NOTICES.txt" -target "$RUST_TARGET"
    package_extension "$STAGE/extension"

    # Icon. resources/icons/icon.ico is used as it is when it was made from the
    # current master; otherwise ImageMagick converts the master, and without
    # ImageMagick the older .ico is used.
    icon="$STAGE/lumiere-sync.ico"
    master=$(icon_master)
    committed="$ROOT/resources/icons/icon.ico"
    if icons_match_master; then
        cp "$committed" "$icon"
    elif command -v magick >/dev/null 2>&1; then
        magick "$master" -define icon:auto-resize=256,128,64,48,32,24,16 "$icon"
    elif command -v convert >/dev/null 2>&1; then
        convert "$master" -define icon:auto-resize=256,128,64,48,32,24,16 "$icon"
    else
        warn "$master has changed since resources/icons/icon.ico was generated, and ImageMagick is not installed: using the older icon. Regenerate it with script/lib/make-icons.py."
        cp "$committed" "$icon"
    fi
    chmod 644 "$STAGE"/*.* "$STAGE"/extension/* 2>/dev/null || true

    if [ "$SIGNING" = 1 ]; then
        step "Signing the programs (Authenticode)"
        for bin in "$STAGE"/*.exe; do sign_file "$bin"; done
    else
        step "Signing: UNSIGNED"
        say "WINDOWS_SIGN_PFX is not set, so this build is UNSIGNED."
        say "Windows SmartScreen will warn users about it. It is fine for local testing."
    fi

    base="$DIST_PREFIX-$VERSION-windows-x86_64"
    zip_path="$DIST/$base.zip"
    setup_path="$DIST/$base.exe"

    step "Building the portable zip"
    rm -f "$zip_path"
    (cd "$WORK" && find "$DIST_PREFIX" -type f | sort | zip -q -X -9 "$zip_path" -@)
    [ -s "$zip_path" ] || die "zip did not produce $zip_path"

    if [ "$PORTABLE_ONLY" = 0 ]; then
        step "Building the installer (Inno Setup, with Wine)"
        rm -f "$setup_path"
        numeric="$(printf '%s' "$VERSION" | sed 's/[-+].*$//').0"
        iscc_args=(/Qp "/DAppVersion=$VERSION" "/DAppNumericVersion=$numeric"
            "/DStageDir=$(wine_path "$STAGE")" "/DOutputDir=$(wine_path "$DIST")"
            "/DOutputBaseFilename=$base" "$(wine_path "$RES/installer.iss")")
        run_wine "$ISCC" "${iscc_args[@]}" || die "Inno Setup failed (see above)"
        [ -s "$setup_path" ] || die "Inno Setup did not produce $setup_path"
        chmod 644 "$setup_path"
        if [ "$SIGNING" = 1 ]; then sign_file "$setup_path"; fi
    fi

    write_sha256sums

    step "Done"
    if [ "$PORTABLE_ONLY" = 0 ]; then say "  $setup_path"; fi
    say "  $zip_path"
    if [ "$PORTABLE_ONLY" = 1 ]; then say "NOTE: --portable-only given: the installer was NOT built."; fi
    if [ "$SIGNING" = 1 ]; then
        say "Signing: SIGNED (Authenticode); the uninstaller inside the installer is not signed."
    else
        say "Signing: UNSIGNED. Set WINDOWS_SIGN_PFX to sign."
    fi
    say "The installer registers the browser native-messaging host; users of the portable build turn it on in Settings (spec PKG-12)."
}

# --- container build --------------------------------------------------------

run_in_container() {
    local engine=${LSYNC_CONTAINER_ENGINE:-} image rust_version go_version with_inno=1 rc
    local cache=/src/target/container context="$RES/container"
    local build_args=() run_args=() script_args=()
    if [ -z "$engine" ]; then
        if command -v docker >/dev/null 2>&1; then
            engine=docker
        elif command -v podman >/dev/null 2>&1; then
            engine=podman
        fi
    fi
    if [ -z "$engine" ] || ! command -v "$engine" >/dev/null 2>&1; then
        missing "docker or podman (for --container)" "sudo apt-get install -y docker.io"
        finish_tool_check
    fi
    "$engine" info >/dev/null 2>&1 ||
        die "$engine is installed but not usable: is its service running, and may this user use it? ($engine info failed)"

    if [ "$CHECK_ONLY" = 1 ]; then
        say "All required tools are there."
        exit 0
    fi

    rust_version=$(sed -n 's/^channel *= *"\(.*\)".*/\1/p' "$ROOT/rust-toolchain.toml")
    go_version=$(awk '$1 == "go" { print $2; exit }' "$ROOT/helpers/storj/go.mod")
    [ -n "$rust_version" ] || die "could not read the toolchain channel from rust-toolchain.toml"
    [ -n "$go_version" ] || die "could not read the go version from helpers/storj/go.mod"
    if [ "$PORTABLE_ONLY" = 1 ]; then with_inno=0; fi
    image="lumiere-sync-build-windows:rust$rust_version-go$go_version-inno$with_inno"

    build_args=(--build-arg "RUST_VERSION=$rust_version" --build-arg "GO_VERSION=$go_version"
        --build-arg "WITH_INNO=$with_inno")
    if [ -n "${LSYNC_CONTAINER_BASE:-}" ]; then
        build_args+=(--build-arg "BASE=$LSYNC_CONTAINER_BASE")
    fi
    step "Building the container image $image with $engine"
    "$engine" build -t "$image" "${build_args[@]}" "$context"

    mkdir -p "$ROOT/target/container" "$DIST"
    run_args=(--rm -v "$ROOT:/src" -w /src
        -e "HOME=$cache/home" -e "CARGO_HOME=$cache/cargo" -e "CARGO_TARGET_DIR=$cache/target"
        -e "GOPATH=$cache/go" -e "GOCACHE=$cache/go-build" -e USER=builder
        -e LSYNC_IN_CONTAINER=1 -e LSYNC_NOTICES_TOOL -e SOURCE_DATE_EPOCH)
    if [ "$engine" = podman ]; then
        run_args+=(--userns=keep-id)
    else
        run_args+=(--user "$(id -u):$(id -g)")
    fi
    if [ "$SIGNING" = 1 ]; then
        # The key is shown to the container as a file it can only read.
        run_args+=(-v "$(cd "$(dirname "$WINDOWS_SIGN_PFX")" && pwd)/$(basename "$WINDOWS_SIGN_PFX"):/run/lsync-sign.pfx:ro"
            -e WINDOWS_SIGN_PFX=/run/lsync-sign.pfx -e WINDOWS_SIGN_PFX_PASSWORD -e WINDOWS_SIGN_TIMESTAMP_URL)
    fi
    if [ "$PORTABLE_ONLY" = 1 ]; then script_args+=(--portable-only); fi
    if [ "$SKIP_EXTENSION" = 1 ]; then script_args+=(--skip-extension); fi
    step "Running $PROG ${script_args[*]:-} in the container"
    set +e
    # shellcheck disable=SC2016  # $HOME and $@ are for the shell in the container
    "$engine" run "${run_args[@]}" "$image" \
        bash -c 'mkdir -p "$HOME" && exec bash script/bundle-windows.sh "$@"' bash ${script_args[@]+"${script_args[@]}"}
    rc=$?
    set -e
    exit "$rc"
}

# --- main -------------------------------------------------------------------

main() {
    parse_args "$@"
    case "$(uname -s)" in
        Linux) ;;
        MINGW* | MSYS*) die "$PROG is for Linux. On Windows run script\\bundle-windows.cmd." ;;
        *) die "$PROG builds on Linux only and this is $(uname -s)." ;;
    esac
    [ "$(uname -m)" = x86_64 ] || die "$PROG builds on x86_64 only and this machine is $(uname -m)."
    umask 022
    VERSION=$(workspace_version)
    if [ "$PORTABLE_ONLY" = 1 ]; then
        step "Lumiere Sync $VERSION: Windows bundle (x86_64, portable zip only), built on Linux"
    else
        step "Lumiere Sync $VERSION: Windows bundle (x86_64, installer and portable zip), built on Linux"
    fi
    check_signing_variables

    if [ "$USE_CONTAINER" = 1 ]; then
        run_in_container
    fi

    check_build_tools
    if [ "$CHECK_ONLY" = 1 ]; then
        say "All required tools are there."
        exit 0
    fi
    build_all
}

# Run only when executed, so that the functions can be sourced for testing.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    main "$@"
fi
