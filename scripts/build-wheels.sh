#!/usr/bin/env bash
# Build the wheels the tests load into Pyodide, into ./dist/wheels:
#   - micropip: the release from PyPI (MICROPIP_VERSION, default 0.12.0), or
#     built from MICROPIP_DIR (a micropip checkout; needs its vendored
#     packaging submodule populated) to test against an unreleased micropip
#   - micropip-uv-resolver, from this repository
set -euo pipefail

HERE="$(cd "$(dirname "$0")/.." && pwd)"
MICROPIP_VERSION="${MICROPIP_VERSION:-0.12.0}"

rm -rf "$HERE/dist/wheels"
mkdir -p "$HERE/dist/wheels"
if [ -n "${MICROPIP_DIR:-}" ]; then
  (cd "$MICROPIP_DIR" && uv build -q --wheel -o "$HERE/dist/wheels" .)
else
  uvx pip download -q --no-deps --only-binary=:all: -d "$HERE/dist/wheels" "micropip==$MICROPIP_VERSION"
fi
(cd "$HERE" && uv build -q --wheel -o "$HERE/dist/wheels" .)
ls "$HERE/dist/wheels"
