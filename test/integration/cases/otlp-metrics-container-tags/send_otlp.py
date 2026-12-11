"""Send an OTLP metrics body to a receiver, with a container ID written over the body's placeholder.

Usage: send_otlp.py BODY PLACEHOLDER CONTAINER_ID URL

The body comes from `bin/correctness/otlp-fixtures`. It holds PLACEHOLDER once, and the placeholder has the length of a
container ID. The container ID exists only when the case runs, so this script writes it over the placeholder. The length
prefixes of the body stay valid because the two texts have the same length.
"""

import sys
import urllib.request


def main():
    body_path, placeholder, container_id, url = sys.argv[1:]
    with open(body_path, "rb") as body_file:
        body = body_file.read()

    placeholder = placeholder.encode("utf-8")
    container_id = container_id.encode("utf-8")
    if len(container_id) != len(placeholder):
        sys.exit("the container ID and the placeholder must have the same length")
    if body.count(placeholder) != 1:
        sys.exit("the body must hold the placeholder exactly once")

    request = urllib.request.Request(
        url,
        data=body.replace(placeholder, container_id),
        headers={"Content-Type": "application/x-protobuf"},
        method="POST",
    )
    # A reply that is not a success raises an error, so the step that runs this script fails.
    with urllib.request.urlopen(request, timeout=10) as reply:
        print("status", reply.status)


if __name__ == "__main__":
    main()
