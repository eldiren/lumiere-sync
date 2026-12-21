#!/usr/bin/env bash
# Build every Windows and Linux package of Lumiere Sync with one command, on a
# Windows computer. The work is done by the two bundle scripts: the Windows one
# runs here, the Linux one in its release container. See docs/BUILDING.md.
#
# From cmd or PowerShell start script\bundle-all.cmd, from Git Bash this file.
set -euo pipefail

PROG="script/bundle-all"
# shellcheck source=script/lib/common.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/common.sh"

LINUX_FORMATS="deb flatpak appimage rpm"
WINDOWS_FORMATS="win-zip setup-exe"

usage() {
    cat <<'EOT'
Usage: script\bundle-all.cmd [FORMAT...] [--check] [--skip-extension] [--help]

Builds the Windows and Linux packages of this version into dist\. FORMAT is any
of the names below; with none, all six are built.

  win-zip    dist\LumiereSync-<version>-windows-x86_64.zip   portable build
  setup-exe  dist\LumiereSync-<version>-windows-x86_64.exe   installer
             (this one always builds win-zip as well)
  deb        dist\LumiereSync-<version>-linux-x86_64.deb
  flatpak    dist\LumiereSync-<version>-linux-x86_64.flatpak
  appimage   dist\LumiereSync-<version>-linux-x86_64.AppImage
  rpm        dist\LumiereSync-<version>-linux-x86_64.rpm

dist\SHA256SUMS covers everything in dist\. Older packages of the same version
are replaced; other versions are left alone.

Options:
  --check           only check that the required tools are there
  --skip-extension  do not build or include the browser extension
  -h, --help        show this help

Runs on Windows only, because the Windows packages need it. The Linux packages
are built in a container, so Docker Desktop has to be running. The macOS
packages need a Mac: script/bundle-macos.sh --dmg.

All tools are checked before anything is built, and none are installed. If one
system's build fails, the other is still built, a summary says what failed, and
the exit code is not zero.

Signing and other variables: see the --help of script\bundle-windows.cmd and
script/bundle-linux.sh.
EOT
}

# wanted <format>: was it asked for?
wanted() {
    case " $FORMATS " in *" $1 "*) return 0 ;; *) return 1 ;; esac
}

# Prints the file that a format produces.
output_of() {
    case "$1" in
        win-zip) printf '%s\n' "$DIST/$DIST_PREFIX-$VERSION-windows-x86_64.zip" ;;
        setup-exe) printf '%s\n' "$DIST/$DIST_PREFIX-$VERSION-windows-x86_64.exe" ;;
        appimage) printf '%s\n' "$DIST/$DIST_PREFIX-$VERSION-linux-$LINUX_ARCH.AppImage" ;;
        *) printf '%s\n' "$DIST/$DIST_PREFIX-$VERSION-linux-$LINUX_ARCH.$1" ;;
    esac
}

bundle_windows() {
    (cd "$ROOT" && MSYS_NO_PATHCONV=1 cmd.exe /d /c 'script\bundle-windows.cmd' "$@")
}

FORMATS=""
CHECK_ONLY=0
VERSION=""
LINUX_ARCH=x86_64

main() {
    local arg fmt out windows=() linux=() windows_args=() linux_args=(--container) failed=0 ok=1

    for arg in "$@"; do
        case "$arg" in
            -h | --help)
                usage
                exit 0
                ;;
            --check) CHECK_ONLY=1 ;;
            --skip-extension)
                windows_args+=(--skip-extension)
                linux_args+=(--skip-extension)
                ;;
            deb | flatpak | appimage | rpm | win-zip | setup-exe) FORMATS="$FORMATS $arg" ;;
            *) usage_error "unknown argument: $arg" ;;
        esac
    done
    if [ -z "$FORMATS" ]; then FORMATS="$WINDOWS_FORMATS $LINUX_FORMATS"; fi
    if wanted setup-exe; then FORMATS="$FORMATS win-zip"; fi
    for fmt in $WINDOWS_FORMATS; do if wanted "$fmt"; then windows+=("$fmt"); fi; done
    for fmt in $LINUX_FORMATS; do if wanted "$fmt"; then linux+=("$fmt"); fi; done
    if ! wanted setup-exe; then windows_args+=(--portable-only); fi

    case "$(uname -s)" in
        MINGW* | MSYS*) ;;
        *) die "$PROG runs on Windows only, because the Windows packages can only be built there. On this system use script/bundle-linux.sh or script/bundle-macos.sh." ;;
    esac
    VERSION=$(workspace_version)
    step "Lumiere Sync $VERSION: ${windows[*]} ${linux[*]}"

    # --- tool check: everything, before the first long build ----------------
    if [ "${#windows[@]}" -gt 0 ]; then
        bundle_windows --check "${windows_args[@]}" || ok=0
    fi
    if [ "${#linux[@]}" -gt 0 ]; then
        bash "$ROOT/script/bundle-linux.sh" --check "${linux_args[@]}" "${linux[@]}" || ok=0
    fi
    [ "$ok" = 1 ] || die "something is missing (see above). Nothing was built."
    if [ "$CHECK_ONLY" = 1 ]; then
        say "All required tools are there."
        exit 0
    fi

    # Remove this version's old packages, so that whatever is there at the end
    # was made by this run.
    for fmt in "${windows[@]}" "${linux[@]}"; do
        out=$(output_of "$fmt")
        rm -f "$out" "$out.asc"
    done
    rm -f "$DIST/SHA256SUMS"

    # One after the other: both use all processor cores, and both write
    # extension/dist and SHA256SUMS.
    if [ "${#windows[@]}" -gt 0 ]; then
        bundle_windows "${windows_args[@]}" || warn "the Windows build failed (see above)"
    fi
    if [ "${#linux[@]}" -gt 0 ]; then
        bash "$ROOT/script/bundle-linux.sh" "${linux_args[@]}" "${linux[@]}" ||
            warn "the Linux build failed, at least in part (see above)"
    fi

    step "Packages of Lumiere Sync $VERSION"
    for fmt in "${windows[@]}" "${linux[@]}"; do
        out=$(output_of "$fmt")
        # SHA256SUMS is written last, so a file that is not in it is unfinished.
        if [ -s "$out" ] && grep -qF "  ${out##*/}" "$DIST/SHA256SUMS" 2>/dev/null; then
            printf '  %-9s OK      dist/%s (%s)\n' "$fmt" "${out##*/}" "$(du -h "$out" | cut -f1)"
        else
            printf '  %-9s FAILED\n' "$fmt"
            failed=$((failed + 1))
        fi
    done
    if [ "$failed" -gt 0 ]; then die "$failed of the requested packages failed."; fi
}

main "$@"
