# Shared helpers for script/bundle-macos.sh and script/bundle-linux.sh.
# Sourced, not executed. Must stay compatible with bash 3.2 (the bash that
# macOS ships): no associative arrays, no mapfile, no ${var,,}.
#
# The caller sets PROG (its name for messages) and `set -euo pipefail` first.
# shellcheck shell=bash
# shellcheck disable=SC2034  # the constants below are used by the scripts that source this file

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
DIST="$ROOT/dist"

APP_NAME="Lumiere Sync"
APP_ID="app.lumiere_sync.LumiereSync"
APP_EXE="lumiere-sync"
DIST_PREFIX="LumiereSync"
# Cargo packages to build and the binaries every bundle must contain (PKG-5).
CARGO_PACKAGES="-p ls-app -p ls-cli"
RUST_BINARIES="lumiere-sync lsync lsync-native-host"
STORJ_HELPER="lsync-storj"

export LC_ALL=C

say() { printf '%s\n' "$*"; }
step() { printf '\n==> %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}
usage_error() {
    printf 'error: %s\n' "$1" >&2
    printf 'Run "%s --help" for usage.\n' "$PROG" >&2
    exit 2
}

# --- version (PKG-4) --------------------------------------------------------

# Prints [workspace.package] version from the root Cargo.toml, the only source.
workspace_version() {
    local v
    v=$(awk '
        /^\[workspace\.package\]/ { inside = 1; next }
        /^\[/ { inside = 0 }
        inside && /^version[ \t]*=/ {
            sub(/^[^"]*"/, ""); sub(/".*$/, ""); print; exit
        }' "$ROOT/Cargo.toml")
    case "$v" in
        [0-9]*.[0-9]*.[0-9]*) printf '%s\n' "$v" ;;
        *) die "could not read [workspace.package] version from $ROOT/Cargo.toml (got '$v')" ;;
    esac
}

# --- tool checks (PKG-1) ----------------------------------------------------

MISSING_COUNT=0
MISSING_TEXT=""

# missing <what> <exact install command>
missing() {
    MISSING_COUNT=$((MISSING_COUNT + 1))
    MISSING_TEXT="${MISSING_TEXT}  - $1
      install with: $2
"
}

# need_cmd <command> <exact install command> [description]
need_cmd() {
    command -v "$1" >/dev/null 2>&1 || missing "${3:-$1}" "$2"
}

# Stops the script if anything was recorded with missing().
finish_tool_check() {
    if [ "$MISSING_COUNT" -gt 0 ]; then
        {
            printf 'error: %d required tool(s) are missing. Nothing was built.\n' "$MISSING_COUNT"
            printf 'This script does not install anything itself. Install them, then run it again:\n\n'
            printf '%s' "$MISSING_TEXT"
        } >&2
        exit 1
    fi
}

# --- cargo ------------------------------------------------------------------

# Prints the cargo target directory (honours CARGO_TARGET_DIR and config).
cargo_target_dir() {
    local d
    d=$(cd "$ROOT" && cargo metadata --format-version 1 --no-deps --locked |
        sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
    [ -n "$d" ] || die "could not determine the cargo target directory"
    printf '%s\n' "$d"
}

# app_feature_args <feature>...
# Prints "--features ls-app/a,ls-app/b" for those of the given GPUI features
# (spec 11.3) that crates/ls-app/Cargo.toml really declares, or nothing.
# Features are never invented: an undeclared one is reported and skipped.
app_feature_args() {
    local declared want list=""
    declared=$(awk '
        /^\[features\]/ { inside = 1; next }
        /^\[/ { inside = 0 }
        inside && /^[A-Za-z0-9_-]+[ \t]*=/ { sub(/[ \t]*=.*/, ""); print }
        ' "$ROOT/crates/ls-app/Cargo.toml")
    for want in "$@"; do
        if printf '%s\n' "$declared" | grep -qx -- "$want"; then
            list="${list:+$list,}ls-app/$want"
        else
            say "note: ls-app declares no '$want' feature; building without it." >&2
        fi
    done
    if [ -n "$list" ]; then
        printf -- '--features %s\n' "$list"
    fi
}

# --- checksums (PKG-3) ------------------------------------------------------

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1"
    else
        shasum -a 256 "$1"
    fi
}

# Rewrites dist/SHA256SUMS to cover every package file in dist/.
write_sha256sums() {
    (
        cd "$DIST" || exit 1
        : >SHA256SUMS.tmp
        for f in "$DIST_PREFIX"-*; do
            [ -f "$f" ] || continue
            case "$f" in *.asc) continue ;; esac
            sha256_of "$f" >>SHA256SUMS.tmp
        done
        mv -f SHA256SUMS.tmp SHA256SUMS
    )
    say "wrote $DIST/SHA256SUMS"
}

# --- third-party notices (PKG-5) --------------------------------------------

# generate_notices <output file> [arguments for third-party-notices.go]
generate_notices() {
    local out=$1
    shift
    step "Generating third-party notices"
    (cd "$ROOT" && go run "$ROOT/script/lib/third-party-notices.go" -root "$ROOT" -out "$out" "$@")
    [ -s "$out" ] || die "third-party notices were not written to $out"
}

# --- browser extension (PKG-12) ---------------------------------------------

SKIP_EXTENSION=0

# Records what is missing for the extension, unless --skip-extension was given.
check_extension_tools() {
    local node_install=$1
    if [ "$SKIP_EXTENSION" = 1 ]; then
        return 0
    fi
    need_cmd node "$node_install" "node (Node.js, builds the browser extension)"
    if [ ! -f "$ROOT/extension/build.mjs" ]; then
        missing "extension/build.mjs (the browser extension build script is not in this checkout)" \
            "restore the extension/ directory, or pass --skip-extension to bundle without the extension"
    fi
}

# package_extension <destination directory>: builds the extension and copies
# its zip files. With --skip-extension it only says so.
package_extension() {
    local dest=$1 f found=0
    if [ "$SKIP_EXTENSION" = 1 ]; then
        say "NOTE: --skip-extension given: the browser extension is NOT in this bundle."
        return 0
    fi
    step "Building the browser extension"
    (cd "$ROOT" && node extension/build.mjs)
    mkdir -p "$dest"
    # Only the archives of this version: extension/dist can hold older ones.
    for f in "$ROOT"/extension/dist/*-"$(workspace_version)".zip; do
        [ -f "$f" ] || continue
        cp "$f" "$dest/"
        found=1
    done
    [ "$found" = 1 ] || die "node extension/build.mjs produced no extension/dist/*-$(workspace_version).zip"
}

# --- icons ------------------------------------------------------------------

# The icon master: a 1024-pixel PNG. Every other icon file is made from it.
icon_master() {
    printf '%s\n' "$ROOT/resources/icons/png/icon-1024.png"
}

ICON_WARNED=0

# True when the pre-generated files in resources/icons/ were made from the
# current icon master. resources/icons/MASTER.sha256 records the master they
# came from (script/lib/make-icons.py writes it).
icons_match_master() {
    local stamp="$ROOT/resources/icons/MASTER.sha256" want have
    [ -f "$stamp" ] || return 1
    want=$(tr -d ' \r\n' <"$stamp")
    if command -v sha256sum >/dev/null 2>&1; then
        have=$(sha256sum <"$(icon_master)" | cut -d' ' -f1)
    else
        have=$(shasum -a 256 <"$(icon_master)" | cut -d' ' -f1)
    fi
    [ "$want" = "$have" ]
}

# render_icon_png <size> <output.png>
# Uses the pre-generated resources/icons/png/icon-<size>.png when it was made
# from the current master. Otherwise resizes the master with sips (macOS) or
# ImageMagick; without either it falls back to the pre-generated file and
# warns that it is out of date.
render_icon_png() {
    local size=$1 out=$2 master pre
    master=$(icon_master)
    pre="$ROOT/resources/icons/png/icon-$size.png"
    [ -f "$master" ] || die "the icon master is missing: $master"
    if [ "$size" = 1024 ]; then
        cp "$master" "$out"
    elif [ -f "$pre" ] && icons_match_master; then
        cp "$pre" "$out"
    elif command -v sips >/dev/null 2>&1; then
        sips -z "$size" "$size" "$master" --out "$out" >/dev/null
    elif command -v magick >/dev/null 2>&1; then
        magick "$master" -resize "${size}x${size}" "$out"
    elif [ -f "$pre" ]; then
        if [ "$ICON_WARNED" = 0 ]; then
            warn "$master has changed since the icons in resources/icons/ were generated, and neither sips nor ImageMagick is installed: using the older pre-generated icons. Regenerate them with script/lib/make-icons.py."
            ICON_WARNED=1
        fi
        cp "$pre" "$out"
    else
        die "cannot produce a ${size}px icon: install ImageMagick, or run script/lib/make-icons.py"
    fi
    [ -s "$out" ] || die "icon rendering produced no file: $out"
}

# --- templates --------------------------------------------------------------

# fill_template <template> <output> KEY=VALUE...   replaces @KEY@ with VALUE.
fill_template() {
    local src=$1 dst=$2 kv key val
    shift 2
    cp "$src" "$dst"
    for kv in "$@"; do
        key=${kv%%=*}
        val=${kv#*=}
        # Escape what is special on the right-hand side of sed s|||.
        val=$(printf '%s' "$val" | sed -e 's/[\\&|]/\\&/g')
        sed -e "s|@${key}@|${val}|g" "$dst" >"$dst.tmp"
        mv -f "$dst.tmp" "$dst"
    done
    if grep -n '@[A-Z_][A-Z_]*@' "$dst" >&2; then
        die "unfilled placeholder left in $dst (from $src)"
    fi
}
