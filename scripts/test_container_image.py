#!/usr/bin/env python3
"""Check the combined RustDesk API, rendezvous and relay Docker image."""
import base64
import os
import socket
import subprocess
import sys
import time
import urllib.request
import uuid

from with_peer_registry import client_container_options, provision_api_fixture


def docker(*args, env=None):
    return subprocess.check_output(["docker", *args], text=True, env=env).strip()


def exposed_port(name, container_port):
    addresses = docker("port", name, f"{container_port}/tcp").splitlines()
    if not addresses:
        raise RuntimeError(f"Container port {container_port}/tcp is not published")
    return int(addresses[0].rsplit(":", 1)[1])


def check_tcp(port):
    with socket.create_connection(("127.0.0.1", port), timeout=1):
        return


def check_websocket(port):
    key = base64.b64encode(os.urandom(16)).decode("ascii")
    request = (
        "GET / HTTP/1.1\r\n"
        "Host: 127.0.0.1\r\n"
        "Connection: Upgrade\r\n"
        "Upgrade: websocket\r\n"
        f"Sec-WebSocket-Key: {key}\r\n"
        "Sec-WebSocket-Version: 13\r\n\r\n"
    ).encode("ascii")
    with socket.create_connection(("127.0.0.1", port), timeout=5) as conn:
        conn.settimeout(5)
        conn.sendall(request)
        response = conn.recv(4096)
        if b"101 Switching Protocols" not in response:
            raise AssertionError(f"WebSocket upgrade failed: {response[:250]!r}")


def fetch_html(port, path):
    url = f"http://127.0.0.1:{port}{path}"
    with urllib.request.urlopen(url, timeout=3) as response:
        body = response.read(16384).decode("utf-8", "replace")
        if response.status != 200 or "<html" not in body.lower():
            raise AssertionError(f"{path} did not return an HTML document")


def check_split_health(image, role):
    """The raw PID 1 must be healthy without s6 or any sibling process."""
    name = f"rustdesk-split-{role}-{uuid.uuid4().hex[:10]}"
    network = client_container_options() if role == "hbbs" else ["--network", "none"]
    docker("run", "--rm", "-d", *network, "--name", name,
           "--entrypoint", f"/usr/bin/{role}", "--workdir", "/data",
           "-e", "PORT=24116", image)
    try:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                docker("exec", name, "/usr/bin/healthcheck.sh")
                return
            except subprocess.CalledProcessError:
                time.sleep(0.5)
        raise TimeoutError(f"Standalone {role} failed its image healthcheck")
    finally:
        subprocess.run(["docker", "rm", "-fv", name], check=False,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def main():
    if len(sys.argv) != 2:
        raise SystemExit("Usage: test_container_image.py ghcr.io/owner/image:tag-arch")
    image = sys.argv[1]
    for role in ("hbbs", "hbbr"):
        check_split_health(image, role)
    name = "rustdesk-image-test-" + uuid.uuid4().hex[:10]
    started = False
    api = provision_api_fixture(in_container=True)
    try:
        docker(
            "run", "--rm", "-d", "--name", name, *client_container_options(),
            *[item for key in api for item in ("-e", key)],
            *[item for port in (21114, 21116, 21117, 21118, 21119)
              for item in ("--publish", f"127.0.0.1::{port}")],
            "-e", "MUST_LOGIN=N",
            "-e", "ENCRYPTED_ONLY=0",
            "-e", "RUSTDESK_API_JWT_KEY=local-integration-test-secret-very-long",
            "-e", "RELAY=127.0.0.1:21117",
            image, env=dict(os.environ, **api),
        )
        started = True
        deadline = time.monotonic() + 120
        last_failure = None
        while time.monotonic() < deadline:
            if docker("inspect", "-f", "{{.State.Running}}", name) != "true":
                raise RuntimeError("Combined RustDesk Docker container stopped during startup")
            try:
                ports = {
                    number: exposed_port(name, number)
                    for number in (21114, 21116, 21117, 21118, 21119)
                }
                for number in (21116, 21117, 21118, 21119):
                    check_tcp(ports[number])
                fetch_html(ports[21114], "/_admin/")
                fetch_html(ports[21114], "/webclient2/")
                check_websocket(ports[21118])
                check_websocket(ports[21119])
                docker("exec", name, "/usr/bin/healthcheck.sh")
                print("Combined image passed API, WebClient v2, hbbs, hbbr and WebSocket checks.")
                return
            except (OSError, ValueError, AssertionError, subprocess.CalledProcessError) as exc:
                last_failure = exc
                time.sleep(1)
        raise TimeoutError(f"Combined image was not ready within 120 seconds: {last_failure}")
    except Exception:
        if started:
            try:
                print("Container output:\n" + docker("logs", "--tail", "140", name), file=sys.stderr)
            except subprocess.CalledProcessError:
                pass
        raise
    finally:
        if started:
            subprocess.run(["docker", "rm", "-fv", name], stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, check=False)


if __name__ == "__main__":
    main()
