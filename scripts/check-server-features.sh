#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

# The image and release builds keep Cargo defaults. Local API commands opt out.
server=(--locked -p octofhir-server --edges normal --color never)
features=$(cargo tree "${server[@]}" --depth 0 --format '{f}')
for feature in embed-ui mimalloc graphql lsp parquet; do
  if [[ ",$features," != *",$feature,"* ]]; then
    echo "Default server is missing $feature" >&2
    exit 1
  fi
done

minimal=$(cargo tree "${server[@]}" --no-default-features --features mimalloc --prefix none --format '{p}')
if grep -E '^(octofhir-graphql|async-graphql|async-lsp|fml-lsp|parquet|arrow-array) v' <<<"$minimal"; then
  echo "Unexpected dependency in the minimal server" >&2
  exit 1
fi
