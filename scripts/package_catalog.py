#!/usr/bin/env python3
"""Capture an OctoFHIR package catalog or rehearse recovery in an empty staging DB.

Set PGDATABASE and use libpq's PG* environment or a password file for connections.
Use a dedicated database created from template0, with no other clients, for restore.
The dump contains all fcm data, including private guides. Keep it confidential.
Only restore your own trusted archives. A checksum detects corruption, not forgery.
This tool never changes the live server configuration or promotes a restored catalog.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile

FORMAT = "octofhir-fcm-v1"
PSQL = ["psql", "-X", "-qAt", "--no-password", "--set=ON_ERROR_STOP=on"]
INVENTORY = """(
    SELECT coalesce(jsonb_agg(jsonb_build_object(
        'name', name, 'version', version, 'priority', priority
    ) ORDER BY name COLLATE "C", version COLLATE "C"), '[]'::jsonb)
    FROM fcm.packages
)"""
CAPTURE = f"""
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL search_path = pg_catalog;
SELECT json_build_object(
    'database', current_database(), 'snapshot', pg_export_snapshot(),
    'packages', {INVENTORY}
);
"""


class Failure(Exception):
    """Safe operator-facing message with no connection or subprocess diagnostics."""


def check(condition, message):
    if not condition:
        raise Failure(message)


def database():
    name = os.environ.get("PGDATABASE", "")
    check(re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,62}", name),
          "Set PGDATABASE to a plain database name.")
    return name


def run(command, source, destination, failure):
    result = subprocess.run(command, stdin=source, stdout=destination, stderr=subprocess.DEVNULL)
    check(result.returncode == 0, failure)
    return result.stdout


def digest(archive):
    archive.seek(0)
    sha = hashlib.sha256()
    for chunk in iter(lambda: archive.read(1024 * 1024), b""):
        sha.update(chunk)
    archive.seek(0)
    return sha.hexdigest()


def capture(folder):
    name = database()
    check(not folder.exists(), "Capture requires a new directory.")
    folder.mkdir(mode=0o700)
    # Keep the exporting session open through pg_dump. A failed capture never
    # publishes a manifest, so the leftover directory cannot pass verification.
    with subprocess.Popen(PSQL, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as session:
        try:
            session.stdin.write(CAPTURE.encode())
            session.stdin.flush()
            line = session.stdout.readline()
            check(line, "Could not export fcm snapshot. Check source schema and access.")
            manifest = json.loads(line)
            snapshot = manifest.pop("snapshot")
            check(manifest["database"] == name and re.fullmatch(r"[0-9A-Fa-f-]+", snapshot),
                  "Source database or exported snapshot did not match.")
            with (folder / "catalog.dump").open("x+b") as archive:
                run(["pg_dump", "--no-password", "--format=custom", "--schema=fcm",
                     "--no-owner", "--no-privileges", "--no-blobs", "--snapshot=" + snapshot],
                    subprocess.DEVNULL, archive, "pg_dump failed. No complete capture was created.")
                archive.flush()
                os.fsync(archive.fileno())
                session.stdin.write(b"COMMIT;\n")
                session.stdin.close()
                check(session.wait() == 0, "Source snapshot session failed.")
                manifest.update(format=FORMAT, sha256=digest(archive))
        finally:
            if session.poll() is None:
                session.terminate()
    with (folder / "manifest.json").open("x", encoding="utf-8") as output:
        json.dump(manifest, output, ensure_ascii=False, indent=2, sort_keys=True)
        output.write("\n")
        output.flush()
        os.fsync(output.fileno())
    return manifest


def private(path, directory=False):
    info = path.lstat()
    kind = stat.S_ISDIR if directory else stat.S_ISREG
    check(kind(info.st_mode) and info.st_uid == os.geteuid() and not info.st_mode & 0o077,
          "Use private, owner-only directories and regular files without symlinks.")


def verify(archive, manifest):
    check(isinstance(manifest, dict) and manifest.get("format") == FORMAT
          and isinstance(manifest.get("database"), str) and manifest["database"]
          and isinstance(manifest.get("packages"), list), "Invalid catalog manifest.")
    for package in manifest["packages"]:
        check(isinstance(package, dict) and set(package) == {"name", "version", "priority"}
              and isinstance(package["name"], str) and isinstance(package["version"], str)
              and (package["priority"] is None or type(package["priority"]) is int),
              "Invalid package inventory.")
    check(archive.read(5) == b"PGDMP" and digest(archive) == manifest.get("sha256"),
          "Archive format or SHA-256 mismatch.")
    toc = run(["pg_restore", "--format=custom", "--list"], archive, subprocess.PIPE,
              "Cannot read PostgreSQL archive.")
    archive.seek(0)
    # Only the schema and its own entries are expected from --schema=fcm.
    # This check does not establish trust in SQL or functions in the archive.
    tables = set()
    for line in toc.splitlines():
        if not line or line.startswith(b";"):
            continue
        item = line.split(maxsplit=3)[-1]
        check(re.match(rb"(?:(?:SCHEMA|COMMENT - SCHEMA) -? ?fcm |[A-Z ]+ fcm )", item),
              "Unexpected archive entry outside the fcm schema.")
        if item.startswith(b"TABLE DATA fcm "):
            tables.add(item.split()[3])
    check({b"packages", b"resources", b"fhirschemas", b"metadata"} <= tables,
          "Archive is missing required fcm tables.")


def guard(target):
    # target is checked as a plain database identifier before interpolation.
    return f"""
SET LOCAL search_path = pg_catalog;
DO $guard$
BEGIN
    IF current_database() <> '{target}'
       OR EXISTS (SELECT FROM pg_database WHERE datname = current_database() AND datistemplate)
       OR NOT pg_try_advisory_xact_lock(1732569101)
       OR EXISTS (SELECT FROM pg_stat_activity WHERE datname = current_database()
                  AND pid <> pg_backend_pid() AND backend_type = 'client backend')
       OR EXISTS (SELECT FROM pg_namespace WHERE nspname NOT IN
                  ('public','information_schema','pg_catalog','pg_toast')
                  AND nspname !~ '^pg_(toast_)?temp_[0-9]+$')
       OR EXISTS (SELECT FROM pg_class WHERE relnamespace = to_regnamespace('public'))
       OR EXISTS (SELECT FROM pg_proc WHERE pronamespace = to_regnamespace('public'))
       OR EXISTS (SELECT FROM pg_type WHERE typnamespace = to_regnamespace('public'))
       OR EXISTS (SELECT FROM pg_extension WHERE extname <> 'plpgsql')
       OR EXISTS (SELECT FROM pg_event_trigger)
       OR EXISTS (SELECT FROM pg_largeobject_metadata)
       OR EXISTS (SELECT FROM pg_publication)
    THEN
        RAISE EXCEPTION 'Expected an empty, dedicated staging database';
    END IF;
END
$guard$;
""".encode()


def restore(folder, archive, manifest, confirmation):
    target = database()
    check(target.endswith("_staging") and target == confirmation
          and target != manifest["database"],
          "Confirm a different PGDATABASE ending in _staging.")
    # Generate the full script first. A truncated pg_restore stream must not
    # cause psql to commit an incomplete catalog. Keep plaintext private.
    with tempfile.TemporaryFile(dir=folder) as script:
        script.write(guard(target))
        script.flush()
        run(["pg_restore", "--format=custom", "--no-owner", "--no-privileges",
             "--exit-on-error", "--file=-"], archive, script,
            "Could not expand archive. Staging was not modified.")
        expected = json.dumps(manifest["packages"], ensure_ascii=False).encode().hex()
        script.write(f"""
SET LOCAL search_path = pg_catalog;
DO $verify$
BEGIN
    IF {INVENTORY} IS DISTINCT FROM
        convert_from(decode('{expected}', 'hex'), 'UTF8')::jsonb
    THEN
        RAISE EXCEPTION 'Package inventory mismatch';
    END IF;
END
$verify$;
""".encode())
        script.seek(0)
        # One connection and transaction for target checks, DDL, COPY and assertions.
        run(PSQL + ["--single-transaction", "--file=-"], script, subprocess.DEVNULL,
            "Restore failed. Check that staging is empty and idle, permissions and inventory.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("capture", "verify", "restore"):
        command = commands.add_parser(name)
        command.add_argument("folder", type=Path)
        if name == "restore":
            command.add_argument("--trust-archive", action="store_true", required=True,
                                 help="Confirm independent trust in this archive's SQL.")
            command.add_argument("--confirm-database", required=True, metavar="NAME_staging")
    args = parser.parse_args()
    os.umask(0o077)
    os.environ["PGCLIENTENCODING"] = "UTF8"
    folder = args.folder
    if args.command == "capture":
        manifest = capture(folder)
    else:
        private(folder, directory=True)
        private(folder / "manifest.json")
        private(folder / "catalog.dump")
        manifest = json.loads((folder / "manifest.json").read_bytes())
        with (folder / "catalog.dump").open("rb") as archive:
            verify(archive, manifest)
            if args.command == "restore":
                restore(folder, archive, manifest, args.confirm_database)
    print(f"{args.command} OK, {len(manifest['packages'])} packages, SHA-256 {manifest['sha256']}")


if __name__ == "__main__":
    try:
        main()
    except Failure as error:
        sys.exit(str(error))
    except (OSError, ValueError, subprocess.SubprocessError):
        sys.exit("File, manifest or PostgreSQL client error. Check paths and permissions.")
