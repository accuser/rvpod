#!/usr/bin/env bash
# Builds the browser module: rvpod-web as release wasm, then wasm-bindgen
# into web/pkg/, which the TypeScript package imports. Bundle the page with
# `npm run build` in web/ afterwards.
#
# wasm-bindgen's CLI must be the same version as the crate, or the module
# fails at load time. This script installs the pinned one if need be:
#
#   cargo install wasm-bindgen-cli --version =0.2.130 --locked

set -euo pipefail

# Keep in step with the `wasm-bindgen` pin in crates/rvpod-web/Cargo.toml.
WASM_BINDGEN_VERSION=0.2.130

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"

installed=$(wasm-bindgen --version 2>/dev/null | awk '{print $2}' || true)
if [ "$installed" != "$WASM_BINDGEN_VERSION" ]; then
    echo "installing wasm-bindgen-cli $WASM_BINDGEN_VERSION (found: ${installed:-none})" >&2
    cargo install wasm-bindgen-cli --version "=$WASM_BINDGEN_VERSION" --locked --force
fi

cargo build -p rvpod-web --target wasm32-unknown-unknown --release

rm -rf web/pkg
wasm-bindgen \
    --target web \
    --out-dir web/pkg \
    --out-name rvpod_web \
    target/wasm32-unknown-unknown/release/rvpod_web.wasm

ls -l web/pkg/rvpod_web_bg.wasm
