#!/bin/sh
# Build the zellij plugin first: the zag binary embeds it.
set -e
cd "$(dirname "$0")"
cargo build --release --target wasm32-wasip1 --manifest-path plugin/Cargo.toml
cargo install --path . "$@"
