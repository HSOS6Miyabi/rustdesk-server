#!/usr/bin/env python3
"""Run tests with a short-lived TimescaleDB container and verified fixture TLS."""
import argparse
import base64
import contextlib
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import time
from urllib.parse import quote
from uuid import uuid4

ROOT = Path(__file__).resolve().parent.parent
IMAGE = "timescale/timescaledb:2.32.3-pg18"
DATABASE = "rustdesk_peer_fixture"
API_DATABASE = "rustdesk_api_fixture"
API_USER = "rustdesk_test_api"
PEER = "rustdesk_test_peer"
MOUNT_CA = "/rustdesk-peer-fixture-ca.pem"


def command(*args, **kwargs):
    return subprocess.run(args, check=True, text=True, **kwargs)


def docker(*args, **kwargs):
    return command("docker", *args, **kwargs)


def fixture_query(sql, *, database=DATABASE):
    """Run trusted integration-fixture SQL only, never against runtime DB_URL."""
    if database not in (DATABASE, API_DATABASE):
        raise RuntimeError("unsafe fixture database name")
    name = os.environ["RUSTDESK_FIXTURE_DB_CONTAINER"]
    if not name.startswith("rustdesk-peer-fixture-") or len(name) != len("rustdesk-peer-fixture-") + 12:
        raise RuntimeError("unsafe fixture DB container name")
    return docker("exec", "-i", name, "psql", "-X", "-w", "-qAt", "-U", "postgres", "-d",
                  database, "-v", "ON_ERROR_STOP=1", input=sql, capture_output=True).stdout.strip()


def provision_api_fixture(*, in_container=False):
    """Create the companion's own DB/role in the already isolated fixture container."""
    name = os.environ["RUSTDESK_FIXTURE_DB_CONTAINER"]
    password = secrets.token_hex(24)
    fixture_query(f"CREATE ROLE {API_USER} LOGIN PASSWORD '{password}'")
    fixture_query(f"CREATE DATABASE {API_DATABASE} OWNER {API_USER}")
    fixture_query("CREATE EXTENSION IF NOT EXISTS timescaledb", database=API_DATABASE)
    port = "5432"
    if not in_container:
        port = docker("port", name, "5432/tcp", capture_output=True).stdout.strip().rsplit(":", 1)[1]
    return {
        "RUSTDESK_API_GORM_TYPE": "postgresql",
        "RUSTDESK_API_POSTGRESQL_HOST": name if in_container else "127.0.0.1",
        "RUSTDESK_API_POSTGRESQL_PORT": port,
        "RUSTDESK_API_POSTGRESQL_USER": API_USER,
        "RUSTDESK_API_POSTGRESQL_PASSWORD": password,
        "RUSTDESK_API_POSTGRESQL_DBNAME": API_DATABASE,
        "RUSTDESK_API_POSTGRESQL_SSLMODE": "verify-full",
        "PGSSLROOTCERT": MOUNT_CA if in_container else os.environ["RUSTDESK_FIXTURE_DB_CA"],
    }


def api_fixture_sql(sql, *parameters):
    """Execute constant test SQL against the disposable API DB; never use an external DSN."""
    fields = sql.split("?")
    if len(fields) != len(parameters) + 1:
        raise ValueError("unexpected fixture SQL parameter count")
    pieces = [fields[0]]
    for value, suffix in zip(parameters, fields[1:]):
        if isinstance(value, str):
            encoded = base64.b64encode(value.encode("utf-8")).decode("ascii")
            pieces.append(f"convert_from(decode('{encoded}','base64'),'UTF8')")
        elif type(value) is int:
            pieces.append(str(value))
        else:
            raise TypeError("unsupported fixture SQL parameter type")
        pieces.append(suffix)
    return fixture_query("".join(pieces), database=API_DATABASE)


def client_container_options():
    return ["--network", os.environ["RUSTDESK_FIXTURE_DB_NETWORK"],
            "--mount", f"type=bind,source={os.environ['RUSTDESK_FIXTURE_DB_CA']},target={MOUNT_CA},readonly",
            "-e", f"DB_URL={os.environ['RUSTDESK_FIXTURE_DOCKER_DB_URL']}"]


def certs(directory, name):
    for args in (
        ("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj",
         "/CN=RustDesk Test CA", "-keyout", "ca.key", "-out", "ca.crt"),
        ("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj",
         f"/CN={name}", "-keyout", "server.key", "-out", "server.csr"),
        ("x509", "-req", "-in", "server.csr", "-CA", "ca.crt", "-CAkey", "ca.key",
         "-CAcreateserial", "-out", "server.crt", "-days", "2", "-extfile", "server.ext"),
    ):
        (directory / "server.ext").write_text(
            f"subjectAltName=DNS:{name},DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n",
            encoding="ascii",
        )
        command("openssl", *args, cwd=directory, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL)


def cleanup_docker(*args):
    subprocess.run(["docker", *args], check=False, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL)


@contextlib.contextmanager
def registry():
    name = "rustdesk-peer-fixture-" + uuid4().hex[:12]
    network = name + "-net"
    password = secrets.token_hex(24)
    with tempfile.TemporaryDirectory(prefix="rustdesk-test-tls-") as scratch:
        directory = Path(scratch)
        certs(directory, name)
        with contextlib.ExitStack() as cleanup:
            docker("network", "create", network, capture_output=True)
            cleanup.callback(cleanup_docker, "network", "rm", network)
            docker(
                "create", "--name", name, "--network", network, "--publish", "127.0.0.1::5432",
                "--env", f"POSTGRES_PASSWORD={secrets.token_hex(24)}", "--env", f"POSTGRES_DB={DATABASE}",
                "--entrypoint", "/bin/sh", IMAGE, "-ec",
                "chown postgres:postgres /tmp/server.key /tmp/server.crt; chmod 600 /tmp/server.key; "
                "exec /usr/local/bin/docker-entrypoint.sh postgres -c ssl=on "
                "-c ssl_cert_file=/tmp/server.crt -c ssl_key_file=/tmp/server.key",
                capture_output=True,
            )
            cleanup.callback(cleanup_docker, "rm", "-fv", name)
            for filename in ("server.key", "server.crt"):
                docker("cp", str(directory / filename), f"{name}:/tmp/{filename}", capture_output=True)
            docker("start", name, capture_output=True)
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                # Test TCP so the Docker entrypoint's socket-only init server can't satisfy readiness.
                try:
                    docker("exec", name, "pg_isready", "-h", "127.0.0.1", "-d", DATABASE,
                           capture_output=True, timeout=5)
                    break
                except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
                    time.sleep(0.5)
            else:
                raise RuntimeError("TimescaleDB fixture did not start")
            prelude = "CREATE EXTENSION IF NOT EXISTS timescaledb;\n"
            setup = "\n".join((ROOT / "migrations" / name).read_text(encoding="utf-8") for name in (
                "0001_peer_registry.sql", "0002_manual_relay_settings.sql", "0003_force_relay_settings.sql"))
            grants = (f"CREATE ROLE {PEER} LOGIN PASSWORD '{password}';\n"
                      f"GRANT USAGE ON SCHEMA rustdesk_registry TO {PEER};\n"
                      f"GRANT SELECT,INSERT,UPDATE ON rustdesk_registry.peer TO {PEER};\n"
                      f"GRANT SELECT,INSERT,UPDATE ON rustdesk_registry.manual_relay_settings TO {PEER};\n"
                      f"GRANT SELECT,INSERT,UPDATE ON rustdesk_registry.force_relay_settings TO {PEER};\n")
            docker("exec", "-i", name, "psql", "-X", "-w", "-U", "postgres", "-d", DATABASE,
                   "-v", "ON_ERROR_STOP=1", input=prelude + setup + grants, capture_output=True)
            port = docker("port", name, "5432/tcp", capture_output=True).stdout.strip().rsplit(":", 1)[1]
            ca = directory / "ca.crt"
            host_url = (f"postgresql://{PEER}:{password}@127.0.0.1:{port}/{DATABASE}"
                        f"?sslrootcert={quote(str(ca), safe='')}")
            network_url = (f"postgresql://{PEER}:{password}@{name}:5432/{DATABASE}"
                           f"?sslrootcert={quote(MOUNT_CA, safe='')}")
            yield dict(os.environ, DB_URL=host_url, RUSTDESK_TEST_PG=host_url,
                       RUSTDESK_FIXTURE_DB_CONTAINER=name, RUSTDESK_FIXTURE_DB_NETWORK=network,
                       RUSTDESK_FIXTURE_DB_CA=str(ca), RUSTDESK_FIXTURE_DOCKER_DB_URL=network_url)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    test = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not test:
        parser.error("provide a test command")
    try:
        with registry() as env:
            return subprocess.run(test, env=env).returncode
    except subprocess.CalledProcessError:
        # Command args and database logs can include fixture secret values.
        parser.exit(1, "Could not provision the disposable TimescaleDB fixture.\n")


if __name__ == "__main__":
    raise SystemExit(main())
