#!/usr/bin/env python3
"""Verify that recreating the combined Docker container preserves API and hbbs data."""
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import time
import urllib.request
import uuid

from with_peer_registry import (
    API_DATABASE, API_USER, MOUNT_CA, client_container_options, fixture_query,
)


def docker(*args, env=None):
    return subprocess.check_output(
        ["docker", *args], text=True, stderr=subprocess.PIPE, env=env,
    ).strip()


def available_ports(container):
    result = {}
    for number in (21114, 21116, 21117):
        mapping = docker("port", container, f"{number}/tcp")
        result[number] = int(mapping.splitlines()[0].rsplit(":", 1)[1])
    return result


def wait_for_services(container):
    last_error = None
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        if docker("inspect", "-f", "{{.State.Running}}", container) != "true":
            raise RuntimeError("the combined container exited before the checks completed")
        try:
            ports = available_ports(container)
            for port in (21116, 21117):
                with socket.create_connection(("127.0.0.1", ports[port]), timeout=2):
                    pass
            with urllib.request.urlopen(
                f"http://127.0.0.1:{ports[21114]}/_admin/", timeout=3
            ) as response:
                if response.status != 200 or b"<html" not in response.read(4096).lower():
                    raise AssertionError("the API console is unavailable")
            return
        except (IndexError, OSError, AssertionError, ValueError) as exc:
            last_error = exc
            time.sleep(1)
    raise TimeoutError(f"services were not ready after starting the container: {last_error}")


def provision_api_database():
    # Different database/owner from the hbbs peer registry. Only the fixture
    # administrator installs the extension. The API performs its usual schema
    # migration and creates the real random-password administrator on boot.
    password = secrets.token_hex(24)
    fixture_query(
        f"CREATE ROLE {API_USER} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE "
        f"PASSWORD '{password}';\n"
        f"CREATE DATABASE {API_DATABASE} OWNER {API_USER};\n"
        f"REVOKE ALL ON DATABASE {API_DATABASE} FROM PUBLIC;"
    )
    extension = fixture_query(
        "CREATE EXTENSION IF NOT EXISTS timescaledb;"
        "SELECT extversion FROM pg_extension WHERE extname='timescaledb';",
        database=API_DATABASE,
    )
    if not extension.startswith("2."):
        raise AssertionError("the independent API database lacks TimescaleDB")
    return {
        "RUSTDESK_API_GORM_TYPE": "postgresql",
        "RUSTDESK_API_POSTGRESQL_HOST": os.environ["RUSTDESK_FIXTURE_DB_CONTAINER"],
        "RUSTDESK_API_POSTGRESQL_PORT": "5432",
        "RUSTDESK_API_POSTGRESQL_USER": API_USER,
        "RUSTDESK_API_POSTGRESQL_PASSWORD": password,
        "RUSTDESK_API_POSTGRESQL_DBNAME": API_DATABASE,
        "RUSTDESK_API_POSTGRESQL_SSLMODE": "verify-full",
        "PGSSLROOTCERT": MOUNT_CA,
    }


def state_of(container):
    state = json.loads(fixture_query(
        """SELECT json_build_object(
               'admin', (SELECT json_build_array(id,username,password) FROM users
                         WHERE username='admin'),
               'version', (SELECT version FROM versions ORDER BY id DESC LIMIT 1));""",
        database=API_DATABASE,
    ))
    admin = state["admin"]
    if not admin or admin[0] <= 0 or admin[1] != "admin" or not admin[2] or (state["version"] or 0) < 282:
        raise AssertionError("administrator or schema migration did not persist")
    # No key contents leave the container. Match both nonempty files by name,
    # and compare SHA-256 digests across the two independently created apps.
    paths = ("/data/id_ed25519.pub", "/data/id_ed25519")
    sums = docker(
        "exec", container, "sh", "-ec",
        'test -s "$1"; test -s "$2"; exec sha256sum -- "$1" "$2"',
        "key-fingerprints", *paths,
    ).splitlines()
    if len(sums) != len(paths):
        raise AssertionError("RustDesk keypair is incomplete")
    fingerprints = []
    for checksum, path in zip(sums, paths):
        match = re.fullmatch(r"([0-9a-f]{64})  " + re.escape(path), checksum)
        if not match:
            raise AssertionError("invalid RustDesk key fingerprint")
        fingerprints.append(match.group(1))
    return (admin, state["version"], *fingerprints)


def launch(container, image, api_volume, server_volume, api_env):
    docker(
        "run", "--rm", "-d", "--name", container, *client_container_options(),
        *[item for port in (21114, 21116, 21117) for item in ("--publish", f"127.0.0.1::{port}")],
        "--mount", f"type=volume,source={api_volume},target=/app/data",
        "--mount", f"type=volume,source={server_volume},target=/data",
        "-e", "MUST_LOGIN=N",
        "-e", "ENCRYPTED_ONLY=0",
        "-e", "RUSTDESK_API_JWT_KEY=local-integration-test-secret-very-long",
        "-e", "RELAY=127.0.0.1:21117",
        *[item for key in api_env for item in ("--env", key)],
        image, env={**os.environ, **api_env},
    )


def main():
    if len(sys.argv) != 2:
        raise SystemExit("Usage: test_persistent_container.py <combined-image>")
    image = sys.argv[1]
    suffix = uuid.uuid4().hex[:10]
    container = f"rustdesk-persistence-{suffix}"
    api_volume, server_volume = f"rustdesk-api-{suffix}", f"rustdesk-server-{suffix}"
    created = []
    running = False
    try:
        api_env = provision_api_database()
        for name in (api_volume, server_volume):
            docker("volume", "create", name)
            created.append(name)
        fixture_query("INSERT INTO rustdesk_registry.peer(guid,id,uuid,pk,info) "
                      "VALUES(decode('010203','hex'),'fixture-persistence',"
                      "decode('040506','hex'),decode('0708','hex'),'{}')")
        snapshots = []
        for _ in range(2):
            launch(container, image, api_volume, server_volume, api_env)
            running = True
            wait_for_services(container)
            assert fixture_query("SELECT encode(pk,'hex') FROM rustdesk_registry.peer "
                                 "WHERE id='fixture-persistence'") == "0708"
            snapshots.append(state_of(container))
            docker("rm", "-fv", container)
            running = False
        if snapshots[0] != snapshots[1]:
            raise AssertionError("the API accounts, schema or RustDesk server key changed")
        print("Independent API fixture accounts, TimescaleDB peer row and hbbs public/private keys persisted across container recreation.")
    except Exception:
        if running:
            try:
                print(docker("inspect", "-f", "fixture container state: {{.State.Status}} (exit {{.State.ExitCode}})", container), file=sys.stderr)
            except subprocess.CalledProcessError:
                pass
        raise
    finally:
        if running:
            subprocess.run(["docker", "rm", "-fv", container], check=False,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for name in created:
            subprocess.run(["docker", "volume", "rm", "-f", name], check=False,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


if __name__ == "__main__":
    main()
