#!/usr/bin/env bash
# Exercise a disposable local cluster with no network listener.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p target
work=$(mktemp -d "$PWD/target/catalog.XXXXXXXX")
export PGHOST="$work" PGPORT=5432 PGDATABASE=original PGUSER=review
unset PGSERVICE PGHOSTADDR PGOPTIONS PGPASSWORD PGPASSFILE
initdb -U review -D "$work/db" -A trust --no-locale -E UTF8 >/dev/null
pg_ctl -D "$work/db" -l "$work/postgres.log" -o "-c listen_addresses='' -k '$work'" -w start
trap 'pg_ctl -D "$work/db" -m fast -w stop && rm -rf "$work"' EXIT
createdb original
createdb review_staging
createdb busy_staging
createdb unrelated
sql() { psql -XqAt -v ON_ERROR_STOP=1 "$@"; }
catalog() { python3 scripts/package_catalog.py "$@"; }
reject() {
    if "$@"; then echo "Unexpected success" >&2; exit 1; fi
}
migrations=crates/octofhir-db-postgres/migrations
sed -n '/^CREATE SCHEMA IF NOT EXISTS fcm;/,/^-- TEMPORARY VALUESET TABLES/p' "$migrations/20241213000001_consolidated_schema.sql" | sql
sql -f "$migrations/20261215000001_package_dependencies.sql"
sql <<'SQL'
CREATE TABLE public.outside_catalog (id text);
INSERT INTO fcm.packages(name, version, manifest_hash, priority, manifest_dependencies)
VALUES ('example.guide','1.0.0','old',6,'{"example.base":"1.0.0"}'),
       ('example.guide','2.0.0','new',1,'{}');
INSERT INTO fcm.resources(resource_type,resource_id,package_name,package_version,fhir_version,content_hash,content)
VALUES ('StructureDefinition','test','example.guide','1.0.0','4.0.1','original','{"id":"test"}');
SQL
sql -d busy_staging -c 'CREATE TABLE public.in_use(id int)'
archive="$work/snapshot"
catalog capture "$archive"
catalog verify "$archive"
reject catalog capture "$archive"
sql -c "UPDATE fcm.packages SET priority=10 WHERE version='2.0.0'"
restore() { PGDATABASE="$1" catalog restore "$archive" --trust-archive --confirm-database "$1"; }
reject restore unrelated
reject restore busy_staging
reject restore original
PGDATABASE=review_staging reject catalog restore "$archive" --trust-archive --confirm-database busy_staging
PGDATABASE=review_staging reject catalog restore "$archive" --confirm-database review_staging
restore review_staging
reject restore review_staging
test "$(sql -d review_staging -c "SELECT version FROM fcm.packages ORDER BY priority DESC LIMIT 1")" = 1.0.0
test "$(sql -c "SELECT version FROM fcm.packages ORDER BY priority DESC LIMIT 1")" = 2.0.0
test "$(sql -d review_staging -c "SELECT content->>'id' FROM fcm.resources")" = test
test "$(sql -d review_staging -c "SELECT to_regclass('public.outside_catalog') IS NULL")" = t
printf x >> "$archive/catalog.dump"
reject catalog verify "$archive"
echo "Catalog recovery checks passed"
