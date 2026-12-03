#!/bin/bash
# Probes of the OTLP receivers of one container, run from inside it. Each probe exits 0 when the receiver behaves as the
# name says, and prints what it saw when it does not.
#
#   probe.sh https-status <port> <status> <method> <path> [s_client option...]
#       One HTTPS request gets `HTTP/1.1 <status>`.
#   probe.sh https-silent <port> <method> <path> [s_client option...]
#       One HTTPS request gets no HTTP reply: the TLS handshake fails, or the server drops the connection.
#   probe.sh plain-status <port> <status> <path>
#       One plaintext GET gets `HTTP/1.1 <status>`.
#   probe.sh plain-silent <port> <path>
#       One plaintext GET gets no HTTP reply.
#   probe.sh plain-refused <port> <path>
#       One plaintext GET gets no `2xx` or `405` reply. A Go server answers it with `400`, as `net/http` does.
#   probe.sh handshake <port> <1.2|1.3> [s_client option...]
#       A client that offers only that TLS version completes the handshake.
#   probe.sh no-handshake <port> <1.2|1.3> [s_client option...]
#       A client that offers only that TLS version does not complete the handshake.
#
# `s_client option` is an option of `openssl s_client`, such as `-cert /tmp/otlp-tls/client.pem`. The server certificate
# is verified against `server.pem`.
set -u

PEM=${PEM:-/tmp/otlp-tls}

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
  plain-status) verdict yes "HTTP/1.1 $2" "$(plain_reply "$1" "$3")" ;;
  plain-silent) verdict no 'HTTP/1\.' "$(plain_reply "$@")" ;;
  plain-refused) verdict no 'HTTP/1\.[01] \(2[0-9][0-9]\|405\)' "$(plain_reply "$@")" ;;
  handshake) verdict yes "New, TLSv$2, Cipher is" "$(negotiate "$@")" ;;
  no-handshake) verdict no "New, TLSv$2, Cipher is" "$(negotiate "$@")" ;;
  *) echo "unknown probe $probe" >&2; exit 2 ;;
esac
