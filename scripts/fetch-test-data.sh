#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

CACHE="target/test-cache"
mkdir -p "$CACHE"

# Pyodide (8 MB wasm)
if [ ! -f "$CACHE/pyodide.asm.wasm" ]; then
  echo "Downloading pyodide.asm.wasm..."
  curl -L -o "$CACHE/pyodide.asm.wasm" \
    "https://cdn.jsdelivr.net/pyodide/v0.29.3/full/pyodide.asm.wasm"
fi

# CPython WASI (28 MB wasm + stdlib)
if [ ! -f "$CACHE/cpython-wasi/python.wasm" ]; then
  echo "Downloading CPython WASI..."
  curl -L -o /tmp/cpython-wasi.zip \
    "https://github.com/brettcannon/cpython-wasi-build/releases/download/v3.13.13/python-3.13.13-wasi_sdk-24.zip"
  unzip -o /tmp/cpython-wasi.zip -d "$CACHE/cpython-wasi"
  rm /tmp/cpython-wasi.zip
fi

echo "Test data ready in $CACHE"
ls -lh "$CACHE/pyodide.asm.wasm" "$CACHE/cpython-wasi/python.wasm"
