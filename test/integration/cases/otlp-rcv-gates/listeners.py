"""Checks the TCP listeners of the network namespace that it runs in.

Usage: listeners.py --present <ports> --absent <ports>

`--present` lists ports that must listen: a listener of the same process or arm, which shows that the process runs and
that this script sees its sockets. The check waits for them. `--absent` lists ports that must not listen. A listener on
a loopback address counts, which a connection from another container does not reach. The check reads the ports on
every address, and it cannot say which process holds one.
"""

import argparse
import sys
import time

WAIT_FOR_PRESENT = 40
ABSENT_SAMPLES = 3
ABSENT_INTERVAL = 2
LISTEN = "0A"


def listening_ports():
    ports = set()
    for table in ("/proc/net/tcp", "/proc/net/tcp6"):
        try:
            with open(table) as handle:
                rows = handle.read().splitlines()[1:]
        except OSError:
            continue
        for row in rows:
            fields = row.split()
            if len(fields) > 3 and fields[3] == LISTEN:
                ports.add(int(fields[1].rsplit(":", 1)[1], 16))
    return ports


def parse(ports):
    return {int(port) for port in ports.split(",") if port}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--present", type=parse, required=True)
    parser.add_argument("--absent", type=parse, required=True)
    args = parser.parse_args()

    deadline = time.time() + WAIT_FOR_PRESENT
    while True:
        ports = listening_ports()
        if args.present <= ports:
            break
        if time.time() > deadline:
            print("no listener on %s after %ds; listening: %s" % (sorted(args.present - ports), WAIT_FOR_PRESENT, sorted(ports)))
            return 1
        time.sleep(1)

    for sample in range(ABSENT_SAMPLES):
        ports = listening_ports()
        found = args.absent & ports
        if found:
            print("listening on %s; listening: %s" % (sorted(found), sorted(ports)))
            return 1
        if sample < ABSENT_SAMPLES - 1:
            time.sleep(ABSENT_INTERVAL)
    print("listening on %s, and on none of %s" % (sorted(args.present), sorted(args.absent)))
    return 0


sys.exit(main())
