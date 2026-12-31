#!/bin/bash
# Probes of the OTLP receivers of one container, run from inside it. Each probe exits 0 when the receiver behaves as the
# name says, and prints what it saw when it does not.
#
#   probe.sh https-status <port> <status> <method> <path> [s_client option...]
#       One HTTPS request gets `HTTP/1.1 <status>`.
#   probe.sh https-silent <port> <method> <path> [s_client option...]
#       One HTTPS request gets no HTTP reply: the TLS handshake fails, or the server drops the connection.
#   probe.sh tcp-refused <port>
#       A TCP connection to 127.0.0.1 is refused. A timeout or other network error does not count.
#   probe.sh plain-status <port> <status> <path>
#       One plaintext GET gets `HTTP/1.1 <status>`.
#   probe.sh plain-silent <port> <path>
#       One plaintext GET gets no HTTP reply.
#   probe.sh plain-refused <port> <path>
#       One plaintext GET gets no `2xx` or `405` reply. A Go server answers it with `400`, as `net/http` does.
#   probe.sh https-version <port> <1.2|1.3> <status> <method> <path> [s_client option...]
#       A client that offers only that TLS version negotiates it, and its HTTPS request gets `HTTP/1.1 <status>`.
#   probe.sh h2-ping <port> <1.2|1.3> [client certificate and key file]
#       A client that offers only that TLS version and ALPN `h2` sends an HTTP/2 PING, and the server acknowledges it with
#       the same nonce. See `h2ping.py`.
#   probe.sh no-handshake <port> <1.2|1.3> [s_client option...]
#       A client that offers only that TLS version connects, and the server answers with the protocol version alert.
#
# A printed cipher alone is no proof that a receiver took the request, so the positive probes need an answer from the
# application protocol.
#
# `s_client option` is an option of `openssl s_client`, such as `-cert /tmp/otlp-tls/client.pem`. The server certificate
# is verified against `server.pem`.
set -u

PEM=${PEM:-/tmp/otlp-tls}
# The Python of the Agent, which has the `ssl` module.
PYTHON=${PYTHON:-/opt/datadog-agent/embedded/bin/python3}

request() {
  printf '%s %s HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n' "$1" "$2"
}

https_reply() {
  local port=$1 method=$2 path=$3
  shift 3
  request "$method" "$path" | timeout 15 openssl s_client -connect "127.0.0.1:$port" -CAfile "$PEM/server.pem" \
    -verify_return_error -quiet "$@" 2>&1
}

plain_reply() {
  local port=$1 path=$2
  (
    exec 3<>"/dev/tcp/127.0.0.1/$port" || exit 3
    request GET "$path" >&3
    timeout 10 cat <&3
  ) 2>&1
}

# One HTTPS request at one TLS version. `-brief` prints `Protocol version: TLSv<version>` of the negotiated session.
versioned_reply() {
  local port=$1 version=$2 method=$3 path=$4
  shift 4
  request "$method" "$path" | timeout 15 openssl s_client -connect "127.0.0.1:$port" -CAfile "$PEM/server.pem" \
    -verify_return_error -brief -ign_eof "-tls${version/./_}" "$@" 2>&1
}

negotiate() {
  local port=$1 version=$2
  shift 2
  printf '' | timeout 15 openssl s_client -connect "127.0.0.1:$port" -alpn h2 -CAfile "$PEM/server.pem" \
    -verify_return_error "-tls${version/./_}" "$@" 2>&1
}

verdict() { # <expected: yes|no> <pattern> <output>
  local found=no
  grep -q "$2" <<<"$3" && found=yes
  if [ "$found" = "$1" ]; then
    return 0
  fi
  echo "expected pattern '$2' to be $([ "$1" = yes ] && echo present || echo absent); output was:"
  echo "$3" | head -c 2000
  return 1
}

probe=${1:?probe}
shift
case $probe in
  https-status) verdict yes "HTTP/1.1 $2" "$(https_reply "$1" "${@:3}")" ;;
  https-silent) verdict no 'HTTP/1\.' "$(https_reply "$@")" ;;
  tcp-refused)
    "$PYTHON" - "$1" <<'PY'
import socket
import sys

port = int(sys.argv[1])
try:
    with socket.create_connection(("127.0.0.1", port), timeout=5):
        raise SystemExit(f"port {port} accepted the connection")
except ConnectionRefusedError:
    pass
PY
    ;;
  plain-status) verdict yes "HTTP/1.1 $2" "$(plain_reply "$1" "$3")" ;;
  plain-silent) verdict no 'HTTP/1\.' "$(plain_reply "$@")" ;;
  plain-refused) verdict no 'HTTP/1\.[01] \(2[0-9][0-9]\|405\)' "$(plain_reply "$@")" ;;
  https-version)
    out=$(versioned_reply "$1" "$2" "$4" "$5" "${@:6}")
    verdict yes "Protocol version: TLSv$2" "$out" && verdict yes "HTTP/1.1 $3" "$out"
    ;;
  h2-ping)
    out=$(timeout 15 "$PYTHON" "$PEM/h2ping.py" "$@" 2>&1)
    verdict yes "PING ack at TLSv$2, ALPN h2" "$out"
    ;;
  no-handshake)
    out=$(negotiate "$@")
    verdict yes 'alert protocol version' "$out" && verdict no "New, TLSv$2, Cipher is" "$out"
    ;;
  *) echo "unknown probe $probe" >&2; exit 2 ;;
esac
