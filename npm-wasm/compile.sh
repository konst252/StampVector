#!/usr/bin/env bash
# Build the engine from the staged, vendored Rust workspace.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=$(realpath -m "${1:?pass an output directory}")
mkdir -p "$out"
export CARGO_TARGET_DIR="$(realpath -m "${CARGO_TARGET_DIR:-$out/target}")"
cd "$here/../rust"
cargo rustc --release --locked --offline -p trace-prototype --target wasm32-unknown-emscripten -- \
  -C link-arg=-sMODULARIZE=1 -C link-arg=-sEXPORT_ES6=1 \
  -C link-arg=-sEXPORTED_FUNCTIONS=_convert_image,_main -C link-arg=-sEXPORTED_RUNTIME_METHODS=FS \
  -C link-arg=-sALLOW_MEMORY_GROWTH=1 -C link-arg=-sSTACK_SIZE=4194304 \
  -C link-arg=-sENVIRONMENT=web,worker -C link-arg=-sSINGLE_FILE=1
cp "$CARGO_TARGET_DIR/wasm32-unknown-emscripten/release/trace-prototype.js" "$out/engine.mjs"
cp "$here/"{package.json,index.mjs,index.d.ts,README.md} "$out/"
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$out/rust-std-COPYRIGHT-library.html"
cp "$(dirname "$(command -v emcc)")/LICENSE" "$out/emscripten-LICENSE"
