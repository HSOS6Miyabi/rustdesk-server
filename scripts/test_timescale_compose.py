#!/usr/bin/env python3
"""Validate packaged Compose variables with fixtures, no container or real credentials."""
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent
SYNTHETIC = {
    "DB_URL": "postgresql://fixture:fixture@hbbs-db.test/hbbs?sslmode=verify-full",
    "RUSTDESK_API_POSTGRESQL_HOST": "api-db.test",
    "RUSTDESK_API_POSTGRESQL_USER": "api-fixture",
    "RUSTDESK_API_POSTGRESQL_PASSWORD": "api-fixture-only",
    "RUSTDESK_API_POSTGRESQL_DBNAME": "api-fixture-db",
    "RUSTDESK_API_JWT_KEY": "synthetic-only-0123456789abcdefghijkl",
    "RUSTDESK_SERVER_IMAGE": "ghcr.io/hsos6miyabi/rustdesk-server:v1.1.17-api.26",
    "RUSTDESK_DATA_DIR": "/tmp/rd-compose-fixture-only",
    "RUSTDESK_RELAY_SERVERS": "relay.test:21117",
}
env = {
    k: v for k, v in os.environ.items()
    if k not in SYNTHETIC and not k.startswith(("DB_", "RUSTDESK_", "COMPOSE_"))
}


def compose(file, env_file, without=None):
    return subprocess.run(
        ["docker", "compose", "--env-file", str(env_file), "-f", str(ROOT / file),
         "config", "--format", "json"],
        cwd=ROOT, capture_output=True, text=True, timeout=20, check=False,
        env={**env, **{k: v for k, v in SYNTHETIC.items() if k != without}},
    )


def rendered(file, env_file, required):
    for key in required:
        failure = compose(file, env_file, key)
        assert failure.returncode != 0 and key in failure.stderr, (file, key)
    result = compose(file, env_file)
    assert result.returncode == 0, file
    return json.loads(result.stdout)["services"]


with tempfile.TemporaryDirectory(prefix="rd-compose-timescale-") as tmp:
    empty = Path(tmp) / "empty.env"
    empty.touch()
    all_services = rendered(
        "docker-compose.yml", empty,
        ("DB_URL", "RUSTDESK_API_POSTGRESQL_HOST", "RUSTDESK_API_POSTGRESQL_USER",
         "RUSTDESK_API_POSTGRESQL_PASSWORD", "RUSTDESK_API_JWT_KEY"),
    )
    combined = all_services["rustdesk"]["environment"]
    assert combined["DB_URL"] == SYNTHETIC["DB_URL"]
    assert combined["RUSTDESK_API_GORM_TYPE"] == "postgresql"
    assert combined["RUSTDESK_API_POSTGRESQL_SSLMODE"] == "verify-full"
    assert combined["RUSTDESK_API_POSTGRESQL_DBNAME"] == SYNTHETIC["RUSTDESK_API_POSTGRESQL_DBNAME"]
    assert combined["RUSTDESK_API_POSTGRESQL_HOST"] == SYNTHETIC["RUSTDESK_API_POSTGRESQL_HOST"]
    split = rendered("docker/examples/split-host-high-nofile.yml", empty, ("DB_URL",))
    assert split["hbbs"]["environment"]["DB_URL"] == SYNTHETIC["DB_URL"]
    assert "DB_URL" not in (split["hbbr"].get("environment") or {})
    assert not any(k.startswith("RUSTDESK_API_POSTGRESQL_") for k in split["hbbs"]["environment"])
print("Combined and split Compose pass Timescale settings explicitly; missing inputs fail before start.")
