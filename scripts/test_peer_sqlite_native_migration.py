#!/usr/bin/env python3
"""Exercise the official offline peer importer on an isolated native TimescaleDB."""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import secrets
import shlex
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[1]
IMAGE = "timescale/timescaledb:2.32.3-pg18"
DATABASE = "rustdesk_peer_import_fixture"
SCHEMA = """
CREATE TABLE peer (
    guid blob PRIMARY KEY NOT NULL,
    id varchar(100) NOT NULL,
    uuid blob NOT NULL,
    pk blob NOT NULL,
    created_at datetime NOT NULL DEFAULT(current_timestamp),
    user blob,
    status tinyint,
    note varchar(300),
    info text NOT NULL
) WITHOUT ROWID;
CREATE UNIQUE INDEX index_peer_id ON peer(id);
CREATE INDEX index_peer_user ON peer(user);
CREATE INDEX index_peer_created_at ON peer(created_at);
CREATE INDEX index_peer_status ON peer(status);
"""
ROWS = [
    (bytes(range(16)), "Synthetic-A", b"\x00\xff", b"\x10\x00",
     "2025-12-31 23:59:59.123456", None, None, None, '{"ip":"192.0.2.1"}'),
    (bytes(range(16, 32)), "synthetic-a", b"\x11\x00", b"\xff\x90",
     "2026-01-01T08:00:00.123456+08:00", b"\x00\x01", 9223372036854775807,
     "普通中文\n双行\t末尾\\N", '{}'),
    (b"\x55" * 16, "a" * 253, b"\x00", b"\x42",
     "2026-01-02T00:00:00Z", b"", 0, "", '  {"synthetic":"text"}  '),
]
UTC_TIMES = ["2025-12-31T23:59:59.123456", "2026-01-01T00:00:00.123456",
             "2026-01-02T00:00:00.000000"]
SNAPSHOT = """
SELECT coalesce(jsonb_agg(jsonb_build_array(
    encode(guid,'hex'), id, encode(uuid,'hex'), encode(pk,'hex'),
    to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US'),
    encode(user_id,'hex'), status, note, info
) ORDER BY guid), '[]'::jsonb)
FROM rustdesk_registry.peer;
"""


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def create_source(path, rows):
    assert not path.exists()
    with closing(sqlite3.connect(path)) as db, db:
        db.executescript(SCHEMA)
        db.executemany("INSERT INTO peer VALUES(?,?,?,?,?,?,?,?,?)", rows)
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        actual = db.execute('SELECT guid,id,uuid,pk,created_at,"user",status,note,info '
                            'FROM peer ORDER BY guid').fetchall()
    assert actual == sorted(rows)


def expected_snapshot():
    # Independently describe logical values: PostgreSQL timestamps use UTC;
    # all opaque values retain every byte, and TEXT retains exact whitespace.
    out = []
    for row, stamp in zip(ROWS, UTC_TIMES):
        guid, identity, uuid, binary, _, user, status, note, info = row
        out.append([guid.hex(), identity, uuid.hex(), binary.hex(), stamp,
                    None if user is None else user.hex(), status, note, info])
    return sorted(out)


def native(source, changed, invalid, initial_hashes, scratch):
    if sys.platform != "linux":
        raise RuntimeError("native gate requires an isolated Linux Docker runner")
    docker = shutil.which("docker")
    if not docker:
        raise RuntimeError("Docker unavailable")
    assert all(path.parent == scratch for path in (source, changed, invalid))
    # A unique disposable no-network/no-published-port database; no external
    # DSN or existing database is accepted. The random init secret stays in the
    # child environment and is never printed. Import psql uses its local socket.
    name = "rustdesk-import-review-" + uuid4().hex
    child_env = dict(os.environ, POSTGRES_PASSWORD=secrets.token_hex(24))
    container = subprocess.run(
        [docker, "create", "--name", name, "--network", "none", "--cpus", "2",
         "--memory", "2g", "--env", "POSTGRES_PASSWORD", "--env",
         "POSTGRES_DB=" + DATABASE, IMAGE],
        env=child_env, text=True, capture_output=True, check=True, timeout=300
    ).stdout.strip()
    assert len(container) == 64 and all(c in "0123456789abcdef" for c in container)
    try:
        subprocess.run([docker, "start", container], capture_output=True, check=True,
                       timeout=60)
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            # Unlike local socket readiness this waits for final (not init) server.
            ready = subprocess.run(
                [docker, "exec", container, "pg_isready", "-h", "127.0.0.1", "-d", DATABASE],
                capture_output=True, timeout=10
            )
            if ready.returncode == 0:
                break
            time.sleep(1)
        else:
            raise RuntimeError("isolated TimescaleDB not ready")

        psql = [docker, "exec", "-i", "--user", "postgres", container, "psql",
                "-X", "-w", "-qAt", "-U", "postgres", "-d", DATABASE,
                "-v", "ON_ERROR_STOP=1"]

        def query(sql):
            completed = subprocess.run(psql, input=sql, text=True, encoding="utf-8",
                                       capture_output=True, timeout=30)
            if completed.returncode:
                raise AssertionError("isolated fixture SQL failed")
            return completed.stdout.strip()

        migration = (ROOT / "migrations" / "0001_peer_registry.sql").read_text(encoding="utf-8")
        query("CREATE EXTENSION IF NOT EXISTS timescaledb;\n" + migration)
        assert query("SELECT count(*) FROM pg_extension WHERE extname='timescaledb';") == "1"
        assert query("SELECT count(*) FROM rustdesk_registry.peer;") == "0"
        print("Native TimescaleDB schema initialized; isolated local socket only.", flush=True)

        # The importer invokes this psql executable with its normal arguments.
        # The wrapper targets the immutable container ID above, not a host DB.
        wrapper = scratch / "fixture-psql"
        command = [docker, "exec", "-i", "--user", "postgres", container,
                   "psql", "-U", "postgres", "-d", DATABASE]
        wrapper.write_text("#!/bin/sh\nexec " + shlex.join(command) + ' "$@"\n',
                           encoding="utf-8")
        wrapper.chmod(0o700)

        def run_import(path, accepted):
            # Remove ambient libpq defaults from the child; even an accidentally
            # configured runner cannot direct the wrapper outside its container.
            env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
            completed = subprocess.run(
                [sys.executable, "-B", str(ROOT / "tools" / "migrate_peer_sqlite.py"),
                 str(path), "--psql", str(wrapper)], env=env, text=True,
                encoding="utf-8", capture_output=True, timeout=45
            )
            if accepted:
                assert completed.returncode == 0, "official importer rejected valid source"
                assert completed.stdout.strip() == "verified_rows=3"
            else:
                assert completed.returncode != 0, "official importer accepted different source"
                assert "verified_rows=" not in completed.stdout
            assert all(digest(p) == sha for p, sha in initial_hashes.items()), "source touched"
            return completed

        expected = expected_snapshot()

        def snapshot():
            return json.loads(query(SNAPSHOT))

        assert snapshot() == []
        run_import(source, True)
        assert snapshot() == expected
        print("Initial import: 3 rows, all 27 fields, UTC instants and bytes exact.", flush=True)
        run_import(source, True)
        assert snapshot() == expected
        print("Exact rerun accepted, no additional rows.", flush=True)

        run_import(changed, False)
        assert snapshot() == expected
        print("Different synthetic source rejected; existing destination unchanged.", flush=True)

        query("UPDATE rustdesk_registry.peer SET note='ordinary different note' "
              "WHERE id='Synthetic-A';")
        differing = snapshot()
        assert differing != expected
        run_import(source, False)
        assert snapshot() == differing
        print("Different destination rejected; no overwrite.", flush=True)

        # Reset only the disposable target to verify failed streaming cannot
        # commit partially staged valid rows. The final source row has excess
        # fractional precision and must be rejected before commit.
        query("TRUNCATE rustdesk_registry.peer;")
        run_import(invalid, False)
        assert snapshot() == []
        print("Invalid final source row: empty destination remains empty.", flush=True)
        run_import(source, True)
        assert snapshot() == expected
        print("Valid import after failure: all 27 fields exact, all source hashes unchanged.",
              flush=True)
    finally:
        subprocess.run([docker, "rm", "-fv", container], capture_output=True,
                       check=True, timeout=60)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--source-only", action="store_true")
    mode.add_argument("--native", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="rustdesk-legacy-import-review-") as tmp:
        scratch = Path(tmp).resolve()
        source, changed, invalid = (scratch / name for name in
                                    ("synthetic.sqlite3", "changed.sqlite3", "invalid.sqlite3"))
        create_source(source, ROWS)
        different = list(ROWS)
        item = list(different[1])
        item[7] = "确实不同的合成说明"
        different[1] = tuple(item)
        create_source(changed, different)
        bad = list(ROWS)
        item = list(bad[-1])
        item[4] = "2026-01-02T00:00:00.1234567Z"
        bad[-1] = tuple(item)
        create_source(invalid, bad)
        hashes = {p: digest(p) for p in (source, changed, invalid)}
        assert len({*hashes.values()}) == 3
        assert len(expected_snapshot()) == 3 and all(len(r) == 9 for r in expected_snapshot())
        print("Synthetic old-schema source fixtures: three independent files, 3 x 9 fields.",
              flush=True)
        if args.native:
            native(source, changed, invalid, hashes, scratch)
        else:
            print("Source-only validation; native import NOT RUN.")


if __name__ == "__main__":
    main()
