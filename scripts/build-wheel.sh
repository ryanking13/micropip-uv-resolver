#!/usr/bin/env bash
# Build the Pyodide wheel of micropip-uv-resolver into ./dist/pywheels: the Python
# package and the extension module micropip_uv_resolver._uv (uv's resolver, an
# Emscripten side module built from uv/crates/uv-resolver-py).
#
# Needs rustup, and uv (for uvx). The first run checks out uv into uv/uv-src
# (uv/scripts/setup.sh, ~15 GB for a fresh build) and installs Pyodide's
# cross-build environment and Emscripten (pyodide-build).
#
# Environment:
#   PYODIDE_VERSION        the Pyodide to build for (default 314.0.8)
#   PYODIDE_BUILD_VERSION  pyodide-build to use (default 0.39.4)
set -euo pipefail

HERE="$(cd "$(dirname "$0")/.." && pwd)"
PYODIDE_VERSION="${PYODIDE_VERSION:-314.0.8}"
PYODIDE_BUILD_VERSION="${PYODIDE_BUILD_VERSION:-0.39.4}"
pyodide() {
  uvx --python 3.14 --from pyodide-cli --with "pyodide-build==$PYODIDE_BUILD_VERSION" pyodide "$@"
}

# uv's checkout, its patch and this repository's crates; the Rust toolchain
# of uv/uv-src/rust-toolchain.toml (also in pyproject.toml's rust_toolchain).
UV_SETUP_EMSDK=0 "$HERE/uv/scripts/setup.sh"

pyodide xbuildenv install "$PYODIDE_VERSION"
pyodide xbuildenv install-emscripten
# Pyodide's Emscripten first on PATH (pyodide build checks its version)
# shellcheck disable=SC1091
source "$(pyodide config get emsdk_dir)/emsdk_env.sh" >/dev/null 2>&1

# Unwinding panics: PyO3 raises a panic in uv as a Python exception, instead
# of aborting the Pyodide runtime (uv's release profile aborts).
export CARGO_PROFILE_RELEASE_PANIC=unwind
pyodide build "$HERE" -o "$HERE/dist/pywheels"
