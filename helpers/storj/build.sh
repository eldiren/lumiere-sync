#!/bin/sh
# Build the Storj helper. Pure Go: no C toolchain is needed on any OS.
# Usage: build.sh [output-dir]   (default: ./bin next to this script)
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=${1:-"$here/bin"}
mkdir -p "$out"
out=$(cd "$out" && pwd)
exe=lsync-storj
case "$(go env GOOS)" in windows) exe=lsync-storj.exe ;; esac
cd "$here"
CGO_ENABLED=0 go build -trimpath -ldflags "-s -w" -o "$out/$exe" .
echo "built $out/$exe"
