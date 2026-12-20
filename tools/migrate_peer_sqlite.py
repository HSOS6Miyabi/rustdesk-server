#!/usr/bin/env python3
"""Import an immutable-for-cutover RustDesk SQLite peer registry into TimescaleDB."""
import argparse
import os
from datetime import datetime
from pathlib import Path
import sqlite3
import subprocess
import sys

COLUMNS = "guid,id,uuid,pk,created_at,user_id,status,note,info"
SOURCE = 'SELECT guid,id,uuid,pk,created_at,"user",status,note,info FROM peer'
PREFIX = """BEGIN;
SET LOCAL TIME ZONE 'UTC';
LOCK TABLE rustdesk_registry.peer IN SHARE ROW EXCLUSIVE MODE;
CREATE TEMP TABLE legacy_peer (LIKE rustdesk_registry.peer INCLUDING INDEXES) ON COMMIT DROP;
COPY pg_temp.legacy_peer (""" + COLUMNS + """) FROM STDIN;
"""
SUFFIX = """
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_catalog.pg_extension WHERE extname = 'timescaledb') THEN
        RAISE EXCEPTION 'TimescaleDB required';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM rustdesk_registry.peer LIMIT 1) THEN
        INSERT INTO rustdesk_registry.peer (""" + COLUMNS + """)
        SELECT """ + COLUMNS + """ FROM pg_temp.legacy_peer;
    END IF;
    IF EXISTS (
        (SELECT * FROM rustdesk_registry.peer EXCEPT SELECT * FROM pg_temp.legacy_peer)
        UNION ALL
        (SELECT * FROM pg_temp.legacy_peer EXCEPT SELECT * FROM rustdesk_registry.peer)
    ) THEN
        RAISE EXCEPTION 'Destination differs from SQLite; import rolled back';
    END IF;
END
$$;
SELECT 'verified_rows=' || count(*) FROM pg_temp.legacy_peer;
COMMIT;
"""


def field(value):
    """Escape one field for PostgreSQL text COPY, never yielding physical control lines."""
    if value is None:
        return r"\N"
    if isinstance(value, bytes):
        value = r"\x" + value.hex()
    elif not isinstance(value, (str, int)):
        raise ValueError("invalid SQLite value type")
    value = str(value)
    if "\x00" in value:
        raise ValueError("PostgreSQL text cannot store NUL; source left untouched")
    return value.replace("\\", "\\\\").replace("\n", "\\n").replace("\r", "\\r").replace("\t", "\\t")


def validated_row(row):
    guid, identity, uuid, key, created, user, status, note, info = row
    if not all(isinstance(v, bytes) for v in (guid, uuid, key)):
        raise ValueError("invalid SQLite peer binary field type")
    if not all(isinstance(v, str) for v in (identity, created, info)):
        raise ValueError("invalid SQLite required peer text field type")
    if ((user is not None and not isinstance(user, bytes))
            or (status is not None and not isinstance(status, int))
            or (note is not None and not isinstance(note, str))):
        raise ValueError("invalid SQLite optional peer field type")
    if len(created) < 19 or created[10] not in ("T", " "):
        raise ValueError("invalid SQLite peer creation timestamp")
    # SQLite default current_timestamp is UTC. Explicit timezone offsets normalize to UTC in PG.
    if "." in created and len(created.split(".", 1)[1].split("+")[0].split("-")[0].rstrip("Z")) > 6:
        raise ValueError("peer creation timestamp precision would be lost")
    datetime.fromisoformat(created.replace("Z", "+00:00"))
    return "\t".join(map(field, row)) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="existing SQLite file (opened read-only)")
    parser.add_argument("--psql", default="psql", help="documented PostgreSQL client executable")
    args = parser.parse_args()
    try:
        with sqlite3.connect(args.source.resolve(strict=True).as_uri() + "?mode=ro",
                             uri=True, isolation_level=None) as src:
            src.execute("BEGIN")
            rows = src.execute(SOURCE)
            # Destination uses existing libpq PG* settings or ~/.pg_service.conf and pgpass,
            # not CLI DSN arguments. Suppress raw psql errors that may include sensitive fields.
            with subprocess.Popen(
                [args.psql, "-X", "-w", "-qAt", "-v", "ON_ERROR_STOP=1"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                env={**os.environ, "PGCLIENTENCODING": "UTF8"},
            ) as dst:
                try:
                    dst.stdin.write(PREFIX.encode("utf-8"))
                    count = 0
                    for row in rows:
                        dst.stdin.write(validated_row(row).encode("utf-8"))
                        count += 1
                    dst.stdin.write(("\\.\n" + SUFFIX).encode("utf-8"))
                    dst.stdin.close()
                    out = dst.stdout.read()
                except Exception:
                    dst.kill()
                    raise
                if dst.wait() or out.strip() != f"verified_rows={count}".encode():
                    raise ValueError("destination refused the atomic import or verification")
                print(f"verified_rows={count}")
    except (OSError, sqlite3.Error, ValueError):
        print("Peer migration failed; verify source types, destination schema and DB permissions.",
              file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
