#!/bin/sh
# Sends one OTLP/gRPC export request to a receiver with millstone, and checks the gRPC status of the answer.
#
# Usage: probe.sh <target> <metrics|traces> <body-file> <status>
#
# `target` names a variable of targets.env. `body-file` holds a serialized export request. `status` is 0 for a call that
# the receiver serves, and 12 for `UNIMPLEMENTED`. No step of panoramic sends a gRPC request, and the image of the
# sender holds millstone but not curl. Millstone takes its payload from its configuration, so this script writes the
# configuration around the bytes of the fixture. A failed call makes millstone exit with 1 and log the status, and tonic
# words `UNIMPLEMENTED` as below. Tonic also maps an HTTP 404 to it, which is why the targets are gRPC ports.
set -u
. /probe/targets.env

target=$1
signal=$2
body=$3
expected=$4

eval "base=\${$target}"

case $signal in
metrics) service=opentelemetry.proto.collector.metrics.v1.MetricsService ;;
traces) service=opentelemetry.proto.collector.trace.v1.TraceService ;;
*)
    echo "unknown signal $signal" >&2
    exit 2
    ;;
esac

payload=$(base64 -w0 "$body") || exit 2
[ -n "$payload" ] || { echo "empty probe body: $body" >&2; exit 2; }
config=$(mktemp) || exit 2
trap 'rm -f "$config"' EXIT
cat >"$config" <<EOF
seed: [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97, 101, 103, 107, 109, 113, 127, 131]
target: "$base/$service/Export"
volume: 1
corpus:
  size: 1
  payload:
    static_base64: "$payload"
EOF

output=$(/usr/local/bin/millstone "$config" 2>&1)
exit_code=$?

case $exit_code in
0) got=0 ;;
*)
    if printf %s "$output" | grep -qF "Operation is not implemented or not supported"; then
        got=12
    else
        got="millstone-exit-$exit_code"
    fi
    ;;
esac

echo "grpc $target $signal: $got (expected $expected)"
if [ "$got" != "$expected" ]; then
    printf %s "$output" | tail -n 5
    exit 1
fi
