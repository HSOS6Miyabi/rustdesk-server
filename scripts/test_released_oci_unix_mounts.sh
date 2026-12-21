#!/usr/bin/env bash
# Compare the two actual published images with the same disposable data volume
# and all three explicit mounts plus a separate legacy bind. No host networking.
set -euo pipefail
pg_image=timescale/timescaledb:2.32.3-pg18
old_image=ghcr.io/hsos6miyabi/rustdesk-server@sha256:cb0f25b015b8be82d2a8935d1ff4e4f709199ecd09cba2b072389e7e112055c5
new_image=ghcr.io/hsos6miyabi/rustdesk-server@sha256:3f5716f8d9785b57635c68055683c03d3d2da963c091313880691601c62f55ff
fixture_db=rustdesk_gate_oci_unix
fixture_role=rustdesk_test_peer
fixture_port=55433
mount_target=/run/rustdesk-oci-fixture-socket
pg_id=''; hbbs_id=''; volume=''; scratch=''
cleanup() {
  for id in "$hbbs_id" "$pg_id"; do
    if [[ "$id" =~ ^[a-f0-9]{64}$ ]]; then docker rm -fv "$id" >/dev/null 2>&1 || true; fi
  done
  if [[ "$volume" =~ ^rustdesk-oci-unix-[a-zA-Z0-9]+$ ]]; then docker volume rm "$volume" >/dev/null 2>&1 || true; fi
  if [[ "$scratch" =~ ^/run/rd-oci-unix\.[a-zA-Z0-9]+$ ]]; then sudo rm -rf -- "$scratch"; fi
}
trap cleanup EXIT
for image in "$pg_image" "$old_image" "$new_image"; do docker pull "$image" >/dev/null; done
uid="$(docker run --rm --network none --entrypoint id "$pg_image" -u postgres)"
[[ "$uid" =~ ^[1-9][0-9]*$ ]]
scratch="$(sudo mktemp -d /run/rd-oci-unix.XXXXXX)"
[[ "$scratch" =~ ^/run/rd-oci-unix\.[a-zA-Z0-9]+$ ]]
sudo chmod 0755 "$scratch"
sock="$scratch/socket"
rw="$scratch/ordinary-bind"
marker="$scratch/legacy-marker"
sudo install -d -o "$uid" -g 0 -m 1775 "$sock"
sudo install -d -o 0 -g 0 -m 0755 "$rw"
sudo install -o 0 -g 0 -m 0644 /dev/null "$marker"
volume="rustdesk-oci-unix-$(basename "$scratch" | cut -d. -f2)"
docker volume create "$volume" >/dev/null
POSTGRES_PASSWORD="$(openssl rand -hex 24)"; export POSTGRES_PASSWORD
peer_password="$(openssl rand -hex 24)"
pg_id="$(docker create --network none --cpus 2 --memory 2g \
  --mount "type=bind,src=$sock,dst=/socket" \
  -e POSTGRES_USER=postgres -e "POSTGRES_DB=$fixture_db" -e POSTGRES_PASSWORD \
  -e TIMESCALEDB_TELEMETRY=off -e "PGPORT=$fixture_port" \
  "$pg_image" -c listen_addresses='' -c unix_socket_directories=/var/run/postgresql,/socket -c "port=$fixture_port")"
[[ "$pg_id" =~ ^[a-f0-9]{64}$ ]]
docker start "$pg_id" >/dev/null
psql=(docker exec -i "$pg_id" psql -X -w -v ON_ERROR_STOP=1 -h /socket -p "$fixture_port" -U postgres -d "$fixture_db")
for attempt in {1..60}; do
  if docker logs "$pg_id" 2>&1 | grep -F 'PostgreSQL init process complete; ready for start up' >/dev/null && "${psql[@]}" -qAt -c 'SELECT 1' </dev/null >/dev/null 2>&1; then break; fi
  if [[ "$attempt" == 60 ]]; then echo 'isolated PostgreSQL did not become ready' >&2; exit 1; fi
  sleep 1
done
"${psql[@]}" -q -c 'CREATE EXTENSION IF NOT EXISTS timescaledb'
"${psql[@]}" -q < migrations/0001_peer_registry.sql
printf "CREATE ROLE %s LOGIN PASSWORD '%s';\nGRANT USAGE ON SCHEMA rustdesk_registry TO %s;\nGRANT SELECT,INSERT,UPDATE ON rustdesk_registry.peer TO %s;\n" "$fixture_role" "$peer_password" "$fixture_role" "$fixture_role" | "${psql[@]}" -q
# Only a synthetic local Unix-socket connection; the secret never appears in logs.
DB_URL="postgresql://${fixture_role}:${peer_password}@localhost:${fixture_port}/${fixture_db}"; export DB_URL
for version in 28 29; do
  if [[ "$version" == 28 ]]; then image="$old_image"; else image="$new_image"; fi
  hbbs_id="$(docker create --network none --cpus 2 --memory 2g \
    --mount "type=bind,src=$rw,dst=/app/data" \
    --mount "type=volume,src=$volume,dst=/data" \
    --mount "type=bind,src=$sock,dst=$mount_target,readonly" \
    -v "$marker:/run/rustdesk-oci-fixture-marker:ro" \
    --entrypoint /usr/bin/hbbs --workdir /data \
    -e PORT=24116 -e DB_URL -e "DB_UNIX_SOCKET_DIR=$mount_target" -e "DB_UNIX_SOCKET_UID=$uid" "$image")"
  [[ "$hbbs_id" =~ ^[a-f0-9]{64}$ ]]
  # Inspect only fixture mount metadata, not env (no credential output).
  docker inspect -f '{{json .Mounts}}' "$hbbs_id" | python3 -c '
import json,sys
rows=json.load(sys.stdin); assert len(rows)==4, "unexpected mount count"
by={r["Destination"]:r for r in rows}; rw,vol,sock,marker=sys.argv[1:]
assert set(by)=={"/app/data","/data","/run/rustdesk-oci-fixture-socket","/run/rustdesk-oci-fixture-marker"}
assert by["/app/data"]["Type"]=="bind" and by["/app/data"]["Source"]==rw and by["/app/data"]["RW"]
assert by["/data"]["Type"]=="volume" and by["/data"]["Name"]==vol and by["/data"]["RW"]
assert by["/run/rustdesk-oci-fixture-socket"]["Type"]=="bind" and by["/run/rustdesk-oci-fixture-socket"]["Source"]==sock and not by["/run/rustdesk-oci-fixture-socket"]["RW"]
assert by["/run/rustdesk-oci-fixture-marker"]["Type"]=="bind" and by["/run/rustdesk-oci-fixture-marker"]["Source"]==marker and not by["/run/rustdesk-oci-fixture-marker"]["RW"]
print("Three explicit mounts plus one legacy bind resolved correctly; same sources across versions")
' "$rw" "$volume" "$sock" "$marker"
  [[ "$(docker inspect -f '{{len .HostConfig.Mounts}}' "$hbbs_id")" == 3 ]]
  [[ "$(docker inspect -f '{{len .HostConfig.Binds}}' "$hbbs_id")" == 1 ]]
  docker start "$hbbs_id" >/dev/null
  for attempt in {1..40}; do
    if [[ "$(docker inspect -f '{{.State.Running}}' "$hbbs_id")" != true ]]; then
      echo "Published .${version} hbbs stopped before readiness" >&2
      docker logs "$hbbs_id" 2>&1 | grep -E 'peer registry (socket directory unavailable|Unix socket unavailable|socket has an untrusted directory|socket does not match)' >&2 || true
      exit 1
    fi
    if docker exec "$hbbs_id" /usr/bin/healthcheck.sh >/dev/null 2>&1; then break; fi
    if [[ "$attempt" == 40 ]]; then echo "Published .${version} direct hbbs healthcheck timed out" >&2; exit 1; fi
    sleep 1
  done
  docker exec "$hbbs_id" test -d "$mount_target"
  docker exec "$hbbs_id" test -S "$mount_target/.s.PGSQL.$fixture_port"
  connected="$("${psql[@]}" -qAt -c "SELECT count(*) FROM pg_stat_activity WHERE datname='$fixture_db' AND application_name='rustdesk-hbbs' AND client_addr IS NULL" </dev/null)"
  [[ "$connected" =~ ^[1-9][0-9]*$ ]] || { echo 'expected native Unix connection absent' >&2; exit 1; }
  echo "Published .${version}: direct PID1 healthy; mounted Unix socket present; PostgreSQL confirms local Unix connection; same data volume retained."
  docker rm -fv "$hbbs_id" >/dev/null; hbbs_id=''
done
