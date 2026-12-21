#!/usr/bin/env bash
# Build the macOS bundle of Lumiere Sync: a universal (arm64 + x86_64) .app,
# and with --dmg also a disk image. See docs/BUILDING.md and spec section 11.
set -euo pipefail

PROG="script/bundle-macos.sh"
# shellcheck source=script/lib/common.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib/common.sh"

TARGETS="aarch64-apple-darwin x86_64-apple-darwin"
BUNDLE_NAME="$APP_NAME.app"

usage() {
    cat <<'EOF'
Usage: script/bundle-macos.sh [--dmg] [--skip-extension] [--help]

Builds "Lumiere Sync.app" as a universal binary (arm64 + x86_64) and writes

  dist/LumiereSync-<version>-macos-universal.app       the bundle
  dist/LumiereSync-<version>-macos-universal.app.zip   the same bundle, zipped
  dist/LumiereSync-<version>-macos-universal.dmg       only with --dmg
  dist/SHA256SUMS

Options:
  --dmg             also build the disk image
  --skip-extension  do not build or include the browser extension
  -h, --help        show this help

Runs on macOS only; cross-compiling is not supported. Required tools are
checked first and are never installed by this script.

Signing (optional; without it the build is UNSIGNED and says so):
  MACOS_CODESIGN_IDENTITY         "Developer ID Application: Name (TEAMID)"
Notarization (optional; needs the identity above), one of:
  MACOS_NOTARY_KEYCHAIN_PROFILE   profile made by "xcrun notarytool store-credentials"
  MACOS_NOTARY_APPLE_ID, MACOS_NOTARY_TEAM_ID, MACOS_NOTARY_PASSWORD
  MACOS_NOTARY_KEY_PATH, MACOS_NOTARY_KEY_ID, MACOS_NOTARY_ISSUER_ID

Other variables:
  MACOSX_DEPLOYMENT_TARGET        oldest macOS to support (default 11.0)
  LSYNC_NOTICES_TOOL              auto | about | license | metadata (default auto)
EOF
}

WANT_DMG=0
for arg in "$@"; do
    case "$arg" in
        -h | --help)
            usage
            exit 0
            ;;
        --dmg) WANT_DMG=1 ;;
        --skip-extension) SKIP_EXTENSION=1 ;;
        *) usage_error "unknown argument: $arg" ;;
    esac
done

if [ "$(uname -s)" != "Darwin" ]; then
    die "$PROG builds on macOS only and this is $(uname -s). Cross-compiling is not supported (spec PKG-8); run it on a Mac."
fi

# --- tool check (PKG-1) -----------------------------------------------------

check_tools() {
    local t sysroot notary_modes=0
    need_cmd cargo "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" "cargo (Rust)"
    need_cmd go "brew install go" "go (builds the Storj helper and the notices)"
    if ! xcode-select -p >/dev/null 2>&1; then
        missing "Xcode" 'open "macappstore://apps.apple.com/app/xcode/id497799835"   then: sudo xcode-select -s /Applications/Xcode.app/Contents/Developer && sudo xcodebuild -license accept'
    elif ! xcrun -sdk macosx -f metal >/dev/null 2>&1; then
        missing "Metal shader tools (part of full Xcode; the Command Line Tools alone do not have them)" \
            'sudo xcode-select -s /Applications/Xcode.app/Contents/Developer && xcodebuild -downloadComponent MetalToolchain'
    fi
    for t in lipo codesign iconutil sips ditto plutil; do
        need_cmd "$t" "xcode-select --install" "$t (macOS developer tool)"
    done
    if [ "$WANT_DMG" = 1 ]; then
        need_cmd hdiutil "hdiutil is part of macOS; restore /usr/bin/hdiutil" "hdiutil"
    fi
    if command -v cargo >/dev/null 2>&1; then
        sysroot=$(cd "$ROOT" && rustc --print sysroot)
        for t in $TARGETS; do
            if [ ! -d "$sysroot/lib/rustlib/$t" ]; then
                missing "Rust target $t (for the universal binary)" "rustup target add $t"
            fi
        done
    fi
    check_extension_tools "brew install node"
    if [ -n "${MACOS_NOTARY_KEYCHAIN_PROFILE:-}" ]; then notary_modes=1; fi
    if [ -n "${MACOS_NOTARY_APPLE_ID:-}" ]; then notary_modes=1; fi
    if [ -n "${MACOS_NOTARY_KEY_PATH:-}" ]; then notary_modes=1; fi
    if [ "$notary_modes" = 1 ] && [ -z "${MACOS_CODESIGN_IDENTITY:-}" ]; then
        die "notarization variables are set but MACOS_CODESIGN_IDENTITY is not: only a signed bundle can be notarized"
    fi
    if [ "$notary_modes" = 1 ]; then
        xcrun -f notarytool >/dev/null 2>&1 || missing "notarytool (Xcode 13 or later)" "update Xcode from the App Store"
        xcrun -f stapler >/dev/null 2>&1 || missing "stapler (Xcode)" "update Xcode from the App Store"
    fi
    finish_tool_check
}

# --- signing (PKG-6) --------------------------------------------------------

SIGN_STATE="UNSIGNED"

notary_args() {
    if [ -n "${MACOS_NOTARY_KEYCHAIN_PROFILE:-}" ]; then
        printf '%s\n' --keychain-profile "$MACOS_NOTARY_KEYCHAIN_PROFILE"
    elif [ -n "${MACOS_NOTARY_APPLE_ID:-}" ]; then
        : "${MACOS_NOTARY_TEAM_ID:?MACOS_NOTARY_TEAM_ID is required with MACOS_NOTARY_APPLE_ID}"
        : "${MACOS_NOTARY_PASSWORD:?MACOS_NOTARY_PASSWORD is required with MACOS_NOTARY_APPLE_ID}"
        printf '%s\n' --apple-id "$MACOS_NOTARY_APPLE_ID" --team-id "$MACOS_NOTARY_TEAM_ID" --password "$MACOS_NOTARY_PASSWORD"
    elif [ -n "${MACOS_NOTARY_KEY_PATH:-}" ]; then
        : "${MACOS_NOTARY_KEY_ID:?MACOS_NOTARY_KEY_ID is required with MACOS_NOTARY_KEY_PATH}"
        : "${MACOS_NOTARY_ISSUER_ID:?MACOS_NOTARY_ISSUER_ID is required with MACOS_NOTARY_KEY_PATH}"
        printf '%s\n' --key "$MACOS_NOTARY_KEY_PATH" --key-id "$MACOS_NOTARY_KEY_ID" --issuer "$MACOS_NOTARY_ISSUER_ID"
    fi
}

can_notarize() {
    [ -n "${MACOS_NOTARY_KEYCHAIN_PROFILE:-}${MACOS_NOTARY_APPLE_ID:-}${MACOS_NOTARY_KEY_PATH:-}" ]
}

# notarize <file to submit (.zip or .dmg)> <thing to staple (.app or .dmg)>
notarize() {
    local args=() line
    while IFS= read -r line; do args+=("$line"); done < <(notary_args)
    step "Notarizing $(basename "$1") (this waits for Apple)"
    xcrun notarytool submit "$1" --wait "${args[@]}"
    xcrun stapler staple "$2"
}

sign_app() {
    local app=$1 exe
    if [ -z "${MACOS_CODESIGN_IDENTITY:-}" ]; then
        step "Signing: UNSIGNED"
        say "MACOS_CODESIGN_IDENTITY is not set, so this build is UNSIGNED (ad-hoc signature only)."
        say "Gatekeeper will refuse it on other Macs. It is fine for local testing."
        codesign --force --sign - "$app/Contents/MacOS/lsync" "$app/Contents/MacOS/lsync-native-host" "$app/Contents/MacOS/$STORJ_HELPER"
        codesign --force --sign - "$app"
        return 0
    fi
    step "Signing with: $MACOS_CODESIGN_IDENTITY"
    for exe in lsync lsync-native-host "$STORJ_HELPER"; do
        codesign --force --timestamp --options runtime \
            --entitlements "$ROOT/resources/macos/entitlements.plist" \
            --sign "$MACOS_CODESIGN_IDENTITY" "$app/Contents/MacOS/$exe"
    done
    codesign --force --timestamp --options runtime \
        --entitlements "$ROOT/resources/macos/entitlements.plist" \
        --sign "$MACOS_CODESIGN_IDENTITY" "$app"
    codesign --verify --deep --strict --verbose=2 "$app"
    SIGN_STATE="SIGNED ($MACOS_CODESIGN_IDENTITY), NOT NOTARIZED"
}

# --- build ------------------------------------------------------------------

main() {
    local version target_dir work app macos res t bin feature_args min_macos build_version
    local out_base out_app out_zip out_dmg iconset size px dmg_stage

    version=$(workspace_version)
    step "Lumiere Sync $version: macOS bundle (universal)"
    check_tools

    min_macos=${MACOSX_DEPLOYMENT_TARGET:-11.0}
    export MACOSX_DEPLOYMENT_TARGET="$min_macos"
    target_dir=$(cargo_target_dir)
    work="$target_dir/bundle/macos"
    app="$work/$BUNDLE_NAME"
    macos="$app/Contents/MacOS"
    res="$app/Contents/Resources"
    rm -rf "$work"
    mkdir -p "$macos" "$res" "$DIST"

    feature_args=$(app_feature_args font-kit)
    for t in $TARGETS; do
        step "cargo build --release --locked --target $t"
        # shellcheck disable=SC2086  # word splitting of the argument lists is intended
        (cd "$ROOT" && cargo build --release --locked --target "$t" $CARGO_PACKAGES $feature_args)
    done

    step "Building the Storj helper (arm64 and x86_64)"
    GOARCH=arm64 sh "$ROOT/helpers/storj/build.sh" "$work/go-arm64"
    GOARCH=amd64 sh "$ROOT/helpers/storj/build.sh" "$work/go-amd64"

    step "Assembling $BUNDLE_NAME"
    for bin in $RUST_BINARIES; do
        for t in $TARGETS; do
            if [ ! -f "$target_dir/$t/release/$bin" ]; then
                if [ "$bin" = lsync-native-host ]; then
                    die "cannot package: the browser native-messaging host '$bin' was not built for $t. It is the second [[bin]] of crates/ls-cli; add it there, then run this script again."
                fi
                die "cannot package: cargo did not produce $target_dir/$t/release/$bin"
            fi
        done
        lipo -create -output "$macos/$bin" \
            "$target_dir/aarch64-apple-darwin/release/$bin" "$target_dir/x86_64-apple-darwin/release/$bin"
    done
    lipo -create -output "$macos/$STORJ_HELPER" "$work/go-arm64/$STORJ_HELPER" "$work/go-amd64/$STORJ_HELPER"
    chmod 755 "$macos"/*
    for bin in $RUST_BINARIES $STORJ_HELPER; do
        say "  $bin: $(lipo -archs "$macos/$bin")"
    done

    cp "$ROOT/LICENSE" "$res/LICENSE"
    generate_notices "$res/THIRD-PARTY-NOTICES.txt" \
        -target aarch64-apple-darwin -target x86_64-apple-darwin -goarch arm64,amd64
    package_extension "$res/extension"

    step "Building the icon"
    iconset="$work/AppIcon.iconset"
    mkdir -p "$iconset"
    render_icon_png 1024 "$work/icon-1024.png"
    for size in 16 32 128 256 512; do
        px=$((size * 2))
        sips -z "$size" "$size" "$work/icon-1024.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
        sips -z "$px" "$px" "$work/icon-1024.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
    done
    iconutil -c icns -o "$res/AppIcon.icns" "$iconset"

    # CFBundleVersion must be numeric: drop any pre-release or build suffix.
    build_version=${version%%[-+]*}
    fill_template "$ROOT/resources/macos/Info.plist.in" "$app/Contents/Info.plist" \
        "VERSION=$version" "BUILD_VERSION=$build_version" "MIN_MACOS=$min_macos" \
        "APP_NAME=$APP_NAME" "APP_ID=$APP_ID" "APP_EXE=$APP_EXE"
    plutil -lint "$app/Contents/Info.plist"

    sign_app "$app"

    out_base="$DIST/$DIST_PREFIX-$version-macos-universal"
    out_app="$out_base.app"
    out_zip="$out_base.app.zip"
    out_dmg="$out_base.dmg"
    rm -rf "$out_app" "$out_zip"
    ditto -c -k --keepParent "$app" "$out_zip"
    if [ -n "${MACOS_CODESIGN_IDENTITY:-}" ] && can_notarize; then
        notarize "$out_zip" "$app"
        rm -f "$out_zip"
        ditto -c -k --keepParent "$app" "$out_zip" # zip again, now with the stapled ticket
        SIGN_STATE="SIGNED (Developer ID) and NOTARIZED"
    fi
    ditto "$app" "$out_app"

    if [ "$WANT_DMG" = 1 ]; then
        step "Building the disk image"
        dmg_stage="$work/dmg"
        mkdir -p "$dmg_stage"
        ditto "$app" "$dmg_stage/$BUNDLE_NAME"
        ln -s /Applications "$dmg_stage/Applications"
        rm -f "$out_dmg"
        hdiutil create -volname "$APP_NAME" -srcfolder "$dmg_stage" -fs HFS+ -format UDZO -ov "$out_dmg"
        if [ -n "${MACOS_CODESIGN_IDENTITY:-}" ]; then
            codesign --force --timestamp --sign "$MACOS_CODESIGN_IDENTITY" "$out_dmg"
            if can_notarize; then
                notarize "$out_dmg" "$out_dmg"
            fi
        fi
    fi

    write_sha256sums

    step "Done"
    say "  $out_app"
    say "  $out_zip"
    if [ "$WANT_DMG" = 1 ]; then say "  $out_dmg"; fi
    say "Signing: $SIGN_STATE"
    if [ "$SIGN_STATE" = "UNSIGNED" ]; then
        say "  Set MACOS_CODESIGN_IDENTITY (and the MACOS_NOTARY_* variables) to sign and notarize. See docs/BUILDING.md."
    fi
    say "The .app does not register the browser native-messaging host by itself; users turn it on in Settings (spec PKG-12)."
}

main
