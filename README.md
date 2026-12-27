<p align="center">
  <img src="ui/public/branding/readme-banner.svg" alt="OctoFHIR" width="480">
</p>

<h3 align="center">The FHIR server you can drive from the keyboard.</h3>

<p align="center">
  A fast FHIR server in Rust on PostgreSQL, with a web console for REST, SQL, GraphQL,
  FHIRPath and CQL, live performance, subscriptions and bulk data built in.
</p>

<p align="center">
  <a href="https://octofhir.github.io/server-rs/">Documentation</a> ·
  <a href="https://octofhir.github.io/server-rs/getting-started/">Getting started</a> ·
  <a href="#conformance">Conformance</a> ·
  <a href="https://octofhir.github.io/server-rs/storybook/">UI kit</a>
</p>

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/public/screenshots/resources-light.webp">
  <img src="docs/public/screenshots/resources-dark.webp" alt="OctoFHIR console: Patient resources with the JSON of the selected one">
</picture>

> **Note:** OctoFHIR is under active development and not yet production-ready.

## Why OctoFHIR

- **One binary, one database.** The server, its search engine and the console ship as a
  single Rust binary on PostgreSQL. Resource tables are created on demand, so loading an
  Implementation Guide needs no migrations.
- **Spec-first.** FHIR R4, R4B, R5 and R6, and 98.7% on the [FHIR262](#conformance)
  conformance suite, the top score in the table below.
- **A console made for developers.** Every way to ask a FHIR server a question, in one place,
  with completion that knows your data: type `subject=` and pick a patient by name.
- **Keyboard-first.** `⌘K` jumps anywhere (`Patient/123` opens it), `g` + a letter switches
  tools, `j`/`k` walk lists, `?` lists the rest.

## What's inside

| Server | Console |
|---|---|
| REST API: CRUD, history, conditional ops, transactions and batches | Resource browser with search in the URL, bulk actions, Undo, and version history with diff and restore |
| Search: chains, `_include`/`_revinclude`, composites, modifiers, sorting | REST console with completion for types, parameters and values |
| GraphQL generated from the FHIR schemas | SQL console with a Postgres language server, and index advice per resource table |
| SQL on FHIR `ViewDefinition`s | FHIRPath and CQL workbenches; notebooks that mix them with REST, SQL and charts |
| Terminology: `$expand`, `$lookup`, `$validate-code`, `$subsumes`, `$translate` | Terminology workbench over every installed package |
| Validation against the base spec or any profile, `$validate` | Bulk validation of stored data with issues grouped by message and path |
| Bulk Data `$export` and `$import` | Export, import from a file or URLs, job progress and downloads |
| Topic-based subscriptions: rest-hook, WebSocket, email, `$status`, `$events` | Subscriptions with a live delivery log, test pings, topics and filters |
| Prometheus `/metrics` with latency histograms | Live performance: throughput, p50/p95/p99 per route, the DB pool |
| OAuth 2.0 and SMART on FHIR, external identity providers | Users, roles, clients, sessions and access policies |
| Access policies as scripts, audit trail | Logs, audit and live server settings |

<table>
  <tr>
    <td width="33%"><img src="docs/public/screenshots/rest-console-dark.webp" alt="REST console completing a reference by practitioner name"></td>
    <td width="33%"><img src="docs/public/screenshots/sql-console-dark.webp" alt="SQL console querying patients"></td>
    <td width="33%"><img src="docs/public/screenshots/palette-dark.webp" alt="Command palette with recent places"></td>
  </tr>
  <tr>
    <td align="center">REST with value completion</td>
    <td align="center">SQL over the same data</td>
    <td align="center"><code>⌘K</code> to go anywhere</td>
  </tr>
  <tr>
    <td width="33%"><img src="docs/public/screenshots/performance-dark.webp" alt="Performance page: live throughput and p50/p95/p99 latency"></td>
    <td width="33%"><img src="docs/public/screenshots/subscriptions-dark.webp" alt="Subscriptions with the delivery log of a rest-hook"></td>
    <td width="33%"><img src="docs/public/screenshots/history-dark.webp" alt="Resource history with a diff against the previous version"></td>
  </tr>
  <tr>
    <td align="center">Live throughput and p99</td>
    <td align="center">Subscriptions you can debug</td>
    <td align="center">History, diff and restore</td>
  </tr>
</table>

## Quick start

**In the browser.** [Open in GitHub Codespaces](https://codespaces.new/octofhir/server-rs): the
published image, PostgreSQL and one synthetic US Core patient, on your own Codespaces quota. When
it is ready, open port 8888, go to `/ui` and sign in as `admin` / `admin123`.

**With Docker.** The server image is published to GitHub Container Registry:

```bash
docker pull ghcr.io/octofhir/octofhir-server:latest
```

The [deployment guide](https://octofhir.github.io/server-rs/deployment/) has a ready
`docker-compose.yml` with PostgreSQL.

**From source.** Use Docker for PostgreSQL, Rust 1.98+ and just. Building the embedded console also requires Node.js and pnpm.

```bash
git clone https://github.com/octofhir/server-rs.git && cd server-rs
docker compose up -d          # PostgreSQL on :5450
just run                      # Build and serve the API and console
```

Open the console at <http://localhost:8888/ui> and sign in as `admin` / `admin123`.

```bash
curl -X POST http://localhost:8888/auth/token \
  -d "grant_type=password&client_id=octofhir-ui&username=admin&password=admin123" \
  --data-urlencode "scope=user/*.cruds system/*.cruds"
```

Configuration lives in `octofhir.toml`; point `OCTOFHIR_CONFIG` at another file, or override any
key with `OCTOFHIR__SECTION__KEY` environment variables.

### Grouping concurrent writes

Set `OCTOFHIR__SERVER__GROUPED_WRITE_TYPES=Patient,Observation` to let concurrent
unconditional REST writes of the same type and operation share a PostgreSQL commit.
The default is empty. Enable this only if clients can accept a shared version ID
across different resources in a group. This setting does not change transaction
Bundles or `$import`.

For requests with a write policy, grouping starts at 16 eligible concurrent
POSTs or PUTs per resource type and verb. The server checks each caller's
policy against its own proposed row and, for updates, the locked previous row.
A denial rolls back the group. The denied caller receives the error and other
callers can retry independently after confirmed rollback. Conditional writes,
`If-Match`, scoped visibility queries and writes requiring reference locks
keep their individual transactions.

Each worker drains up to 64 waiting requests without a timer. A full queue falls
back to independent writes. Each successful response waits for the commit.
Measure throughput and tail latency at the expected concurrency before enabling
this on a busy server.

## Development

```bash
just build-api                 # Build the minimal server without starting it
just api                       # Start the minimal server
just dev                       # Same API with cargo-watch reloads
just check-api                 # Check only the server binary and its dependencies
just check-api --lib           # Check handlers without the binary target
just watch-api                 # Check the server library on save, excluding main.rs
just check-crate octofhir-core --features events # Check a library in isolation
just test-crate octofhir-search # Unit tests with the library's default features
just test-api                  # Server library tests
just test-api validation_skip  # Filter library tests by name
just test-suite json_acceptance # One integration binary (requires Docker)
just test                      # Full workspace with all features
```

For local development with [Forge](https://github.com/0xtlt/forge), run
`forge doctor`, then `just forge-build-api` to build or `just forge-api` to build
and start the server. Both use the same API features and keep their artifacts
in `target/forge-dev`. The default commands, CI and Docker builds use Cargo.

The local API skips the embedded console, GraphQL, language servers and Parquet.
FHIR REST, authentication, validation, CQL and the JSON, NDJSON and CSV outputs of
SQL on FHIR remain available. The Docker image and regular Cargo builds include
all four optional components. Configuration cannot enable an omitted component.

Select extra features for a particular command or test a library in isolation.

```bash
just api_features=mimalloc,graphql dev
just api_features=mimalloc,graphql,lsp,parquet api
just api_features=mimalloc,parquet test-suite sql_conformance
just test-crate octofhir-sof-output
just test-crate octofhir-promql
```

For operation development, run the unit tests of the affected library on save
with `just watch-crate octofhir-measure`. Use `just test-crate <package>` for
a single pass. Both commands use the library's own dependency graph.

| Package | Logic tested in isolation |
| --- | --- |
| `octofhir-measure` | Population scoring, stratification and MeasureReport assembly |
| `octofhir-graph` | GraphDefinition parsing, traversal and resource budgets |
| `octofhir-bulk` | Export parameters, manifest pages and polling |
| `octofhir-terminology-ops` | Local code lookup, validation, translation, expansion and hierarchy checks |

Run `just test-suite authorization_scopes` for server access checks and
`just test-suite bulk_data` for the export workflow. Server integration tests
require Docker.

The API commands use the incremental `dev-fast` profile, omit debug symbols,
use lighter dependency optimization and keep mimalloc. They work without `ui/dist`.
Use `just ui-install` once and `just ui-dev` in another terminal to open the
console at <http://localhost:4000/ui/> with the API on port 8888.

Use `just dev-bundled` to watch the server with an existing UI build and
normal debug symbols. Default builds include the `embed-ui` feature and need
`ui/dist`. For performance measurements use a release build. The fast profile
trades runtime speed for shorter builds.

The console's components live in [`packages/ui-kit`](packages/ui-kit) (Storybook:
`pnpm -C packages/ui-kit storybook`).

### Library dependency profiles

The HTTP server enables its required integrations. Independent consumers can use
`default-features = false` for `octofhir-api` (DTOs without Axum),
`octofhir-config` (files/events/secrets without PostgreSQL), and
`octofhir-notifications` (queues/templates without delivery clients). Existing
defaults retain HTTP responses, database configuration, and all notification
adapters. Notifications also offer separate `smtp` and `http` features. The default
`octofhir-cql-service` profile also avoids HTTP/TLS/LSP and database drivers; hosts
supply storage through its existing traits.

Run `bash scripts/check-library-deps.sh` to exercise these independent consumers
and check that transport/database dependencies stay out of their minimal graphs.

## Conformance

Results of the [FHIR262](https://github.com/HealthSamurai/fhir262) conformance suite
(suite commit `5f53746`, FHIR R4, 1572 tests):

| Server | CRUD | Search | Validation | Total | Run |
|---|---:|---:|---:|---:|---|
| **OctoFHIR** | 8/8 | 1258/1278 | 286/286 | **1552/1572 (98.7%)** | 2026-10-30, local |
| WSO2 FHIR Server | 7/8 | 1206/1278 | 284/286 | 1497/1572 (95.2%) | 2026-09-14, WSO2² |
| Aidbox | 6/8 | 1147/1278 | 259/286 | 1412/1572 (89.8%) | 2026-05-25, FHIR262 |
| HAPI | 8/8 | 1124/1278 | 256/286 | 1388/1572 (88.3%) | 2026-05-25, FHIR262 |
| Microsoft FHIR Server | 8/8 | 992/1278 | 225/286 | 1225/1572 (77.9%) | 2026-05-25, FHIR262 |
| fhir-candle | 6/8 | 1175/1278 | 26/286 | 1207/1572 (76.8%) | 2026-05-25, FHIR262 |
| Medplum¹ | 8/8 | 31/1278 | 230/286 | 269/1572 (17.1%) | 2026-05-25, FHIR262 |

All runs use the same 1572 tests. "FHIR262" is the suite's own published run;
"WSO2" is the run published in the WSO2 FHIR Server docs.

¹ Medplum's search result most likely reflects an environment failure in that run
rather than its actual search support.

² WSO2 runs the suite from a fork (`prdai-archive/fhir262`) whose harness boots one
server for all test files; the tests themselves are unchanged.

Known failures, all in `tests/Search/intervals.ts` on Periods that touch or straddle
the requested range: 14 `ap` cases (FHIR leaves the `ap` window to the server) and 6
`le` cases whose expectations contradict the suite's own "overlaps request end" case.
OctoFHIR follows the spec's `ge` = `gt` or `eq`, `le` = `lt` or `eq`.

To reproduce, check out FHIR262 next to this repo, add the `impl/octofhir` adapter,
tag the server image as `octofhir-server-local:dev` and run `make test-octofhir`.

## US Core with Inferno

```bash
just inferno-setup       # Clone Inferno (once)
just inferno-server-up   # Start OctoFHIR in Docker
just inferno-up          # Start Inferno
just inferno-seed        # Seed 43 US Core resources
just inferno-ui          # Open http://localhost
# Run the tests in the Inferno UI, then:
just inferno-results     # Generate conformance-results/<timestamp>/
```

## License

OctoFHIR is open source under the [Apache License 2.0](LICENSE): use it, change it and run it
anywhere, including commercially. See [NOTICE](NOTICE) for attribution.
