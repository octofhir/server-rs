#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
manifest=tests/library-consumer/Cargo.toml
# Build the consumer into the workspace's target directory: its own would duplicate every
# dependency build (several GB) next to the test crate.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
for feature in api config notifications cql core storage search search-canonical graphql; do
  cargo run --manifest-path "$manifest" --no-default-features --features "$feature"
  tree=$(cargo tree --color never --manifest-path "$manifest" --no-default-features --features "$feature" --edges normal,build --prefix none --format '{p}')
  if printf '%s\n' "$tree" | grep -E '^(axum|reqwest|hyper|hyper-util|rustls|native-tls|openssl|sqlx|sqlx-core|sqlx-postgres|lettre|aws-lc-rs) v'; then
    echo "Unexpected transport/database dependency in $feature consumer" >&2
    exit 1
  fi
done

for feature in core storage; do
  tree=$(cargo tree --color never --manifest-path "$manifest" --no-default-features --features "$feature" --edges normal,build --prefix none --format '{p}')
  if printf '%s\n' "$tree" | grep -E '^(tokio|futures-util) v'; then
    echo "Unexpected async event runtime in $feature consumer" >&2
    exit 1
  fi
done
tree=$(cargo tree --color never --manifest-path "$manifest" --no-default-features --features graphql --edges normal,build --prefix none --format '{p}')
if printf '%s\n' "$tree" | grep -E '^(octofhir-auth|rquickjs|octofhir-canonical-core|octofhir-canonical-manager|notify) v'; then
  echo "Server adapter leaked into GraphQL consumer" >&2
  exit 1
fi

# The server owns its SQL transport and catalog. Keep the embedded engine
# independent of the Banshee facade, database, config and LSP features.
cargo tree --color never --locked -p octofhir-server --edges normal,build --prefix none --format '{p} [{f}]' |
  awk '
    $1 ~ /^banshee($|[_-])/ {
      if ($1 !~ /^banshee_(syntax|lexer|parser|hir|completion|format)$/ || $0 !~ /\[\]( \(\*\))?$/) {
        print "Unexpected embedded SQL dependency or feature: " $0 > "/dev/stderr"
        failed = 1
      }
      if (version && version != $2) {
        print "Mixed Banshee versions: " version " and " $2 > "/dev/stderr"
        failed = 1
      }
      version = $2
    }
    END { exit failed }
  '
