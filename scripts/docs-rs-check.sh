#!/usr/bin/env bash

# Build docs for the supplied manifests or all publishable crates by default.
set -euo pipefail

manifests=("$@")
if [ "$#" -eq 0 ]; then
  paths=$(find . -name Cargo.toml -not -path '*/target/*' \
    -exec grep -q '^\[package\]' {} \; \
    ! -exec grep -q '^publish[[:space:]]*=[[:space:]]*false' {} \; -print | sort)
  mapfile -t manifests <<< "${paths:?No publishable crates found}"
fi

for manifest_path in "${manifests[@]}"; do
  if [ ! -f "$manifest_path" ]; then
    echo "Manifest not found: $manifest_path" >&2
    exit 1
  fi

  echo "Building docs for ${manifest_path}"
  cargo +"${RUSTUP_TOOLCHAIN:-nightly}" docs-rs --manifest-path="$manifest_path" --offline
done
