#!/bin/sh
# Sends one OTLP/gRPC export request to a receiver and checks the gRPC status of the answer.
#
# Usage: probe.sh <target> <metrics|traces> <body-file> <status>
#
# `target` names a variable of targets.env. `body-file` holds a serialized export request. A body is at most 255 bytes
# long, because the length prefix that gRPC puts before a message has one length byte here. No step of panoramic sends
# a gRPC request, so the case sends it with curl.
set -u
. /probe/targets.env

target=$1
signal=$2
body=$3
expected=$4

eval "base=\${$target}"
# The case writes an address with the scheme of its protocol. curl wants `http`, for gRPC over HTTP/2 as well.
base=http://${base#*://}

case $signal in
metrics) service=opentelemetry.proto.collector.metrics.v1.MetricsService ;;
traces) service=opentelemetry.proto.collector.trace.v1.TraceService ;;
*)
    echo "unknown signal $signal" >&2
    exit 2
    ;;
esac

length=$(wc -c <"$body")
[ "$length" -le 255 ] || { echo "body $body is $length bytes, more than 255" >&2; exit 2; }
headers=$({
    printf "\\000\\000\\000\\000\\$(printf %03o "$length")"
    cat "$body"
} | curl -s --http2-prior-knowledge --max-time 10 -o /dev/null -D - \
    -H 'Content-Type: application/grpc' -H 'TE: trailers' --data-binary @- "$base/$service/Export")
curl_exit=$?
got=$(printf %s "$headers" | tr -d '\r' | awk -F': *' 'tolower($1) == "grpc-status" {print $2}')
[ "$curl_exit" -eq 0 ] || got="curl-exit-$curl_exit"
echo "grpc $target $signal: $got (expected $expected)"
[ "$got" = "$expected" ]
