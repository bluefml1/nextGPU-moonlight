#!/bin/sh
# Build the browser OpenH264 decoder Moonlight Web loads from /libopenh264/decoder.js.
# Upstream leaves this file out of the repo. The release server serves static/, and
# npm run build copies web/libopenh264/decoder.js into dist/ before CI renames dist to static.
set -eu

ROOT="$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/web/libopenh264/decoder.js"
WORKDIR="${OPENH264_JS_SRC:-}"

if [ -z "$WORKDIR" ]; then
    WORKDIR="$(mktemp -d)"
    cleanup() { rm -rf "$WORKDIR"; }
    trap cleanup EXIT
    git clone --depth 1 https://github.com/MrCreativ3001/openh264-js.git "$WORKDIR"
    git -C "$WORKDIR" submodule update --init --depth 1
fi

if ! command -v docker >/dev/null 2>&1; then
    echo "docker is required to build decoder.js" >&2
    exit 1
fi

docker compose -f "$WORKDIR/docker-compose.yml" up --build --abort-on-container-exit
test -s "$WORKDIR/build/decoder.js"
cp "$WORKDIR/build/decoder.js" "$OUT"
echo "Wrote $OUT"
