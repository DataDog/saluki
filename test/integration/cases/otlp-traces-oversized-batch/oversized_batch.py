#!/opt/datadog-agent/embedded/bin/python3
"""Send a batch of OTLP traces that is too large for one ADP trace request, and check how it reaches the intake.

The case runs this script in the ADP container. The script uses the standard library only, because it runs in the Agent
image. It builds the large trace when it runs, so the case commits no payload of several megabytes.

Usage:

    oversized_batch.py --port N [--host 127.0.0.1] [--request-timeout 60]
    oversized_batch.py --check --intake-url URL [--request-timeout 10]

The first form sends one OTLP/HTTP request to the receiver on `--port` and requires the answer 200. The second form
reads the span requests that the intake recorded once, and prints a verdict.

The request
-----------

The request holds five traces of the service `otlp-traces-oversized-batch`, each in its own `ResourceSpans`. ADP keeps
the order of the `ResourceSpans` of a request, so its trace encoder receives the traces in this order:

- Four small traces of one span each.
- The large trace. It holds one `SERVER` root and 300 `INTERNAL` children. Each child has an attribute of 20,000 random
  base64 characters, which is below the limit of 25,000 characters of a `meta` value. The random text does not
  compress, so the trace is about 6 MB before compression and about 4.5 MB after it. That is over the 3.2 MB that ADP
  sends in one trace request, so the large trace cannot fit in a request by itself.

The trace encoder accepts each trace into one batch, and only finds out that the batch is too large when it compresses
the batch. It must then split the batch, send each small trace, and drop the large trace. A single split in half puts
two small traces in the same half as the large trace.

The check
---------

The check requires that the spans of the service are the spans of the four small traces, and that they arrived in at
least two requests. Four small traces fit in one request, so more than one request shows that ADP split the batch. The
case runs the check after a step that saw the four spans arrive, and settle, so a single read is enough. It prints one
verdict:

- `PASS`: the spans of the small traces arrived, in at least two requests, and no span of the large trace arrived. The
  exit code is 0.
- `FAIL`: a span is missing or unexpected, or the spans arrived in one request. The exit code is 1.
- `ERROR`: the dump is not readable, or it does not have the expected shape. The exit code is 2.
"""

import argparse
import base64
import http.client
import json
import os
import socket
import struct
import sys
import time
import urllib.error
import urllib.request

SERVICE = "otlp-traces-oversized-batch"

# The trace IDs of the small traces, and of the large trace. Each one is also the seed of the span IDs of its trace.
SMALL_TRACE_IDS = (0x0B01, 0x0B02, 0x0B03, 0x0B04)
LARGE_TRACE_ID = 0x0B10

# The children of the root of the large trace, and the characters of the attribute of each child.
CHILDREN = 300
ATTRIBUTE_CHARS = 20_000

SPAN_KIND_SERVER = 2
SPAN_KIND_INTERNAL = 1

# The `Content-Type` that the receiver accepts for a protobuf body.
CONTENT_TYPE = "application/x-protobuf"


# --- The request ------------------------------------------------------------------------------------------------


def varint(value):
    out = bytearray()
    while True:
        low = value & 0x7F
        value >>= 7
        if not value:
            out.append(low)
            return bytes(out)
        out.append(low | 0x80)


def varint_field(field, value):
    return varint(field << 3) + varint(value)


def fixed64_field(field, value):
    return varint(field << 3 | 1) + struct.pack("<Q", value)


def bytes_field(field, payload):
    return varint(field << 3 | 2) + varint(len(payload)) + payload


def span_id(trace, number):
    return ((trace << 32) | number).to_bytes(8, "big")


def resource_protobuf():
    value = bytes_field(1, SERVICE.encode())  # AnyValue.string_value
    attribute = bytes_field(1, b"service.name") + bytes_field(2, value)  # KeyValue
    return bytes_field(1, attribute)  # Resource.attributes


def filler():
    """Random text that does not compress: base64 of random bytes."""
    return base64.b64encode(os.urandom(ATTRIBUTE_CHARS * 3 // 4)).decode()


def span_protobuf(trace, number, name, kind, now, parent=None, text=None):
    span = (
        bytes_field(1, trace.to_bytes(16, "big"))
        + bytes_field(2, span_id(trace, number))
        + (bytes_field(4, span_id(trace, parent)) if parent else b"")
        + bytes_field(5, name.encode())
        + varint_field(6, kind)
        + fixed64_field(7, now - 5_000_000)
        + fixed64_field(8, now)
    )
    if text is not None:
        value = bytes_field(1, text.encode())  # AnyValue.string_value
        span += bytes_field(9, bytes_field(1, b"oversized_batch.filler") + bytes_field(2, value))  # Span.attributes
    return span


def resource_spans(spans):
    scope_spans = b"".join(bytes_field(2, span) for span in spans)  # ScopeSpans.spans
    return bytes_field(1, resource_protobuf()) + bytes_field(2, scope_spans)  # ResourceSpans.scope_spans


def request_body(now):
    """The ExportTraceServiceRequest: the small traces, then the large trace."""
    traces = [
        [span_protobuf(trace, 1, "otlpprobe.oversized_batch.small", SPAN_KIND_SERVER, now)] for trace in SMALL_TRACE_IDS
    ]
    large = [span_protobuf(LARGE_TRACE_ID, 1, "otlpprobe.oversized_batch.large.root", SPAN_KIND_SERVER, now)]
    for number in range(2, CHILDREN + 2):
        large.append(
            span_protobuf(
                LARGE_TRACE_ID,
                number,
                "otlpprobe.oversized_batch.large.child",
                SPAN_KIND_INTERNAL,
                now,
                parent=1,
                text=filler(),
            )
        )
    traces.append(large)
    return b"".join(bytes_field(1, resource_spans(spans)) for spans in traces)


def send(args):
    body = request_body(time.time_ns())
    print(f"sending {len(body)} bytes to {args.host}:{args.port}", flush=True)
    connection = http.client.HTTPConnection(args.host, args.port, timeout=args.request_timeout)
    try:
        connection.request("POST", "/v1/traces", body, {"Content-Type": CONTENT_TYPE})
        response = connection.getresponse()
        status, answer = response.status, response.read()
    except (OSError, http.client.HTTPException) as error:
        print(f"ERROR the request ended with {type(error).__name__}: {error}", flush=True)
        return 2
    finally:
        connection.close()
    print(f"answer {status} body={answer[:100]!r}", flush=True)
    if status != 200:
        print(f"FAIL the receiver answered {status}, not 200", flush=True)
        return 1
    return 0


# --- The check --------------------------------------------------------------------------------------------------


class DumpError(Exception):
    """The dump of the intake is not readable, or does not have the expected shape."""


def read_dump(url, timeout):
    try:
        with urllib.request.urlopen(f"{url.rstrip('/')}/traces/dump_span_requests", timeout=timeout) as response:
            if response.status != 200:
                raise DumpError(f"the intake answered {response.status}")
            return json.load(response)
    except (OSError, http.client.HTTPException, urllib.error.URLError, socket.timeout) as error:
        raise DumpError(f"the dump is not readable: {type(error).__name__}: {error}") from error
    except ValueError as error:
        raise DumpError(f"the dump is not JSON: {error}") from error


def trace_ids_by_request(dump):
    """The trace ID of each span of the service, for each request that carries one."""
    if not isinstance(dump, list):
        raise DumpError("the dump is not a list of requests")
    requests = []
    for request in dump:
        items = request.get("items") if isinstance(request, dict) else None
        if not isinstance(items, list):
            raise DumpError("a request of the dump has no list of items")
        trace_ids = []
        for span in items:
            if not isinstance(span, dict) or not isinstance(span.get("service"), str):
                raise DumpError("a span of the dump has no service")
            if span["service"] != SERVICE:
                continue
            if not isinstance(span.get("trace_id"), int):
                raise DumpError("a span of the service has no trace ID")
            trace_ids.append(span["trace_id"])
        if trace_ids:
            requests.append(trace_ids)
    return requests


def judge(requests):
    """The verdict on the spans of the service, grouped by request: `(verdict, message)`."""
    trace_ids = sorted(trace_id for request in requests for trace_id in request)
    if trace_ids != sorted(SMALL_TRACE_IDS):
        large = trace_ids.count(LARGE_TRACE_ID)
        return "FAIL", (
            f"the spans have the trace IDs {[hex(trace_id) for trace_id in trace_ids if trace_id != LARGE_TRACE_ID]} "
            f"and {large} spans of the large trace, not one span of each small trace"
        )
    if len(requests) < 2:
        return "FAIL", "the small traces arrived in one request, so ADP did not split the batch"
    return "PASS", f"the {len(SMALL_TRACE_IDS)} small traces arrived in {len(requests)} requests, without the large trace"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="read the intake, not send the request")
    parser.add_argument("--port", type=int, help="the port of the receiver")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--intake-url", help="the URL of the intake, such as http://intake:2049")
    parser.add_argument("--request-timeout", type=float)
    args = parser.parse_args(argv)
    if args.check:
        if not args.intake_url:
            parser.error("--check needs --intake-url")
        try:
            requests = trace_ids_by_request(read_dump(args.intake_url, args.request_timeout or 10))
        except DumpError as error:
            print(f"ERROR {error}", flush=True)
            return 2
        verdict, message = judge(requests)
        print(f"{verdict} {SERVICE}: {message}", flush=True)
        return 0 if verdict == "PASS" else 1
    if args.port is None:
        parser.error("--port is required")
    args.request_timeout = args.request_timeout or 60
    return send(args)


if __name__ == "__main__":
    sys.exit(main())
