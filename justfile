# OctoFHIR Development Commands
# Run `just --list` to see all available commands

# Variables (override via environment)
set export := true
CONFIG := "octofhir.toml"
RUST_LOG := "info"
OTEL_EXPORTER_OTLP_ENDPOINT := "http://localhost:4318"

# Default recipe - show available commands
default:
    @just --list

# Build all crates in workspace
build:
    RUST_LOG={{RUST_LOG}} cargo build

# Run server with config file (builds UI bundle first)
run:
    pnpm -C ui install
    pnpm -C ui build
    OCTOFHIR_CONFIG={{CONFIG}} \
    RUST_LOG={{RUST_LOG}} \
    OTEL_EXPORTER_OTLP_ENDPOINT={{OTEL_EXPORTER_OTLP_ENDPOINT}} \
    cargo run --bin octofhir-server

# Keep the API build, watch, check and test commands on the same Cargo profile.
api_features := "mimalloc"
api_flags := "--locked --profile dev-fast -p octofhir-server --no-default-features --features " + api_features

# Minimal backend. Example with GraphQL enabled: just api_features=mimalloc,graphql api
build-api:
    OCTOFHIR_EMBED_GIT_INFO=0 cargo build {{api_flags}} --bin octofhir-server

# Optional local Forge build. Keep its compiler artifacts separate from Cargo.
forge-build-api:
    CARGO_TARGET_DIR="$PWD/target/forge-dev" OCTOFHIR_EMBED_GIT_INFO=0 forge build {{api_flags}} --bin octofhir-server

# Start the Forge-built API with the same configuration as just api.
[positional-arguments]
forge-api *args: forge-build-api
    OCTOFHIR_CONFIG={{quote(CONFIG)}} ./target/forge-dev/dev-fast/octofhir-server "$@"

# Start the API without a frontend build. Use just ui-dev in a second terminal.
api:
    OCTOFHIR_CONFIG={{CONFIG}} OCTOFHIR_EMBED_GIT_INFO=0 cargo run {{api_flags}} --bin octofhir-server

# Watch backend sources and manifests only (requires cargo-watch).
dev:
    OCTOFHIR_CONFIG={{CONFIG}} OCTOFHIR_EMBED_GIT_INFO=0 cargo watch -w crates -w Cargo.toml -w Cargo.lock -x 'run {{api_flags}} --bin octofhir-server'

# Type-check the API without linking the binary or building integration tests.
check-api target="--bin octofhir-server":
    OCTOFHIR_EMBED_GIT_INFO=0 cargo check {{api_flags}} {{target}}

# Check server library changes on save. Run check-api for main.rs as well.
watch-api:
    OCTOFHIR_EMBED_GIT_INFO=0 cargo watch -w crates -w Cargo.toml -w Cargo.lock -x 'check {{api_flags}} --lib'

# Check a workspace library in isolation with its default features.
check-crate package *args:
    OCTOFHIR_EMBED_GIT_INFO=0 cargo check --locked --profile dev-fast --lib -p {{quote(package)}} {{args}}

# Run only this library's unit tests, without linking the server.
test-crate package *args:
    OCTOFHIR_EMBED_GIT_INFO=0 cargo test --locked --profile dev-fast --lib -p {{quote(package)}} {{args}}

# Rerun one workspace crate's unit tests when its sources or manifests change.
watch-crate package:
    OCTOFHIR_EMBED_GIT_INFO=0 cargo watch -w {{quote("crates/" + package)}} -w Cargo.toml -w Cargo.lock -- cargo test --locked --profile dev-fast --lib -p {{quote(package)}}

# Run server unit tests, optionally filtered by name.
test-api filter="":
    OCTOFHIR_EMBED_GIT_INFO=0 cargo test {{api_flags}} --lib {{quote(filter)}}

# Run one server integration suite, optionally filtered by test name.
test-suite suite filter="":
    OCTOFHIR_EMBED_GIT_INFO=0 cargo test {{api_flags}} --test {{quote(suite)}} {{quote(filter)}}

# Watch the server with the previously built console embedded.
dev-bundled:
    OCTOFHIR_CONFIG={{CONFIG}} \
    RUST_LOG={{RUST_LOG}} \
    OTEL_EXPORTER_OTLP_ENDPOINT={{OTEL_EXPORTER_OTLP_ENDPOINT}} \
    cargo watch -x 'run --bin octofhir-server'

# Run all tests
test:
    RUST_LOG={{RUST_LOG}} cargo test --all --all-features

# Format code
fmt:
    cargo fmt --all

# Lint (clippy)  
lint:
    cargo clippy --all-targets --all-features -- -D warnings

# Check (fast type check)
check:
    cargo check --all-targets --all-features

# Build docs
doc:
    cargo doc --no-deps --all-features

# Docs: dev and build (Astro + Starlight)
docs-dev:
    cd docs && pnpm install && pnpm dev

docs-build:
    cd docs && pnpm install && pnpm build

# Clean build artifacts
clean:
    cargo clean

# Install development tools
install-tools:
    cargo install cargo-watch

# Print example server config
example-config:
    @cat octofhir.toml

# Start PostgreSQL database
db-up:
    docker compose up -d

# Stop PostgreSQL database
db-down:
    docker compose down

# Start local OTEL collector (requires Docker)
otel-up:
    docker run --rm -d -p 4318:4318 -p 16686:16686 --name otelcol jaegertracing/all-in-one:latest

# Stop local OTEL collector
otel-down:
    docker rm -f otelcol || true

# Run benchmarks (when implemented)
bench:
    cargo bench

# Generate coverage report (requires cargo-tarpaulin)
coverage:
    cargo tarpaulin --out html --output-dir coverage

# Update dependencies
update:
    cargo update

# Audit dependencies for security vulnerabilities
audit:
    cargo audit

# =============================================================================
# CLI Tool
# =============================================================================

# Build the unified client from an adjacent Toolbox checkout
cli-build:
    cargo build --locked --manifest-path "${OCTOFHIR_TOOLBOX_DIR:-../fhir-toolbox}/cli/Cargo.toml"

# Run the installed client. Override OCTOFHIR_CLI to test a local build.
[positional-arguments]
cli *ARGS:
    "${OCTOFHIR_CLI:-octofhir}" "$@"

# Install the standalone CLI via Homebrew
cli-install:
    brew install octofhir/tap/octofhir

# Smoke test a local server using a temporary client profile
cli-test-local:
    #!/usr/bin/env bash
    set -euo pipefail
    client="${OCTOFHIR_CLI:-octofhir}"
    temporary_home="$(mktemp -d)"
    export HOME="$temporary_home"
    trap 'find "$temporary_home" -depth -delete' EXIT
    function local_client() {
        "$client" --profile local-test --server "http://127.0.0.1:${OCTOFHIR_TEST_PORT:-8888}" "$@"
    }
    local_client status
    printf '%s\n' "${OCTOFHIR_TEST_PASSWORD:-admin123}" | local_client login --username admin --password-stdin --auth-flow oauth --client-id octofhir-ui --scope 'user/Patient.rs'
    local_client whoami
    local_client metadata --format table
    local_client search Patient --format table

# =============================================================================
# k6 Load Testing
# =============================================================================

flame:
    CARGO_PROFILE_RELEASE_DEBUG=true cargo flamegraph --release --bin octofhir-server -o ./flamegraph.svg --post-process 'head -200000'

# Build release binary with debug symbols (bench profile)
profile-build:
    cargo build --profile bench --bin octofhir-server

# Run server with macOS sample profiler (120s capture). Run k6 benchmarks in another terminal.
profile:
    @echo "Starting server under profiler (120s capture)..."
    @echo "Run 'just bench-crud' in another terminal to generate load"
    target/release/octofhir-server &
    @sleep 5
    sample octofhir-server 120 -f profile_output.txt
    @echo "Profile saved to profile_output.txt"

# k6 variables
K6_BASE_URL := "http://localhost:8888/fhir"
K6_AUTH_USER := "admin"
K6_AUTH_PASSWORD := "admin123"
K6_CLIENT_ID := "k6-test"

# Create k6-test OAuth client and AccessPolicy (run once, saves secret to .k6-secret)
k6-setup:
   bun run scripts/k6-setup.ts

# =============================================================================
# Performance Benchmarks (k6/)
# =============================================================================

# Run all benchmarks
bench-all: bench-crud bench-search bench-transaction bench-concurrent

# Run CRUD benchmark (3 min, 100 VUs)
bench-crud:
    @mkdir -p benchmark-results
    AUTH_USER={{K6_AUTH_USER}} AUTH_PASSWORD={{K6_AUTH_PASSWORD}} \
    BASE_URL={{K6_BASE_URL}} CLIENT_ID={{K6_CLIENT_ID}} \
    CLIENT_SECRET=$(cat .k6-secret) \
    k6 run k6/benchmarks/crud.js

# Run search benchmark (6 min total: 3 min seed + 3 min search)
bench-search:
    @mkdir -p benchmark-results
    AUTH_USER={{K6_AUTH_USER}} AUTH_PASSWORD={{K6_AUTH_PASSWORD}} \
    BASE_URL={{K6_BASE_URL}} CLIENT_ID={{K6_CLIENT_ID}} \
    CLIENT_SECRET=$(cat .k6-secret) \
    k6 run k6/benchmarks/search.js

# Run transaction/batch benchmark (7 min, varying VUs)
bench-transaction:
    @mkdir -p benchmark-results
    AUTH_USER={{K6_AUTH_USER}} AUTH_PASSWORD={{K6_AUTH_PASSWORD}} \
    BASE_URL={{K6_BASE_URL}} CLIENT_ID={{K6_CLIENT_ID}} \
    CLIENT_SECRET=$(cat .k6-secret) \
    k6 run k6/benchmarks/transaction.js

# Run concurrent users benchmark (8 min, 10-300 VUs ramp)
bench-concurrent:
    @mkdir -p benchmark-results
    AUTH_USER={{K6_AUTH_USER}} AUTH_PASSWORD={{K6_AUTH_PASSWORD}} \
    BASE_URL={{K6_BASE_URL}} CLIENT_ID={{K6_CLIENT_ID}} \
    CLIENT_SECRET=$(cat .k6-secret) \
    k6 run k6/benchmarks/concurrent.js

# Run bulk export benchmark (15 min)
bench-bulk:
    @mkdir -p benchmark-results
    AUTH_USER={{K6_AUTH_USER}} AUTH_PASSWORD={{K6_AUTH_PASSWORD}} \
    BASE_URL={{K6_BASE_URL}} CLIENT_ID={{K6_CLIENT_ID}} \
    CLIENT_SECRET=$(cat .k6-secret) \
    k6 run k6/benchmarks/bulk.js

# Quick benchmark validation (single iteration, no thresholds)
bench-validate:
    @mkdir -p benchmark-results
    AUTH_USER={{K6_AUTH_USER}} AUTH_PASSWORD={{K6_AUTH_PASSWORD}} \
    BASE_URL={{K6_BASE_URL}} CLIENT_ID={{K6_CLIENT_ID}} \
    CLIENT_SECRET=$(cat .k6-secret) \
    k6 run --iterations 1 --vus 1 --no-thresholds k6/benchmarks/crud.js

# Verbose benchmark validation with HTTP debug
bench-validate-verbose:
    @mkdir -p benchmark-results
    AUTH_USER={{K6_AUTH_USER}} AUTH_PASSWORD={{K6_AUTH_PASSWORD}} \
    BASE_URL={{K6_BASE_URL}} CLIENT_ID={{K6_CLIENT_ID}} \
    CLIENT_SECRET=$(cat .k6-secret) \
    k6 run --iterations 1 --vus 1 --no-thresholds --http-debug=full k6/benchmarks/crud.js

# =============================================================================
# UI Commands
# =============================================================================

# Install all workspace dependencies
ui-install:
    pnpm install

# Build UI production bundle
ui-build:
    pnpm -C ui build

# Run UI dev server
ui-dev:
    pnpm -C ui dev

# Typecheck all packages
ui-typecheck:
    pnpm -r typecheck

# Lint all packages
ui-lint:
    pnpm -r lint

# Format all packages
ui-format:
    pnpm -r format

# =============================================================================
# Storybook Commands
# =============================================================================

# Run Storybook dev server
storybook:
    pnpm -C packages/ui-kit storybook

# Build Storybook static site
storybook-build:
    pnpm -C packages/ui-kit storybook:build

# =============================================================================
# Docker Commands (GitHub Container Registry)
# =============================================================================

# Docker image settings
DOCKER_REGISTRY := "ghcr.io"
DOCKER_IMAGE := "octofhir/octofhir-server"
DOCKER_TAG := `git describe --tags --always --dirty 2>/dev/null || echo "dev"`

# Build Docker image
docker-build:
    docker build -t {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:{{DOCKER_TAG}} \
                 -t {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:latest .

# Build Docker image (no cache)
docker-build-fresh:
    docker build --no-cache -t {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:{{DOCKER_TAG}} \
                            -t {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:latest .

# Push Docker image to GitHub Container Registry
docker-push:
    docker push {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:{{DOCKER_TAG}}
    docker push {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:latest

# Build and push Docker image
docker-release: docker-build docker-push

# Multi-platform build settings (linux/amd64 for CI runners, linux/arm64 for Apple Silicon)
DOCKER_PLATFORMS := "linux/amd64,linux/arm64"
DOCKER_BUILDER := "octofhir-multi"

# Ensure a docker-container buildx builder exists (required for multi-platform)
docker-buildx-setup:
    docker buildx inspect {{DOCKER_BUILDER}} >/dev/null 2>&1 \
        || docker buildx create --name {{DOCKER_BUILDER}} --driver docker-container --bootstrap

# Build and push a multi-platform image (amd64 + arm64) to the registry
docker-release-multi: docker-buildx-setup
    docker buildx build --builder {{DOCKER_BUILDER}} \
        --platform {{DOCKER_PLATFORMS}} \
        -t {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:{{DOCKER_TAG}} \
        -t {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:latest \
        --push .

# Run Docker container locally (requires running postgres)
docker-run:
    docker run --rm -it \
        --network octofhir-network \
        -p 8888:8888 \
        -e OCTOFHIR__STORAGE__POSTGRES__HOST=octofhir-postgres \
        -e OCTOFHIR__STORAGE__POSTGRES__PORT=5432 \
        -e OCTOFHIR__BOOTSTRAP__ADMIN_USER__PASSWORD=admin123 \
        {{DOCKER_REGISTRY}}/{{DOCKER_IMAGE}}:latest

# Login to GitHub Container Registry (requires gh cli)
docker-login:
    gh auth token | docker login {{DOCKER_REGISTRY}} -u $(gh api user -q .login) --password-stdin

# =============================================================================
# Conformance Testing (Inferno)
# =============================================================================

# Setup Inferno US Core Test Kit (clone + configure, run once)
inferno-setup:
    bash scripts/inferno/setup.sh

# Start OctoFHIR in Docker for conformance testing
inferno-server-up:
    docker compose -f docker-compose.yml -f docker-compose.inferno.yml up -d --build

# Start Inferno (requires inferno-setup first)
inferno-up:
    cd inferno/us-core-test-kit && docker compose up -d

# Start all services (OctoFHIR + Inferno) with health checks
inferno-start:
    bash scripts/inferno/start.sh

# Stop OctoFHIR conformance server
inferno-server-down:
    docker compose -f docker-compose.yml -f docker-compose.inferno.yml down

# Stop Inferno
inferno-stop:
    cd inferno/us-core-test-kit && docker compose down

# Stop everything (OctoFHIR + Inferno)
inferno-down: inferno-server-down inferno-stop

# Seed test data for Inferno
inferno-seed:
    NODE_TLS_REJECT_UNAUTHORIZED=0 bun run scripts/inferno/seed-data.ts

# Run conformance tests (full workflow: health check + seed + instructions)
inferno-test:
    bun run scripts/inferno/run-tests.ts

# Collect and categorize test results
inferno-results *ARGS:
    bun run scripts/inferno/collect-results.ts {{ARGS}}

# Run an Inferno suite through its API against a local server: export, submit or us-core
inferno-bulk MODE="export" *ARGS:
    bun run scripts/inferno/run-bulk.ts {{MODE}} {{ARGS}}

# Open Inferno UI in browser
inferno-ui:
    open http://localhost:4567
