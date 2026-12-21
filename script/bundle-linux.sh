#!/usr/bin/env bash
# Build the Linux packages of Lumiere Sync: Flatpak, .deb, AppImage and .rpm,
# for the architecture of this machine. See docs/BUILDING.md and spec section 11.
set -euo pipefail

PROG="script/bundle-linux.sh"
# shellcheck source=script/lib/common.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/common.sh"

ALL_FORMATS="flatpak deb appimage rpm"
FLATPAK_RUNTIME_VERSION=${LSYNC_FLATPAK_RUNTIME_VERSION:-25.08}
RES="$ROOT/resources/linux"

usage() {
    cat <<'EOF'
Usage: script/bundle-linux.sh [FORMAT...] [--container] [--skip-extension] [--check]
                              [--help]

FORMAT is any of: flatpak deb appimage rpm. With none, all four are built.
Output, for the architecture of this machine (<arch> is x86_64 or aarch64):

  dist/LumiereSync-<version>-linux-<arch>.flatpak
  dist/LumiereSync-<version>-linux-<arch>.deb
  dist/LumiereSync-<version>-linux-<arch>.AppImage
  dist/LumiereSync-<version>-linux-<arch>.rpm
  dist/SHA256SUMS

The formats are independent: if one packager is missing or one format fails,
the others are still built, a summary says which failed, and the exit code is
not zero.

Options:
  --container       build inside the release container (old glibc, so the
                    packages also run on older distributions); needs Docker or
                    Podman. Image: resources/linux/container/Dockerfile.
  --skip-extension  do not build or include the browser extension
  --check           only check that the required tools are there
  -h, --help        show this help

Runs on Linux, and with --container also in Git Bash on Windows;
cross-compiling is not supported. Required tools are checked first and are never installed by this script.

Signing (optional; without it the packages are UNSIGNED and it says so):
  LINUX_GPG_KEY     GPG key id or fingerprint: writes a detached <file>.asc
                    next to each package and signs the Flatpak bundle

Other variables:
  APPIMAGETOOL                   path of appimagetool, if it is not on PATH
  LSYNC_FLATPAK_RUNTIME_VERSION  org.freedesktop.Platform version (default 25.08)
  LSYNC_CONTAINER_ENGINE         docker or podman (default: whichever exists)
  LSYNC_CONTAINER_BASE           base image for --container (default ubuntu:22.04)
  LSYNC_MAINTAINER               Maintainer field of the .deb
  LSYNC_NOTICES_TOOL             auto | about | license | metadata (default auto)
EOF
}

FORMATS=""
USE_CONTAINER=0
CHECK_ONLY=0
ON_WINDOWS=0

parse_args() {
    local arg
    for arg in "$@"; do
        case "$arg" in
            -h | --help)
                usage
                exit 0
                ;;
            --container) USE_CONTAINER=1 ;;
            --skip-extension) SKIP_EXTENSION=1 ;;
            --check) CHECK_ONLY=1 ;;
            flatpak | deb | appimage | rpm)
                case " $FORMATS " in
                    *" $arg "*) ;;
                    *) FORMATS="${FORMATS:+$FORMATS }$arg" ;;
                esac
                ;;
            *) usage_error "unknown argument: $arg" ;;
        esac
    done
    if [ -z "$FORMATS" ]; then
        FORMATS=$ALL_FORMATS
    fi
}

ext_of() {
    case "$1" in
        appimage) printf 'AppImage\n' ;;
        *) printf '%s\n' "$1" ;;
    esac
}

# --- install commands for this distribution ---------------------------------

PM=apt
detect_package_manager() {
    local ids=""
    if [ -r /etc/os-release ]; then
        # shellcheck disable=SC1091
        ids=$(. /etc/os-release && printf '%s %s' "${ID:-}" "${ID_LIKE:-}")
    fi
    case " $ids " in
        *" debian "* | *" ubuntu "*) PM=apt ;;
        *" fedora "* | *" rhel "* | *" centos "*) PM=dnf ;;
        *" arch "*) PM=pacman ;;
        *" suse "* | *" opensuse "*) PM=zypper ;;
        *) PM=apt ;;
    esac
}

# install_cmd <apt packages> <dnf packages> <pacman packages> <zypper packages>
install_cmd() {
    case "$PM" in
        apt) printf 'sudo apt-get install -y %s\n' "$1" ;;
        dnf) printf 'sudo dnf install -y %s\n' "$2" ;;
        pacman) printf 'sudo pacman -S --needed %s\n' "$3" ;;
        zypper) printf 'sudo zypper install -y %s\n' "$4" ;;
    esac
}

# pkg-config module : apt : dnf : pacman : zypper
DEV_LIBS="
wayland-client:libwayland-dev:wayland-devel:wayland:wayland-devel
xcb:libxcb1-dev:libxcb-devel:libxcb:libxcb-devel
x11-xcb:libx11-xcb-dev:libX11-devel:libx11:libX11-devel
xkbcommon:libxkbcommon-dev:libxkbcommon-devel:libxkbcommon:libxkbcommon-devel
xkbcommon-x11:libxkbcommon-x11-dev:libxkbcommon-x11-devel:libxkbcommon-x11:libxkbcommon-x11-devel
fontconfig:libfontconfig-dev:fontconfig-devel:fontconfig:fontconfig-devel
freetype2:libfreetype-dev:freetype-devel:freetype2:freetype2-devel
dbus-1:libdbus-1-dev:dbus-devel:dbus:dbus-1-devel
"

# --- tool check (PKG-1, PKG-9) ----------------------------------------------

# Tools that every format needs. Missing ones stop the script.
check_build_tools() {
    local line mod a d p z la="" ld="" lp="" lz="" mods="" go_version go_arch
    need_cmd cargo "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" "cargo (Rust)"
    # Distribution packages of Go are often too old for helpers/storj/go.mod,
    # so the install command is the official archive of exactly that version.
    go_version=$(awk '$1 == "go" { print $2; exit }' "$ROOT/helpers/storj/go.mod")
    case "$ARCH" in x86_64) go_arch=amd64 ;; aarch64) go_arch=arm64 ;; *) go_arch=$ARCH ;; esac
    need_cmd go "curl -fsSL https://go.dev/dl/go$go_version.linux-$go_arch.tar.gz | sudo tar -C /usr/local -xz && export PATH=\$PATH:/usr/local/go/bin" \
        "go (builds the Storj helper and the notices)"
    need_cmd cc "$(install_cmd build-essential 'gcc gcc-c++ make' base-devel 'gcc gcc-c++ make')" "cc (C toolchain)"
    need_cmd pkg-config "$(install_cmd pkg-config pkgconf-pkg-config pkgconf pkg-config)"
    if command -v pkg-config >/dev/null 2>&1; then
        for line in $DEV_LIBS; do
            IFS=: read -r mod a d p z <<EOF
$line
EOF
            if ! pkg-config --exists "$mod"; then
                mods="${mods:+$mods, }$mod"
                la="${la:+$la }$a" ld="${ld:+$ld }$d" lp="${lp:+$lp }$p" lz="${lz:+$lz }$z"
            fi
        done
        if [ -n "$mods" ]; then
            missing "Wayland/X11 development packages ($mods)" "$(install_cmd "$la" "$ld" "$lp" "$lz")"
        fi
    fi
    check_extension_tools "$(install_cmd nodejs nodejs nodejs nodejs)"
    if [ -n "${LINUX_GPG_KEY:-}" ]; then
        need_cmd gpg "$(install_cmd gnupg gnupg2 gnupg gpg2)" "gpg (LINUX_GPG_KEY is set)"
    fi
}

# packager_problem <format>: prints what is missing for one format, with the
# install command, or nothing when the format can be built.
packager_problem() {
    local tool
    case "$1" in
        deb)
            command -v dpkg-deb >/dev/null 2>&1 ||
                printf 'dpkg-deb is missing; install with: %s\n' "$(install_cmd dpkg dpkg dpkg dpkg)"
            ;;
        rpm)
            command -v rpmbuild >/dev/null 2>&1 ||
                printf 'rpmbuild is missing; install with: %s\n' "$(install_cmd rpm rpm-build rpm-tools rpm-build)"
            ;;
        appimage)
            tool=${APPIMAGETOOL:-appimagetool}
            command -v "$tool" >/dev/null 2>&1 ||
                printf 'appimagetool is missing; install with: %s\n' \
                    "mkdir -p ~/.local/bin && curl -fL -o ~/.local/bin/appimagetool https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$ARCH.AppImage && chmod +x ~/.local/bin/appimagetool   (and have ~/.local/bin on PATH, or set APPIMAGETOOL)"
            ;;
        flatpak)
            if ! command -v flatpak >/dev/null 2>&1 || ! command -v flatpak-builder >/dev/null 2>&1; then
                printf 'flatpak and flatpak-builder are missing; install with: %s\n' \
                    "$(install_cmd 'flatpak flatpak-builder librsvg2-common' 'flatpak flatpak-builder librsvg2' 'flatpak flatpak-builder librsvg' 'flatpak flatpak-builder gdk-pixbuf-loader-rsvg')"
            elif ! flatpak info "org.freedesktop.Platform//$FLATPAK_RUNTIME_VERSION" >/dev/null 2>&1 ||
                ! flatpak info "org.freedesktop.Sdk//$FLATPAK_RUNTIME_VERSION" >/dev/null 2>&1; then
                printf 'the Flatpak runtime %s is missing; install with: %s\n' "$FLATPAK_RUNTIME_VERSION" \
                    "flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo && flatpak install --user -y flathub org.freedesktop.Platform//$FLATPAK_RUNTIME_VERSION org.freedesktop.Sdk//$FLATPAK_RUNTIME_VERSION"
            fi
            ;;
    esac
}

# Results per format, in RESULT_<format>: "ok <file>" or "failed <reason>".
set_result() { printf -v "RESULT_$1" '%s' "$2"; }
get_result() {
    local name="RESULT_$1"
    printf '%s\n' "${!name:-}"
}

# --- signing (PKG-6) --------------------------------------------------------

gpg_sign() {
    gpg --batch --yes --local-user "$LINUX_GPG_KEY" --armor --detach-sign --output "$1.asc" "$1"
    say "signed: $1.asc"
}

# --- build once, then lay out per format ------------------------------------

# Builds everything into $STAGE: bin/, icons/, LICENSE, notices, extension/.
prepare_stage() {
    local target_dir feature_args bin size triple date
    target_dir=$(cargo_target_dir)
    WORK="$target_dir/bundle/linux"
    STAGE="$WORK/stage"
    rm -rf "$WORK"
    mkdir -p "$STAGE/bin" "$STAGE/icons" "$DIST"

    feature_args=$(app_feature_args wayland x11)
    step "cargo build --release --locked"
    # shellcheck disable=SC2086  # word splitting of the argument lists is intended
    (cd "$ROOT" && cargo build --release --locked $CARGO_PACKAGES $feature_args)

    step "Building the Storj helper"
    sh "$ROOT/helpers/storj/build.sh" "$STAGE/bin"

    for bin in $RUST_BINARIES; do
        if [ ! -f "$target_dir/release/$bin" ]; then
            if [ "$bin" = lsync-native-host ]; then
                die "cannot package: the browser native-messaging host '$bin' was not built. It is the second [[bin]] of crates/ls-cli; add it there, then run this script again."
            fi
            die "cannot package: cargo did not produce $target_dir/release/$bin"
        fi
        cp "$target_dir/release/$bin" "$STAGE/bin/$bin"
    done
    [ -f "$STAGE/bin/$STORJ_HELPER" ] || die "cannot package: helpers/storj/build.sh did not produce $STORJ_HELPER"
    chmod 755 "$STAGE/bin"/*

    cp "$ROOT/LICENSE" "$STAGE/LICENSE"
    triple=$(cd "$ROOT" && rustc -vV | sed -n 's/^host: //p')
    generate_notices "$STAGE/THIRD-PARTY-NOTICES.txt" -target "$triple"
    package_extension "$STAGE/extension"

    step "Preparing icons and metadata"
    for size in 16 24 32 48 64 128 256 512; do
        render_icon_png "$size" "$STAGE/icons/$size.png"
    done
    if [ -n "${SOURCE_DATE_EPOCH:-}" ]; then
        date=$(date -u -d "@$SOURCE_DATE_EPOCH" +%Y-%m-%d)
    else
        date=$(date -u +%Y-%m-%d)
    fi
    fill_template "$RES/$APP_ID.metainfo.xml.in" "$STAGE/$APP_ID.metainfo.xml" "VERSION=$VERSION" "DATE=$date"
}

# stage_tree <destination> <prefix>: installs the staged files as a Unix tree,
# for example stage_tree "$root" /usr.
stage_tree() {
    local p="$1$2" size
    rm -rf "$1"
    mkdir -p "$p/bin" "$p/lib/lumiere-sync" "$p/share/applications" "$p/share/metainfo" \
        "$p/share/doc/lumiere-sync" "$p/share/lumiere-sync"
    # All four programs live together: the application finds lsync-storj next
    # to its own executable. bin/ holds links for the two that users start.
    install -m 755 "$STAGE/bin/"* "$p/lib/lumiere-sync/"
    ln -s ../lib/lumiere-sync/lumiere-sync "$p/bin/lumiere-sync"
    ln -s ../lib/lumiere-sync/lsync "$p/bin/lsync"
    install -m 644 "$RES/$APP_ID.desktop" "$p/share/applications/$APP_ID.desktop"
    install -m 644 "$STAGE/$APP_ID.metainfo.xml" "$p/share/metainfo/$APP_ID.metainfo.xml"
    install -m 644 "$STAGE/LICENSE" "$STAGE/THIRD-PARTY-NOTICES.txt" "$p/share/doc/lumiere-sync/"
    for size in 16 24 32 48 64 128 256 512; do
        mkdir -p "$p/share/icons/hicolor/${size}x${size}/apps"
        install -m 644 "$STAGE/icons/$size.png" "$p/share/icons/hicolor/${size}x${size}/apps/$APP_ID.png"
    done
    if [ -d "$STAGE/extension" ]; then
        mkdir -p "$p/share/lumiere-sync/extension"
        install -m 644 "$STAGE/extension/"* "$p/share/lumiere-sync/extension/"
    fi
}

# Debian and RPM versions cannot contain "-": a pre-release 1.0.0-rc.1 becomes 1.0.0~rc.1.
package_version() { printf '%s\n' "$VERSION" | tr - '~'; }

deb_depends() {
    local tree=$1 found="" dir="$WORK/deb/shlibs"
    if command -v dpkg-shlibdeps >/dev/null 2>&1; then
        mkdir -p "$dir/debian"
        printf 'Source: lumiere-sync\n\nPackage: lumiere-sync\nArchitecture: any\n' >"$dir/debian/control"
        found=$(cd "$dir" && dpkg-shlibdeps -O "$tree/usr/lib/lumiere-sync/lumiere-sync" \
            "$tree/usr/lib/lumiere-sync/lsync" "$tree/usr/lib/lumiere-sync/lsync-native-host" 2>/dev/null |
            sed -n 's/^shlibs:Depends=//p') || found=""
    fi
    # Libraries that are loaded at run time and so are invisible to dpkg-shlibdeps.
    printf '%s\n' "${found:-libc6, libgcc-s1}, libwayland-client0, libxkbcommon0, libxkbcommon-x11-0, libxcb1, libfontconfig1, libfreetype6"
}

build_deb() {
    local out=$1 tree="$WORK/deb/root" arch size
    rm -rf "$WORK/deb"
    stage_tree "$tree" /usr
    arch=$(dpkg --print-architecture)
    size=$(du -sk "$tree/usr" | cut -f1)
    mkdir -p "$tree/DEBIAN"
    fill_template "$RES/deb/control.in" "$tree/DEBIAN/control" \
        "DEB_VERSION=$(package_version)" "DEB_ARCH=$arch" "INSTALLED_SIZE=$size" \
        "DEPENDS=$(deb_depends "$tree")" \
        "MAINTAINER=${LSYNC_MAINTAINER:-Lumiere Sync developers <noreply@lumiere-sync.invalid>}"
    install -m 755 "$RES/deb/postinst" "$RES/deb/prerm" "$tree/DEBIAN/"
    cat >"$tree/usr/share/doc/lumiere-sync/copyright" <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: Lumiere Sync

Files: *
Copyright: Lumiere Sync developers
License: GPL-3.0-only
 The full text is in /usr/share/doc/lumiere-sync/LICENSE. The licences of the
 included third-party software are in
 /usr/share/doc/lumiere-sync/THIRD-PARTY-NOTICES.txt.
EOF
    chmod 644 "$tree/DEBIAN/control" "$tree/usr/share/doc/lumiere-sync/copyright"
    chmod 755 "$tree/DEBIAN"
    dpkg-deb --root-owner-group -Zxz --build "$tree" "$out"
}

build_rpm() {
    local out=$1 tree="$WORK/rpm/root" top="$WORK/rpm/build" built
    rm -rf "$WORK/rpm"
    stage_tree "$tree" /usr
    rpmbuild -bb --target "$ARCH" \
        --define "_topdir $top" \
        --define "lsync_version $(package_version)" \
        --define "lsync_tree $tree" \
        "$RES/rpm/lumiere-sync.spec"
    built=$(find "$top/RPMS" -name '*.rpm' | head -n 1)
    [ -n "$built" ] || die "rpmbuild produced no .rpm"
    cp "$built" "$out"
}

build_appimage() {
    local out=$1 appdir="$WORK/appimage/LumiereSync.AppDir" tool=${APPIMAGETOOL:-appimagetool}
    rm -rf "$WORK/appimage"
    stage_tree "$appdir" /usr
    install -m 755 "$RES/appimage/AppRun" "$appdir/AppRun"
    install -m 644 "$RES/$APP_ID.desktop" "$appdir/$APP_ID.desktop"
    install -m 644 "$STAGE/icons/256.png" "$appdir/$APP_ID.png"
    ln -s "$APP_ID.png" "$appdir/.DirIcon"
    ARCH="$ARCH" "$tool" --no-appstream "$appdir" "$out"
    chmod 755 "$out"
}

build_flatpak() {
    local out=$1 dir="$WORK/flatpak" manifest gpg=""
    rm -rf "$dir"
    stage_tree "$dir/tree" ""
    manifest="$dir/$APP_ID.yml"
    fill_template "$RES/flatpak/$APP_ID.yml.in" "$manifest" \
        "RUNTIME_VERSION=$FLATPAK_RUNTIME_VERSION" "TREE=$dir/tree"
    if [ -n "${LINUX_GPG_KEY:-}" ]; then
        gpg="--gpg-sign=$LINUX_GPG_KEY"
    fi
    # shellcheck disable=SC2086  # $gpg is one optional argument
    flatpak-builder --force-clean --disable-rofiles-fuse $gpg \
        --state-dir="$dir/state" --repo="$dir/repo" "$dir/build" "$manifest"
    # shellcheck disable=SC2086
    flatpak build-bundle $gpg --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
        "$dir/repo" "$out" "$APP_ID"
}

# run_format <format>: builds one format without letting its failure stop the
# others (PKG-9), and records the result.
run_format() {
    local fmt=$1 out problem rc
    out="$DIST/$DIST_PREFIX-$VERSION-linux-$ARCH.$(ext_of "$fmt")"
    problem=$(packager_problem "$fmt")
    if [ -n "$problem" ]; then
        set_result "$fmt" "failed $problem"
        return 0
    fi
    step "Packaging: $fmt"
    rm -f "$out" "$out.asc"
    # A subshell with its own `set -e`, outside any `if`, so that the first
    # failing command ends this format and only this format.
    set +e
    (
        set -e
        "build_$fmt" "$out"
        [ -s "$out" ]
        if [ -n "${LINUX_GPG_KEY:-}" ]; then gpg_sign "$out"; fi
    )
    rc=$?
    set -e
    if [ "$rc" -eq 0 ]; then
        set_result "$fmt" "ok $out"
    else
        rm -f "$out" "$out.asc"
        set_result "$fmt" "failed the packaging step exited with code $rc (see the output above)"
    fi
}

# --- container build (PKG-9) ------------------------------------------------

run_in_container() {
    local engine=${LSYNC_CONTAINER_ENGINE:-} image rust_version go_version with_flatpak=0 rc fmt out
    local cache=/src/target/container src=$ROOT context="$RES/container"
    local build_args=() run_args=() script_args=()
    if [ -z "$engine" ]; then
        if command -v docker >/dev/null 2>&1; then
            engine=docker
        elif command -v podman >/dev/null 2>&1; then
            engine=podman
        fi
    fi
    if [ -z "$engine" ] || ! command -v "$engine" >/dev/null 2>&1; then
        missing "docker or podman (for --container)" "$(install_cmd docker.io podman podman podman)"
        finish_tool_check
    fi
    "$engine" info >/dev/null 2>&1 ||
        die "$engine is installed but not usable: is its service (on Windows: Docker Desktop) running, and may this user use it? ($engine info failed)"
    if [ -n "${LINUX_GPG_KEY:-}" ]; then
        need_cmd gpg "$(install_cmd gnupg gnupg2 gnupg gpg2)" "gpg (LINUX_GPG_KEY is set)"
        finish_tool_check
    fi

    if [ "$CHECK_ONLY" = 1 ]; then
        say "All required tools are there."
        exit 0
    fi

    if [ "$ON_WINDOWS" = 1 ]; then
        # The engine needs Windows paths for this computer and Unix paths for
        # the container; Git Bash must not rewrite either.
        src=$(cygpath -m "$ROOT")
        context=$(cygpath -m "$context")
        export MSYS_NO_PATHCONV=1
    fi

    rust_version=$(sed -n 's/^channel *= *"\(.*\)".*/\1/p' "$ROOT/rust-toolchain.toml")
    go_version=$(awk '$1 == "go" { print $2; exit }' "$ROOT/helpers/storj/go.mod")
    [ -n "$rust_version" ] || die "could not read the toolchain channel from rust-toolchain.toml"
    [ -n "$go_version" ] || die "could not read the go version from helpers/storj/go.mod"
    case " $FORMATS " in *" flatpak "*) with_flatpak=1 ;; esac
    image="lumiere-sync-build:rust$rust_version-go$go_version-flatpak$with_flatpak"

    build_args=(--build-arg "RUST_VERSION=$rust_version" --build-arg "GO_VERSION=$go_version"
        --build-arg "FLATPAK_RUNTIME_VERSION=$FLATPAK_RUNTIME_VERSION" --build-arg "WITH_FLATPAK=$with_flatpak")
    if [ -n "${LSYNC_CONTAINER_BASE:-}" ]; then
        build_args+=(--build-arg "BASE=$LSYNC_CONTAINER_BASE")
    fi
    step "Building the container image $image with $engine"
    "$engine" build -t "$image" "${build_args[@]}" "$context"

    mkdir -p "$ROOT/target/container" "$DIST"
    run_args=(--rm -v "$src:/src" -w /src
        -e "HOME=$cache/home" -e "CARGO_HOME=$cache/cargo" -e "CARGO_TARGET_DIR=$cache/target"
        -e "GOPATH=$cache/go" -e "GOCACHE=$cache/go-build"
        -e "LSYNC_FLATPAK_RUNTIME_VERSION=$FLATPAK_RUNTIME_VERSION"
        -e LSYNC_IN_CONTAINER=1 -e LSYNC_NOTICES_TOOL -e LSYNC_MAINTAINER -e SOURCE_DATE_EPOCH)
    if [ "$ON_WINDOWS" = 1 ]; then
        # Windows folders are slow inside the container, so the caches and the
        # build output live in a volume. Files in dist/ belong to the Windows
        # user whoever writes them.
        run_args+=(-v "lumiere-sync-build:$cache")
    elif [ "$engine" = podman ]; then
        run_args+=(--userns=keep-id)
    else
        run_args+=(--user "$(id -u):$(id -g)")
    fi
    if [ "$with_flatpak" = 1 ]; then
        run_args+=(--privileged) # flatpak-builder sandboxes its build with bubblewrap
    fi
    # shellcheck disable=SC2206  # FORMATS is a list of plain words
    script_args=($FORMATS)
    if [ "$SKIP_EXTENSION" = 1 ]; then
        script_args+=(--skip-extension)
    fi
    step "Running script/bundle-linux.sh ${script_args[*]} in the container"
    set +e
    # shellcheck disable=SC2016  # $HOME and $@ are for the shell in the container
    "$engine" run "${run_args[@]}" "$image" \
        bash -c 'mkdir -p "$HOME" && exec bash script/bundle-linux.sh "$@"' bash "${script_args[@]}"
    rc=$?
    set -e

    # Keys stay on the host: detached signatures are made here, afterwards.
    if [ -n "${LINUX_GPG_KEY:-}" ]; then
        for fmt in $FORMATS; do
            out="$DIST/$DIST_PREFIX-$VERSION-linux-$ARCH.$(ext_of "$fmt")"
            if [ -f "$out" ]; then gpg_sign "$out"; fi
        done
    else
        say "Signing: UNSIGNED (LINUX_GPG_KEY is not set)."
    fi
    exit "$rc"
}

# --- main -------------------------------------------------------------------

main() {
    local fmt result failed=0 built=0 problem buildable=0 unbuildable=0
    parse_args "$@"

    case "$(uname -s)" in
        Linux) ;;
        MINGW* | MSYS*)
            ON_WINDOWS=1
            [ "$USE_CONTAINER" = 1 ] ||
                die "$PROG builds on Windows only in a container: add --container."
            ;;
        *) die "$PROG builds on Linux only and this is $(uname -s). Cross-compiling is not supported (spec PKG-8); run it on Linux." ;;
    esac
    umask 022
    VERSION=$(workspace_version)
    ARCH=$(uname -m)
    detect_package_manager
    step "Lumiere Sync $VERSION: Linux packages ($FORMATS) for $ARCH"

    if [ "$USE_CONTAINER" = 1 ]; then
        run_in_container
    fi

    check_build_tools
    for fmt in $FORMATS; do
        problem=$(packager_problem "$fmt")
        if [ -n "$problem" ]; then
            warn "$fmt cannot be built and will be reported as FAILED: $problem"
            unbuildable=$((unbuildable + 1))
        else
            buildable=1
        fi
    done
    finish_tool_check
    if [ "$buildable" = 0 ]; then
        die "none of the requested formats can be packaged (see the install commands above). Nothing was built."
    fi

    if [ "$CHECK_ONLY" = 1 ]; then
        [ "$unbuildable" = 0 ] || die "$unbuildable of the requested formats cannot be packaged."
        say "All required tools are there."
        exit 0
    fi

    prepare_stage
    for fmt in $FORMATS; do
        run_format "$fmt"
    done

    for fmt in $FORMATS; do
        case "$(get_result "$fmt")" in ok\ *) built=1 ;; esac
    done
    if [ "$built" = 1 ]; then
        write_sha256sums
    fi

    step "Summary"
    for fmt in $FORMATS; do
        result=$(get_result "$fmt")
        case "$result" in
            ok\ *) printf '  %-9s OK      %s\n' "$fmt" "${result#ok }" ;;
            *)
                printf '  %-9s FAILED  %s\n' "$fmt" "${result#failed }"
                failed=$((failed + 1))
                ;;
        esac
    done
    if [ -n "${LINUX_GPG_KEY:-}" ]; then
        say "Signing: SIGNED with GPG key $LINUX_GPG_KEY (detached .asc files)."
    elif [ -n "${LSYNC_IN_CONTAINER:-}" ]; then
        say "Signing: not done in the container; the calling script signs afterwards if LINUX_GPG_KEY is set."
    else
        say "Signing: UNSIGNED. Set LINUX_GPG_KEY to sign. See docs/BUILDING.md."
    fi
    say "The .deb and .rpm register the browser native-messaging host when installed; AppImage and Flatpak users turn it on in Settings (spec PKG-12)."
    if [ "$failed" -gt 0 ]; then
        printf 'error: %d of the requested formats failed.\n' "$failed" >&2
        exit 1
    fi
}

# Run only when executed, so that the functions can be sourced for testing.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    main "$@"
fi
