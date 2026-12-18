"""Checks the stats requests of the probe service at each intake.

The Agent splits stats by their number of groups only, so it sends the stats of a bucket in one request. ADP also
splits stats that exceed the compressed size limit of a request. The check passes when:

- the largest stats request of the Agent exceeds the limit, so the fixture makes stats that one request can't hold;
- no stats request of ADP exceeds the limit;
- ADP sent the groups of one bucket in more than one request;
- ADP sent each group of a bucket in one request only.

`compare` checks that the groups that reach each intake are the same. The mock intake keeps neither the body of a
request nor the `splitPayload` field of its payload, so the check reads the size of a request from its
`Content-Length` header, and does not check the field.

Usage: check_split.py <ADP intake URL> <Agent intake URL>
"""

import json
import sys
import urllib.request
from collections import defaultdict

SERVICE = "probe-stats-split"

# The compressed size limit of a request to the intake.
COMPRESSED_LIMIT = 3_200_000

ADP_USER_AGENT = "agent-data-plane/"
TRACE_AGENT_USER_AGENT = "Datadog Trace Agent/"


def stats_requests(intake_url, user_agent):
    """Returns the size and the groups of each stats request of `user_agent` that holds a group of the service.

    A group is its aggregation key and the time frame of its bucket.
    """
    with urllib.request.urlopen(f"{intake_url}/traces/dump_stats_requests", timeout=60) as response:
        records = json.load(response)

    requests = []
    for record in records:
        headers = record["headers"]
        if not headers.get("user-agent", "").startswith(user_agent):
            continue
        groups = [
            (key, timeframe)
            for key, group in record["items"]["groups"].items()
            for timeframe, stats in group["buckets"].items()
            if stats["service"] == SERVICE
        ]
        if not groups:
            continue
        if "content-length" not in headers:
            sys.exit(f"stats request {record['seq']} of '{user_agent}' has no Content-Length header")
        requests.append((record["seq"], int(headers["content-length"]), groups))
    return requests


def check(adp_requests, agent_requests):
    """Returns the failures of the check."""
    if not agent_requests:
        return ["the Agent sent no stats of the service"]
    if not adp_requests:
        return ["ADP sent no stats of the service"]

    failures = []
    largest_agent = max(size for _, size, _ in agent_requests)
    if largest_agent <= COMPRESSED_LIMIT:
        failures.append(
            f"the largest stats request of the Agent has {largest_agent} bytes, within the limit of {COMPRESSED_LIMIT}"
            " bytes, so the fixture does not make stats that ADP has to split"
        )

    for seq, size, _ in adp_requests:
        if size > COMPRESSED_LIMIT:
            failures.append(f"stats request {seq} of ADP has {size} bytes, over the limit of {COMPRESSED_LIMIT} bytes")

    requests_by_timeframe = defaultdict(set)
    requests_by_group = defaultdict(list)
    for seq, _, groups in adp_requests:
        for group in groups:
            requests_by_timeframe[group[1]].add(seq)
            requests_by_group[group].append(seq)

    if all(len(seqs) < 2 for seqs in requests_by_timeframe.values()):
        failures.append(
            "ADP sent the groups of each bucket in one request: "
            + ", ".join(f"bucket {timeframe} in request {min(seqs)}" for timeframe, seqs in requests_by_timeframe.items())
        )

    duplicates = {group: seqs for group, seqs in requests_by_group.items() if len(seqs) > 1}
    if duplicates:
        (key, timeframe), seqs = next(iter(duplicates.items()))
        failures.append(
            f"ADP sent {len(duplicates)} groups in more than one request, such as group {key} of bucket {timeframe}"
            f" in requests {seqs}"
        )

    return failures


def main():
    adp_url, agent_url = sys.argv[1:]
    adp_requests = stats_requests(adp_url, ADP_USER_AGENT)
    agent_requests = stats_requests(agent_url, TRACE_AGENT_USER_AGENT)
    for name, requests in (("ADP", adp_requests), ("Agent", agent_requests)):
        for seq, size, groups in requests:
            print(f"{name} stats request {seq}: {size} bytes, {len(groups)} groups of the service")

    failures = check(adp_requests, agent_requests)
    if failures:
        sys.exit("\n".join(failures))
    print("ADP split the stats of the service into requests within the limit")


if __name__ == "__main__":
    main()
