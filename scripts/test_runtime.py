#!/usr/bin/env python3
"""Exercise the running RustDesk rendezvous and relay listeners."""
import base64
import os
import pathlib
import random
import socket
import subprocess
import sys
import tempfile
import time

from with_peer_registry import fixture_query
from test_webrtc_rendezvous import (
    check_webrtc_signaling, check_ws_registration_cleanup, check_ws_relay_fallback,
    check_ws_presence, parse_fields, raw_field, text_field,
)


def open_port(port, socktype=socket.SOCK_STREAM):
    sock = socket.socket(socket.AF_INET, socktype)
    sock.bind(("127.0.0.1", port))
    return sock


def find_ports():
    candidates = list(range(40116, 50116, 11))
    random.SystemRandom().shuffle(candidates)
    for base in candidates:
        sockets = []
        try:
            sockets = [open_port(base + shift) for shift in (-1, 0, 1, 2, 3)]
            sockets.append(open_port(base, socket.SOCK_DGRAM))
            return base
        except OSError:
            continue
        finally:
            for sock in sockets:
                sock.close()
    raise RuntimeError("No available port range for RustDesk integration test")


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
    with socket.create_connection(("127.0.0.1", port), timeout=3) as conn:
        conn.settimeout(3)
        conn.sendall(request)
        response = conn.recv(4096)
        if b"101 Switching Protocols" not in response:
            raise AssertionError(f"WebSocket port {port} did not accept upgrade: {response[:250]!r}")


def check_udp_rendezvous(port):
    peer_id = b"runtime-test-abcdef"
    register = bytes([0x0A, len(peer_id)]) + peer_id
    wire = bytes([0x32, len(register)]) + register
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as conn:
        conn.settimeout(3)
        conn.sendto(wire, ("127.0.0.1", port))
        response, _ = conn.recvfrom(4096)
    if not response or response[0] != 0x3A:
        raise AssertionError(f"Unexpected UDP registration response: {response[:30]!r}")


def check_registration_recovery(port):
    """An unsuccessful registry write must not be visible, even on a retry."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as peer:
        peer.connect(("127.0.0.1", port))
        peer.settimeout(3)

        def register(device, key, expected):
            payload = text_field(1, device) + raw_field(2, identity) + raw_field(3, key)
            peer.send(raw_field(15, payload))
            reply = parse_fields(peer.recv(4096))
            result = parse_fields(reply[16][0]).get(1, [0])[0]
            if result != expected:
                raise AssertionError(f"Unexpected registration result for {device}: {result}")

        for op in ("INSERT", "UPDATE"):
            device = f"db-retry-{op.lower()}"
            identity, key = os.urandom(16), os.urandom(32)
            if op == "UPDATE":
                register(device, os.urandom(32), 0)

            fixture_query(f"""CREATE OR REPLACE FUNCTION rustdesk_registry.fixture_failed_write()
                           RETURNS trigger LANGUAGE plpgsql AS $$
                           BEGIN RAISE EXCEPTION 'synthetic storage failure'; END $$;
                           CREATE TRIGGER fixture_failed_write BEFORE {op} ON rustdesk_registry.peer
                           FOR EACH ROW WHEN (NEW.id = '{device}')
                           EXECUTE FUNCTION rustdesk_registry.fixture_failed_write();""")
            try:
                register(device, key, 7)  # SERVER_ERROR
            finally:
                fixture_query("DROP TRIGGER fixture_failed_write ON rustdesk_registry.peer")

            if op == "INSERT":
                peer.send(raw_field(6, text_field(1, device)))
                reply = parse_fields(peer.recv(4096))
                if parse_fields(reply[7][0]).get(2) != [1]:
                    raise AssertionError("Failed registration was already marked active")
            register(device, key, 0)
            if fixture_query(f"SELECT encode(pk,'hex') FROM rustdesk_registry.peer WHERE id='{device}'") != key.hex():
                raise AssertionError(f"{op} retry was acknowledged but not persisted")
    print("Failed inserts and updates remain retryable and are not published early.")


def check_invalid_config(hbbs, hbbr, work, env):
    for binary in (hbbs, hbbr):
        result = subprocess.run(
            [binary, "--bind=127.0.0.1", "--port=65534"], cwd=work, env=env,
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=4,
        )
        if result.returncode == 0 or b"Invalid port" not in result.stderr:
            raise AssertionError("A listener port must leave room for the WebSocket port")
    result = subprocess.run(
        [hbbs, "--bind=127.0.0.1"], cwd=work, env={**env, "MAX_DATABASE_CONNECTIONS": "0"},
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=4,
    )
    if result.returncode == 0 or b"MAX_DATABASE_CONNECTIONS" not in result.stderr:
        raise AssertionError("A zero-sized database pool must be rejected at startup")


def main():
    if len(sys.argv) != 3:
        raise SystemExit("Usage: test_runtime.py /path/to/hbbs /path/to/hbbr")
    hbbs, hbbr = [str(pathlib.Path(item).resolve()) for item in sys.argv[1:]]
    base = find_ports()
    with tempfile.TemporaryDirectory(prefix="rustdesk-runtime-") as work:
        workpath = pathlib.Path(work)
        env = os.environ.copy()
        env["DB_URL"] = os.environ["RUSTDESK_TEST_PG"]
        env["TEST_HBBS"] = "no"
        env["MUST_LOGIN"] = "N"
        check_invalid_config(hbbs, hbbr, work, env)
        processes = []
        logs = []
        try:
            for name, binary, port in (
                ("hbbs", hbbs, base),
                ("hbbr", hbbr, base + 1),
            ):
                log = (workpath / f"{name}.log").open("wb")
                logs.append(log)
                proc = subprocess.Popen(
                    [binary, "--bind=127.0.0.1", f"--port={port}"],
                    cwd=work, env=env, stdout=log, stderr=subprocess.STDOUT,
                )
                processes.append((name, proc))
            ports = [base - 1, base, base + 1, base + 2, base + 3]
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                for name, proc in processes:
                    if proc.poll() is not None:
                        raise RuntimeError(f"{name} exited with code {proc.returncode}")
                try:
                    for port in ports:
                        check_tcp(port)
                    break
                except OSError:
                    time.sleep(0.2)
            else:
                raise TimeoutError("RustDesk listeners were not available within 30 seconds")
            check_websocket(base + 2)
            check_websocket(base + 3)
            check_udp_rendezvous(base)
            check_registration_recovery(base)
            check_ws_registration_cleanup(base)
            check_ws_presence(base)
            public_key=(workpath / "id_ed25519.pub").read_text().strip()
            if not public_key:
                raise AssertionError("Server generated an empty public key")
            check_ws_relay_fallback(base, public_key)
            check_webrtc_signaling(base, public_key)
            print("Both servers started; TCP, WebSocket, UDP and WebRTC signaling checks passed.")
        except Exception:
            for stream in logs:
                stream.flush()
            for name, _ in processes:
                logpath = workpath / f"{name}.log"
                if logpath.exists():
                    print(f"\n{name} output:\n{logpath.read_text(errors='replace')[-5000:]}", file=sys.stderr)
            raise
        finally:
            for _, proc in processes:
                if proc.poll() is None:
                    proc.terminate()
            for _, proc in processes:
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
            for stream in logs:
                stream.close()


if __name__ == "__main__":
    main()
