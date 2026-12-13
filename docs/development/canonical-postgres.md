# PostgreSQL canonical reads

The server supplies `PostgresPackageStore` as both the package and search
store for Canonical Manager. Its exact lookup reads resource metadata and
the JSONB body in **one SQL statement** when a single row wins. A supplied
FHIR release filters candidates first. Exact URL case wins over a folded
match, followed by the highest package priority.

If several rows tie, the first query returns only metadata. The store uses
`ResourceIndex::compare_version` to compare business versions and then
package versions. A second statement reads the selected row by primary key,
including fresh metadata and content together. Reinstalling a package
deletes its rows. If the chosen row has disappeared, resolution reports
the missing resource instead of mixing data from two installations.

Pinned versions, fuzzy matches and version fallback use the resolver's
candidate selection. The subsequent body lookup matches the selected FHIR
release, resource type, logical ID and business version within the package.
The first resolution can also load package metadata. The statement counts
below cover reads from `fcm.resources` only.

## Reproduce

Run the [integration tests](../../crates/octofhir-db-postgres/tests/canonical_resolution.rs)
with Docker and the `postgres:18-alpine` image available locally. They start
isolated databases on loopback, run the server migrations and use
`pg_stat_statements` to check the number of resource queries.

~~~sh
cargo test --locked -p octofhir-db-postgres --test canonical_resolution
CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 \
  cargo --config 'profile.dev.package."*".opt-level=0' test --locked -j2 \
    -p octofhir-db-postgres --test canonical_resolution -- \
    --ignored --exact measure_default_manager_reads --nocapture
~~~

## Local measurement

Both builds used Canonical Manager `f1ab7bab`, the same test and lockfile,
and PostgreSQL 18 on an Apple M1. The baseline used only the store
implementation from server revision `84c01f7`. Run order was baseline,
updated, updated, baseline. Each fresh database held 211 synthetic
ValueSets with distinct URLs and 4 KiB descriptions. Each process used one
connection, discarded one warm-up pass and timed ten passes. Each pass
resolved every URL sequentially through `CanonicalManager::resolve` without
the optional resolution cache and checked each full JSON result.

| Store | Resource statements per pass | Median of 20 passes |
| --- | ---: | ---: |
| Baseline | 422 | 217.59 ms |
| Updated | 211 | 114.26 ms |

This local test measures the unique-match workload in an unoptimized test
build. It excludes HTTP, package installation and concurrent requests.
Network latency and the share of ambiguous URLs affect application timings.
