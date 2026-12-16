#!/bin/bash
set -eu

# Bound connect as well as read time; Docker allows five seconds in total.
if [[ ${1:-} != --bounded ]]; then
    exec /usr/bin/timeout 4s /bin/bash "$0" --bounded
fi

fail() { echo "healthcheck: $*" >&2; exit 1; }

probe() {
    local service=$1 port=$2 status line
    [[ $port =~ ^[0-9]{1,5}$ ]] && (( 10#$port > 0 && 10#$port <= 65535 )) ||
        fail "invalid $service port"
    # A listening socket alone can still accept a TCP handshake while hbbs
    # is out of descriptors. Require a response from the application.
    exec 3<>"/dev/tcp/127.0.0.1/$port" || fail "$service not listening on $port"
    if [[ $service == api ]]; then
        printf 'GET /api/version HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n' >&3
        IFS= read -rt 1 status <&3 && [[ $status == 'HTTP/1.1 200 '* ]] ||
            fail "API not ready on $port"
    else
        printf '%s\r\n' 'GET / HTTP/1.1' 'Host: 127.0.0.1' 'Connection: Upgrade' \
            'Upgrade: websocket' 'Sec-WebSocket-Version: 13' \
            'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' '' >&3
        IFS= read -rt 1 status <&3 && [[ $status == 'HTTP/1.1 101 '* ]] ||
            fail "$service WebSocket upgrade failed on $port"
        local accepted=no
        while IFS= read -rt 1 line <&3; do
            [[ $line == $'\r' ]] && break
            if [[ ${line,,} == 'sec-websocket-accept: '* ]] &&
                [[ ${line#*: } == $'s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r' ]]; then
                accepted=yes
            fi
        done
        [[ $accepted == yes && $line == $'\r' ]] || fail "$service invalid WebSocket response"
    fi
    exec 3>&-
}

base=${PORT:-21116}
[[ $base =~ ^[0-9]{1,5}$ ]] || fail 'invalid PORT'
case "$(</proc/1/comm)" in
    hbbs) probe hbbs "${RUSTDESK_HEALTHCHECK_WS_PORT:-$((10#$base + 2))}" ;;
    hbbr) probe hbbr "${RUSTDESK_HEALTHCHECK_WS_PORT:-$((10#$base + 3))}" ;;
    *)
        # The image's default /init starts all three services under s6.
        for service in hbbs hbbr api; do
            state=$(/package/admin/s6/command/s6-svstat -o up "/run/s6-rc/servicedirs/$service") ||
                fail "$service not supervised"
            [[ $state == true ]] || fail "$service down"
        done
        probe hbbs "$((10#$base + 2))"
        probe hbbr "$((10#$base + 3))"
        probe api "${RUSTDESK_HEALTHCHECK_API_PORT:-21114}"
        ;;
esac
