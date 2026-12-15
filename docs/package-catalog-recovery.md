# Rehearse a package catalog rollback

Keep a private snapshot of the installed guide versions and their dependencies
before changing the catalog. Restore the previous catalog into a **new empty
staging database** to inspect it alongside the proposed versions. A running
server can cache definitions and compiled schemas. Changing a priority in SQL
alone can leave different consumers using different versions.

This procedure covers the PostgreSQL `fcm` schema, including profiles,
compiled schemas, dependencies and priorities. It does not restore clinical
tables, credentials, external files, runtime configuration, roles or grants.
Keep a separate full database backup, package archives and the matching server
build and configuration. Treat every dump as sensitive and executable. Only
restore an archive from a trusted source and verify its digest independently.

## Capture

Use Python 3.10+ and matching PostgreSQL client tools on the operator host.
Configure libpq with PGHOST, PGPORT, PGUSER and a private password file or
local peer authentication. Use a direct connection to one database instance.
Choose an existing private parent directory with room for the dump and its
expanded SQL. The destination directory must be new.

```sh
snapshot="$HOME/private/guide-review-001"
PGDATABASE=review_source python3 scripts/package_catalog.py capture "$snapshot"
python3 scripts/package_catalog.py verify "$snapshot"
```

Capture exports one read-only PostgreSQL snapshot for both the inventory
and pg_dump. Save the SHA-256 in a separate trusted location. The manifest
lists the source database, installed versions and priorities. Offline
verification checks the archive digest and table of contents. A matching
digest alone cannot establish who supplied the archive.

## Restore and inspect

Provision an empty database from template0 on an isolated staging cluster.
Use a role restricted to that database. Keep other clients disconnected.
Confirm the target host and database before proceeding. The script requires
a different database name ending in `_staging`.

```sh
export PGDATABASE=previous_staging
python3 scripts/package_catalog.py restore "$snapshot" \
  --trust-archive --confirm-database previous_staging
psql -X -c 'SELECT name, version, priority FROM fcm.packages ORDER BY name, version'
```

The script checks the target, restores the schema and compares the inventory
in one transaction. Restored objects belong to the restoring role. The source
is unchanged. A failed restore should be investigated before another attempt.

Compare against the intended package graph and revalidate synthetic records
in a separate test environment. For live recovery, follow your deployment's
approved database recovery procedure, including reconciliation of writes since
the backup, a cold restart of every consumer and validation of the active
profiles before resuming traffic. This tool never switches a live server.

Run `bash scripts/test-package-catalog.sh` as a non-root user with local
PostgreSQL binaries to exercise the workflow on disposable databases.
